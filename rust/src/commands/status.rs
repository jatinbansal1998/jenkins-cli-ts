//! `status`: a job's last build, or one exact build; interactively, several
//! picked jobs and a follow-up menu. Ported from `src/commands/status.ts`.
//! `--watch` then runs `wait`.

use std::cell::Cell;
use std::collections::HashMap;

use chrono::Utc;
use serde::Serialize;

use futures_util::{StreamExt, stream};

use super::input::{PendingInputsTarget, run_pending_inputs_menu};
use super::wait::{run_wait, watch_from_menu};
use super::{
    build, cancel, command_args, history, job_query, logs, non_interactive, open_session, rerun,
};
use crate::cli::args::{GlobalArgs, flag};
use crate::cli::commands::StatusArgs;
use crate::context::Context;
use crate::error::CliError;
use crate::flows::{ActionEffect, MenuAction, Terminal, menu_action_result, run_status_flow};
use crate::format::json::{JsonBuild, json_build};
use crate::format::status::{format_status_details, format_status_summary};
use crate::jenkins::client::JENKINS_READ_LIMIT;
use crate::jenkins::models::BuildStatus;
use crate::jenkins::urls::{normalize_job_url, normalize_optional_job_url};
use crate::jobs::state::{known_stage_total, record_known_stage_total, record_recent_job};
use crate::output::{emit_json_success, print_hint, print_line, print_ok};
use crate::session::Session;
use crate::targets::{
    JobTarget, ResolvedTarget, SelectorArgs, UrlFlag, normalize_controller_target_url,
    parse_build_selection, resolve_build_selector, resolve_job_target, resolve_job_targets,
};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusJson {
    job: String,
    /// `ENABLED` or `DISABLED`; absent when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    job_state: Option<&'static str>,
    build: Option<JsonBuild>,
}

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &StatusArgs) -> Result<u8, CliError> {
    let session = open_session(ctx, global, "status")?;
    run_with(ctx, &session, global, args).await
}

/// `run` on an open session, as the interactive menus call it.
pub async fn run_with(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    args: &StatusArgs,
) -> Result<u8, CliError> {
    let job = job_query(&args.job)?;
    let build = parse_build_selection(args.build.build.as_deref())?;
    let watch = flag(args.watch, args.no_watch) == Some(true);
    let selector = SelectorArgs {
        job: job.clone(),
        job_url: args.job.job_url.clone(),
        build,
        build_url: args.build_url.build_url.clone(),
        ..SelectorArgs::default()
    };

    if global.json {
        if watch {
            return Err(CliError::usage(
                "Cannot combine --watch with --json.",
                vec!["The --json output is a single document. Drop --watch or --json.".to_string()],
            ));
        }
        return run_json(ctx, session, &selector).await.map(|()| 0);
    }
    let interval = args.interval.interval.as_deref();
    let non_interactive = non_interactive(global);
    let has_build_url = args
        .build_url
        .build_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty());
    if build.is_some() || has_build_url {
        let build_url = run_exact(ctx, session, &selector, non_interactive).await?;
        if !watch {
            return Ok(0);
        }
        let selector = SelectorArgs {
            build_url: Some(build_url),
            ..SelectorArgs::default()
        };
        return watch_build(ctx, session, &selector, interval, non_interactive).await;
    }
    let has = |value: &Option<String>| value.as_deref().is_some_and(|text| !text.is_empty());
    if has(&job) && has(&args.job.job_url) {
        return Err(CliError::usage(
            "Provide either --job or --job-url, not both.",
            vec!["Remove one of the flags and try again.".to_string()],
        ));
    }
    if !non_interactive {
        let job_url = args.job.job_url.clone();
        return run_interactive(ctx, session, global, job, job_url, watch, interval).await;
    }

    let target = resolve_job_target(
        session,
        job.as_deref(),
        args.job.job_url.as_deref(),
        non_interactive,
    )
    .await?;
    record_recent_job(
        &session.cache_dir,
        &session.env.jenkins_url,
        &target.job_url,
    )
    .await;
    let status = session.client.get_job_status(&target.job_url).await?;
    let job_state = job_state(status.disabled);
    let label = if target.job_label.is_empty() {
        target.job_url.clone()
    } else {
        target.job_label.clone()
    };
    let Some(build_number) = status.build_number.filter(|number| *number != 0) else {
        print_ok(&append_job_state(
            &format!("No builds found for {label}."),
            job_state,
        ));
        return Ok(0);
    };
    let url = status
        .build_url
        .clone()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| target.job_url.clone());
    print_status(
        session,
        &status,
        &target.job_url,
        &url,
        &format_status_summary(&label, build_number, &result_label(&status), false),
        job_state,
    )
    .await;
    if !watch {
        return Ok(0);
    }
    let selector = SelectorArgs {
        job_url: Some(target.job_url),
        ..SelectorArgs::default()
    };
    watch_build(ctx, session, &selector, interval, true).await
}

