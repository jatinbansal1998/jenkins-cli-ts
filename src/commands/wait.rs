//! `wait`: poll a build, a queue item or a job's next build until it
//! finishes, and exit with a code for its result. Ported from
//! `src/commands/wait.ts`. `status --watch`, `cancel` and `replay --follow
//! --json` reuse [`wait_for_build`].

use std::time::Instant;

use serde::Serialize;

use super::{command_args, job_query, non_interactive};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::WaitArgs;
use crate::context::Context;
use crate::error::{
    CliError, EXIT_INTERRUPTED, EXIT_SUCCESS, EXIT_TIMEOUT, exit_code_for_build_result,
};
use crate::flows::print_menu_action_error;
use crate::format::format_duration;
use crate::format::json::{JsonBuild, json_build};
use crate::format::status::{format_compact_status, format_status_details};
use crate::jenkins::models::{BuildStatus, LastBuildSummary};
use crate::jobs::state::{known_stage_total, record_known_stage_total};
use crate::output::{emit_json_success, print_error, print_hint, print_ok};
use crate::session::{Session, is_interactive};
use crate::targets::{ResolvedTarget, SelectorArgs, parse_build_selection, resolve_build_selector};
use crate::util::parse_duration_ms;
use crate::watch::output::{
    WatchSpinner, emit_watch_message, persist_watch_message, report_outage,
};
use crate::watch::{
    JenkinsOutage, WatchAction, WatchCancel, WatchControls, find_queue_item_for_job,
    find_watched_build, next_watch_poll_ms, parse_watch_interval_ms,
    request_cancellation_for_watch_target, wait_for_poll_interval,
};

/// What a wait ended with. `status` is the finished build, when one was read.
#[derive(Debug, Clone, Default)]
pub struct WaitResult {
    pub result: String,
    pub build_number: Option<i64>,
    pub build_url: Option<String>,
    pub cancelled: bool,
    pub cancel_issued: bool,
    pub timed_out: bool,
    pub status: Option<BuildStatus>,
}

impl WaitResult {
    fn ended(result: &str, build_number: Option<i64>, build_url: Option<String>) -> WaitResult {
        WaitResult {
            result: result.to_string(),
            build_number,
            build_url,
            ..WaitResult::default()
        }
    }

    /// The exit code a wait reports for this outcome.
    pub fn exit_code(&self) -> u8 {
        if self.timed_out {
            EXIT_TIMEOUT
        } else if self.cancelled {
            EXIT_INTERRUPTED
        } else if self.cancel_issued {
            EXIT_SUCCESS
        } else {
            exit_code_for_build_result(&self.result)
        }
    }
}

/// What to wait for. At least one of the URLs must be set.
#[derive(Debug, Clone, Default)]
pub struct WaitTarget {
    pub job_url: Option<String>,
    pub job_label: String,
    pub build_url: Option<String>,
    pub build_number: Option<i64>,
    pub queue_url: Option<String>,
}

pub struct WaitOptions {
    /// Fixed poll interval; `None` starts fast and settles at the default.
    pub interval_ms: Option<u64>,
    pub timeout_ms: Option<u64>,
    /// A live spinner instead of one line per poll.
    pub spinner: bool,
    /// `--json`: nothing but the outage warnings is printed.
    pub suppress_output: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WaitJson {
    result: String,
    build: JsonBuild,
    waited_ms: u128,
}

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &WaitArgs) -> Result<u8, CliError> {
    let started_at = Instant::now();
    let session = Session::open(ctx, global, "wait", is_interactive(ctx, global, false))?;
    let non_interactive = non_interactive(ctx, global) || global.json;
    let result = run_wait(
        ctx,
        &session,
        &selector(args)?,
        args.interval.interval.as_deref(),
        args.timeout.as_deref(),
        non_interactive,
        global.json,
    )
    .await?;
    if global.json {
        let status = result.status.clone().unwrap_or_default();
        // TIMEOUT is the wait's outcome, not the build's: a build that has
        // started is still running.
        let build = json_build(&BuildStatus {
            build_number: result.build_number,
            build_url: result.build_url.clone(),
            result: (!result.timed_out).then(|| result.result.clone()),
            building: result.timed_out && result.build_number.is_some(),
            duration_ms: status.duration_ms,
            queue_time_ms: status.queue_time_ms,
            parameters: status.parameters,
            branch: status.branch,
            revisions: status.revisions,
            triggered_by: status.triggered_by,
            ..BuildStatus::default()
        });
        emit_json_success(
            "wait",
            &WaitJson {
                result: result.result.clone(),
                build,
                waited_ms: started_at.elapsed().as_millis(),
            },
        );
    }
    Ok(result.exit_code())
}

