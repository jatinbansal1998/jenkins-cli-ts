//! The one build follower. `build --watch`, `wait` (with `status --watch`,
//! `cancel` and `replay --follow --json`), and `logs` or `replay --follow`
//! on a queued build all wait on a build the same way: poll its queue item
//! until the build exists, then the build until it ends, keep polling while
//! Jenkins is unavailable, and read the watch keys. Each caller renders the
//! [`FollowEvent`]s in its own words.

use std::collections::VecDeque;
use std::time::Instant;

use super::{
    JenkinsOutage, WatchAction, WatchControls, find_queue_item_for_job, find_watched_build,
    next_watch_poll_ms, started_triggered_build, wait_for_poll_interval,
};
use crate::config::resolve::assert_protected_mutation_allowed;
use crate::error::{CliError, ErrorCode};
use crate::jenkins::client::JenkinsClient;
use crate::jenkins::models::BuildStatus;
use crate::session::Session;

/// What to follow.
#[derive(Debug, Clone)]
pub enum FollowTarget {
    /// A build this CLI started, as far as its trigger knew it.
    Triggered {
        job_url: String,
        build_url: Option<String>,
        build_number: Option<i64>,
        queue_url: Option<String>,
        /// `Triggered::baseline`: the job's last build number before the
        /// trigger. Only a newer build can be the triggered one.
        baseline: i64,
    },
    /// A known build.
    Build {
        job_url: Option<String>,
        build_url: String,
        build_number: Option<i64>,
    },
    /// A queue item someone named. With its job, the job's last build is
    /// read before the item, so a build found once the item is gone must be
    /// newer than it; without, a gone item is an error.
    Queue {
        queue_url: String,
        job_url: Option<String>,
    },
    /// A job: its newest queued build, else its last build.
    Job { job_url: String },
}

impl FollowTarget {
    pub fn job_url(&self) -> Option<&str> {
        match self {
            FollowTarget::Triggered { job_url, .. } | FollowTarget::Job { job_url } => {
                Some(job_url)
            }
            FollowTarget::Build { job_url, .. } | FollowTarget::Queue { job_url, .. } => {
                job_url.as_deref()
            }
        }
    }
}

/// What one step of following found.
#[derive(Debug)]
pub enum FollowEvent {
    /// Jenkins became unavailable or reachable again; following goes on.
    Outage(String),
    /// The queue item has no build yet.
    Queued { elapsed_ms: u64 },
    /// Neither a queue item nor a build is known yet.
    Waiting { elapsed_ms: u64 },
    /// The build is known now; it was not when following started.
    Started { build_url: String },
    /// The build is running.
    Running(Box<BuildStatus>),
    /// The build ended. `build_url` is Jenkins' URL for it. Final.
    Finished {
        status: Box<BuildStatus>,
        build_url: String,
    },
    /// Jenkins cancelled the queue item before its build started. Final.
    QueueCancelled,
    /// `c` asked Jenkins to stop the build; following goes on to its end.
    StopRequested { message: String },
    /// `c` cancelled the queue item. Final.
    QueueItemCancelled { message: String },
    /// `c` failed; following goes on.
    CancelFailed(CliError),
    /// Esc: following stopped; the build may still be running. Final.
    Stopped,
    /// The timeout passed. Final.
    TimedOut { elapsed_ms: u64 },
}

/// Follows one build; call [`BuildFollower::next`] until a final event.
pub struct BuildFollower<'a> {
    session: &'a Session,
    job_url: Option<String>,
    build_url: Option<String>,
    build_number: Option<i64>,
    queue_url: Option<String>,
    /// The job's last build number before the followed build could start,
    /// 0 for none; `None` until known. Only a newer build is the followed
    /// one.
    baseline: Option<i64>,
    /// `FollowTarget::Job`: with neither a build nor a queue item known,
    /// take the job's queued or last build rather than wait for one above
    /// the baseline.
    any_job_build: bool,
    controls: Option<WatchControls>,
    interval_ms: Option<u64>,
    timeout_ms: Option<u64>,
    outage: JenkinsOutage,
    started_at: Instant,
    completed_polls: u64,
    /// Set after a poll that left nothing new: wait before the next one.
    delay_ms: Option<u64>,
    events: VecDeque<FollowEvent>,
}

