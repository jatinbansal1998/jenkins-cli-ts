//! Small per-controller user state (`state-<key>.json`): recent jobs, branch
//! history and known stage totals. Every change is a read-modify-write under
//! an OS file lock on `<file>.flock`, so concurrent commands cannot drop each
//! other's updates.

use std::fs;
use std::path::Path;
use std::time::Duration;

use chrono::Utc;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::fuzzy::sort_jobs_by_display_name;
use super::{job_state_path, write_json_file};
use crate::error::{CliError, ErrorCode};
use crate::jenkins::models::{JenkinsJob, lenient};
use crate::jenkins::urls::{
    job_url_from_build_url, job_url_key, normalize_job_url, normalize_optional_job_url,
};
use crate::logger::iso;

pub const MAX_RECENT_JOBS: usize = 20;
const MAX_BRANCHES_PER_JOB: usize = 10;
const DEFAULT_BRANCHES: [&str; 3] = ["development", "staging", "master"];
/// About one second of waiting, as proper-lockfile's 12 retries did.
const LOCK_RETRY_DELAYS_MS: [u64; 12] = [20, 40, 80, 100, 100, 100, 100, 100, 100, 100, 100, 100];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownStageTotal {
    pub total_stages: f64,
    pub updated_at: String,
}

/// `branches` and `known_stage_totals` are keyed by `job_url_key`;
/// `repo_recent_jobs` is keyed by normalized git remote.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobState {
    pub recent_jobs: Vec<String>,
    pub branches: IndexMap<String, Vec<String>>,
    pub known_stage_totals: IndexMap<String, KnownStageTotal>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub repo_recent_jobs: IndexMap<String, Vec<String>>,
}

/// The file as written; each part is validated on its own so one bad part
/// does not lose the others.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawJobState {
    #[serde(default, deserialize_with = "lenient")]
    recent_jobs: Option<Vec<serde_json::Value>>,
    #[serde(default, deserialize_with = "lenient")]
    branches: Option<IndexMap<String, serde_json::Value>>,
    #[serde(default, deserialize_with = "lenient")]
    known_stage_totals: Option<IndexMap<String, serde_json::Value>>,
    #[serde(default, deserialize_with = "lenient")]
    repo_recent_jobs: Option<IndexMap<String, serde_json::Value>>,
}

pub fn read_job_state(cache_dir: &Path, jenkins_url: &str) -> JobState {
    let Ok(text) = fs::read_to_string(job_state_path(cache_dir, jenkins_url)) else {
        return JobState::default();
    };
    let Ok(raw) = serde_json::from_str::<RawJobState>(&text) else {
        return JobState::default();
    };
    let recent: Vec<String> = raw
        .recent_jobs
        .unwrap_or_default()
        .iter()
        .filter_map(|entry| entry.as_str().map(str::to_string))
        .collect();
    JobState {
        recent_jobs: normalize_recent_jobs(&recent),
        branches: raw
            .branches
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(key, entries)| {
                let entries = entries.as_array()?;
                Some((
                    key,
                    entries
                        .iter()
                        .filter_map(|e| e.as_str().map(str::to_string))
                        .collect(),
                ))
            })
            .collect(),
        known_stage_totals: raw
            .known_stage_totals
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(key, entry)| {
                let total: KnownStageTotal = serde_json::from_value(entry).ok()?;
                (total.total_stages.is_finite() && total.total_stages > 0.0).then_some((key, total))
            })
            .collect(),
        repo_recent_jobs: raw
            .repo_recent_jobs
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(key, entries)| {
                let key = key.trim().to_string();
                if key.is_empty() {
                    return None;
                }
                let entries: Vec<String> = entries
                    .as_array()?
                    .iter()
                    .filter_map(|e| e.as_str().map(str::to_string))
                    .collect();
                let normalized = normalize_recent_jobs(&entries);
                (!normalized.is_empty()).then_some((key, normalized))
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
            vec![],
        )
    };
    fs::create_dir_all(cache_dir).map_err(failed)?;
    let mut lock_path = state_path.clone().into_os_string();
    lock_path.push(".flock");
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(failed)?;
    acquire_lock(&lock_file).await.map_err(failed)?;
    // The OS releases the lock when `lock_file` is dropped, even on error.
    if let Some(next) = update(read_job_state(cache_dir, jenkins_url)) {
        let text = serde_json::to_string(&next).unwrap_or_default();
        write_json_file(cache_dir, &state_path, &text).map_err(failed)?;
    }
    Ok(())
}

