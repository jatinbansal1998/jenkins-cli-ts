//! `wait`: poll a build, a queue item or a job's next build until it
//! finishes, and exit with a code for its result. `build --watch`, `status
//! --watch`, `cancel` and `replay --follow --json` reuse [`wait_for_build`].

use std::time::Instant;

use serde::Serialize;

use super::{build_selector, command_args, open_session};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::WaitArgs;
use crate::context::Context;
use crate::error::{
    CliError, EXIT_INTERRUPTED, EXIT_SUCCESS, EXIT_TIMEOUT, exit_code_for_build_result,
};
use crate::flows::print_menu_action_error;
use crate::format::format_duration;
use crate::format::json::{JsonBuild, json_build};
use crate::format::status::{format_compact_status, format_status_details, format_status_summary};
use crate::jenkins::models::BuildStatus;
use crate::jobs::state::{known_stage_total, record_known_stage_total};
use crate::output::{emit_json_success, print_error, print_hint, print_ok};
use crate::session::{OutputMode, Session};
use crate::targets::{ResolvedTarget, SelectorArgs, resolve_build_selector};
use crate::util::parse_duration_ms;
use crate::watch::follow::{BuildFollower, FollowEvent, FollowTarget};
use crate::watch::output::{
    WatchSpinner, emit_watch_message, persist_watch_message, report_outage,
};
use crate::watch::{WatchControls, parse_watch_interval_ms};

/// Output wording differences between `wait` and `build --watch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WatchStyle {
    #[default]
    Wait,
    Build,
}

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

#[derive(Default)]
pub struct WaitOptions {
    pub interval_ms: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub spinner: bool,
    pub suppress_output: bool,
    pub style: WatchStyle,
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
    let session = open_session(ctx, global, "wait")?;
    let result = run_wait(
        ctx,
        &session,
        &selector(args)?,
        args.interval.interval.as_deref(),
        args.timeout.as_deref(),
        !session.interactive(),
        session.mode == OutputMode::Json,
    )
    .await?;
    if session.mode == OutputMode::Json {
        let status = result.status.clone().unwrap_or_default();
        // TIMEOUT is the wait's outcome, not the build's: a started build is still running.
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
    let mut s = build_selector(
        &args.job,
        args.build.build.as_deref(),
        args.build_url.build_url.as_deref(),
        args.queue_url.queue_url.as_deref(),
    )?;
    s.allow_queue = true;
    s.allow_queue_with_job = true;
    Ok(s)
}

/// The list and status menus' "Watch": an interactive wait on `target_flag`
/// (`--job-url=…`). Its result is not the exit code.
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
    let timeout_ms = timeout
        .filter(|t| !t.trim().is_empty())
        .map(|t| parse_duration_ms(t, "--timeout"))
        .transpose()?;
    if timeout_ms == Some(0) {
        return Err(CliError::usage(
            "Invalid --timeout value.",
            vec!["Use a timeout greater than 0ms (e.g. --timeout 10m).".to_string()],
        ));
    }
    let (label, target) = match resolve_build_selector(session, selector, non_interactive).await? {
        ResolvedTarget::Build {
            job_url,
            job_label,
            build_url,
            build_number,
        } => (
            job_label,
            FollowTarget::Build {
                job_url: Some(job_url),
                build_url,
                build_number: Some(build_number as i64),
            },
        ),
        ResolvedTarget::Queue {
            queue_url,
            job_url,
            job_label,
        } => (job_label, FollowTarget::Queue { queue_url, job_url }),
        ResolvedTarget::Job(t) => (t.job_label, FollowTarget::Job { job_url: t.job_url }),
    };
    wait_for_build(
        ctx,
        session,
        &label,
        target,
        &WaitOptions {
            interval_ms,
            timeout_ms,
            spinner: !json && !non_interactive && ctx.stdout_is_tty,
            suppress_output: json,
            style: WatchStyle::Wait,
        },
    )
    .await
}