/// `--watch`: wait for the shown build, exiting with its result's code.
async fn watch_build(
    ctx: &Context,
    session: &Session,
    selector: &SelectorArgs,
    interval: Option<&str>,
    non_interactive: bool,
) -> Result<u8, CliError> {
    let result = run_wait(
        ctx,
        session,
        selector,
        interval,
        None,
        non_interactive,
        false,
    )
    .await?;
    Ok(result.exit_code())
}

/// Picked jobs' statuses in pick order, then the follow-up menu for a
/// single job, until the user stops checking jobs. Exits with the code the
/// last failed build watched from "Build" set.
async fn run_interactive(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    job: Option<String>,
    job_url: Option<String>,
    // `--watch`: wait on each shown job, as TS does.
    watch: bool,
    interval: Option<&str>,
) -> Result<u8, CliError> {
    let exit_code = Cell::new(0);
    let mut job_url = match normalize_optional_job_url(job_url.as_deref()) {
        Some(url) => Some(normalize_controller_target_url(
            &url,
            &session.env.jenkins_url,
            UrlFlag::JobUrl,
        )?),
        None => None,
    };
    let mut job_query = job
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    loop {
        // The build shown for each job is the one follow-up actions act on,
        // even if a newer build starts while the menu is open.
        let mut displayed_build_urls: HashMap<String, String> = HashMap::new();
        let targets = match &job_url {
            Some(url) => vec![JobTarget {
                job_url: url.clone(),
                job_label: url.clone(),
            }],
            None => resolve_job_targets(session, Some(&job_query), None, false, true).await?,
        };
        // One round trip for all jobs; output still stops at the first
        // failed job, in pick order.
        let reads: Vec<Result<BuildStatus, CliError>> = stream::iter(&targets)
            .map(|target| session.client.get_job_status(&target.job_url))
            .buffered(JENKINS_READ_LIMIT)
            .collect()
            .await;
        for (index, (target, read)) in targets.iter().zip(reads).enumerate() {
            if targets.len() > 1 && index > 0 {
                print_line("");
                print_line(&"-".repeat(60));
            }
            record_recent_job(
                &session.cache_dir,
                &session.env.jenkins_url,
                &target.job_url,
            )
            .await;
            let status = read?;
            let label = if target.job_label.is_empty() {
                target.job_url.clone()
            } else {
                target.job_label.clone()
            };
            let Some(build_number) = status.build_number.filter(|number| *number != 0) else {
                print_ok(&append_job_state(
                    &format!("No builds found for {label}."),
                    job_state(status.disabled),
                ));
                continue;
            };
            // Rebuilt from the validated job URL and the shown number so the
            // menu acts on exactly this build, whatever URL Jenkins reported.
            displayed_build_urls.insert(
                target.job_url.clone(),
                format!("{}/{build_number}/", normalize_job_url(&target.job_url)),
            );
            let url = status
                .build_url
                .clone()
                .filter(|url| !url.is_empty())
                .unwrap_or_else(|| target.job_url.clone());
            print_status(
                session,
                &status,
                &target.job_url,
                &url,
                &format_status_summary(&label, build_number, &result_label(&status), false),
                job_state(status.disabled),
            )
            .await;
            if watch {
                let selector = SelectorArgs {
                    job_url: Some(target.job_url.clone()),
                    ..SelectorArgs::default()
                };
                // The exit code is the menu's, not the watched build's.
                watch_build(ctx, session, &selector, interval, false).await?;
            }
        }

        let primary = match targets.as_slice() {
            [only] => Some(only.clone()),
            _ => None,
        };
        let terminal = run_status_flow(
            primary.as_ref().map(|target| target.job_label.as_str()),
            async |action| {
                let Some(target) = &primary else {
                    return ActionEffect::Error;
                };
                let shown = displayed_build_urls
                    .get(&target.job_url)
                    .map(String::as_str);
                let result = if action == MenuAction::Build {
                    build::run_from_menu(ctx, session, global, &target.job_url, &exit_code).await
                } else {
                    run_menu_action(ctx, session, global, action, target, shown, interval).await
                };
                menu_action_result(ctx, result)
            },
        )
        .await?;
        if terminal != Terminal::Repeat {
            return Ok(exit_code.get());
        }
        job_url = None;
        job_query.clear();
    }
}

/// The status menu's actions on the one job shown; `shown_build_url` is the
/// build its status showed.
async fn run_menu_action(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    action: MenuAction,
    target: &JobTarget,
    shown_build_url: Option<&str>,
    interval: Option<&str>,
) -> Result<ActionEffect, CliError> {
    let job_url = format!("--job-url={}", target.job_url);
    match action {
        MenuAction::Watch => {
            let waited = watch_from_menu(ctx, session, job_url, interval).await?;
            if waited.cancelled {
                return Ok(ActionEffect::WatchCancelled);
            }
        }
        MenuAction::Logs => {
            logs::run_with(ctx, session, global, &command_args(&[job_url])).await?;
        }
        MenuAction::History => {
            history::run_with(ctx, session, global, &command_args(&[job_url])).await?;
        }
        MenuAction::PendingInputs => {
            let opened_from = PendingInputsTarget {
                job_url: &target.job_url,
                job_label: Some(&target.job_label),
                build_url: shown_build_url,
                queue_url: None,
            };
            run_pending_inputs_menu(ctx, session, opened_from).await?;
        }
        MenuAction::Cancel => {
            cancel::run_with(ctx, session, global, &command_args(&[job_url])).await?;
        }
        MenuAction::Rerun => {
            rerun::run_with(session, global, &command_args(&[job_url])).await?;
        }
        MenuAction::RerunLast => rerun::run_rerun_last(session, &target.job_url).await?,
        _ => return Ok(ActionEffect::Error),
    }
    Ok(ActionEffect::Ok)
}

