//! `update-state.json` in the config dir: when updates were last checked, the
//! chosen channel and the cached version policy. Same file name and format as
//! 1.x (2-space JSON plus newline, mode 0600), so 1.x and 2.x builds share it.

use std::fs::{self, File};
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use super::version::Channel;
use crate::error::{CliError, ErrorCode};
use crate::util::{create_private_dir, lock_flock, write_atomic};

const STATE_FILE_NAME: &str = "update-state.json";
/// Not `.lock`: 1.x's proper-lockfile leaves a `.lock` directory behind.
const LOCK_FILE_NAME: &str = "update-state.json.flock";

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_channel: Option<Channel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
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

pub fn is_due(last: Option<&str>, now: DateTime<Utc>, interval: TimeDelta) -> bool {
    last.and_then(|t| DateTime::parse_from_rfc3339(t.trim()).ok())
        .is_none_or(|at| now.signed_duration_since(at) >= interval)
}

fn state_file(config_dir: &Path) -> PathBuf {
    config_dir.join(STATE_FILE_NAME)
}

pub fn read_update_state(config_dir: &Path) -> UpdateState {
    fs::read_to_string(state_file(config_dir))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn update_update_state(
    config_dir: &Path,
    change: impl FnOnce(&mut UpdateState),
) -> Result<(), CliError> {
    let failed = |error: std::io::Error| {
        CliError::new(
            ErrorCode::UpdateFailed,
            format!("Unable to save {STATE_FILE_NAME}: {error}"),
            (),
        )
    };
    create_private_dir(config_dir).map_err(failed)?;
    let _lock = lock_exclusive(&config_dir.join(LOCK_FILE_NAME)).map_err(failed)?;
    let mut state = read_update_state(config_dir);
    change(&mut state);
    let mut text = serde_json::to_string_pretty(&state).unwrap_or_default();
    text.push('\n');
    write_atomic(
        config_dir,
        &state_file(config_dir),
        &format!("{STATE_FILE_NAME}."),
        text.as_bytes(),
        true,
    )
    .map_err(failed)
}

fn lock_exclusive(path: &Path) -> std::io::Result<File> {
    lock_flock(path, true, "another jenkins-cli process holds the lock")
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

    /// The 1.x file shape: camelCase keys, absent fields omitted, 2-space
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
