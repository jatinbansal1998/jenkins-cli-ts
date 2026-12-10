//! `rerun`: trigger a job again with a build's recorded parameters. Ported
//! from `src/commands/rerun.ts` and `rerun-core.ts`.

use indexmap::IndexMap;
use serde::Serialize;

use super::{job_query, non_interactive, open_session};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::BuildTargetArgs;
use crate::config::resolve::assert_protected_mutation_allowed;
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::format::json::{JsonMutationTarget, json_trigger_target};
use crate::jenkins::models::{BuildPermalink, BuildStatus, TriggerBuildResult};
use crate::jenkins::normalize::{extract_branch_from_params, to_param_record};
use crate::jobs::state::{record_branch_selection, record_recent_job};
use crate::output::{emit_json_success, print_ok};
use crate::session::Session;
use crate::targets::{
    ResolvedTarget, SelectorArgs, parse_build_selection, resolve_build_selector, resolve_job_target,
};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonSource {
    #[serde(skip_serializing_if = "Option::is_none")]
    build_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_number: Option<i64>,
}

#[derive(Debug, Serialize)]
struct RerunReceipt {
    source: JsonSource,
    target: JsonMutationTarget,
}

/// A triggered rerun and the build it copied.
pub struct Rerun {
    pub params: IndexMap<String, String>,
    pub result: TriggerBuildResult,
    source_build_url: Option<String>,
    source_build_number: Option<i64>,
}

pub async fn run(
    ctx: &Context,
    global: &GlobalArgs,
    args: &BuildTargetArgs,
) -> Result<(), CliError> {
    let session = open_session(ctx, global, "rerun")?;
    run_with(ctx, &session, global, args).await
}

/// `run` on an open session, as the interactive menus call it.
pub async fn run_with(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    args: &BuildTargetArgs,
) -> Result<(), CliError> {
    let selector = SelectorArgs {
        job: job_query(&args.job)?,
        job_url: args.job.job_url.clone(),
        build: parse_build_selection(args.build.build.as_deref())?,
        build_url: args.build_url.build_url.clone(),
        ..SelectorArgs::default()
    };
    assert_protected_mutation_allowed(&session.env)?;
    let target = resolve_build_selector(
        session,
        &selector,
        non_interactive(ctx, global) || global.json,
    )
    .await?;
    let (rerun, job_label, job_url, source) = match target {
        ResolvedTarget::Queue { .. } => {
            return Err(CliError::usage(
                "Rerun requires a build or job target.",
                vec![],
            ));
        }
        ResolvedTarget::Build {
            job_url,
            job_label,
            build_url,
            build_number,
        } => {
            let status = session.client.get_build_status(&build_url).await?;
            let source_url = status.build_url.clone().unwrap_or(build_url);
            let source_number = status.build_number.unwrap_or(build_number as i64);
            let rerun = trigger_with_recorded_params(
                session,
                &job_url,
                &status,
                Some(source_url),
                Some(source_number),
            )
            .await?;
            (rerun, job_label, job_url, "selected build")
        }
        ResolvedTarget::Job(target) => {
            let Some(last_failed) = session
                .client
                .get_permalink_build(&target.job_url, BuildPermalink::LastFailedBuild)
                .await?
            else {
                return Err(CliError::new(
                    ErrorCode::NoBuilds,
                    format!("No failed build found for {}.", target.job_label),
                    vec!["Run a build first, then rerun once a failed build exists.".to_string()],
                ));
            };
            let status = session
                .client
                .get_build_status(&last_failed.build_url)
                .await?;
            let rerun = trigger_with_recorded_params(
                session,
                &target.job_url,
                &status,
                Some(last_failed.build_url),
                Some(last_failed.build_number),
            )
            .await?;
            (rerun, target.job_label, target.job_url, "failed build")
        }
    };
    if global.json {
        emit_json_success(
            "rerun",
            &RerunReceipt {
                source: JsonSource {
                    build_url: rerun.source_build_url,
                    build_number: rerun.source_build_number,
                },
                target: json_trigger_target(&rerun.result),
            },
        );
        return Ok(());
    }
    print_rerun_result(&job_label, &job_url, source, &rerun);
    Ok(())
}

/// The menus' "Rerun last build": the job's last build, whatever its result.
pub async fn run_rerun_last(session: &Session, job_url: &str) -> Result<(), CliError> {
    assert_protected_mutation_allowed(&session.env)?;
    let target = resolve_job_target(session, None, Some(job_url), false).await?;
    let rerun = rerun_last_build(session, &target.job_url, &target.job_label).await?;
    print_rerun_result(&target.job_label, &target.job_url, "last build", &rerun);
    Ok(())
}

/// Triggers the job again with its last build's parameters.
pub async fn rerun_last_build(
    session: &Session,
    job_url: &str,
    job_label: &str,
) -> Result<Rerun, CliError> {
    let status = session.client.get_job_status(job_url).await?;
    if status.build_number.is_none() && status.build_url.is_none() {
        return Err(CliError::new(
            ErrorCode::NoBuilds,
            format!("No previous build found for {job_label}."),
            vec!["Run a build first, then rerun once a previous build exists.".to_string()],
        ));
    }
    let source_url = status.build_url.clone();
    let source_number = status.build_number;
    // The job status reads the build's details best effort; a failed read
    // there would rerun with the job's defaults instead of what it recorded.
    let recorded = match &source_url {
        Some(url) => session.client.get_build_status(url).await?,
        None => status,
    };
    trigger_with_recorded_params(session, job_url, &recorded, source_url, source_number).await
}

async fn trigger_with_recorded_params(
    session: &Session,
    job_url: &str,
    status: &BuildStatus,
    source_build_url: Option<String>,
    source_build_number: Option<i64>,
) -> Result<Rerun, CliError> {
    let params = to_param_record(status.parameters.as_deref());
    let result = session.client.trigger_build(job_url, &params).await?;
    record_recent_job(&session.cache_dir, &session.env.jenkins_url, job_url).await;
    if let Some(branch) = extract_branch_from_params(&params) {
        // The build is already queued; a cache write must not fail it.
        let _ = record_branch_selection(
            &session.cache_dir,
            &session.env.jenkins_url,
            job_url,
            &branch,
        )
        .await;
    }
    Ok(Rerun {
        params,
        result,
        source_build_url,
        source_build_number,
    })
}

pub fn print_rerun_result(job_label: &str, job_url: &str, source: &str, rerun: &Rerun) {
    let reference = match (&rerun.source_build_number, &rerun.source_build_url) {
        (Some(number), _) => format!("{source} #{number}"),
        (None, Some(url)) => format!("{source} {url}"),
        (None, None) => format!("the {source}"),
    };
    print_ok(&format!("Rerunning {job_label} from {reference}."));
    let result = &rerun.result;
    if let Some(build_url) = &result.build_url {
        print_ok(&format!("Build started at {build_url}."));
    } else if result.queue_url.is_some() {
        let tracking = result
            .job_url
            .as_deref()
            .filter(|url| !url.is_empty())
            .unwrap_or(job_url);
        print_ok(&format!(
            "Build queued for {job_label}. Track at {tracking}."
        ));
    } else {
        print_ok(&format!("Build triggered for {job_label}."));
    }
}
