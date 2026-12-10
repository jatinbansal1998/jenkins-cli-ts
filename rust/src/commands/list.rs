//! `list`, also the default command. Ported from `src/commands/list.ts`.
//! The interactive action menu is PR 2c.

use super::{non_interactive, not_ported, open_session, parse_limit};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::ListOptions;
use crate::context::Context;
use crate::error::CliError;
use crate::jenkins::models::JenkinsJob;
use crate::jenkins::urls::canonical_job_url;
use crate::jobs::fuzzy::{MIN_SCORE, job_display_label, rank_jobs, sort_jobs_by_display_name};
use crate::jobs::load_jobs;
use crate::output::{emit_json_success, print_line, print_ok};

pub async fn run(
    ctx: &Context,
    global: &GlobalArgs,
    options: &ListOptions,
) -> Result<(), CliError> {
    let limit = parse_limit(options.limit)?;
    let session = open_session(ctx, global, "list")?;
    if !global.json && !non_interactive(global) {
        return Err(not_ported("the interactive list menu"));
    }
    let jobs = load_jobs(
        &session.client,
        &session.job_cache_env(),
        &session.cache_dir,
        options.refresh,
    )
    .await?;
    let active_only = options.active_only;
    let jobs: Vec<JenkinsJob> = jobs
        .into_iter()
        // Active: built at least once and not disabled. An unknown disabled
        // state is not taken to mean disabled.
        .filter(|job| {
            !active_only || (job.disabled != Some(true) && matches!(job.last_build, Some(Some(_))))
        })
        .collect();
    let search = options.search.as_deref().map(str::trim).unwrap_or_default();
    let mut matches = filtered_jobs(&jobs, search);
    if let Some(limit) = limit {
        matches.truncate(limit);
    }
    if global.json {
        let data: Vec<JenkinsJob> = matches
            .into_iter()
            .map(|job| JenkinsJob {
                url: canonical_job_url(&job.url),
                ..job
            })
            .collect();
        emit_json_success("list", &data);
        return Ok(());
    }
    if !search.is_empty() && matches.is_empty() {
        print_ok(&format!("No jobs match \"{search}\"."));
        return Ok(());
    }
    for job in &matches {
        print_line(&format!("{}  {}", job_display_label(job), job.url));
    }
    Ok(())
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
