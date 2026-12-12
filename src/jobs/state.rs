//! Small per-controller user state (`state-<key>.json`): recent jobs, branch
//! history and known stage totals. Every change is a read-modify-write under
//! an OS file lock on `<file>.flock`, so concurrent commands cannot drop each
//! other's updates.

use std::fs;
use std::path::Path;

use chrono::Utc;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::fuzzy::sort_jobs_by_display_name;
use super::{job_state_path, write_json_file};
use crate::error::{CliError, ErrorCode};
use crate::jenkins::models::{JenkinsJob, lenient};
use crate::jenkins::urls::{
    job_url_from_build_url, job_url_key, normalize_job_url, normalize_optional_job_url,
};
use crate::logger::iso;
use crate::util::lock_flock_async;

pub const MAX_RECENT_JOBS: usize = 20;
const MAX_BRANCHES_PER_JOB: usize = 10;
const DEFAULT_BRANCHES: [&str; 3] = ["development", "staging", "master"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownStageTotal {
    pub total_stages: f64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobState {
    pub recent_jobs: Vec<String>,
    pub branches: IndexMap<String, Vec<String>>,
    pub known_stage_totals: IndexMap<String, KnownStageTotal>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub repo_recent_jobs: IndexMap<String, Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawJobState {
    #[serde(default, deserialize_with = "lenient")]
    recent_jobs: Option<Vec<Value>>,
    #[serde(default, deserialize_with = "lenient")]
    branches: Option<IndexMap<String, Value>>,
    #[serde(default, deserialize_with = "lenient")]
    known_stage_totals: Option<IndexMap<String, Value>>,
    #[serde(default, deserialize_with = "lenient")]
    repo_recent_jobs: Option<IndexMap<String, Value>>,
}

fn str_list(values: &[Value]) -> Vec<String> {
    values
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

pub fn read_job_state(cache_dir: &Path, jenkins_url: &str) -> JobState {
    let Ok(text) = fs::read_to_string(job_state_path(cache_dir, jenkins_url)) else {
        return JobState::default();
    };
    let Ok(raw) = serde_json::from_str::<RawJobState>(&text) else {
        return JobState::default();
    };
    JobState {
        recent_jobs: normalize_recent_jobs(&str_list(&raw.recent_jobs.unwrap_or_default())),
        branches: raw
            .branches
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(k, v)| Some((k, str_list(v.as_array()?))))
            .collect(),
        known_stage_totals: raw
            .known_stage_totals
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(k, v)| {
                let total: KnownStageTotal = serde_json::from_value(v).ok()?;
                (total.total_stages.is_finite() && total.total_stages > 0.0).then_some((k, total))
            })
            .collect(),
        repo_recent_jobs: raw
            .repo_recent_jobs
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(k, v)| {
                let k = k.trim().to_string();
                let list = normalize_recent_jobs(&str_list(v.as_array()?));
                (!k.is_empty() && !list.is_empty()).then_some((k, list))
            })
            .collect(),
    }
}

/// `update` returns the next state, or `None` when nothing changed so the
/// write is skipped.
pub async fn update_job_state(
    cache_dir: &Path,
    jenkins_url: &str,
    update: impl FnOnce(JobState) -> Option<JobState>,
) -> Result<(), CliError> {
    let state_path = job_state_path(cache_dir, jenkins_url);
    let failed = |error: std::io::Error| {
        CliError::new(
            ErrorCode::UnexpectedError,
            format!("Unable to update {}: {error}", state_path.display()),
            (),
        )
    };
    fs::create_dir_all(cache_dir).map_err(failed)?;
    let mut lock_path = state_path.clone().into_os_string();
    lock_path.push(".flock");
    let _lock = lock_flock_async(
        Path::new(&lock_path),
        false,
        "the job state file is locked by another command",
    )
    .await
    .map_err(failed)?;
    if let Some(next) = update(read_job_state(cache_dir, jenkins_url)) {
        let text = serde_json::to_string(&next).unwrap_or_default();
        write_json_file(cache_dir, &state_path, &text).map_err(failed)?;
    }
    Ok(())
}

fn dedupe_by(
    entries: impl IntoIterator<Item = String>,
    mut key_of: impl FnMut(&str) -> Option<String>,
) -> Vec<String> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for entry in entries {
        if let Some(key) = key_of(&entry)
            && !seen.contains(&key)
        {
            seen.push(key);
            out.push(entry);
        }
    }
    out
}

/// Moves `item` to the front of `list`, removing duplicates by `key_of` and
/// capping at `limit`. Returns `false` if `item` was already first.
fn prepend_unique(
    list: &mut Vec<String>,
    item: String,
    limit: usize,
    key_of: impl Fn(&str) -> Option<String>,
) -> bool {
    if list.first() == Some(&item) {
        return false;
    }
    let key = key_of(&item);
    list.retain(|entry| key_of(entry) != key);
    list.insert(0, item);
    list.truncate(limit);
    true
}