/// Follows `target` to its end, one status line per poll (a live spinner
/// when `options.spinner`), then prints its status. On a terminal, Esc
/// stops the wait and `c` cancels the build.
pub async fn wait_for_build(
    ctx: &Context,
    session: &Session,
    label: &str,
    target: FollowTarget,
    options: &WaitOptions,
) -> Result<WaitResult, CliError> {
    let emit_output = !options.suppress_output;
    let is_build = options.style == WatchStyle::Build;
    let job_url = target.job_url().map(str::to_string);
    let controls = if !session.interactive() || options.suppress_output {
        None
    } else {
        WatchControls::listen(ctx)
    };
    let mut follower = BuildFollower::new(
        session,
        target,
        options.interval_ms,
        options.timeout_ms,
        controls,
    );
    let prompt = match (is_build, follower.has_controls()) {
        (true, true) => format!("Watching {label} (press Esc to stop, c to cancel)"),
        (true, false) => format!("Watching {label}"),
        (false, true) => format!("Waiting for {label} (Esc to stop, c to cancel)"),
        (false, false) => format!("Waiting for {label}"),
    };
    if follower.has_controls() {
        print_hint("Controls: Esc stops watching. Press c to cancel the build.");
    }
    let mut spinner = options.spinner.then(WatchSpinner::on_terminal);
    if let Some(spinner) = spinner.as_mut() {
        spinner.start(&prompt);
    }
    let res = run_follow_loop(
        ctx,
        session,
        label,
        job_url.as_deref(),
        &mut follower,
        &mut spinner,
        &prompt,
        emit_output,
        options.style,
    )
    .await;
    if res.is_err()
        && is_build
        && let Some(spinner) = spinner.as_mut()
    {
        spinner.error("Watch failed.");
    }
    res
}

#[allow(clippy::too_many_arguments)]
async fn run_follow_loop(
    ctx: &Context,
    session: &Session,
    label: &str,
    job_url: Option<&str>,
    follower: &mut BuildFollower<'_>,
    spinner: &mut Option<WatchSpinner>,
    prompt: &str,
    emit_output: bool,
    style: WatchStyle,
) -> Result<WaitResult, CliError> {
    let is_build = style == WatchStyle::Build;
    let stage_total = |build_url: Option<&str>| {
        known_stage_total(
            &session.cache_dir,
            &session.env.jenkins_url,
            job_url,
            build_url,
        )
    };
    let mut known_total_stages = stage_total(follower.build_url());
    let mut cancel_issued = false;
    let ended = |result: &str, follower: &BuildFollower| {
        WaitResult::ended(
            result,
            follower.build_number(),
            follower.build_url().map(str::to_string),
        )
    };

    loop {
        match follower.next().await? {
            FollowEvent::TimedOut { elapsed_ms } => {
                let msg = format!(
                    "Timed out after {} while waiting for {label}.",
                    format_duration(elapsed_ms as i64)
                );
                emit_error(spinner.as_mut(), &msg, emit_output);
                return Ok(WaitResult {
                    timed_out: true,
                    ..ended("TIMEOUT", follower)
                });
            }
            FollowEvent::Stopped => {
                let msg = if is_build {
                    "Watch stopped."
                } else {
                    "Wait stopped."
                };
                match spinner.as_mut() {
                    Some(s) => s.stop(msg),
                    None if !is_build => print_hint(msg),
                    None => {}
                }
                return Ok(WaitResult {
                    cancelled: true,
                    cancel_issued: !is_build && cancel_issued,
                    ..ended("CANCELLED", follower)
                });
            }
            FollowEvent::StopRequested { message } => {
                cancel_issued = true;
                persist_watch_message(spinner.as_mut(), prompt, &message);
            }
            FollowEvent::QueueItemCancelled { message } => {
                persist_watch_message(spinner.as_mut(), prompt, &message);
                return Ok(WaitResult {
                    cancel_issued: true,
                    ..ended("ABORTED", follower)
                });
            }
            FollowEvent::CancelFailed(error) => {
                if let Some(s) = spinner.as_mut() {
                    s.stop("Cancel failed.");
                }
                print_menu_action_error(ctx, &error);
                if let Some(s) = spinner.as_mut() {
                    s.start(prompt);
                }
            }
            FollowEvent::Outage(message) => report_outage(spinner.as_mut(), prompt, &message),
            FollowEvent::Queued { elapsed_ms } => {
                let d = format_duration(elapsed_ms as i64);
                let msg = if is_build {
                    format!("{label}: Queued | Waiting for executor | Elapsed: {d}")
                } else {
                    format!("{label}: queued | elapsed {d}")
                };
                emit_watch_message(spinner.as_mut(), &msg, emit_output);
            }
            FollowEvent::Waiting { elapsed_ms } => {
                let d = format_duration(elapsed_ms as i64);
                let msg = if is_build {
                    format!("{label}: Waiting for build to start | Elapsed: {d}")
                } else {
                    format!("{label}: waiting for build start | elapsed {d}")
                };
                emit_watch_message(spinner.as_mut(), &msg, emit_output);
            }
            FollowEvent::Started { build_url } => {
                if known_total_stages.is_none() {
                    known_total_stages = stage_total(Some(&build_url));
                }
            }
            FollowEvent::Running(status) => {
                let msg = compact_status_line(label, &status, follower, known_total_stages);
                emit_watch_message(spinner.as_mut(), &msg, emit_output);
            }
            FollowEvent::Finished { status, build_url } => {
                let msg = compact_status_line(label, &status, follower, known_total_stages);
                emit_watch_message(spinner.as_mut(), &msg, emit_output);
                if let Some(s) = spinner.as_mut() {
                    s.stop("Build completed.");
                }
                let mut done = finish(
                    session,
                    job_url,
                    label,
                    *status,
                    build_url,
                    follower.build_number(),
                    known_total_stages,
                    emit_output,
                    style,
                )
                .await;
                done.cancel_issued = cancel_issued;
                return Ok(done);
            }
            FollowEvent::QueueCancelled => {
                let msg = format!("Queue item for {label} was cancelled before it started.");
                emit_error(spinner.as_mut(), &msg, emit_output);
                let num = is_build.then(|| follower.build_number()).flatten();
                return Ok(WaitResult::ended("ABORTED", num, None));
            }
        }
    }
}

