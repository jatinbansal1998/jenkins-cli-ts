//! Local error logs and opt-in API logs in the config dir, kept for seven
//! days. Registered secrets (the API token and its Basic credential) are
//! masked before anything reaches disk. Nothing is uploaded. Ported from
//! `src/logger.ts`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};

use crate::error::{CliError, ErrorCause};

const LOG_RETENTION_DAYS: i64 = 7;
const REDACTED: &str = "<redacted>";
/// Errors in one chain, the top one included, as `logCliError` caps it.
const MAX_CAUSE_DEPTH: usize = 8;

pub struct Logger {
    dir: PathBuf,
    version: String,
    /// Gates the API log (`--debug` / `JENKINS_DEBUG` / config `debug`).
    debug: AtomicBool,
    /// Longest first, so an overlapping secret cannot leave a suffix exposed.
    secrets: Mutex<Vec<String>>,
}

impl Logger {
    pub fn new(dir: PathBuf, version: &str) -> Logger {
        Logger {
            dir,
            version: version.to_string(),
            debug: AtomicBool::new(false),
            secrets: Mutex::new(Vec::new()),
        }
    }

    pub fn set_debug(&self, enabled: bool) {
        self.debug.store(enabled, Ordering::Relaxed);
    }

    pub fn is_debug(&self) -> bool {
        self.debug.load(Ordering::Relaxed)
    }

    /// Masks `secret` in every later log write.
    pub fn register_secret(&self, secret: &str) {
        if secret.is_empty() {
            return;
        }
        let mut secrets = self
            .secrets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !secrets.iter().any(|known| known == secret) {
            secrets.push(secret.to_string());
            secrets.sort_by_key(|known| std::cmp::Reverse(known.len()));
        }
    }

    fn redact(&self, payload: &str) -> String {
        let secrets = self
            .secrets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut text = payload.to_string();
        for secret in secrets.iter() {
            text = text.replace(secret.as_str(), REDACTED);
        }
        text
    }

    /// Appends one entry to `error-YYYY-MM-DD.log`, the CliError half of
    /// `handleCliError`. Disk failures must not mask the original error.
    pub fn log_cli_error(&self, error: &CliError, now: DateTime<Utc>) {
        // The first two lines read as the TS stack did; the code follows.
        let mut entry = format!(
            "[{}] jenkins-cli {}\nCliError: {}\n    at {}\n  code: {}",
            iso(now),
            self.version,
            error.message,
            error.location,
            error.code.as_str()
        );
        for hint in &error.hints {
            entry.push_str("\n  hint: ");
            entry.push_str(hint);
        }
        // The cause chain, capped as in TS so a cycle cannot grow the log.
        let mut cause = error.cause.as_deref();
        let mut depth = 1;
        while let Some(next) = cause
            && depth < MAX_CAUSE_DEPTH
        {
            entry.push_str("\nCaused by\n");
            match next {
                ErrorCause::Cli(inner) => {
                    entry.push_str(&format!(
                        "CliError: {}\n    at {}",
                        inner.message, inner.location
                    ));
                    cause = inner.cause.as_deref();
                }
                ErrorCause::Detail(detail) => {
                    entry.push_str(detail);
                    cause = None;
                }
            }
            depth += 1;
        }
        entry.push_str("\n\n");
        let _ = self.append("error", &entry, now);
    }

    /// One block in `api-YYYY-MM-DD.log` when debug logging is on. Request
    /// and response bodies are never passed here.
    pub fn log_api(&self, lines: &[String], now: DateTime<Utc>) {
        if !self.is_debug() {
            return;
        }
        let payload = lines
            .iter()
            .filter(|line| !line.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        if !payload.is_empty() {
            let _ = self.append("api", &format!("{payload}\n\n"), now);
        }
    }

    fn append(&self, kind: &str, payload: &str, now: DateTime<Utc>) -> std::io::Result<()> {
        create_private_dir(&self.dir)?;
        let path = self
            .dir
            .join(format!("{kind}-{}.log", now.format("%Y-%m-%d")));
        let mut file = open_private_append(&path)?;
        file.write_all(self.redact(payload).as_bytes())
    }

    /// Deletes dated logs past the retention window and the undated legacy
    /// `api.log` (which older versions wrote unredacted). Best effort.
    pub fn prune_old_logs(&self, now: DateTime<Utc>) {
        let cutoff = now - chrono::TimeDelta::days(LOG_RETENTION_DAYS);
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == "analytics-id" {
                let _ = fs::remove_file(entry.path());
                continue;
            }
            let Some(date) = dated_log_date(&name) else {
                continue;
            };
            // A file dated D holds entries up to the end of day D, so it only
            // leaves retention once that whole day is past the cutoff.
            let end_of_day = date
                .succ_opt()
                .and_then(|next| next.and_hms_opt(0, 0, 0))
                .map(|midnight| midnight.and_utc());
            if end_of_day.is_some_and(|end| end <= cutoff) {
                let _ = fs::remove_file(entry.path());
            }
        }
        let legacy = self.dir.join("api.log");
        if let Ok(modified) = fs::metadata(&legacy).and_then(|meta| meta.modified())
            && DateTime::<Utc>::from(modified) <= cutoff
        {
            let _ = fs::remove_file(legacy);
        }
    }
}