fn selector(args: &WaitArgs) -> Result<SelectorArgs, CliError> {
    Ok(SelectorArgs {
        job: job_query(&args.job)?,
        job_url: args.job.job_url.clone(),
        build: parse_build_selection(args.build.build.as_deref())?,
        build_url: args.build_url.build_url.clone(),
        queue_url: args.queue_url.queue_url.clone(),
        allow_queue: true,
        allow_queue_with_job: true,
    })
}

/// A menu's "Watch": an interactive wait on `target_flag` (`--job-url=…`,
/// `--build-url=…` or `--queue-url=…`). Its result is not the exit code.
pub async fn watch_from_menu(
    ctx: &Context,
    session: &Session,
    target_flag: String,
    interval: Option<&str>,
) -> Result<WaitResult, CliError> {
    let args: WaitArgs = command_args(&[target_flag]);
    run_wait(
        ctx,
        session,
        &selector(&args)?,
        interval,
        None,
        false,
        false,
    )
    .await
}

/// Resolves the selector and waits, as `runWait` does for `wait` itself and
/// for `status --watch`. `json` keeps stdout for the document.
pub async fn run_wait(
    ctx: &Context,
    session: &Session,
    selector: &SelectorArgs,
    interval: Option<&str>,
    timeout: Option<&str>,
    non_interactive: bool,
    json: bool,
) -> Result<WaitResult, CliError> {
    let interval_ms = parse_watch_interval_ms(interval)?;
    let timeout_ms = match timeout.filter(|timeout| !timeout.trim().is_empty()) {
        Some(timeout) => Some(parse_duration_ms(timeout, "--timeout")?),
        None => None,
    };
    if timeout_ms == Some(0) {
        return Err(CliError::usage(
            "Invalid --timeout value.",
            vec!["Use a timeout greater than 0ms (e.g. --timeout 10m).".to_string()],
        ));
    }
    let target = match resolve_build_selector(session, selector, non_interactive).await? {
        ResolvedTarget::Build {
            job_url,
            job_label,
            build_url,
            build_number,
        } => WaitTarget {
            job_url: Some(job_url),
            job_label,
            build_url: Some(build_url),
            build_number: Some(build_number as i64),
            queue_url: None,
        },
        ResolvedTarget::Queue {
            queue_url,
            job_url,
            job_label,
        } => WaitTarget {
            job_url,
            job_label,
            queue_url: Some(queue_url),
            ..WaitTarget::default()
        },
        ResolvedTarget::Job(target) => WaitTarget {
            job_url: Some(target.job_url),
            job_label: target.job_label,
            ..WaitTarget::default()
        },
    };
    wait_for_build(
        ctx,
        session,
        target,
        &WaitOptions {
            interval_ms,
            timeout_ms,
            spinner: !json && !non_interactive && ctx.stdout_is_tty,
            suppress_output: json,
        },
    )
    .await
}