/// What a cancel key did.
enum Cancelled {
    /// Jenkins was asked to stop this build.
    Build {
        build_url: String,
        build_number: Option<i64>,
    },
    /// The queue item was cancelled.
    Queue(String),
}

impl<'a> BuildFollower<'a> {
    /// `interval_ms` is `--interval`, `None` to ramp up; `controls` are the
    /// watch keys, when the caller listens for them.
    pub fn new(
        session: &'a Session,
        target: FollowTarget,
        interval_ms: Option<u64>,
        timeout_ms: Option<u64>,
        controls: Option<WatchControls>,
    ) -> BuildFollower<'a> {
        let any_job_build = matches!(target, FollowTarget::Job { .. });
        let (job_url, build_url, build_number, queue_url, baseline) = match target {
            FollowTarget::Triggered {
                job_url,
                build_url,
                build_number,
                queue_url,
                baseline,
            } => (
                Some(job_url),
                build_url,
                build_number,
                queue_url,
                Some(baseline),
            ),
            FollowTarget::Build {
                job_url,
                build_url,
                build_number,
            } => (job_url, Some(build_url), build_number, None, None),
            FollowTarget::Queue { queue_url, job_url } => {
                (job_url, None, None, Some(queue_url), None)
            }
            FollowTarget::Job { job_url } => (Some(job_url), None, None, None, None),
        };
        BuildFollower {
            session,
            any_job_build,
            job_url,
            build_url,
            build_number,
            queue_url,
            baseline,
            controls,
            interval_ms,
            timeout_ms,
            outage: JenkinsOutage::new(interval_ms),
            started_at: Instant::now(),
            completed_polls: 0,
            delay_ms: None,
            events: VecDeque::new(),
        }
    }

    /// Whether Esc and `c` are read.
    pub fn has_controls(&self) -> bool {
        self.controls.is_some()
    }

    pub fn build_url(&self) -> Option<&str> {
        self.build_url.as_deref()
    }

    pub fn build_number(&self) -> Option<i64> {
        self.build_number
    }

    /// The next event. Waits between polls; an error is one Jenkins
    /// answered with, or an outage that outlasted its limit.
    pub async fn next(&mut self) -> Result<FollowEvent, CliError> {
        loop {
            if let Some(event) = self.events.pop_front() {
                return Ok(event);
            }
            if let Some(delay_ms) = self.delay_ms.take() {
                // The timeout holds whatever the interval or outage delay.
                let left_ms = self.timeout_ms.map(|timeout| {
                    timeout.saturating_sub(self.started_at.elapsed().as_millis() as u64)
                });
                let delay_ms = left_ms.map_or(delay_ms, |left_ms| delay_ms.min(left_ms));
                wait_for_poll_interval(self.controls.as_ref(), delay_ms).await;
            }
            let elapsed_ms = self.started_at.elapsed().as_millis() as u64;
            if self.timeout_ms.is_some_and(|timeout| elapsed_ms >= timeout) {
                return Ok(FollowEvent::TimedOut { elapsed_ms });
            }
            if let Some(event) = self.read_keys().await {
                return Ok(event);
            }
            match self.poll(elapsed_ms).await {
                Ok(event) => {
                    // Ahead of what this poll found, which may be the last
                    // event a caller reads.
                    let mut recovered = None;
                    self.outage
                        .recovered(&mut |message| recovered = Some(outage_event(message)));
                    if let Some(recovered) = recovered {
                        self.events.push_front(recovered);
                    }
                    // `None`: the queue item became a build; poll it at once.
                    if let Some(event) = event {
                        if matches!(
                            event,
                            FollowEvent::Queued { .. }
                                | FollowEvent::Waiting { .. }
                                | FollowEvent::Running(_)
                        ) {
                            self.delay_ms =
                                Some(next_watch_poll_ms(self.completed_polls, self.interval_ms));
                            self.completed_polls += 1;
                        }
                        self.events.push_back(event);
                    }
                }
                Err(error) => {
                    let events = &mut self.events;
                    let delay_ms = self.outage.retry_delay_ms(error, &mut |message| {
                        events.push_back(outage_event(message))
                    })?;
                    self.delay_ms = Some(delay_ms);
                }
            }
        }
    }

    /// One poll: the build's status once it is known, else its queue item,
    /// else the job's builds. `None` when the build just became known.
    async fn poll(&mut self, elapsed_ms: u64) -> Result<Option<FollowEvent>, CliError> {
        let client = &self.session.client;
        if let Some(build_url) = self.build_url.clone() {
            let status = client.get_build_status(&build_url).await?;
            if status.building {
                return Ok(Some(FollowEvent::Running(Box::new(status))));
            }
            let build_url = status
                .build_url
                .clone()
                .filter(|url| !url.is_empty())
                .unwrap_or(build_url);
            return Ok(Some(FollowEvent::Finished {
                status: Box::new(status),
                build_url,
            }));
        }
        if let Some(queue_url) = self.queue_url.clone() {
            if self.baseline.is_none()
                && let Some(job_url) = &self.job_url
            {
                self.baseline = Some(last_build_number(client, job_url).await?);
            }
            let item = client.get_queue_build(&queue_url).await?;
            match item {
                Some(item) => {
                    if let Some(build_url) = item.build_url {
                        self.started(build_url, item.build_number);
                        return Ok(None);
                    }
                    if item.cancelled {
                        return Ok(Some(FollowEvent::QueueCancelled));
                    }
                }
                // The job's build is only a fallback once the queue item is
                // gone. Without the job nothing else names the build, so
                // waiting would never end.
                None => {
                    let (Some(job_url), Some(baseline)) = (&self.job_url, self.baseline) else {
                        return Err(queue_item_gone(&queue_url));
                    };
                    if let Some(build) = find_watched_build(client, job_url, Some(baseline)).await?
                    {
                        self.started(build.build_url, Some(build.build_number));
                        return Ok(None);
                    }
                }
            }
            return Ok(Some(FollowEvent::Queued { elapsed_ms }));
        }
        let job_url = self
            .job_url
            .clone()
            .expect("a follow target names a build, a queue item or a job");
        if self.any_job_build {
            // A queued build is the one to wait for: the job's last build
            // ran before it. The baseline is read before the queue, so a
            // build leaving the queue in between is newer than it.
            let baseline = last_build_number(client, &job_url).await?;
            let items = client.list_queue_items().await?;
            if let Some(item) = find_queue_item_for_job(&items, &job_url) {
                self.queue_url = Some(item.queue_url.clone());
                self.baseline = Some(baseline);
                return Ok(None);
            }
            // Read again: a build that left the queue after the first read
            // is the job's last build now.
            if let Some(last) = client.get_last_build(&job_url).await? {
                self.started(last.build_url, Some(last.build_number));
                return Ok(None);
            }
        } else if let Some(build) = find_watched_build(client, &job_url, self.baseline).await? {
            self.started(build.build_url, Some(build.build_number));
            return Ok(None);
        }
        Ok(Some(FollowEvent::Waiting { elapsed_ms }))
    }

    fn started(&mut self, build_url: String, build_number: Option<i64>) {
        self.queue_url = None;
        self.build_url = Some(build_url.clone());
        self.build_number = build_number;
        self.events.push_back(FollowEvent::Started { build_url });
    }

    /// Esc stops following; `c` cancels the build or its queue item.
    async fn read_keys(&mut self) -> Option<FollowEvent> {
        let controls = self.controls.as_ref()?;
        match controls.action()? {
            WatchAction::Stop => Some(FollowEvent::Stopped),
            WatchAction::Cancel => {
                controls.clear();
                Some(match self.cancel().await {
                    Ok(Cancelled::Build {
                        build_url,
                        build_number,
                    }) => {
                        let message = format!("Cancellation requested for build: {build_url}");
                        self.queue_url = None;
                        self.build_url = Some(build_url);
                        self.build_number = build_number.or(self.build_number);
                        FollowEvent::StopRequested { message }
                    }
                    Ok(Cancelled::Queue(queue_url)) => FollowEvent::QueueItemCancelled {
                        message: format!("Cancelled queue item: {queue_url}"),
                    },
                    Err(error) => FollowEvent::CancelFailed(error),
                })
            }
        }
    }

    /// Cancels what is followed: its build, else its queue item. Before
    /// either is known, a triggered build is only one above the baseline;
    /// a job's is its running build or newest queue item.
    async fn cancel(&self) -> Result<Cancelled, CliError> {
        // Following itself reads only, but the cancel key writes to Jenkins.
        assert_protected_mutation_allowed(&self.session.env)?;
        let client = &self.session.client;
        if let Some(build_url) = self.build_url.as_deref() {
            client.stop_build(build_url).await?;
            return Ok(Cancelled::Build {
                build_url: build_url.to_string(),
                build_number: None,
            });
        }
        if let Some(queue_url) = self.queue_url.as_deref() {
            if client.cancel_queue_item(queue_url).await? {
                return Ok(Cancelled::Queue(queue_url.to_string()));
            }
            // The job's running build may be someone else's, so it is no
            // stand-in for the followed queue item.
            return Err(CliError::new(
                ErrorCode::NoActiveBuild,
                format!("Queue item {queue_url} is no longer in the queue; nothing was cancelled."),
                vec!["The watch continues. Press c again once the build has started.".to_string()],
            ));
        }
        if let Some(job_url) = self.job_url.as_deref() {
            if !self.any_job_build {
                let started =
                    started_triggered_build(client, job_url, self.baseline.unwrap_or(0)).await?;
                client.stop_build(&started.build_url).await?;
                return Ok(Cancelled::Build {
                    build_url: started.build_url,
                    build_number: None,
                });
            }
            if let Some(last) = client.get_last_build(job_url).await?
                && last.building
            {
                client.stop_build(&last.build_url).await?;
                return Ok(Cancelled::Build {
                    build_url: last.build_url,
                    build_number: Some(last.build_number),
                });
            }
            let items = client.list_queue_items().await?;
            if let Some(item) = find_queue_item_for_job(&items, job_url)
                && client.cancel_queue_item(&item.queue_url).await?
            {
                return Ok(Cancelled::Queue(item.queue_url.clone()));
            }
        }
        Err(CliError::new(
            ErrorCode::NoActiveBuild,
            "No running or queued build found for the current watch.",
            vec!["The build may have already completed.".to_string()],
        ))
    }
}

/// A queue item Jenkins no longer has (404), followed without its job.
fn queue_item_gone(queue_url: &str) -> CliError {
    CliError::new(
        ErrorCode::QueueItemNotFound,
        format!(
            "Queue item {queue_url} is not in the queue: its build already started, or it never existed."
        ),
        vec![
            "Jenkins forgets a queue item 5 minutes after it leaves the queue. Find its build with `jenkins-cli history`."
                .to_string(),
        ],
    )
}

fn outage_event(message: &str) -> FollowEvent {
    FollowEvent::Outage(message.to_string())
}

/// The job's last build number, 0 when it has none.
async fn last_build_number(client: &JenkinsClient, job_url: &str) -> Result<i64, CliError> {
    Ok(client
        .get_last_build(job_url)
        .await?
        .map_or(0, |last| last.build_number))
}
