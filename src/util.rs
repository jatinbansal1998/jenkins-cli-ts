//! Small parsers and filesystem/concurrency helpers shared across modules.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use crate::error::{CliError, ErrorCode};

/// `String.prototype.trim`: strips U+FEFF (BOM), keeps U+0085 (NEL), matching 1.x keychain accounts.
pub fn js_trim(value: &str) -> &str {
    value.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// Trimmed non-empty slice (standard whitespace).
pub fn trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Trimmed non-empty slice (JS whitespace: strips U+FEFF, keeps U+0085).
pub fn js_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(js_trim).filter(|s| !s.is_empty())
}

/// Trimmed value (JS whitespace), or `None` when missing or blank.
pub fn normalize_optional_string(value: Option<&str>) -> Option<String> {
    js_trimmed(value).map(str::to_string)
}

/// Tri-state flag: "true"/"1" is true, "false"/"0" is false, anything else unset.
pub fn parse_boolean_flag(value: Option<&str>) -> Option<bool> {
    match normalize_optional_string(value)?.to_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// Parses `500ms`, `30s`, `5m`, `1h`; a bare number is milliseconds.
pub fn parse_duration_ms(input: &str, label: &str) -> Result<u64, CliError> {
    let value = js_trim(input);
    if value.is_empty() {
        return Err(CliError::usage(
            format!("Missing {label}."),
            format!("Provide {label} with a duration like 30s, 5m, or 1h."),
        ));
    }
    let invalid = || {
        CliError::usage(
            format!("Invalid {label} value \"{value}\"."),
            "Use duration values like 500ms, 30s, 5m, or 1h.",
        )
    };
    let end = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let (digits, unit) = value.split_at(end);
    if digits.is_empty() {
        return Err(invalid());
    }
    let mult: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        _ => return Err(invalid()),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mult))
        .ok_or_else(invalid)
}

/// Parses an http(s) URL after JS-trimming, or `ConfigInvalid`.
pub fn parse_http_url(raw_url: &str) -> Result<url::Url, CliError> {
    let parsed = url::Url::parse(js_trim(raw_url)).map_err(|_| {
        CliError::new(
            ErrorCode::ConfigInvalid,
            "Invalid JENKINS_URL.",
            "Use a full URL like https://jenkins.example.com.",
        )
    })?;
    if matches!(parsed.scheme(), "http" | "https") {
        Ok(parsed)
    } else {
        Err(CliError::new(
            ErrorCode::ConfigInvalid,
            "Invalid JENKINS_URL protocol.",
            "Use http:// or https:// for JENKINS_URL.",
        ))
    }
}

/// Normalizes and validates a Jenkins controller URL (WHATWG, no trailing slashes).
pub fn normalize_url(raw_url: &str) -> Result<String, CliError> {
    Ok(parse_http_url(raw_url)?
        .as_str()
        .trim_end_matches('/')
        .to_string())
}

pub fn lock_mutex<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    fs::create_dir_all(dir)
}

pub(crate) fn set_private_file_mode(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Writes `bytes` via a temp file in `dir` and renames it to `path`.
pub(crate) fn write_atomic(
    dir: &Path,
    path: &Path,
    prefix: &str,
    bytes: &[u8],
    private: bool,
) -> io::Result<()> {
    if private {
        create_private_dir(dir)?;
    } else {
        fs::create_dir_all(dir)?;
    }
    let mut temp = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(".tmp")
        .tempfile_in(dir)?;
    temp.write_all(bytes)?;
    if private {
        set_private_file_mode(temp.path())?;
    }
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

const SYNC_LOCK_DELAYS_MS: [u64; 12] = [20, 28, 36, 44, 52, 60, 68, 76, 84, 92, 100, 100];
const ASYNC_LOCK_DELAYS_MS: [u64; 12] = [20, 40, 80, 100, 100, 100, 100, 100, 100, 100, 100, 100];

fn open_lock_file(path: &Path, private: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    if private {
        set_private_file_mode(path)?;
    }
    Ok(file)
}

pub(crate) fn lock_flock(path: &Path, private: bool, busy_msg: &'static str) -> io::Result<File> {
    let file = open_lock_file(path, private)?;
    for delay in SYNC_LOCK_DELAYS_MS {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(delay)),
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
    file.try_lock()
        .map(|()| file)
        .map_err(|e| map_lock_err(e, busy_msg))
}

pub(crate) async fn lock_flock_async(
    path: &Path,
    private: bool,
    busy_msg: &'static str,
) -> io::Result<File> {
    let file = open_lock_file(path, private)?;
    for delay in ASYNC_LOCK_DELAYS_MS {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
    file.try_lock()
        .map(|()| file)
        .map_err(|e| map_lock_err(e, busy_msg))
}

fn map_lock_err(err: TryLockError, busy_msg: &'static str) -> io::Error {
    match err {
        TryLockError::WouldBlock => io::Error::new(io::ErrorKind::WouldBlock, busy_msg),
        TryLockError::Error(e) => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boolean_flags_are_tri_state() {
        assert_eq!(parse_boolean_flag(Some(" TRUE ")), Some(true));
        assert_eq!(parse_boolean_flag(Some("1")), Some(true));
        assert_eq!(parse_boolean_flag(Some("false")), Some(false));
        assert_eq!(parse_boolean_flag(Some("0")), Some(false));
        assert_eq!(parse_boolean_flag(Some("yes")), None);
        assert_eq!(parse_boolean_flag(Some("")), None);
        assert_eq!(parse_boolean_flag(None), None);
    }

    #[test]
    fn durations_parse_like_ts() {
        assert_eq!(parse_duration_ms("500", "--timeout"), Ok(500));
        assert_eq!(parse_duration_ms("500ms", "--timeout"), Ok(500));
        assert_eq!(parse_duration_ms(" 30S ", "--timeout"), Ok(30_000));
        assert_eq!(parse_duration_ms("2m", "--timeout"), Ok(120_000));
        assert_eq!(parse_duration_ms("1h", "--timeout"), Ok(3_600_000));
        let invalid = parse_duration_ms("1.5s", "--timeout").unwrap_err();
        assert_eq!(invalid.message, "Invalid --timeout value \"1.5s\".");
        assert_eq!(invalid.code, ErrorCode::InvalidUsage);
        assert_eq!(
            parse_duration_ms("  ", "JENKINS_TIMEOUT_MS")
                .unwrap_err()
                .message,
            "Missing JENKINS_TIMEOUT_MS."
        );
    }

    #[test]
    fn urls_normalize_like_whatwg() {
        assert_eq!(
            normalize_url(" https://JENKINS.Example.COM:443/path// ").unwrap(),
            "https://jenkins.example.com/path"
        );
        assert_eq!(
            normalize_url("http://localhost:8080").unwrap(),
            "http://localhost:8080"
        );
        assert_eq!(
            normalize_url("ftp://x").unwrap_err().message,
            "Invalid JENKINS_URL protocol."
        );
        assert_eq!(
            normalize_url("not a url").unwrap_err().message,
            "Invalid JENKINS_URL."
        );
    }
}