/// Canonical URLs, deduplicated by case-insensitive key, in order.
pub fn normalize_recent_jobs(entries: &[String]) -> Vec<String> {
    dedupe_by(entries.iter().map(|e| normalize_job_url(e)), |e| {
        job_url_key(Some(e))
    })
}

/// Recently used jobs first, then the rest by name.
pub fn preferred_jobs(cache_dir: &Path, jenkins_url: &str, jobs: &[JenkinsJob]) -> Vec<JenkinsJob> {
    let state = read_job_state(cache_dir, jenkins_url);
    let by_key: IndexMap<String, &JenkinsJob> = jobs
        .iter()
        .filter_map(|job| Some((job_url_key(Some(&job.url))?, job)))
        .collect();
    let mut result: Vec<JenkinsJob> = state
        .recent_jobs
        .iter()
        .filter_map(|url| by_key.get(&job_url_key(Some(url))?).map(|j| (*j).clone()))
        .collect();
    if result.is_empty() {
        return sort_jobs_by_display_name(jobs);
    }
    let seen: Vec<String> = result
        .iter()
        .filter_map(|j| job_url_key(Some(&j.url)))
        .collect();
    result.extend(
        sort_jobs_by_display_name(jobs)
            .into_iter()
            .filter(|j| !seen.contains(&job_url_key(Some(&j.url)).unwrap_or_default())),
    );
    result
}

pub async fn record_recent_job(cache_dir: &Path, jenkins_url: &str, job_url: &str) {
    let job_url = normalize_job_url(job_url);
    if job_url.is_empty() {
        return;
    }
    let _ = update_job_state(cache_dir, jenkins_url, |mut state| {
        prepend_unique(&mut state.recent_jobs, job_url, MAX_RECENT_JOBS, |e| {
            job_url_key(Some(e))
        })
        .then_some(state)
    })
    .await;
}

pub fn repo_recent_jobs(cache_dir: &Path, jenkins_url: &str, repo_keys: &[&str]) -> Vec<String> {
    if repo_keys.is_empty() {
        return Vec::new();
    }
    let state = read_job_state(cache_dir, jenkins_url);
    let combined: Vec<String> = repo_keys
        .iter()
        .filter_map(|k| state.repo_recent_jobs.get(*k))
        .flatten()
        .cloned()
        .collect();
    normalize_recent_jobs(&combined)
}

pub async fn record_repo_recent_job(
    cache_dir: &Path,
    jenkins_url: &str,
    repo_key: &str,
    job_url: &str,
) {
    let repo_key = repo_key.trim().to_string();
    let job_url = normalize_job_url(job_url);
    if repo_key.is_empty() || job_url.is_empty() {
        return;
    }
    let _ = update_job_state(cache_dir, jenkins_url, |mut state| {
        let list = state.repo_recent_jobs.entry(repo_key).or_default();
        prepend_unique(list, job_url, MAX_RECENT_JOBS, |e| job_url_key(Some(e))).then_some(state)
    })
    .await;
}

fn is_default_branch(branch: &str) -> bool {
    DEFAULT_BRANCHES.contains(&branch.to_lowercase().as_str())
}

pub fn dedupe_case_insensitive(entries: &[String]) -> Vec<String> {
    dedupe_by(entries.iter().cloned(), |e| Some(e.to_lowercase()))
}

pub fn remove_branch(entries: &[String], target: &str) -> Vec<String> {
    let key = target.to_lowercase();
    entries
        .iter()
        .filter(|e| e.to_lowercase() != key)
        .cloned()
        .collect()
}

pub fn cached_branch_history(cache_dir: &Path, jenkins_url: &str, job_url: &str) -> Vec<String> {
    let Some(key) = job_url_key(Some(job_url)) else {
        return Vec::new();
    };
    let entries: Vec<String> = read_job_state(cache_dir, jenkins_url)
        .branches
        .get(&key)
        .into_iter()
        .flatten()
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty() && !is_default_branch(e))
        .collect();
    dedupe_case_insensitive(&entries)
}

pub fn cached_branches(cache_dir: &Path, jenkins_url: &str, job_url: &str) -> Vec<String> {
    let mut entries = cached_branch_history(cache_dir, jenkins_url, job_url);
    entries.extend(DEFAULT_BRANCHES.iter().map(|b| (*b).to_string()));
    dedupe_case_insensitive(&entries)
}

