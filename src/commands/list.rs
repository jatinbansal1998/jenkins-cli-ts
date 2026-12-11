//! `list`, also the default command.

use std::cell::Cell;

use super::input::{PendingInputsTarget, run_pending_inputs_menu};
use super::wait::watch_from_menu;
use super::{
    build, cancel, command_args, history, logs, open_session, params, parse_limit, rerun, status,
};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::ListOptions;
use crate::context::Context;
use crate::error::CliError;
use crate::flows::build_pre::JobPick;
use crate::flows::job_picker::pick_job;
use crate::flows::{ActionEffect, MenuAction, menu_action_result, run_list_flow};
use crate::jenkins::models::JenkinsJob;
use crate::jenkins::urls::canonical_job_url;
use crate::jobs::fuzzy::{
    MIN_SCORE, job_display_label, job_display_name, rank_jobs, sort_jobs_by_display_name,
};
use crate::jobs::load_jobs;
use crate::output::{JsonMeta, emit_json_success_with, print_line, print_ok};
use crate::session::{OutputMode, Session};
use crate::targets::resolve_job_target;

pub async fn run(
    ctx: &Context,
    global: &GlobalArgs,
    options: &ListOptions,
) -> Result<u8, CliError> {
    let limit = parse_limit(options.limit)?;
    let session = open_session(ctx, global, "list")?;
    let cache = load_jobs(
        &session.client,
        &session.job_cache_env(),
        &session.cache_dir,
        options.refresh,
    )
    .await?;
    let active_only = options.active_only;
    let jobs: Vec<JenkinsJob> = cache
        .jobs
        .into_iter()
        // Active: built at least once and not disabled. An unknown disabled
        // state is not taken to mean disabled.
        .filter(|job| {
            !active_only || (job.disabled != Some(true) && matches!(job.last_build, Some(Some(_))))
        })
        .collect();
    let search = options.search.as_deref().map(str::trim).unwrap_or_default();
    if session.interactive() {
        return run_menu(ctx, &session, &jobs, search).await;
    }
    let mut matches = filtered_jobs(&jobs, search);
    if let Some(limit) = limit {
        matches.truncate(limit);
    }
    if session.mode == OutputMode::Json {
        let data: Vec<JenkinsJob> = matches
            .into_iter()
            .map(|job| JenkinsJob {
                url: canonical_job_url(&job.url),
                remotes: None,
                last_built_branch: None,
                multibranch: None,
                ..job
            })
            .collect();
        emit_json_success_with(
            "list",
            JsonMeta {
                cached_at: Some(&cache.fetched_at),
                ..JsonMeta::default()
            },
            &data,
        );
        return Ok(0);
    }
    if !search.is_empty() && matches.is_empty() {
        print_ok(&format!("No jobs match \"{search}\"."));
        return Ok(0);
    }
    for job in &matches {
        print_line(&format!("{}  {}", job_display_label(job), job.url));
    }
    Ok(0)
}

/// Pick a job, act on it, repeat. `search` seeds only the first picker.
/// Exits with the code the last failed build watched from "Build" set.
async fn run_menu(
    ctx: &Context,
    session: &Session,
    jobs: &[JenkinsJob],
    search: &str,
) -> Result<u8, CliError> {
    let exit_code = Cell::new(0);
    let mut initial_query = (!search.is_empty()).then(|| search.to_string());
    run_list_flow(
        async || {
            let pick = pick_job(
                &session.cache_dir,
                &session.env.jenkins_url,
                jobs,
                initial_query.as_deref(),
                None,
            )?;
            Ok(match pick {
                JobPick::Selected(job) => {
                    initial_query = None;
                    Some(*job)
                }
                JobPick::Cancelled(_) => None,
            })
        },
        job_display_name,
        async |action, job: &JenkinsJob| {
            let result = run_action(ctx, session, action, job, &exit_code).await;
            menu_action_result(ctx, result)
        },
    )
    .await?;
    Ok(exit_code.get())
}

async fn run_action(
    ctx: &Context,
    session: &Session,
    action: MenuAction,
    job: &JenkinsJob,
    exit_code: &Cell<u8>,
) -> Result<ActionEffect, CliError> {
    let job_url = vec![format!("--job-url={}", job.url)];
    match action {
        MenuAction::Build => {
            return build::run_from_menu(ctx, session, &job.url, exit_code).await;
        }
        MenuAction::ViewParams => {
            // With the job's URL given, nothing is left to prompt for.
            params::run_with(session, &command_args(&job_url)).await?;
        }
        MenuAction::Status => {
            // Printed once, then back to this menu.
            let target = resolve_job_target(session, None, Some(&job.url), true).await?;
            status::show_job(ctx, session, target, false, None).await?;
        }
        MenuAction::History => {
            history::run_with(ctx, session, &command_args(&job_url)).await?;
        }
        MenuAction::Watch => {
            let waited = watch_from_menu(ctx, session, job_url[0].clone(), None).await?;
            if waited.cancelled {
                return Ok(ActionEffect::WatchCancelled);
            }
        }
        MenuAction::Logs => {
            logs::run_with(ctx, session, &command_args(&job_url)).await?;
        }
        MenuAction::PendingInputs => {
            let label = job_display_label(job);
            let opened_from = PendingInputsTarget {
                job_url: &job.url,
                job_label: Some(&label),
                build_url: None,
                queue_url: None,
            };
            run_pending_inputs_menu(ctx, session, opened_from).await?;
        }
        MenuAction::Cancel => {
            cancel::run_with(ctx, session, &command_args(&job_url)).await?;
        }
        MenuAction::Rerun => {
            rerun::run_with(session, &command_args(&job_url)).await?;
        }
        MenuAction::RerunLast => rerun::run_rerun_last(session, &job.url).await?,
        MenuAction::Search | MenuAction::Exit | MenuAction::Done => {
            return Ok(ActionEffect::Error);
        }
    }
    Ok(ActionEffect::Ok)
}

fn filtered_jobs(jobs: &[JenkinsJob], search: &str) -> Vec<JenkinsJob> {
    if search.is_empty() {
        return sort_jobs_by_display_name(jobs);
    }
    rank_jobs(search, jobs)
        .into_iter()
        .filter(|ranked| ranked.score >= MIN_SCORE)
        .map(|ranked| ranked.job)
        .collect()
}