/// Matches `api-YYYY-MM-DD.log` and `error-YYYY-MM-DD.log`.
fn dated_log_date(name: &str) -> Option<NaiveDate> {
    let stem = name.strip_suffix(".log")?;
    let date = stem
        .strip_prefix("api-")
        .or_else(|| stem.strip_prefix("error-"))?;
    if date.len() != 10 {
        return None;
    }
    NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()
}

/// `Date.prototype.toISOString` format: UTC, milliseconds, `Z`.
pub fn iso(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)
}

/// 0600, and never through a symlink someone planted in the config dir, nor
/// blocking on a FIFO.
#[cfg(unix)]
fn open_private_append(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("log path is not a regular file"));
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(not(unix))]
fn open_private_append(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new().append(true).create(true).open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use chrono::TimeZone;

    fn at(y: i32, m: u32, d: u32, h: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap()
    }

    #[test]
    fn error_log_is_dated_and_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let logger = Logger::new(dir.path().join("cfg"), "9.9.9");
        logger.register_secret("tok");
        logger.register_secret("tok-longer");
        let error = CliError::new(
            ErrorCode::JenkinsAuthError,
            "bad tok-longer and tok",
            vec!["hint tok".to_string()],
        );
        logger.log_cli_error(&error, at(2026, 12, 10, 8));
        let text = fs::read_to_string(dir.path().join("cfg/error-2026-12-10.log")).unwrap();
        assert_eq!(
            text,
            format!(
                "[2026-12-10T08:00:00.000Z] jenkins-cli 9.9.9\nCliError: bad <redacted> and <redacted>\n    at {}\n  code: JENKINS_AUTH_ERROR\n  hint: hint <redacted>\n\n",
                error.location
            )
        );
    }

    #[test]
    fn api_log_only_in_debug_mode() {
        let dir = tempfile::tempdir().unwrap();
        let logger = Logger::new(dir.path().to_path_buf(), "1");
        let now = at(2026, 12, 10, 8);
        logger.log_api(&["REQUEST GET /".to_string()], now);
        assert!(!dir.path().join("api-2026-12-10.log").exists());
        logger.set_debug(true);
        logger.log_api(&["REQUEST GET /".to_string(), String::new()], now);
        assert_eq!(
            fs::read_to_string(dir.path().join("api-2026-12-10.log")).unwrap(),
            "REQUEST GET /\n\n"
        );
    }

    #[test]
    fn prune_keeps_seven_whole_days() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "api-2026-12-02.log",
            "error-2026-12-03.log",
            "api-2026-12-04.log",
            "notes.log",
            "analytics-id",
        ] {
            fs::write(dir.path().join(name), "x").unwrap();
        }
        let logger = Logger::new(dir.path().to_path_buf(), "1");
        // Cutoff is 2026-12-03 12:00: the 12-02 file ended before it, the
        // 12-03 file still holds entries after it.
        logger.prune_old_logs(at(2026, 12, 10, 12));
        let mut left: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["api-2026-12-04.log", "error-2026-12-03.log", "notes.log"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn logs_are_private_and_refuse_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let logger = Logger::new(dir.path().to_path_buf(), "1");
        let now = at(2026, 12, 10, 8);
        let target = dir.path().join("elsewhere");
        fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("error-2026-12-10.log")).unwrap();
        logger.log_cli_error(&CliError::usage("x", vec![]), now);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "",
            "a symlinked log is not followed"
        );

        logger.set_debug(true);
        logger.log_api(&["line".to_string()], now);
        let mode = fs::metadata(dir.path().join("api-2026-12-10.log"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
