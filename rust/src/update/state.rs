//! `update-state.json` in the config dir: when updates were last checked, the
//! chosen channel and the cached version policy. Ported from `readUpdateState`
//! and `patchUpdateState` in `src/update.ts`; same file name and format
//! (2-space JSON plus newline, mode 0600), so TS and Rust builds share it.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use super::version::Channel;
use crate::config::file::{create_private_dir, set_private_file_mode};
use crate::error::{CliError, ErrorCode};

const STATE_FILE_NAME: &str = "update-state.json";
/// Not `.lock`: TS's proper-lockfile leaves a `.lock` directory behind, which
/// would block a lock file of that name.
const LOCK_FILE_NAME: &str = "update-state.json.flock";
/// proper-lockfile's budget in TS: 12 retries, 20–100 ms apart (about 1 s).
const LOCK_RETRIES: u64 = 12;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_channel: Option<Channel>,
    /// ISO 8601; the background update check runs at most hourly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
    /// The tag a Homebrew or Windows user was last told about, so the hint
    /// shows once per release.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_notified_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_allowed_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_allowed_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_allowed_fetched_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_allowed_source_url: Option<String>,
}

impl UpdateState {
    pub fn channel(&self) -> Channel {
        self.update_channel.unwrap_or(Channel::Stable)
    }
}

/// True when `last` (ISO 8601) is missing, unreadable or at least
/// `interval` old: the hourly gate for the update check and the policy fetch.
pub fn is_due(last: Option<&str>, now: DateTime<Utc>, interval: TimeDelta) -> bool {
    match last.and_then(|text| DateTime::parse_from_rfc3339(text.trim()).ok()) {
        Some(at) => now.signed_duration_since(at) >= interval,
        None => true,
    }
}

fn state_file(config_dir: &Path) -> PathBuf {
    config_dir.join(STATE_FILE_NAME)
}

/// The saved state, or the empty state when the file is missing or invalid:
/// update bookkeeping must never stop a command.
pub fn read_update_state(config_dir: &Path) -> UpdateState {
    fs::read_to_string(state_file(config_dir))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Re-reads the state under an exclusive lock, applies `change` and writes it
/// back atomically. The lock keeps a foreground command and a background
/// worker from dropping each other's fields.
pub fn update_update_state(
    config_dir: &Path,
    change: impl FnOnce(&mut UpdateState),
) -> Result<(), CliError> {
    let failed = |error: std::io::Error| {
        CliError::new(
            ErrorCode::UpdateFailed,
            format!("Unable to save {STATE_FILE_NAME}: {error}"),
            vec![],
        )
    };
    create_private_dir(config_dir).map_err(failed)?;
    // The OS releases the lock when this handle closes, at the end of this
    // function or when the process dies, so there is no stale lock to clean.
    let lock = lock_exclusive(&config_dir.join(LOCK_FILE_NAME)).map_err(failed)?;

    let mut state = read_update_state(config_dir);
    change(&mut state);
    let mut text = serde_json::to_string_pretty(&state).unwrap_or_default();
    text.push('\n');

    let mut temp = tempfile::Builder::new()
        .prefix(&format!("{STATE_FILE_NAME}."))
        .suffix(".tmp")
        .tempfile_in(config_dir)
        .map_err(failed)?;
    temp.write_all(text.as_bytes()).map_err(failed)?;
    set_private_file_mode(temp.path()).map_err(failed)?;
    temp.persist(state_file(config_dir))
        .map_err(|error| failed(error.error))?;
    drop(lock);
    Ok(())
}

fn lock_exclusive(path: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    set_private_file_mode(path)?;
    for attempt in 0..=LOCK_RETRIES {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if attempt < LOCK_RETRIES => {
                std::thread::sleep(Duration::from_millis((20 + attempt * 8).min(100)));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "another jenkins-cli process holds the lock",
                ));
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    unreachable!("the last attempt returns")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_after_an_hour_or_when_unknown() {
        let now = DateTime::parse_from_rfc3339("2026-12-10T10:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let hour = TimeDelta::hours(1);
        assert!(is_due(None, now, hour));
        assert!(is_due(Some("garbage"), now, hour));
        assert!(is_due(Some("2026-12-10T09:00:00.000Z"), now, hour));
        assert!(!is_due(Some("2026-12-10T09:00:00.001Z"), now, hour));
        assert!(!is_due(Some("2026-12-10T11:00:00.000Z"), now, hour));
    }

    #[test]
    fn missing_or_invalid_file_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_update_state(dir.path()), UpdateState::default());
        fs::write(dir.path().join(STATE_FILE_NAME), "[1]").unwrap();
        assert_eq!(read_update_state(dir.path()), UpdateState::default());
    }

    /// The TS file shape: camelCase keys, absent fields omitted, 2-space
    /// indent, trailing newline, and existing fields kept.
    #[test]
    fn update_keeps_other_fields_and_writes_ts_format() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(STATE_FILE_NAME),
            r#"{"updateChannel":"prerelease","minAllowedVersion":"v1.1.0"}"#,
        )
        .unwrap();
        update_update_state(dir.path(), |state| {
            state.last_checked_at = Some("2026-12-10T08:00:00.000Z".to_string());
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join(STATE_FILE_NAME)).unwrap(),
            "{\n  \"updateChannel\": \"prerelease\",\n  \"lastCheckedAt\": \"2026-12-10T08:00:00.000Z\",\n  \"minAllowedVersion\": \"v1.1.0\"\n}\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join(STATE_FILE_NAME))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_held_lock_makes_the_write_fail_instead_of_racing() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock_exclusive(&dir.path().join(LOCK_FILE_NAME)).unwrap();
        let error = update_update_state(dir.path(), |_| {}).unwrap_err();
        assert_eq!(error.code, ErrorCode::UpdateFailed);
        assert!(!dir.path().join(STATE_FILE_NAME).exists());
        drop(held);
        update_update_state(dir.path(), |_| {}).unwrap();
        assert!(dir.path().join(STATE_FILE_NAME).exists());
    }
}
