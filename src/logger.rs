//! Local error logs and opt-in API logs in the config dir, kept for seven
//! days. Registered secrets (the API token and its Basic credential) are
//! masked before anything reaches disk. Nothing is uploaded.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};

use crate::error::{CliError, ErrorCause};
use crate::util::{create_private_dir, lock_mutex};

const LOG_RETENTION_DAYS: i64 = 7;
const REDACTED: &str = "<redacted>";
const MAX_CAUSE_DEPTH: usize = 8;

pub struct Logger {
    dir: PathBuf,
    version: String,
    debug: AtomicBool,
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

    pub fn register_secret(&self, secret: &str) {
        if secret.is_empty() {
            return;
        }
        let mut secrets = lock_mutex(&self.secrets);
        if !secrets.iter().any(|known| known == secret) {
            secrets.push(secret.to_string());
            secrets.sort_by_key(|known| std::cmp::Reverse(known.len()));
        }
    }

    fn redact(&self, payload: &str) -> String {
        lock_mutex(&self.secrets)
            .iter()
            .fold(payload.to_string(), |text, s| text.replace(s, REDACTED))
    }

    pub fn log_cli_error(&self, error: &CliError, now: DateTime<Utc>) {
        let mut entry = String::new();
        let _ = write!(
            entry,
            "[{}] jenkins-cli {}\nCliError: {}\n    at {}\n  code: {}",
            iso(now),
            self.version,
            error.message,
            error.location,
            error.code.as_str()
        );
        for hint in &error.hints {
            let _ = write!(entry, "\n  hint: {hint}");
        }
        let (mut cause, mut depth) = (error.cause.as_deref(), 1);
        while let Some(next) = cause
            && depth < MAX_CAUSE_DEPTH
        {
            entry.push_str("\nCaused by\n");
            cause = match next {
                ErrorCause::Cli(inner) => {
                    let _ = write!(
                        entry,
                        "CliError: {}\n    at {}",
                        inner.message, inner.location
                    );
                    inner.cause.as_deref()
                }
                ErrorCause::Detail(detail) => {
                    entry.push_str(detail);
                    None
                }
            };
            depth += 1;
        }
        entry.push_str("\n\n");
        let _ = self.append("error", &entry, now);
    }

    pub fn log_api(&self, lines: &[String], now: DateTime<Utc>) {
        if !self.is_debug() {
            return;
        }
        let mut payload = String::new();
        for line in lines.iter().filter(|l| !l.is_empty()) {
            payload.push_str(line);
            payload.push('\n');
        }
        if !payload.is_empty() {
            payload.push('\n');
            let _ = self.append("api", &payload, now);
        }
    }

    fn append(&self, kind: &str, payload: &str, now: DateTime<Utc>) -> std::io::Result<()> {
        create_private_dir(&self.dir)?;
        let path = self
            .dir
            .join(format!("{kind}-{}.log", now.format("%Y-%m-%d")));
        open_private_append(&path)?.write_all(self.redact(payload).as_bytes())
    }

    pub fn prune_old_logs(&self, now: DateTime<Utc>) {
        let cutoff = now - chrono::TimeDelta::days(LOG_RETENTION_DAYS);
        let cutoff_date = cutoff.date_naive();
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let remove = if name == "analytics-id" {
                true
            } else if name == "api.log" {
                entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| DateTime::<Utc>::from(t) <= cutoff)
            } else {
                dated_log_date(&name).is_some_and(|d| d < cutoff_date)
            };
            if remove {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn dated_log_date(name: &str) -> Option<NaiveDate> {
    let stem = name.strip_suffix(".log")?;
    let date = stem
        .strip_prefix("api-")
        .or_else(|| stem.strip_prefix("error-"))?;
    (date.len() == 10)
        .then(|| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
        .flatten()
}

pub fn iso(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// 0600, refusing symlinks and FIFOs.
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
