//! Profile management behind the `auth` group: list, use, rename and
//! delete. Ported from `src/profile-operations.ts`.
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

use indexmap::IndexMap;
use serde::Serialize;

use super::keychain::{Keychain, account_for};
use crate::config::file::{
    JenkinsConfig, ProfileConfig, TokenStorage, migrate_legacy_config_if_needed,
    normalize_profile_name, read_config, write_config,
};
use crate::config::paths::Paths;
use crate::error::{CliError, ErrorCode};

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
    let hints = if available.is_empty() {
        vec![
            "No profiles are configured yet. Run `jenkins-cli auth login --profile <name>`."
                .to_string(),
        ]
    } else {
        vec![format!("Available profiles: {}.", available.join(", "))]
    };
    CliError::new(
        ErrorCode::ProfileNotFound,
        format!("Profile \"{profile_name}\" was not found."),
        hints,
    )
}

fn profile_name_required() -> CliError {
    CliError::new(ErrorCode::InvalidUsage, "Profile name is required.", vec![])
}

fn secure_store_access_error() -> CliError {
    CliError::new(
        ErrorCode::SecureStoreError,
        "Unable to access the OS secure store; no changes were made.",
        vec!["Ensure your login keychain / keyring is unlocked and try again.".to_string()],
    )
}

/// The configured default when it names a profile, else the first one.
fn resolve_default(
    profiles: &IndexMap<String, ProfileConfig>,
    requested: Option<&String>,
) -> Option<String> {
    match requested {
        Some(name) if profiles.contains_key(name) => Some(name.clone()),
        _ => profiles.keys().next().cloned(),
    }
}

