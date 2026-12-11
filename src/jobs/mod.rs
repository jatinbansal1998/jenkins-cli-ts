//! The local job list cache. One file per controller (`jobs-<key>.json`),
//! rewritten only by a refresh. A cache older than three hours is still used,
//! and a detached `refresh-job-cache` process renews it in the background; a
//! `.refreshing` marker keeps concurrent commands from starting a second one.

pub mod fuzzy;
pub mod infer;
pub mod state;

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::resolve::EnvConfig;
use crate::error::{CliError, ErrorCode};
use crate::jenkins::client::JenkinsClient;
use crate::jenkins::models::JenkinsJob;
use crate::jenkins::urls::{job_url_key, normalize_optional_job_url};
use crate::logger::iso;
use crate::output;

/// Each cached job carries its last build's `building` and `result`, so a
/// longer TTL shows finished builds as running for that long.
const CACHE_TTL_MS: i64 = 3 * 60 * 60 * 1000;
/// A refresh marker older than this belongs to a worker that died.
const REFRESH_LOCK_TTL_MS: i64 = 10 * 60 * 1000;
pub const JOB_CACHE_REFRESH_COMMAND: &str = "refresh-job-cache";

/// The settings a cached job list depends on, and what a refresh worker needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobCacheEnv {
    pub jenkins_url: String,
    pub jenkins_user: String,
    pub use_crumb: bool,
    pub folder_depth: u64,
    pub timeout_ms: Option<u64>,
    pub transport_retries: Option<u64>,
}

impl JobCacheEnv {
    pub fn from_env(env: &EnvConfig) -> JobCacheEnv {
        JobCacheEnv {
            jenkins_url: env.jenkins_url.clone(),
            jenkins_user: env.jenkins_user.clone(),
            use_crumb: env.use_crumb,
            folder_depth: env.folder_depth,
            timeout_ms: env.timeout_ms,
            transport_retries: env.transport_retries,
        }
    }
}

/// What the parent hands the detached refresh worker on stdin. The token
/// goes over stdin, not the environment: a process's environment stays
/// readable (`ps e`, /proc/<pid>/environ) for its whole life.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshPayload {
    pub jenkins_url: String,
    pub jenkins_user: String,
    pub jenkins_api_token: String,
    pub use_crumb: bool,
    pub folder_depth: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport_retries: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobCache {
    pub jenkins_url: String,
    pub user: String,
    pub fetched_at: String,
    pub jobs: Vec<JenkinsJob>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_depth: Option<f64>,
}

/// `<host>-<first 16 hex of sha256(url)>`: readable, and distinct per URL.
pub fn cache_key(jenkins_url: &str) -> String {
    let normalized = jenkins_url
        .trim()
        .to_lowercase()
        .trim_end_matches('/')
        .to_string();
    let host = url::Url::parse(&normalized)
        .ok()
        .and_then(|url| {
            url.host_str().map(|host| match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_string(),
            })
        })
        .unwrap_or_else(|| "jenkins".to_string())
        .to_lowercase();
    let mut safe = String::new();
    let mut in_run = false;
    for c in host.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-' {
            safe.push(c);
            in_run = false;
        } else if !in_run {
            safe.push('-');
            in_run = true;
        }
    }
    let safe = safe.trim_matches('-');
    let digest = Sha256::digest(normalized.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}",
        if safe.is_empty() { "jenkins" } else { safe },
        &hex[..16]
    )
}

pub fn job_cache_path(cache_dir: &Path, jenkins_url: &str) -> PathBuf {
    cache_dir.join(format!("jobs-{}.json", cache_key(jenkins_url)))
}

pub fn job_state_path(cache_dir: &Path, jenkins_url: &str) -> PathBuf {
    cache_dir.join(format!("state-{}.json", cache_key(jenkins_url)))
}

fn refresh_lock_path(cache_dir: &Path, jenkins_url: &str) -> PathBuf {
    let mut path = job_cache_path(cache_dir, jenkins_url).into_os_string();
    path.push(".refreshing");
    PathBuf::from(path)
}

/// The cached job list, fetching it when missing or made for other
/// settings. A stale cache is returned as is and refreshed in the
/// background.
pub async fn load_jobs(
    client: &JenkinsClient,
    env: &JobCacheEnv,
    cache_dir: &Path,
    refresh: bool,
) -> Result<JobCache, CliError> {
    Ok(load_jobs_checked(client, env, cache_dir, refresh).await?.0)
}

