//! `list`, also the default command.

use std::cell::Cell;

use super::{dispatch_job_menu_action, open_session, parse_limit};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::ListOptions;
use crate::context::Context;
use crate::error::CliError;
use crate::flows::build_pre::JobPick;
use crate::flows::job_picker::pick_job;
use crate::flows::{menu_action_result, run_list_flow};
use crate::jenkins::models::JenkinsJob;
use crate::jenkins::urls::canonical_job_url;
use crate::jobs::fuzzy::{
    MIN_SCORE, job_display_label, job_display_name, rank_jobs, sort_jobs_by_display_name,
};
use crate::jobs::load_jobs;
use crate::output::{JsonMeta, emit_json_success_with, print_line, print_ok};
use crate::session::{OutputMode, Session};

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

async fn run_menu(
    ctx: &Context,
    session: &Session,
    jobs: &[JenkinsJob],
    search: &str,
) -> Result<u8, CliError> {
    let exit_code = Cell::new(0);
    let mut initial_query = (!search.is_empty()).then(|| search.to_string());
    run_list_flow(
        async || match pick_job(
            &session.cache_dir,
            &session.env.jenkins_url,
            jobs,
            initial_query.as_deref(),
            None,
        )? {
            JobPick::Selected(job) => {
                initial_query = None;
                Ok(Some(*job))
            }
            JobPick::Cancelled(_) => Ok(None),
        },
        job_display_name,
        async |action, job: &JenkinsJob| {
            let label = job_display_label(job);
            let res = dispatch_job_menu_action(
                ctx, session, action, &job.url, &label, None, None, &exit_code,
            )
            .await;
            menu_action_result(ctx, res)
        },
    )
    .await?;
    Ok(exit_code.get())
}

fn filtered_jobs(jobs: &[JenkinsJob], search: &str) -> Vec<JenkinsJob> {
    if search.is_empty() {
        return sort_jobs_by_display_name(jobs);
    }
    rank_jobs(search, jobs)
        .into_iter()
        .filter(|r| r.score >= MIN_SCORE)
        .map(|r| r.job)
        .collect()
}