async fn run_json(
    ctx: &Context,
    session: &Session,
    selector: &SelectorArgs,
) -> Result<(), CliError> {
    let target = resolve_build_selector(session, selector, true).await?;
    let data = match target {
        ResolvedTarget::Build {
            job_url,
            job_label,
            build_url,
            ..
        } => {
            record_recent_job(&session.cache_dir, &session.env.jenkins_url, &job_url).await;
            let (status, disabled) = tokio::join!(
                session.client.get_build_status(&build_url),
                read_job_disabled(ctx, session, &job_url)
            );
            StatusJson {
                job: job_label,
                job_state: job_state(disabled),
                build: Some(json_build(&status?)),
            }
        }
        ResolvedTarget::Job(target) => {
            record_recent_job(
                &session.cache_dir,
                &session.env.jenkins_url,
                &target.job_url,
            )
            .await;
            let status = session.client.get_job_status(&target.job_url).await?;
            StatusJson {
                job: target.job_label,
                job_state: job_state(status.disabled),
                build: status
                    .build_number
                    .filter(|number| *number != 0)
                    .map(|_| json_build(&status)),
            }
        }
        ResolvedTarget::Queue { .. } => {
            return Err(CliError::usage(
                "Status requires a build or job target.",
                vec![],
            ));
        }
    };
    emit_json_success("status", &data);
    Ok(())
}

async fn run_exact(
    ctx: &Context,
    session: &Session,
    selector: &SelectorArgs,
    non_interactive: bool,
) -> Result<String, CliError> {
    let ResolvedTarget::Build {
        job_url,
        job_label,
        build_url,
        build_number,
    } = resolve_build_selector(session, selector, non_interactive).await?
    else {
        return Err(CliError::usage(
            "Status requires an exact build target.",
            vec![],
        ));
    };
    record_recent_job(&session.cache_dir, &session.env.jenkins_url, &job_url).await;
    let (status, disabled) = tokio::join!(
        session.client.get_build_status(&build_url),
        read_job_disabled(ctx, session, &job_url)
    );
    let status = status?;
    let url = status
        .build_url
        .clone()
        .filter(|url| !url.is_empty())
        .unwrap_or(build_url);
    let number = status.build_number.unwrap_or(build_number as i64);
    print_status(
        session,
        &status,
        &job_url,
        &url,
        &format_status_summary(&job_label, number, &result_label(&status), true),
        job_state(disabled),
    )
    .await;
    Ok(url)
}

/// Prints the summary and details, then remembers the stage count of a
/// finished good build so later running builds can show `[n/total]`.
async fn print_status(
    session: &Session,
    status: &BuildStatus,
    job_url: &str,
    url: &str,
    summary: &str,
    job_state: Option<&'static str>,
) {
    let known = known_stage_total(
        &session.cache_dir,
        &session.env.jenkins_url,
        Some(job_url),
        Some(url),
    );
    let details = format_status_details(status, known, url);
    let output = if details.is_empty() {
        summary.to_string()
    } else {
        format!("{summary}\n{details}")
    };
    print_ok(&append_job_state(&output, job_state));
    let result = result_label(status);
    if !status.building && (result == "SUCCESS" || result == "UNSTABLE") {
        let total = status.stages.as_ref().map_or(0, Vec::len);
        record_known_stage_total(
            &session.cache_dir,
            &session.env.jenkins_url,
            Some(job_url),
            Some(url),
            total,
        )
        .await;
    }
}

fn result_label(status: &BuildStatus) -> String {
    if status.building {
        return "RUNNING".to_string();
    }
    status
        .result
        .clone()
        .filter(|result| !result.is_empty())
        .unwrap_or_else(|| "UNKNOWN".to_string())
}

/// Best effort: the job state is extra context, not worth failing over.
async fn read_job_disabled(ctx: &Context, session: &Session, job_url: &str) -> Option<bool> {
    match session.client.get_job_disabled(job_url).await {
        Ok(disabled) => disabled,
        Err(error) => {
            ctx.logger.log_cli_error(&error, Utc::now());
            print_hint(&format!("Could not determine job state: {}", error.message));
            None
        }
    }
}

fn job_state(disabled: Option<bool>) -> Option<&'static str> {
    disabled.map(|disabled| if disabled { "DISABLED" } else { "ENABLED" })
}

fn append_job_state(output: &str, job_state: Option<&'static str>) -> String {
    match job_state {
        Some(state) => format!("{output}\nJob state: {state}"),
        None => output.to_string(),
    }
}