/// Like [`load_jobs`], plus whether this call fetched fresh data from Jenkins.
pub async fn load_jobs_checked(
    client: &JenkinsClient,
    env: &JobCacheEnv,
    cache_dir: &Path,
    refresh: bool,
) -> Result<(JobCache, bool), CliError> {
    if refresh {
        return Ok((fetch_and_cache_jobs(client, env, cache_dir).await?, true));
    }
    let Some(cache) = read_job_cache(cache_dir, &env.jenkins_url) else {
        return Ok((fetch_and_cache_jobs(client, env, cache_dir).await?, true));
    };
    // An empty list matches nothing, so every command would end in a fetch
    // or a "no jobs" error until the cache expires.
    if cache.jobs.is_empty() || !cache_matches_env(&cache, env) {
        return Ok((fetch_and_cache_jobs(client, env, cache_dir).await?, true));
    }
    // An unparsable date reads as fresh, as it did in 1.x.
    if let Ok(fetched_at) = DateTime::parse_from_rfc3339(&cache.fetched_at) {
        let age_ms = (Utc::now() - fetched_at.with_timezone(&Utc)).num_milliseconds();
        // Only the command that starts the refresh says so: while it runs,
        // every other command would repeat the hint.
        if age_ms > CACHE_TTL_MS && schedule_background_refresh(client, env, cache_dir)? {
            output::print_hint(&format!(
                "Job cache is {} old; refreshing it in the background. Run `jenkins-cli list --refresh` to wait for fresh data.",
                format_age(age_ms)
            ));
        }
    }
    Ok((cache, false))
}

/// [`fuzzy::resolve_job_match`] over `jobs`, fetching the list again once
/// on a miss: a job created after the cache was filled, or a new
/// multibranch branch, would otherwise stay unknown until the cache expires.
pub async fn resolve_job_match_refreshing(
    client: &JenkinsClient,
    env: &JobCacheEnv,
    cache_dir: &Path,
    query: &str,
    jobs: &[JenkinsJob],
) -> Result<JenkinsJob, CliError> {
    match fuzzy::resolve_job_match(query, jobs) {
        Err(error) if error.code == ErrorCode::JobNotFound => {
            let cache = fetch_and_cache_jobs(client, env, cache_dir).await?;
            fuzzy::resolve_job_match(query, &cache.jobs)
        }
        matched => matched,
    }
}

/// Drops the controller's cached job list, so the next command fetches one
/// that includes an item just created. Best effort: the item exists either
/// way, and a miss refetches the list anyway.
pub fn invalidate_job_cache(cache_dir: &Path, jenkins_url: &str) {
    let _ = fs::remove_file(job_cache_path(cache_dir, jenkins_url));
}

pub fn read_job_cache(cache_dir: &Path, jenkins_url: &str) -> Option<JobCache> {
    let text = fs::read_to_string(job_cache_path(cache_dir, jenkins_url)).ok()?;
    let mut cache: JobCache = serde_json::from_str(&text).ok()?;
    for job in &mut cache.jobs {
        job.url = normalize_optional_job_url(Some(&job.url))
            .unwrap_or_else(|| job.url.trim().to_string());
        // Malformed activity falls back to "unknown" so one bad entry cannot
        // invalidate a usable cache (the lenient deserializer already did).
        if let Some(Some(build)) = &job.last_build
            && (build.number < 0 || build.url.trim().is_empty())
        {
            job.last_build = None;
        }
    }
    Some(cache)
}

fn cache_matches_env(cache: &JobCache, env: &JobCacheEnv) -> bool {
    cache.jenkins_url == env.jenkins_url
        && cache.user == env.jenkins_user
        && cache.folder_depth == Some(env.folder_depth as f64)
}

/// Keeps a job's previously known git remotes when a fresh fetch reports none
/// (for example, when its new last build failed before checkout).
fn preserve_previous_remotes(fresh: &mut [JenkinsJob], previous: Option<&[JenkinsJob]>) {
    let Some(previous) = previous else {
        return;
    };
    let by_key: HashMap<String, Vec<String>> = previous
        .iter()
        .filter_map(|job| {
            let remotes = job.remotes.as_ref().filter(|r| !r.is_empty())?;
            let key = job_url_key(Some(&job.url))?;
            Some((key, remotes.clone()))
        })
        .collect();
    if by_key.is_empty() {
        return;
    }
    for job in fresh {
        if job.remotes.as_ref().is_none_or(Vec::is_empty)
            && let Some(key) = job_url_key(Some(&job.url))
            && let Some(prev) = by_key.get(&key)
        {
            job.remotes = Some(prev.clone());
        }
    }
}