pub async fn wait_for_build(
    ctx: &Context,
    session: &Session,
    target: WaitTarget,
    options: &WaitOptions,
) -> Result<WaitResult, CliError> {
    if target.build_url.is_none() && target.queue_url.is_none() && target.job_url.is_none() {
        return Err(CliError::usage(
            "Missing wait target.",
            vec!["Provide --job, --job-url, --build-url, or --queue-url.".to_string()],
        ));
    }
    let client = &session.client;
    let emit_output = !options.suppress_output;
    let label = target.job_label.clone();
    let controls = WatchControls::listen(ctx);
    let prompt = if controls.is_some() {
        format!("Waiting for {label} (Esc to stop, c to cancel)")
    } else {
        format!("Waiting for {label}")
    };
    if controls.is_some() {
        print_hint("Controls: Esc stops watching. Press c to cancel the build.");
    }
    let mut cancel_issued = false;
    let mut spinner = options.spinner.then(WatchSpinner::on_terminal);
    if let Some(spinner) = spinner.as_mut() {
        spinner.start(&prompt);
    }
    let started_at = Instant::now();
    let mut outage = JenkinsOutage::new(options.interval_ms);
    let job_url = target.job_url.clone();
    let mut build_url = target.build_url.clone();
    let mut build_number = target.build_number;
    let mut queue_url = target.queue_url.clone();
    // The job's newest build before the queued one could start; `None` until
    // read. Only a newer build can be the queued one.
    let mut baseline: Option<Option<LastBuildSummary>> = None;
    let stage_total = |build_url: Option<&str>| {
        known_stage_total(
            &session.cache_dir,
            &session.env.jenkins_url,
            job_url.as_deref(),
            build_url,
        )
    };
    let mut known_total_stages = stage_total(build_url.as_deref());
    let mut completed_polls = 0;

    loop {
        let elapsed_ms = started_at.elapsed().as_millis() as i64;
        if let Some(timeout_ms) = options.timeout_ms
            && elapsed_ms >= timeout_ms as i64
        {
            let message = format!(
                "Timed out after {} while waiting for {label}.",
                format_duration(elapsed_ms)
            );
            match spinner.as_mut() {
                Some(spinner) => spinner.error(&message),
                None if emit_output => print_error(&message),
                None => {}
            }
            return Ok(WaitResult {
                timed_out: true,
                ..WaitResult::ended("TIMEOUT", build_number, build_url)
            });
        }

        match controls.as_ref().and_then(WatchControls::action) {
            Some(WatchAction::Stop) => {
                let message = "Wait stopped.";
                match spinner.as_mut() {
                    Some(spinner) => spinner.stop(message),
                    None => print_hint(message),
                }
                return Ok(WaitResult {
                    cancelled: true,
                    cancel_issued,
                    ..WaitResult::ended("CANCELLED", build_number, build_url)
                });
            }
            Some(WatchAction::Cancel) => {
                if let Some(controls) = &controls {
                    controls.clear();
                }
                match request_cancellation_for_watch_target(
                    session,
                    job_url.as_deref(),
                    build_url.as_deref(),
                    queue_url.as_deref(),
                )
                .await
                {
                    Ok(WatchCancel::Build {
                        build_url: cancelled_url,
                        build_number: cancelled_number,
                        message,
                    }) => {
                        cancel_issued = true;
                        build_url = Some(cancelled_url);
                        build_number = cancelled_number.or(build_number);
                        queue_url = None;
                        persist_watch_message(spinner.as_mut(), &prompt, &message);
                        continue;
                    }
                    Ok(WatchCancel::Queue { message }) => {
                        persist_watch_message(spinner.as_mut(), &prompt, &message);
                        return Ok(WaitResult {
                            cancel_issued: true,
                            ..WaitResult::ended("ABORTED", build_number, build_url)
                        });
                    }
                    Err(error) => {
                        if let Some(spinner) = spinner.as_mut() {
                            spinner.stop("Cancel failed.");
                        }
                        print_menu_action_error(ctx, &error);
                        if let Some(spinner) = spinner.as_mut() {
                            spinner.start(&prompt);
                        }
                    }
                }
            }
            None => {}
        }

        let poll: Result<Poll, CliError> = async {
            if let Some(queued_url) = queue_url.clone() {
                if let Some(job_url) = job_url.as_deref()
                    && baseline.is_none()
                {
                    baseline = Some(client.get_last_build(job_url).await?);
                }
                let queued = client.get_queue_build(&queued_url).await?;
                if let Some(started) = queued.as_ref().and_then(|q| q.build_url.clone()) {
                    build_url = Some(started);
                    build_number = queued.as_ref().and_then(|q| q.build_number);
                    queue_url = None;
                    if known_total_stages.is_none() {
                        known_total_stages = stage_total(build_url.as_deref());
                    }
                    return Ok(Poll::Again);
                }
                if queued.as_ref().is_some_and(|q| q.cancelled) {
                    return Ok(Poll::Done(Box::new(WaitResult::ended(
                        "ABORTED", None, None,
                    ))));
                }
                // The job's build is only a fallback once the queue item is gone.
                if queued.is_none()
                    && let Some(job_url) = job_url.as_deref()
                {
                    let baseline_number = baseline
                        .as_ref()
                        .and_then(|b| b.as_ref())
                        .map(|b| b.build_number);
                    if let Some(watched) =
                        find_watched_build(client, job_url, baseline_number).await?
                    {
                        queue_url = None;
                        build_number = Some(watched.build_number);
                        build_url = Some(watched.build_url);
                        return Ok(Poll::Again);
                    }
                }
                return Ok(Poll::Waiting(format!(
                    "{label}: queued | elapsed {}",
                    format_duration(elapsed_ms)
                )));
            }
            if let Some(url) = build_url.clone() {
                let status = client.get_build_status(&url).await?;
                return Ok(Poll::Build(Box::new(status), url));
            }
            if let Some(job_url) = job_url.as_deref() {
                // A queued build is the one to wait for: the job's last build
                // ran before it. The baseline is read before the queue, so a
                // build leaving the queue in between is newer than it.
                let baseline_build = client.get_last_build(job_url).await?;
                let items = client.list_queue_items().await?;
                if let Some(queued) = find_queue_item_for_job(&items, job_url) {
                    queue_url = Some(queued.queue_url.clone());
                    baseline = Some(baseline_build);
                    return Ok(Poll::Again);
                }
                // Read again: a build that left the queue after the first read
                // is the job's last build now.
                if let Some(last) = client.get_last_build(job_url).await? {
                    build_number = Some(last.build_number);
                    build_url = Some(last.build_url);
                    return Ok(Poll::Again);
                }
                return Ok(Poll::Waiting(format!(
                    "{label}: waiting for build start | elapsed {}",
                    format_duration(elapsed_ms)
                )));
            }
            Ok(Poll::Again)
        }
        .await;

        let poll = match poll {
            Ok(poll) => poll,
            Err(error) => {
                let delay = outage.retry_delay_ms(error, &mut |message| {
                    report_outage(spinner.as_mut(), &prompt, message)
                })?;
                wait_for_poll_interval(controls.as_ref(), delay).await;
                continue;
            }
        };
        match poll {
            Poll::Again => continue,
            Poll::Done(result) => {
                let message = format!("Queue item for {label} was cancelled before it started.");
                match spinner.as_mut() {
                    Some(spinner) => spinner.error(&message),
                    None if emit_output => print_error(&message),
                    None => {}
                }
                return Ok(*result);
            }
            Poll::Waiting(message) => {
                outage.recovered(&mut |message| report_outage(spinner.as_mut(), &prompt, message));
                emit_watch_message(spinner.as_mut(), &message, emit_output);
            }
            Poll::Build(status, url) => {
                outage.recovered(&mut |message| report_outage(spinner.as_mut(), &prompt, message));
                let current = status.result_label();
                let message = format!(
                    "{label}: {}",
                    format_compact_status(
                        status.build_number.or(build_number),
                        &current,
                        &status,
                        known_total_stages,
                    )
                );
                emit_watch_message(spinner.as_mut(), &message, emit_output);
                if !status.building {
                    if let Some(spinner) = spinner.as_mut() {
                        spinner.stop("Build completed.");
                    }
                    let final_url = status
                        .build_url
                        .clone()
                        .filter(|u| !u.is_empty())
                        .unwrap_or(url);
                    return Ok(WaitResult {
                        cancel_issued,
                        ..finish(
                            session,
                            job_url.as_deref(),
                            &label,
                            *status,
                            final_url,
                            build_number,
                            known_total_stages,
                            emit_output,
                        )
                        .await
                    });
                }
            }
        }
        wait_for_poll_interval(
            controls.as_ref(),
            next_watch_poll_ms(completed_polls, options.interval_ms),
        )
        .await;
        completed_polls += 1;
    }
}

