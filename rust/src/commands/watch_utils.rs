//! Polling helpers shared by the commands that follow a build. Ported from
//! `src/commands/watch-utils.ts`. The Esc/c watch controls need raw key
//! input, which arrives with the prompt layer (PR 2c).

use std::time::Instant;

use crate::error::{CliError, ErrorCode};
use crate::format::format_duration;
use crate::jenkins::client::JenkinsClient;
use crate::jenkins::http::is_jenkins_unavailable;
use crate::jenkins::models::{LastBuildSummary, QueueItemSummary};
use crate::jenkins::urls::are_same_job_urls;
use crate::util::parse_duration_ms;

/// How long a watch keeps polling while Jenkins cannot answer.
pub const JENKINS_UNAVAILABLE_LIMIT_MS: u64 = 10 * 60_000;
/// While Jenkins is unavailable, polls back off up to this delay.
const UNAVAILABLE_MAX_DELAY_MS: u64 = 30_000;
const DEFAULT_WATCH_INTERVAL_MS: u64 = 5_000;
const WATCH_INTERVAL_RAMP_STEP_MS: u64 = 1_000;

/// Delay before the next watch poll. An explicit interval is used as is.
/// Otherwise polls start at 1s and grow by 1s up to the default, so a short
/// build reports as soon as it finishes while a long one costs no extra load.
pub fn next_watch_poll_ms(completed_polls: u64, interval_ms: Option<u64>) -> u64 {
    interval_ms.unwrap_or_else(|| {
        DEFAULT_WATCH_INTERVAL_MS.min((completed_polls + 1) * WATCH_INTERVAL_RAMP_STEP_MS)
    })
}

/// `--interval`; `None` when absent or blank, so polls ramp up.
pub fn parse_watch_interval_ms(value: Option<&str>) -> Result<Option<u64>, CliError> {
    let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let interval = parse_duration_ms(value, "--interval")?;
    if interval == 0 {
        return Err(CliError::usage(
            "Invalid --interval value.",
            vec!["Use an interval greater than 0ms (e.g. --interval 5s).".to_string()],
        ));
    }
    Ok(Some(interval))
}

/// Keeps a watch polling while Jenkins is temporarily unavailable, as while
/// the controller restarts. Watches only read an existing build or queue
/// item, so repeating a poll is safe. Each caller shows the messages its own
/// way: a live spinner keeps them in scrollback.
pub struct JenkinsOutage {
    poll_interval_ms: u64,
    started_at: Option<Instant>,
    delay_ms: u64,
}

impl JenkinsOutage {
    /// `interval_ms` is the watch's explicit interval; `None` backs off from
    /// the default.
    pub fn new(interval_ms: Option<u64>) -> JenkinsOutage {
        let poll_interval_ms = interval_ms.unwrap_or(DEFAULT_WATCH_INTERVAL_MS);
        JenkinsOutage {
            poll_interval_ms,
            started_at: None,
            delay_ms: poll_interval_ms,
        }
    }

    /// How long to wait before the next poll, or `error` back when it does
    /// not mean Jenkins is unavailable or the outage outlasted the limit.
    pub fn retry_delay_ms(
        &mut self,
        error: CliError,
        report: &mut dyn FnMut(&str),
    ) -> Result<u64, CliError> {
        if !is_jenkins_unavailable(&error) {
            return Err(error);
        }
        let Some(started_at) = self.started_at else {
            self.started_at = Some(Instant::now());
            self.delay_ms = self.poll_interval_ms;
            report(&format!(
                "Jenkins is unavailable, retrying for up to {}. {}",
                format_duration(JENKINS_UNAVAILABLE_LIMIT_MS as i64),
                error.message
            ));
            return Ok(self.delay_ms);
        };
        let elapsed_ms = started_at.elapsed().as_millis() as u64;
        if elapsed_ms >= JENKINS_UNAVAILABLE_LIMIT_MS {
            return Err(CliError::new(
                ErrorCode::JenkinsUnreachable,
                format!(
                    "Jenkins stayed unavailable for {}, so the watch stopped. {}",
                    format_duration(elapsed_ms as i64),
                    error.message
                ),
                vec![
                    "The build may still be running. Check it with `status`, or resume with `wait`."
                        .to_string(),
                ],
            )
            .caused_by(error));
        }
        self.delay_ms =
            (self.delay_ms * 2).min(self.poll_interval_ms.max(UNAVAILABLE_MAX_DELAY_MS));
        Ok(self.delay_ms)
    }

    /// Call after a poll succeeds.
    pub fn recovered(&mut self, report: &mut dyn FnMut(&str)) {
        if let Some(started_at) = self.started_at.take() {
            report(&format!(
                "Jenkins is reachable again after {}.",
                format_duration(started_at.elapsed().as_millis() as i64)
            ));
        }
    }
}

/// The job's newest build, if it is the one a watch is waiting for: a build
/// newer than the one seen before the trigger. The baseline itself is never
/// the watched build, even while it is still running: a build queued behind
/// it has not started yet.
pub async fn find_watched_build(
    client: &JenkinsClient,
    job_url: &str,
    baseline_build_number: Option<i64>,
) -> Result<Option<LastBuildSummary>, CliError> {
    let Some(last) = client.get_last_build(job_url).await? else {
        return Ok(None);
    };
    let watched = baseline_build_number.is_none_or(|baseline| last.build_number > baseline);
    Ok(watched.then_some(last))
}

/// The job's most recently queued item.
pub fn find_queue_item_for_job<'a>(
    items: &'a [QueueItemSummary],
    job_url: &str,
) -> Option<&'a QueueItemSummary> {
    // The first of equal timestamps wins, as the TS stable sort kept it.
    items
        .iter()
        .filter(|item| are_same_job_urls(item.job_url.as_deref(), Some(job_url)))
        .fold(
            None,
            |newest: Option<&QueueItemSummary>, item| match newest {
                Some(newest)
                    if newest.in_queue_since.unwrap_or(0) >= item.in_queue_since.unwrap_or(0) =>
                {
                    Some(newest)
                }
                _ => Some(item),
            },
        )
}