async fn acquire_lock(file: &fs::File) -> std::io::Result<()> {
    for delay in LOCK_RETRY_DELAYS_MS {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
    }
    file.try_lock().map_err(|error| match error {
        fs::TryLockError::WouldBlock => {
            std::io::Error::other("the job state file is locked by another command")
        }
        fs::TryLockError::Error(error) => error,
    })
}

/// Canonical URLs, deduplicated by case-insensitive key, in order.
pub fn normalize_recent_jobs(entries: &[String]) -> Vec<String> {
    let mut seen = Vec::new();
    let mut normalized = Vec::new();
    for entry in entries {
        let canonical = normalize_job_url(entry);
        let Some(key) = job_url_key(Some(&canonical)) else {
            continue;
        };
        if !seen.contains(&key) {
            seen.push(key);
            normalized.push(canonical);
        }
    }
    normalized
}

/// Recently used jobs first, then the rest by name.
pub fn preferred_jobs(cache_dir: &Path, jenkins_url: &str, jobs: &[JenkinsJob]) -> Vec<JenkinsJob> {
    let state = read_job_state(cache_dir, jenkins_url);
    let by_key: IndexMap<String, &JenkinsJob> = jobs
        .iter()
        .filter_map(|job| Some((job_url_key(Some(&job.url))?, job)))
        .collect();
    let preferred: Vec<JenkinsJob> = state
        .recent_jobs
        .iter()
        .filter_map(|url| {
            by_key
                .get(&job_url_key(Some(url)).unwrap_or_default())
                .map(|job| (*job).clone())
        })
        .collect();
    if preferred.is_empty() {
        return sort_jobs_by_display_name(jobs);
    }
    let seen: Vec<String> = preferred
        .iter()
        .filter_map(|j| job_url_key(Some(&j.url)))
        .collect();
    let mut result = preferred;
    result.extend(
        sort_jobs_by_display_name(jobs)
            .into_iter()
            .filter(|job| !seen.contains(&job_url_key(Some(&job.url)).unwrap_or_default())),
    );
    result
}

/// Best effort: a failed write only loses the recency hint.
pub async fn record_recent_job(cache_dir: &Path, jenkins_url: &str, job_url: &str) {
    let job_url = normalize_job_url(job_url);
    if job_url.is_empty() {
        return;
    }
    let key = job_url_key(Some(&job_url));
    let _ = update_job_state(cache_dir, jenkins_url, |mut state| {
        if state.recent_jobs.first() == Some(&job_url) {
            return None;
        }
        let mut recent = vec![job_url.clone()];
        recent.extend(
            state
                .recent_jobs
                .into_iter()
                .filter(|entry| job_url_key(Some(entry)) != key),
        );
        recent.truncate(MAX_RECENT_JOBS);
        state.recent_jobs = recent;
        Some(state)
    })
    .await;
}

/// Recent job URLs recorded while inside any of `repo_keys`, deduplicated in
/// key priority order.
pub fn repo_recent_jobs(cache_dir: &Path, jenkins_url: &str, repo_keys: &[&str]) -> Vec<String> {
    if repo_keys.is_empty() {
        return Vec::new();
    }
    let state = read_job_state(cache_dir, jenkins_url);
    let mut combined = Vec::new();
    for repo_key in repo_keys {
        if let Some(entries) = state.repo_recent_jobs.get(*repo_key) {
            combined.extend(entries.iter().cloned());
        }
    }
    normalize_recent_jobs(&combined)
}

/// Records `job_url` as recently used for `repo_key`. Best effort.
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
    let key = job_url_key(Some(&job_url));
    let _ = update_job_state(cache_dir, jenkins_url, |mut state| {
        let existing = state
            .repo_recent_jobs
            .get(&repo_key)
            .cloned()
            .unwrap_or_default();
        if existing.first() == Some(&job_url) {
            return None;
        }
        let mut recent = vec![job_url.clone()];
        recent.extend(
            existing
                .into_iter()
                .filter(|entry| job_url_key(Some(entry)) != key),
        );
        recent.truncate(MAX_RECENT_JOBS);
        state.repo_recent_jobs.insert(repo_key.clone(), recent);
        Some(state)
    })
    .await;
}