enum Poll {
    /// The target moved on (queue item to build); poll again at once.
    Again,
    Done(Box<WaitResult>),
    /// Still waiting; show this.
    Waiting(String),
    Build(Box<BuildStatus>, String),
}

/// Remembers the stage count of a good build, prints the final status and
/// builds the result.
#[allow(clippy::too_many_arguments)]
async fn finish(
    session: &Session,
    job_url: Option<&str>,
    label: &str,
    status: BuildStatus,
    final_url: String,
    build_number: Option<i64>,
    known_total_stages: Option<f64>,
    emit_output: bool,
) -> WaitResult {
    let stage_count = status.stages.as_ref().map_or(0, Vec::len);
    let resolved_total = if stage_count > 0 {
        Some(stage_count as f64)
    } else {
        known_total_stages
    };
    let result = status.result_or_unknown();
    if result == "SUCCESS" || result == "UNSTABLE" {
        record_known_stage_total(
            &session.cache_dir,
            &session.env.jenkins_url,
            job_url,
            Some(&final_url),
            stage_count,
        )
        .await;
    }
    if emit_output {
        let number = status
            .build_number
            .map(|number| format!(" #{number}"))
            .unwrap_or_default();
        let summary = format!("Build for {label}{number}: {result}");
        let details = format_status_details(&status, resolved_total, &final_url);
        print_ok(&if details.is_empty() {
            summary
        } else {
            format!("{summary}\n{details}")
        });
    }
    WaitResult {
        build_number: status.build_number.or(build_number),
        build_url: Some(final_url),
        status: Some(status),
        ..WaitResult::ended(&result, None, None)
    }
}