fn config_payload(
    config: &JenkinsConfig,
    profiles: IndexMap<String, ProfileConfig>,
    default_profile: Option<String>,
) -> JenkinsConfig {
    JenkinsConfig {
        profiles,
        default_profile,
        ..config.clone()
    }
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
                vec!["Check the config file permissions and try again.".to_string()],
            )
        })
    }

    fn account(&self, name: &str, profile: &ProfileConfig) -> Result<String, CliError> {
        account_for(name, &profile.jenkins_url)
    }

    /// Deletes an entry and checks it is gone: `delete_token` is best effort,
    /// so the read is what turns a silent failure into an error.
    fn strict_delete(&self, account: &str) -> Result<(), ()> {
        self.keychain.delete_token(account);
        match self.keychain.get_token(account) {
            Ok(None) => Ok(()),
            _ => Err(()),
        }
    }

    pub fn list(&self) -> Result<ProfileList, CliError> {
        let config = self.read()?;
        let profiles = config
            .as_ref()
            .map(|config| config.profiles.clone())
            .unwrap_or_default();
        let default_profile = resolve_default(
            &profiles,
            config
                .as_ref()
                .and_then(|config| config.default_profile.as_ref()),
        );
        Ok(ProfileList {
            profiles: profiles
                .iter()
                .map(|(name, profile)| ProfileSummary {
                    name: name.clone(),
                    jenkins_url: profile.jenkins_url.clone(),
                    jenkins_user: profile.jenkins_user.clone(),
                    token_storage: if profile.token_storage == Some(TokenStorage::Keychain) {
                        "keychain".to_string()
                    } else {
                        "plaintext".to_string()
                    },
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
        let config = self.read()?.unwrap_or_else(JenkinsConfig::empty);
        let names: Vec<String> = config.profiles.keys().cloned().collect();
        if names.is_empty() {
            return Err(CliError::new(
                ErrorCode::ProfileNotFound,
                "No profiles are configured.",
                vec!["Run `jenkins-cli auth login --profile <name>` to add one.".to_string()],
            ));
        }
        if !config.profiles.contains_key(&profile_name) {
            return Err(unknown_profile_error(&profile_name, &names));
        }
        let active = resolve_default(&config.profiles, config.default_profile.as_ref());
        if active.as_ref() == Some(&profile_name) {
            return Ok((profile_name, false));
        }
        self.write_or_fail(&config_payload(
            &config,
            config.profiles.clone(),
            Some(profile_name.clone()),
        ))?;
        Ok((profile_name, true))
    }

    /// Changes only the read-only flag; `Ok(false)` when it already matched.
    pub fn set_protection(&self, name: &str, protected: bool) -> Result<bool, CliError> {
        let profile_name = normalize_profile_name(name);
        if profile_name.is_empty() {
            return Err(profile_name_required());
        }
        let config = self.read()?.unwrap_or_else(JenkinsConfig::empty);
        let Some(profile) = config.profiles.get(&profile_name) else {
            let available: Vec<String> = config.profiles.keys().cloned().collect();
            return Err(unknown_profile_error(&profile_name, &available));
        };
        if profile.protected == protected {
            return Ok(false);
        }
        let mut profiles = config.profiles.clone();
        profiles.insert(
            profile_name,
            ProfileConfig {
                protected,
                ..profile.clone()
            },
        );
        self.write_or_fail(&config_payload(
            &config,
            profiles,
            config.default_profile.clone(),
        ))?;
        Ok(true)
    }

    /// Deletes the named profiles and their keychain entries. A missing
    /// keychain token counts as already absent; any other keychain failure
    /// stops before the config changes.
    pub fn delete_strict(&self, names: &[String]) -> Result<DeleteResult, CliError> {
        let config = self.read()?.unwrap_or_else(JenkinsConfig::empty);
        let available: Vec<String> = config.profiles.keys().cloned().collect();
        let targets: Vec<String> = names
            .iter()
            .map(|name| normalize_profile_name(name))
            .collect();
        for target in &targets {
            if target.is_empty() {
                return Err(profile_name_required());
            }
            if !config.profiles.contains_key(target) {
                return Err(unknown_profile_error(target, &available));
            }
        }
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
        let mut retained: Vec<RetainedEntry> = Vec::new();
        for name in names {
            let Some(profile) = config.profiles.get(name) else {
                continue;
            };
            if profile.token_storage != Some(TokenStorage::Keychain) {
                continue;
            }
            let account = self.account(name, profile)?;
            match self.keychain.get_token(&account) {
                Ok(Some(token)) => retained.push(RetainedEntry {
                    profile_name: name.clone(),
                    account,
                    token,
                }),
                Ok(None) => {}
                Err(_) => return Err(secure_store_access_error()),
            }
        }

        // 2. Delete the entries and check they are gone.
        let mut deleted_entries: Vec<RetainedEntry> = Vec::new();
        for entry in &retained {
            if self.strict_delete(&entry.account).is_err() {
                let failures = self.restore(&deleted_entries);
                let mut hints = describe_restore_failures(&failures);
                hints.push(
                    "Ensure your login keychain / keyring is unlocked and try again.".to_string(),
                );
                return Err(CliError::new(
                    ErrorCode::SecureStoreError,
                    format!(
                        "Unable to delete the secure-store token for profile \"{}\"; the config was not changed.",
                        entry.profile_name
                    ),
                    hints,
                ));
            }
            deleted_entries.push(entry.clone());
        }

        // 3. Write the config without them.
        let remaining: IndexMap<String, ProfileConfig> = config
            .profiles
            .iter()
            .filter(|(name, _)| !names.contains(name))
            .map(|(name, profile)| (name.clone(), profile.clone()))
            .collect();
        let kept_default = config
            .default_profile
            .as_ref()
            .filter(|name| !names.contains(name));
        let next_default = resolve_default(&remaining, kept_default);
        if self
            .write(&config_payload(config, remaining, next_default.clone()))
            .is_err()
        {
            // 4. Put the deleted entries back.
            let failures = self.restore(&deleted_entries);
            let mut hints = describe_restore_failures(&failures);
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

    fn restore(&self, entries: &[RetainedEntry]) -> Vec<String> {
        entries
            .iter()
            .filter(|entry| {
                self.keychain
                    .set_token(&entry.account, &entry.token)
                    .is_err()
            })
            .map(|entry| entry.profile_name.clone())
            .collect()
    }

    /// Renames a profile, moving a keychain token to the account derived from
    /// the new name. Renaming to the same normalized name is a no-op.
    pub fn rename(&self, old_raw: &str, new_raw: &str) -> Result<RenameResult, CliError> {
        let old_name = normalize_profile_name(old_raw);
        let new_name = normalize_profile_name(new_raw);
        if old_name.is_empty() || new_name.is_empty() {
            return Err(CliError::new(
                ErrorCode::InvalidUsage,
                "Profile names are required.",
                vec!["Run `jenkins-cli auth rename <old> <new>`.".to_string()],
            ));
        }
        let config = self.read()?.unwrap_or_else(JenkinsConfig::empty);
        let Some(source) = config.profiles.get(&old_name).cloned() else {
            let available: Vec<String> = config.profiles.keys().cloned().collect();
            return Err(unknown_profile_error(&old_name, &available));
        };
        let is_default = resolve_default(&config.profiles, config.default_profile.as_ref())
            .as_ref()
            == Some(&old_name);
        if old_name == new_name {
            return Ok(RenameResult {
                from: old_name,
                to: new_name,
                is_default,
                changed: false,
            });
        }
        if config.profiles.contains_key(&new_name) {
            return Err(CliError::new(
                ErrorCode::InvalidUsage,
                format!("Profile \"{new_name}\" already exists."),
                vec!["Choose a different name or delete the existing profile first.".to_string()],
            ));
        }

        // Rebuilt in order so the renamed profile keeps its position.
        let renamed: IndexMap<String, ProfileConfig> = config
            .profiles
            .iter()
            .map(|(name, profile)| {
                let key = if *name == old_name {
                    new_name.clone()
                } else {
                    name.clone()
                };
                (key, profile.clone())
            })
            .collect();
        let next_default = if config.default_profile.as_ref() == Some(&old_name) {
            Some(new_name.clone())
        } else {
            config.default_profile.clone()
        };
        let payload = config_payload(&config, renamed, next_default);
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

        let old_account = self.account(&old_name, &source)?;
        let new_account = self.account(&new_name, &source)?;
        let token = match self.keychain.get_token(&old_account) {
            Ok(token) => token,
            Err(_) => return Err(secure_store_access_error()),
        };
        let Some(token) = token else {
            // The token is already missing; rename and keep it missing.
            self.write_or_fail(&payload)?;
            return Ok(result);
        };

        // Write and check the new entry before touching anything else.
        let copied = self
            .keychain
            .set_token(&new_account, &token)
            .and_then(|()| self.keychain.get_token(&new_account));
        if !matches!(copied, Ok(Some(ref stored)) if *stored == token) {
            self.keychain.delete_token(&new_account);
            return Err(CliError::new(
                ErrorCode::SecureStoreError,
                "Unable to write the renamed token to the OS secure store; no changes were made.",
                vec!["Ensure your login keychain / keyring is unlocked and try again.".to_string()],
            ));
        }

        if self.write(&payload).is_err() {
            let hints = if self.strict_delete(&new_account).is_err() {
                vec![
                    format!(
                        "Rollback also failed: an extra secure-store entry for \"{new_name}\" may remain."
                    ),
                    "Check the config file permissions and your keychain, then try again."
                        .to_string(),
                ]
            } else {
                vec!["Check the config file permissions and try again.".to_string()]
            };
            return Err(CliError::new(
                ErrorCode::ConfigWriteFailed,
                "Failed to update the config file; the rename was not applied.",
                hints,
            ));
        }

        if self.strict_delete(&old_account).is_err() {
            // The config already uses the new name but the old entry stayed.
            // Put the original state back where possible.
            let mut hints = Vec::new();
            if self.write(&config).is_err() {
                hints.push(format!(
                    "Rollback also failed: the config now uses \"{new_name}\" while a stale secure-store entry for \"{old_name}\" remains."
                ));
            }
            if self.strict_delete(&new_account).is_err() {
                hints.push(format!(
                    "Rollback also failed: a duplicate secure-store entry for \"{new_name}\" remains."
                ));
            }
            hints.push(
                "Ensure your login keychain / keyring is unlocked and try again.".to_string(),
            );
            return Err(CliError::new(
                ErrorCode::SecureStoreError,
                "Failed to remove the old secure-store entry; the rename was rolled back.",
                hints,
            ));
        }
        Ok(result)
    }
}

#[derive(Debug, Clone)]
struct RetainedEntry {
    profile_name: String,
    account: String,
    token: String,
}

fn describe_restore_failures(failed_profiles: &[String]) -> Vec<String> {
    if failed_profiles.is_empty() {
        return vec![];
    }
    let names: Vec<String> = failed_profiles
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect();
    vec![format!(
        "Rollback also failed: secure-store tokens for {} could not be restored. Run `jenkins-cli auth login` for them.",
        names.join(", ")
    )]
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