fn emit_error(spinner: Option<&mut WatchSpinner>, message: &str, emit_output: bool) {
    match spinner {
        Some(s) => s.error(message),
        None if emit_output => print_error(message),
        None => {}
    }
}

fn compact_status_line(
    label: &str,
    status: &BuildStatus,
    follower: &BuildFollower,
    known_total_stages: Option<f64>,
) -> String {
    format!(
        "{label}: {}",
        format_compact_status(
            status.build_number.or(follower.build_number()),
            &status.result_label(),
            status,
            known_total_stages,
        )
    )
}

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
    style: WatchStyle,
) -> WaitResult {
    let is_build = style == WatchStyle::Build;
    let stage_count = status.stages.as_ref().map_or(0, Vec::len);
    let number = status.build_number.or(build_number);
    let result = if is_build {
        status.result_label()
    } else {
        status.result_or_unknown()
    };
    let should_record = if is_build {
        emit_output && result == "SUCCESS"
    } else {
        result == "SUCCESS" || result == "UNSTABLE"
    };
    if should_record {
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
        let (summary, detail_stages) = if is_build {
            let summary = match number {
                Some(n) => format_status_summary(label, n, &result, false),
                None => format!("Build for {label} completed: {result}"),
            };
            (summary, known_total_stages)
        } else {
            let suffix = status
                .build_number
                .map(|n| format!(" #{n}"))
                .unwrap_or_default();
            let resolved = if stage_count > 0 {
                Some(stage_count as f64)
            } else {
                known_total_stages
            };
            (format!("Build for {label}{suffix}: {result}"), resolved)
        };
        let details = format_status_details(&status, detail_stages, &final_url);
        print_ok(&if details.is_empty() {
            summary
        } else {
            format!("{summary}\n{details}")
        });
    }
    WaitResult {
        build_number: number,
        build_url: Some(final_url),
        status: Some(status),
        ..WaitResult::ended(&result, None, None)
    }
}
