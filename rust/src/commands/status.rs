//! `status`: a job's last build, or one exact build. Ported from
//! `src/commands/status.ts`. `--watch` then runs `wait`; the interactive
//! follow-up menu is PR 2c.

use chrono::Utc;
use serde::Serialize;

use super::wait::run_wait;
use super::{job_query, non_interactive, not_ported, open_session};
use crate::cli::args::{GlobalArgs, flag};
use crate::cli::commands::StatusArgs;
use crate::context::Context;
use crate::error::CliError;
use crate::format::json::{JsonBuild, json_build};
use crate::format::status::{format_status_details, format_status_summary};
use crate::jenkins::models::BuildStatus;
use crate::jobs::state::{known_stage_total, record_known_stage_total, record_recent_job};
use crate::output::{emit_json_success, print_hint, print_ok};
use crate::session::Session;
use crate::targets::{
    ResolvedTarget, SelectorArgs, parse_build_selection, resolve_build_selector, resolve_job_target,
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
        return run_json(ctx, &session, &selector).await.map(|()| 0);
    }
    let interval = args.interval.interval.as_deref();
    let non_interactive = non_interactive(global);
    let has_build_url = args
        .build_url
        .build_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty());
    if build.is_some() || has_build_url {
        let build_url = run_exact(ctx, &session, &selector, non_interactive).await?;
        if !watch {
            return Ok(0);
        }
        let selector = SelectorArgs {
            build_url: Some(build_url),
            ..SelectorArgs::default()
        };
        return watch_build(ctx, &session, &selector, interval, non_interactive).await;
    }
    let has = |value: &Option<String>| value.as_deref().is_some_and(|text| !text.is_empty());
    if has(&job) && has(&args.job.job_url) {
        return Err(CliError::usage(
            "Provide either --job or --job-url, not both.",
            vec!["Remove one of the flags and try again.".to_string()],
        ));
    }
    if !non_interactive {
        return Err(not_ported("the interactive status menu"));
    }

    let target = resolve_job_target(
        &session,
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
        &session,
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
    watch_build(ctx, &session, &selector, interval, true).await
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
