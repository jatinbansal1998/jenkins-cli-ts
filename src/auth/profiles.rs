//! Profile management behind the `auth` group: list, use, rename and
//! delete.
//!
//! Changes that touch both the config file and the keychain use
//! compensation, so a caller never sees success after a partial change:
//! 1. read and keep the affected keychain tokens in memory;
//! 2. delete those keychain entries and check they are gone;
//! 3. write the new config atomically;
//! 4. if that write fails, put the deleted entries back and say whether
//!    that worked.
//!
//! Messages never include tokens or keychain backend details.

use serde::Serialize;

use super::keychain::{Keychain, account_for};
#[cfg(test)]
use crate::config::file::ProfileConfig;
use crate::config::file::{
    JenkinsConfig, TokenStorage, migrate_legacy_config_if_needed, normalize_profile_name,
    read_config, write_config,
};
use crate::config::paths::Paths;
use crate::config::resolve::missing_profile_error;
use crate::error::{CliError, ErrorCode};

const UNLOCK_HINT: &str = "Ensure your login keychain / keyring is unlocked and try again.";

/// The config file and the keychain the operations change.
pub struct ProfileStore {
    pub paths: Paths,
    pub keychain: Keychain,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSummary {
    pub name: String,
    pub jenkins_url: String,
    pub jenkins_user: String,
    /// `keychain` or `plaintext`.
    pub token_storage: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileList {
    pub profiles: Vec<ProfileSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
}

#[derive(Debug)]
pub struct DeleteResult {
    pub deleted: Vec<String>,
    pub next_default: Option<String>,
}

#[derive(Debug)]
pub struct RenameResult {
    pub from: String,
    pub to: String,
    pub is_default: bool,
    pub changed: bool,
}

pub fn unknown_profile_error(profile_name: &str, available: &[String]) -> CliError {
    missing_profile_error(profile_name, available, false)
}

fn profile_name_required() -> CliError {
    CliError::usage("Profile name is required.", ())
}

fn secure_store_access_error() -> CliError {
    CliError::new(
        ErrorCode::SecureStoreError,
        "Unable to access the OS secure store; no changes were made.",
        UNLOCK_HINT,
    )
}

fn require_profile(config: &JenkinsConfig, raw: &str) -> Result<String, CliError> {
    let name = normalize_profile_name(raw);
    if name.is_empty() {
        return Err(profile_name_required());
    }
    if !config.profiles.contains_key(&name) {
        let available: Vec<String> = config.profiles.keys().cloned().collect();
        return Err(unknown_profile_error(&name, &available));
    }
    Ok(name)
}

impl ProfileStore {
    fn read(&self) -> Result<Option<JenkinsConfig>, CliError> {
        let file = self.paths.config_file();
        let loaded = read_config(&file)?;
        Ok(
            migrate_legacy_config_if_needed(loaded, &self.paths.config_dir, &file)
                .map(|loaded| loaded.config),
        )
    }

    fn write(&self, config: &JenkinsConfig) -> Result<(), CliError> {
        write_config(config, &self.paths.config_dir, &self.paths.config_file())
    }

    /// A failed write reported without the file system detail.
    fn write_or_fail(&self, config: &JenkinsConfig) -> Result<(), CliError> {
        self.write(config).map_err(|_| {
            CliError::new(
                ErrorCode::ConfigWriteFailed,
                "Failed to update the config file.",
                "Check the config file permissions and try again.",
            )
        })
    }

    pub fn list(&self) -> Result<ProfileList, CliError> {
        let config = self.read()?.unwrap_or_else(JenkinsConfig::empty);
        let default_profile = config.default_profile_name();
        Ok(ProfileList {
            profiles: config
                .profiles
                .iter()
                .map(|(name, p)| ProfileSummary {
                    name: name.clone(),
                    jenkins_url: p.jenkins_url.clone(),
                    jenkins_user: p.jenkins_user.clone(),
                    token_storage: if p.token_storage == Some(TokenStorage::Keychain) {
                        "keychain"
                    } else {
                        "plaintext"
                    }
                    .to_string(),
                    is_default: Some(name) == default_profile.as_ref(),
                })
                .collect(),
            default_profile,
        })
    }

    /// Makes `name` the default; `Ok(false)` when it already was.
    pub fn select(&self, name: &str) -> Result<(String, bool), CliError> {
        let profile_name = normalize_profile_name(name);
        if profile_name.is_empty() {
            return Err(profile_name_required());
        }
        let mut config = self.read()?.unwrap_or_else(JenkinsConfig::empty);
        if config.profiles.is_empty() {
            return Err(CliError::new(
                ErrorCode::ProfileNotFound,
                "No profiles are configured.",
                "Run `jenkins-cli auth login --profile <name>` to add one.",
            ));
        }
        let profile_name = require_profile(&config, &profile_name)?;
        if config.default_profile_name().as_ref() == Some(&profile_name) {
            return Ok((profile_name, false));
        }
        config.default_profile = Some(profile_name.clone());
        self.write_or_fail(&config)?;
        Ok((profile_name, true))
    }

    /// Changes only the read-only flag; `Ok(false)` when it already matched.
    pub fn set_protection(&self, name: &str, protected: bool) -> Result<bool, CliError> {
        let mut config = self.read()?.unwrap_or_else(JenkinsConfig::empty);
        let profile_name = require_profile(&config, name)?;
        let profile = config.profiles.get_mut(&profile_name).unwrap();
        if profile.protected == protected {
            return Ok(false);
        }
        profile.protected = protected;
        self.write_or_fail(&config)?;
        Ok(true)
    }

    /// Deletes the named profiles and their keychain entries. A missing
    /// keychain token counts as already absent; any other keychain failure
    /// stops before the config changes.
    pub fn delete_strict(&self, names: &[String]) -> Result<DeleteResult, CliError> {
        let config = self.read()?.unwrap_or_else(JenkinsConfig::empty);
        let targets: Vec<String> = names
            .iter()
            .map(|n| require_profile(&config, n))
            .collect::<Result<_, _>>()?;
        self.perform_delete(&config, &targets)
    }

    /// Deletes every profile. No profiles is a successful no-op.
    pub fn delete_all(&self) -> Result<DeleteResult, CliError> {
        let Some(config) = self.read()? else {
            return Ok(DeleteResult {
                deleted: vec![],
                next_default: None,
            });
        };
        let names: Vec<String> = config.profiles.keys().cloned().collect();
        if names.is_empty() {
            return Ok(DeleteResult {
                deleted: vec![],
                next_default: None,
            });
        }
        self.perform_delete(&config, &names)
    }

    fn perform_delete(
        &self,
        config: &JenkinsConfig,
        names: &[String],
    ) -> Result<DeleteResult, CliError> {
        // 1. Keep the keychain tokens so a failed config write can restore them.
        let mut retained = Vec::new();
        for name in names {
            let Some(profile) = config
                .profiles
                .get(name)
                .filter(|p| p.token_storage == Some(TokenStorage::Keychain))
            else {
                continue;
            };
            let account = account_for(name, &profile.jenkins_url)?;
            match self.keychain.get_token(&account) {
                Ok(Some(token)) => retained.push((name.clone(), account, token)),
                Ok(None) => {}
                Err(_) => return Err(secure_store_access_error()),
            }
        }

        // 2. Delete the entries and check they are gone.
        let mut deleted_entries = Vec::new();
        for entry in &retained {
            if !self.keychain.delete_verified(&entry.1) {
                let mut hints = self.restore_hints(&deleted_entries);
                hints.push(UNLOCK_HINT.to_string());
                return Err(CliError::new(
                    ErrorCode::SecureStoreError,
                    format!(
                        "Unable to delete the secure-store token for profile \"{}\"; the config was not changed.",
                        entry.0
                    ),
                    hints,
                ));
            }
            deleted_entries.push(entry);
        }

        // 3. Write the config without them.
        let mut next = config.clone();
        next.profiles.retain(|name, _| !names.contains(name));
        if next
            .default_profile
            .as_ref()
            .is_some_and(|d| names.contains(d))
        {
            next.default_profile = None;
        }
        let next_default = next.default_profile_name();
        next.default_profile = next_default.clone();
        if self.write(&next).is_err() {
            // 4. Put the deleted entries back.
            let mut hints = self.restore_hints(&deleted_entries);
            hints.push("Check the config file permissions and try again.".to_string());
            return Err(CliError::new(
                ErrorCode::ConfigWriteFailed,
                "Failed to update the config file; no profiles were removed.",
                hints,
            ));
        }
        Ok(DeleteResult {
            deleted: names.to_vec(),
            next_default,
        })
    }

    fn restore_hints(&self, entries: &[&(String, String, String)]) -> Vec<String> {
        let failed: Vec<String> = entries
            .iter()
            .filter(|(_, account, token)| self.keychain.set_token(account, token).is_err())
            .map(|(name, _, _)| format!("\"{name}\""))
            .collect();
        if failed.is_empty() {
            vec![]
        } else {
            vec![format!(
                "Rollback also failed: secure-store tokens for {} could not be restored. Run `jenkins-cli auth login` for them.",
                failed.join(", ")
            )]
        }
    }

    /// Renames a profile, moving a keychain token to the account derived from
    /// the new name. Renaming to the same normalized name is a no-op.
    pub fn rename(&self, old_raw: &str, new_raw: &str) -> Result<RenameResult, CliError> {
        let old_name = normalize_profile_name(old_raw);
        let new_name = normalize_profile_name(new_raw);
        if old_name.is_empty() || new_name.is_empty() {
            return Err(CliError::usage(
                "Profile names are required.",
                "Run `jenkins-cli auth rename <old> <new>`.",
            ));
        }
        let config = self.read()?.unwrap_or_else(JenkinsConfig::empty);
        let old_name = require_profile(&config, &old_name)?;
        let source = config.profiles[&old_name].clone();
        let is_default = config.default_profile_name().as_ref() == Some(&old_name);
        if old_name == new_name {
            return Ok(RenameResult {
                from: old_name,
                to: new_name,
                is_default,
                changed: false,
            });
        }
        if config.profiles.contains_key(&new_name) {
            return Err(CliError::usage(
                format!("Profile \"{new_name}\" already exists."),
                "Choose a different name or delete the existing profile first.",
            ));
        }

        // Rebuilt in order so the renamed profile keeps its position.
        let mut payload = config.clone();
        payload.profiles = config
            .profiles
            .iter()
            .map(|(k, v)| {
                (
                    if *k == old_name {
                        new_name.clone()
                    } else {
                        k.clone()
                    },
                    v.clone(),
                )
            })
            .collect();
        if payload.default_profile.as_ref() == Some(&old_name) {
            payload.default_profile = Some(new_name.clone());
        }
        let result = RenameResult {
            from: old_name.clone(),
            to: new_name.clone(),
            is_default,
            changed: true,
        };

        if source.token_storage != Some(TokenStorage::Keychain) {
            self.write_or_fail(&payload)?;
            return Ok(result);
        }

        let old_account = account_for(&old_name, &source.jenkins_url)?;
        let new_account = account_for(&new_name, &source.jenkins_url)?;
        let Some(token) = self
            .keychain
            .get_token(&old_account)
            .map_err(|_| secure_store_access_error())?
        else {
            self.write_or_fail(&payload)?;
            return Ok(result);
        };

        // Write and check the new entry before touching anything else.
        if !matches!(self.keychain.set_verified(&new_account, &token), Ok(true)) {
            self.keychain.delete_token(&new_account);
            return Err(CliError::new(
                ErrorCode::SecureStoreError,
                "Unable to write the renamed token to the OS secure store; no changes were made.",
                UNLOCK_HINT,
            ));
        }

        if self.write(&payload).is_err() {
            let mut hints = Vec::new();
            if !self.keychain.delete_verified(&new_account) {
                hints.push(format!(
                    "Rollback also failed: an extra secure-store entry for \"{new_name}\" may remain."
                ));
                hints.push(
                    "Check the config file permissions and your keychain, then try again."
                        .to_string(),
                );
            } else {
                hints.push("Check the config file permissions and try again.".to_string());
            }
            return Err(CliError::new(
                ErrorCode::ConfigWriteFailed,
                "Failed to update the config file; the rename was not applied.",
                hints,
            ));
        }

        if !self.keychain.delete_verified(&old_account) {
            let mut hints = Vec::new();
            if self.write(&config).is_err() {
                hints.push(format!(
                    "Rollback also failed: the config now uses \"{new_name}\" while a stale secure-store entry for \"{old_name}\" remains."
                ));
            }
            if !self.keychain.delete_verified(&new_account) {
                hints.push(format!(
                    "Rollback also failed: a duplicate secure-store entry for \"{new_name}\" remains."
                ));
            }
            hints.push(UNLOCK_HINT.to_string());
            return Err(CliError::new(
                ErrorCode::SecureStoreError,
                "Failed to remove the old secure-store entry; the rename was rolled back.",
                hints,
            ));
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::env::{EnvSnapshot, Platform};

    fn profile(url: &str) -> ProfileConfig {
        ProfileConfig {
            jenkins_url: url.to_string(),
            jenkins_user: "alice".to_string(),
            jenkins_api_token: crate::secret::Secret::from("plain"),
            branch_param: None,
            use_crumb: None,
            folder_depth: None,
            timeout_ms: None,
            retries: None,
            token_storage: None,
            secure_storage_opt_out: false,
            protected: false,
        }
    }

    fn store_with(
        profiles: &[(&str, &str)],
        default: Option<&str>,
    ) -> (tempfile::TempDir, ProfileStore) {
        let dir = tempfile::tempdir().unwrap();
        let env = EnvSnapshot {
            jenkins_cli_config_dir: Some(dir.path().display().to_string()),
            ..EnvSnapshot::default()
        };
        let store = ProfileStore {
            paths: Paths::resolve(&env, Platform::current()),
            keychain: Keychain::disabled(),
        };
        let mut config = JenkinsConfig::empty();
        for (name, url) in profiles {
            config.profiles.insert(name.to_string(), profile(url));
        }
        config.default_profile = default.map(str::to_string);
        store.write(&config).unwrap();
        (dir, store)
    }

    #[test]
    fn deleting_the_default_promotes_the_next_profile() {
        let (_dir, store) = store_with(
            &[("a", "https://a.example"), ("b", "https://b.example")],
            Some("a"),
        );
        let result = store.delete_strict(&["a".to_string()]).unwrap();
        assert_eq!(result.next_default.as_deref(), Some("b"));
        let list = store.list().unwrap();
        assert_eq!(list.profiles.len(), 1);
        assert!(list.profiles[0].is_default);
    }

    #[test]
    fn rename_keeps_position_and_default() {
        let (_dir, store) = store_with(
            &[("a", "https://a.example"), ("b", "https://b.example")],
            Some("b"),
        );
        let result = store.rename(" b ", "c").unwrap();
        assert!(result.changed && result.is_default);
        let list = store.list().unwrap();
        let names: Vec<&str> = list.profiles.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["a", "c"]);
        assert_eq!(list.default_profile.as_deref(), Some("c"));
        let clash = store.rename("a", "c").unwrap_err();
        assert_eq!(clash.message, "Profile \"c\" already exists.");
    }

    #[test]
    fn selecting_an_unknown_profile_lists_the_known_ones() {
        let (_dir, store) = store_with(&[("a", "https://a.example")], None);
        let error = store.select("zzz").unwrap_err();
        assert_eq!(error.hints, ["Available profiles: a."]);
        assert_eq!(store.select("a").unwrap(), ("a".to_string(), false));
    }
}