pub async fn record_branch_selection(
    cache_dir: &Path,
    jenkins_url: &str,
    job_url: &str,
    branch: &str,
) -> Result<(), CliError> {
    let branch = branch.trim().to_string();
    let Some(key) = job_url_key(Some(job_url)).filter(|_| !branch.is_empty()) else {
        return Ok(());
    };
    update_job_state(cache_dir, jenkins_url, |mut state| {
        let list = state.branches.entry(key).or_default();
        prepend_unique(list, branch, MAX_BRANCHES_PER_JOB, |e| {
            Some(e.to_lowercase())
        })
        .then_some(state)
    })
    .await
}

pub async fn remove_cached_branch(
    cache_dir: &Path,
    jenkins_url: &str,
    job_url: &str,
    branch: &str,
) -> Result<bool, CliError> {
    let target = branch.trim();
    let Some(key) =
        job_url_key(Some(job_url)).filter(|_| !target.is_empty() && !is_default_branch(target))
    else {
        return Ok(false);
    };
    let mut removed = false;
    update_job_state(cache_dir, jenkins_url, |mut state| {
        let existing = state.branches.get(&key)?;
        let updated = remove_branch(existing, target);
        (updated.len() != existing.len()).then(|| {
            removed = true;
            state.branches.insert(key, updated);
            state
        })
    })
    .await?;
    Ok(removed)
}

pub fn stage_cache_job_url(job_url: Option<&str>, build_url: Option<&str>) -> Option<String> {
    normalize_optional_job_url(job_url).or_else(|| job_url_from_build_url(build_url))
}

pub fn known_stage_total(
    cache_dir: &Path,
    jenkins_url: &str,
    job_url: Option<&str>,
    build_url: Option<&str>,
) -> Option<f64> {
    let key = job_url_key(stage_cache_job_url(job_url, build_url).as_deref())?;
    read_job_state(cache_dir, jenkins_url)
        .known_stage_totals
        .get(&key)
        .map(|t| t.total_stages)
}

pub async fn record_known_stage_total(
    cache_dir: &Path,
    jenkins_url: &str,
    job_url: Option<&str>,
    build_url: Option<&str>,
    total_stages: usize,
) {
    let Some(key) = (total_stages > 0)
        .then(|| job_url_key(stage_cache_job_url(job_url, build_url).as_deref()))
        .flatten()
    else {
        return;
    };
    let total = total_stages as f64;
    let _ = update_job_state(cache_dir, jenkins_url, |mut state| {
        if state.known_stage_totals.get(&key).map(|t| t.total_stages) == Some(total) {
            return None;
        }
        state.known_stage_totals.insert(
            key,
            KnownStageTotal {
                total_stages: total,
                updated_at: iso(Utc::now()),
            },
        );
        Some(state)
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn updates_merge_under_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://ci";
        record_recent_job(dir.path(), url, "https://ci/job/a/").await;
        record_recent_job(dir.path(), url, "https://ci/job/b").await;
        record_recent_job(dir.path(), url, "https://CI/job/A").await;
        record_branch_selection(dir.path(), url, "https://ci/job/a", "feature")
            .await
            .unwrap();
        record_known_stage_total(dir.path(), url, None, Some("https://ci/job/a/7/"), 4).await;
        let state = read_job_state(dir.path(), url);
        assert_eq!(state.recent_jobs, ["https://CI/job/A", "https://ci/job/b"]);
        assert_eq!(
            cached_branches(dir.path(), url, "https://ci/job/a/"),
            ["feature", "development", "staging", "master"]
        );
        assert_eq!(
            known_stage_total(dir.path(), url, Some("https://ci/job/a"), None),
            Some(4.0)
        );
        assert!(
            remove_cached_branch(dir.path(), url, "https://ci/job/a", "FEATURE")
                .await
                .unwrap()
        );
    }

    #[test]
    fn a_held_lock_blocks_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.flock");
        let first = fs::File::create(&path).unwrap();
        first.try_lock().unwrap();
        let second = fs::OpenOptions::new().write(true).open(&path).unwrap();
        assert!(matches!(
            second.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(first);
        assert!(second.try_lock().is_ok());
    }

    #[tokio::test]
    async fn per_repo_recent_jobs_deduplicate_and_old_state_files_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://ci";
        // State written before `repoRecentJobs` existed still loads.
        fs::write(
            job_state_path(dir.path(), url),
            r#"{"recentJobs":["https://ci/job/old"],"branches":{},"knownStageTotals":{}}"#,
        )
        .unwrap();
        assert!(repo_recent_jobs(dir.path(), url, &["github.com/acme/app"]).is_empty());

        record_repo_recent_job(dir.path(), url, "github.com/acme/app", "https://ci/job/a/").await;
        record_repo_recent_job(dir.path(), url, "github.com/acme/app", "https://ci/job/b").await;
        record_repo_recent_job(dir.path(), url, "github.com/acme/app", "https://CI/job/A").await;
        assert_eq!(
            repo_recent_jobs(dir.path(), url, &["github.com/acme/app"]),
            ["https://CI/job/A", "https://ci/job/b"]
        );
    }
}
