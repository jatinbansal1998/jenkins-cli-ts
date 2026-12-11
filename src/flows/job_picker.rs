//! The job picker: search the cached jobs by name or description and pick
//! one or several.

use std::path::Path;

use super::build_pre::JobPick;
use crate::error::CliError;
use crate::git::GitContext;
use crate::jenkins::models::JenkinsJob;
use crate::jenkins::urls::are_same_job_urls;
use crate::jobs::fuzzy::{job_display_label, suggested_jobs};
use crate::jobs::infer::{picker_context_label, rank_for_git};
use crate::jobs::state::{preferred_jobs, repo_recent_jobs};
use crate::prompts::{self, PromptOption};

const PICKER_MESSAGE: &str = "Job name or description";
const PICKER_PLACEHOLDER: &str = "e.g. api prod deploy";
const MAX_ITEMS: usize = 10;

pub enum JobPickerResult {
    Selected(Vec<JenkinsJob>),
    /// The last search, so a reopened picker can offer it again.
    Cancelled(String),
}

fn find_job(jobs: &[JenkinsJob], url: &str) -> Option<JenkinsJob> {
    jobs.iter()
        .find(|job| are_same_job_urls(Some(&job.url), Some(url)))
        .cloned()
}

fn picker_option_label(job: &JenkinsJob) -> String {
    let base = job_display_label(job);
    match job.last_built_branch.as_deref() {
        Some(branch) if !branch.is_empty() => format!("{base} (last: {branch})"),
        _ => base,
    }
}

/// `multiple`: several jobs, in the order picked. When `git` matches jobs in
/// the cache (single-job mode), opens ranked for that repo under a git context
/// label; otherwise recently used jobs come first until something is typed.
pub fn pick_jobs(
    cache_dir: &Path,
    jenkins_url: &str,
    jobs: &[JenkinsJob],
    multiple: bool,
    initial_query: Option<&str>,
    git: Option<&GitContext>,
) -> Result<JobPickerResult, CliError> {
    let global_preferred = preferred_jobs(cache_dir, jenkins_url, jobs);
    let (preferred, context_label) = match git.filter(|_| !multiple) {
        Some(git) => {
            let repo_keys: Vec<&str> = git.remotes.iter().map(|r| r.normalized.as_str()).collect();
            let recents = repo_recent_jobs(cache_dir, jenkins_url, &repo_keys);
            match rank_for_git(git, jobs, &recents, &global_preferred, true) {
                Some(inference) => {
                    let label = picker_context_label(&inference);
                    (inference.ordered_jobs, Some(label))
                }
                None => (global_preferred, None),
            }
        }
        None => (global_preferred, None),
    };
    // An emptied search keeps showing matches for the last query.
    let mut latest_query = initial_query.map(str::trim).unwrap_or_default().to_string();
    loop {
        let initial_input = latest_query.clone();
        let mut source = |typed: &str| -> Vec<PromptOption> {
            if !typed.is_empty() {
                latest_query = typed.to_string();
            }
            let shown = if !typed.trim().is_empty() {
                suggested_jobs(typed, jobs)
            } else if !latest_query.is_empty() {
                suggested_jobs(&latest_query, jobs)
            } else {
                preferred.clone()
            };
            shown
                .iter()
                .map(|job| PromptOption::new(&job.url, picker_option_label(job)))
                .collect()
        };
        let check = |values: &[String]| -> Option<String> {
            if values.is_empty() {
                return Some(
                    if multiple {
                        "Select at least one job to continue."
                    } else {
                        "Select a job to continue."
                    }
                    .to_string(),
                );
            }
            (!values.iter().all(|url| find_job(jobs, url).is_some()))
                .then(|| "Selected job is no longer available.".to_string())
        };
        let response = if multiple {
            prompts::autocomplete_multiselect(
                PICKER_MESSAGE,
                PICKER_PLACEHOLDER,
                MAX_ITEMS,
                &mut source,
                &check,
            )?
        } else {
            prompts::autocomplete(
                PICKER_MESSAGE,
                PICKER_PLACEHOLDER,
                &initial_input,
                context_label.as_deref(),
                MAX_ITEMS,
                &mut source,
                &check,
            )?
        };
        let Some(values) = response else {
            return Ok(JobPickerResult::Cancelled(latest_query));
        };
        let selected: Vec<JenkinsJob> = values
            .iter()
            .filter_map(|url| find_job(jobs, url))
            .collect();
        if !selected.is_empty() && selected.len() == values.len() {
            return Ok(JobPickerResult::Selected(selected));
        }
    }
}

/// One job.
pub fn pick_job(
    cache_dir: &Path,
    jenkins_url: &str,
    jobs: &[JenkinsJob],
    initial_query: Option<&str>,
    git: Option<&GitContext>,
) -> Result<JobPick, CliError> {
    Ok(
        match pick_jobs(cache_dir, jenkins_url, jobs, false, initial_query, git)? {
            JobPickerResult::Selected(mut jobs) => JobPick::Selected(Box::new(jobs.remove(0))),
            JobPickerResult::Cancelled(typed) => JobPick::Cancelled(typed),
        },
    )
}