fn is_default_branch(branch: &str) -> bool {
    DEFAULT_BRANCHES.contains(&branch.to_lowercase().as_str())
}

pub fn dedupe_case_insensitive(entries: &[String]) -> Vec<String> {
    let mut seen = Vec::new();
    let mut result = Vec::new();
    for entry in entries {
        let key = entry.to_lowercase();
        if !seen.contains(&key) {
            seen.push(key);
            result.push(entry.clone());
        }
    }
    result
}

pub fn remove_branch(entries: &[String], target: &str) -> Vec<String> {
    let key = target.to_lowercase();
    entries
        .iter()
        .filter(|e| e.to_lowercase() != key)
        .cloned()
        .collect()
}

/// Branches used before for a job, without the built-in defaults.
pub fn cached_branch_history(cache_dir: &Path, jenkins_url: &str, job_url: &str) -> Vec<String> {
    let Some(key) = job_url_key(Some(job_url)) else {
        return Vec::new();
    };
    let state = read_job_state(cache_dir, jenkins_url);
    let entries: Vec<String> = state
        .branches
        .get(&key)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty() && !is_default_branch(e))
        .collect();
    dedupe_case_insensitive(&entries)
}

/// Branch history followed by the defaults.
pub fn cached_branches(cache_dir: &Path, jenkins_url: &str, job_url: &str) -> Vec<String> {
    let mut entries = cached_branch_history(cache_dir, jenkins_url, job_url);
    entries.extend(DEFAULT_BRANCHES.iter().map(|b| b.to_string()));
    dedupe_case_insensitive(&entries)
}

pub async fn record_branch_selection(
    cache_dir: &Path,
    jenkins_url: &str,
    job_url: &str,
    branch: &str,
) -> Result<(), CliError> {
    let branch = branch.trim().to_string();
    let Some(key) = job_url_key(Some(job_url)) else {
        return Ok(());
    };
    if branch.is_empty() {
        return Ok(());
    }
    update_job_state(cache_dir, jenkins_url, |mut state| {
        let existing = state.branches.get(&key).cloned().unwrap_or_default();
        if existing.first() == Some(&branch) {
            return None;
        }
        let mut updated = vec![branch.clone()];
        updated.extend(remove_branch(&existing, &branch));
        updated.truncate(MAX_BRANCHES_PER_JOB);
        state.branches.insert(key.clone(), updated);
        Some(state)
    })
    .await
}

/// `true` when the branch was in the history.
pub async fn remove_cached_branch(
    cache_dir: &Path,
    jenkins_url: &str,
    job_url: &str,
    branch: &str,
) -> Result<bool, CliError> {
    let target = branch.trim().to_string();
    let Some(key) = job_url_key(Some(job_url)) else {
        return Ok(false);
    };
    if target.is_empty() || is_default_branch(&target) {
        return Ok(false);
    }
    let mut removed = false;
    update_job_state(cache_dir, jenkins_url, |mut state| {
        let existing = state.branches.get(&key).cloned().unwrap_or_default();
        let updated = remove_branch(&existing, &target);
        if updated.len() == existing.len() {
            return None;
        }
        removed = true;
        state.branches.insert(key.clone(), updated);
        Some(state)
    })
    .await?;
    Ok(removed)
}

/// The job a stage total belongs to: the explicit job URL, else the one
/// the build URL sits under.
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
        .map(|total| total.total_stages)
}

/// Remembers how many stages a job's builds have, for progress display.
/// Best effort.
pub async fn record_known_stage_total(
    cache_dir: &Path,
    jenkins_url: &str,
    job_url: Option<&str>,
    build_url: Option<&str>,
    total_stages: usize,
) {
    if total_stages == 0 {
        return;
    }
    let Some(key) = job_url_key(stage_cache_job_url(job_url, build_url).as_deref()) else {
        return;
    };
    let total = total_stages as f64;
    let _ = update_job_state(cache_dir, jenkins_url, |mut state| {
        if state.known_stage_totals.get(&key).map(|t| t.total_stages) == Some(total) {
            return None;
        }
        state.known_stage_totals.insert(
            key.clone(),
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
