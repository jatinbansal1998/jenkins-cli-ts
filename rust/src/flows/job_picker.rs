//! The job picker: search the cached jobs by name or description and pick
//! one or several. Ported from `src/job-picker.ts`.

use std::path::Path;

use super::build_pre::JobPick;
use crate::error::CliError;
use crate::jenkins::models::JenkinsJob;
use crate::jenkins::urls::are_same_job_urls;
use crate::jobs::fuzzy::{job_display_label, suggested_jobs};
use crate::jobs::state::preferred_jobs;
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

/// `multiple`: several jobs, in the order picked. Recently used jobs come
/// first until something is typed.
pub fn pick_jobs(
    cache_dir: &Path,
    jenkins_url: &str,
    jobs: &[JenkinsJob],
    multiple: bool,
    initial_query: Option<&str>,
) -> Result<JobPickerResult, CliError> {
    let preferred = preferred_jobs(cache_dir, jenkins_url, jobs);
    // An emptied search keeps showing matches for the last query, as in TS.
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
                .map(|job| PromptOption::new(&job.url, job_display_label(job)))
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
) -> Result<JobPick, CliError> {
    Ok(
        match pick_jobs(cache_dir, jenkins_url, jobs, false, initial_query)? {
            JobPickerResult::Selected(mut jobs) => JobPick::Selected(jobs.remove(0)),
            JobPickerResult::Cancelled(typed) => JobPick::Cancelled(typed),
        },
    )
}