pub async fn fetch_and_cache_jobs(
    client: &JenkinsClient,
    env: &JobCacheEnv,
    cache_dir: &Path,
) -> Result<JobCache, CliError> {
    let previous = read_job_cache(cache_dir, &env.jenkins_url);
    let mut jobs = client.list_jobs().await?;
    preserve_previous_remotes(&mut jobs, previous.as_ref().map(|c| c.jobs.as_slice()));
    let cache = JobCache {
        jenkins_url: env.jenkins_url.clone(),
        user: env.jenkins_user.clone(),
        fetched_at: iso(Utc::now()),
        jobs: jobs
            .iter()
            .map(|job| JenkinsJob {
                url: normalize_optional_job_url(Some(&job.url))
                    .unwrap_or_else(|| job.url.trim().to_string()),
                ..job.clone()
            })
            .collect(),
        folder_depth: Some(env.folder_depth as f64),
    };
    let text = serde_json::to_string(&cache).unwrap_or_default();
    write_json_file(
        cache_dir,
        &job_cache_path(cache_dir, &env.jenkins_url),
        &text,
    )
    .map_err(|error| {
        CliError::new(
            ErrorCode::UnexpectedError,
            format!("Unable to write the job cache: {error}"),
            vec![format!("Check permissions for {}.", cache_dir.display())],
        )
    })?;
    Ok(JobCache { jobs, ..cache })
}

/// Compact JSON through a temp file, so readers never see a partial file.
pub fn write_json_file(cache_dir: &Path, path: &Path, text: &str) -> std::io::Result<()> {
    fs::create_dir_all(cache_dir)?;
    let mut temp = tempfile::Builder::new()
        .prefix(&format!(
            "{}.",
            path.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        ))
        .suffix(".tmp")
        .tempfile_in(path.parent().unwrap_or(cache_dir))?;
    temp.write_all(text.as_bytes())?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn format_age(age_ms: i64) -> String {
    let hours = age_ms / (60 * 60 * 1000);
    if hours < 48 {
        format!("{hours}h")
    } else {
        format!("{}d", hours / 24)
    }
}

/// Starts a detached refresh worker; false when one is already running or
/// none could be started.
fn schedule_background_refresh(
    client: &JenkinsClient,
    env: &JobCacheEnv,
    cache_dir: &Path,
) -> Result<bool, CliError> {
    let lock_path = refresh_lock_path(cache_dir, &env.jenkins_url);
    if fs::create_dir_all(cache_dir).is_err() || !acquire_refresh_lock(&lock_path) {
        return Ok(false);
    }
    let spawned = client.resolve_api_token().and_then(|token| {
        let payload = RefreshPayload {
            jenkins_url: env.jenkins_url.clone(),
            jenkins_user: env.jenkins_user.clone(),
            jenkins_api_token: token,
            use_crumb: env.use_crumb,
            folder_depth: env.folder_depth as f64,
            timeout_ms: env.timeout_ms.map(|v| v as f64),
            transport_retries: env.transport_retries.map(|v| v as f64),
        };
        spawn_refresh_worker(&serde_json::to_string(&payload).unwrap_or_default())
            .map_err(|error| CliError::new(ErrorCode::UnexpectedError, error.to_string(), vec![]))
    });
    if let Err(error) = spawned {
        // No worker will clear the lock, so release it for the next run.
        let _ = fs::remove_file(&lock_path);
        // Unusable credentials must surface; a failed spawn only delays
        // freshness.
        if error.code == ErrorCode::JenkinsAuthError {
            return Err(error);
        }
        return Ok(false);
    }
    Ok(true)
}

/// Create-exclusive, so only one command starts a worker. A marker older
/// than ten minutes is from a worker that died and is replaced.
fn acquire_refresh_lock(lock_path: &Path) -> bool {
    for _ in 0..2 {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(mut file) => {
                let _ = file.write_all(iso(Utc::now()).as_bytes());
                return true;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if is_refresh_in_progress(lock_path) {
                    return false;
                }
                let _ = fs::remove_file(lock_path);
            }
            Err(_) => return false,
        }
    }
    false
}

fn is_refresh_in_progress(lock_path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(lock_path) else {
        return false;
    };
    DateTime::parse_from_rfc3339(text.trim()).is_ok_and(|started| {
        (Utc::now() - started.with_timezone(&Utc)).num_milliseconds() < REFRESH_LOCK_TTL_MS
    })
}

pub fn clear_refresh_lock(cache_dir: &Path, jenkins_url: &str) {
    let _ = fs::remove_file(refresh_lock_path(cache_dir, jenkins_url));
}

/// Starts this binary as `refresh-job-cache` in its own process group (so
/// Ctrl-C in the terminal does not reach it) and hands it the payload.
fn spawn_refresh_worker(payload: &str) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut command = std::process::Command::new(exe);
    command
        .args([JOB_CACHE_REFRESH_COMMAND, "--non-interactive"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload.as_bytes())?;
    }
    Ok(())
}

/// Parses the worker's stdin payload.
pub fn parse_refresh_payload(raw: &str) -> Result<RefreshPayload, CliError> {
    serde_json::from_str(raw).map_err(|_| {
        CliError::usage(
            "The job cache refresh payload on stdin is missing or malformed.",
            vec![],
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_keys_match_ts() {
        // Expected values printed by 1.x's buildCacheKey.
        assert_eq!(
            cache_key("https://Jenkins.Example.com/"),
            "jenkins.example.com-de010d3875ae0938"
        );
        assert_eq!(
            cache_key("http://localhost:8080"),
            "localhost-8080-a76d8c3e94eba61f"
        );
    }

    #[test]
    fn refresh_marker_is_exclusive_until_stale() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("jobs-x.json.refreshing");
        assert!(acquire_refresh_lock(&lock));
        assert!(
            !acquire_refresh_lock(&lock),
            "a live marker blocks a second worker"
        );
        fs::write(&lock, "2000-01-01T00:00:00.000Z").unwrap();
        assert!(acquire_refresh_lock(&lock), "a stale marker is replaced");
    }

    #[test]
    fn cache_round_trips_and_ignores_bad_activity() {
        let dir = tempfile::tempdir().unwrap();
        let path = job_cache_path(dir.path(), "https://ci");
        fs::write(
            &path,
            r#"{"jenkinsUrl":"https://ci","user":"u","fetchedAt":"2026-01-01T00:00:00.000Z","folderDepth":3,
                "jobs":[{"name":"a","url":"https://ci/job/a/ ","lastBuild":{"number":-1,"url":"x"}},
                        {"name":"b","url":"https://ci/job/b","disabled":"yes","lastBuild":null},
                        {"name":"c","url":"https://ci/job/c","lastBuild":"x"},
                        {"name":"d","url":"https://ci/job/d","lastBuild":{"url":"x"}},
                        {"name":"e","url":"https://ci/job/e","lastBuild":{"number":1.5,"url":"x"}}]}"#,
        )
        .unwrap();
        let cache = read_job_cache(dir.path(), "https://ci").unwrap();
        assert_eq!(cache.jobs[0].url, "https://ci/job/a");
        assert_eq!(cache.jobs[0].last_build, None);
        assert_eq!(cache.jobs[1].last_build, Some(None));
        assert_eq!(cache.jobs[1].disabled, None);
        // Malformed activity is unknown, not "never built".
        for job in &cache.jobs[2..] {
            assert_eq!(job.last_build, None, "{}", job.name);
        }
        // Old cache entries without git metadata still load cleanly.
        assert_eq!(cache.jobs[0].remotes, None);
        assert_eq!(cache.jobs[0].last_built_branch, None);
        assert_eq!(cache.jobs[0].multibranch, None);
    }

    #[test]
    fn refresh_keeps_previous_remotes_when_new_last_build_has_none() {
        let previous = vec![
            JenkinsJob {
                name: "deploy".to_string(),
                full_name: None,
                url: "https://ci/job/deploy/".to_string(),
                disabled: Some(false),
                last_build: None,
                remotes: Some(vec!["github.com/acme/app".to_string()]),
                last_built_branch: Some("main".to_string()),
                multibranch: None,
            },
            JenkinsJob {
                name: "moved".to_string(),
                full_name: None,
                url: "https://ci/job/moved".to_string(),
                disabled: Some(false),
                last_build: None,
                remotes: Some(vec!["github.com/acme/old".to_string()]),
                last_built_branch: None,
                multibranch: None,
            },
        ];
        let mut fresh = vec![
            JenkinsJob {
                name: "deploy".to_string(),
                full_name: None,
                url: "https://CI/job/deploy".to_string(),
                disabled: Some(false),
                last_build: None,
                remotes: None,
                last_built_branch: None,
                multibranch: None,
            },
            JenkinsJob {
                name: "moved".to_string(),
                full_name: None,
                url: "https://ci/job/moved/".to_string(),
                disabled: Some(false),
                last_build: None,
                remotes: Some(vec!["github.com/acme/new".to_string()]),
                last_built_branch: Some("main".to_string()),
                multibranch: None,
            },
        ];
        preserve_previous_remotes(&mut fresh, Some(&previous));
        assert_eq!(
            fresh[0].remotes,
            Some(vec!["github.com/acme/app".to_string()])
        );
        assert_eq!(
            fresh[1].remotes,
            Some(vec!["github.com/acme/new".to_string()])
        );
    }
}
