//! Moves a profile's plaintext API token into the OS keychain before a
//! command runs. Ported from `src/token-migration.ts`.
//!
//! The token is written and read back before the config changes, so any
//! failure leaves the working plaintext profile untouched.

use super::keychain::{Keychain, account_for};
use crate::config::file::{
    JenkinsConfig, KEYCHAIN_TOKEN_SENTINEL, ProfileConfig, TokenStorage, write_config,
};
use crate::config::paths::Paths;
use crate::config::resolve::EnvConfig;
use crate::output;
use crate::secret::Secret;

/// Only profiles from the config file migrate: env-var and one-off
/// (`--url/--user/--token`) credentials have no profile to update.
pub fn should_migrate_token(env: &EnvConfig, profile: Option<&ProfileConfig>) -> bool {
    let Some(profile) = profile else {
        return false;
    };
    if env.profile_name.is_none()
        || env.token_storage == Some(TokenStorage::Keychain)
        || profile.token_storage == Some(TokenStorage::Keychain)
        || profile.secure_storage_opt_out
    {
        return false;
    }
    !profile.jenkins_api_token.expose().is_empty()
}

/// Migrates an eligible profile. `report` is false for non-interactive runs,
/// which stay silent so structured output is not contaminated.
pub fn maybe_migrate_token(
    env: &EnvConfig,
    config: Option<&JenkinsConfig>,
    keychain: &Keychain,
    paths: &Paths,
    report: bool,
) {
    let hint = |line: String| {
        if report {
            output::print_hint(&line);
        }
    };
    let Some(profile_name) = env.profile_name.clone() else {
        return;
    };
    let Some(config) = config else {
        return;
    };
    let profile = config.profiles.get(&profile_name);
    if !should_migrate_token(env, profile) {
        return;
    }
    let Some(profile) = profile else {
        return;
    };
    // Probing the keyring costs a subprocess or D-Bus round trip; only pay it
    // for a profile that can actually migrate.
    if !keychain.is_available() {
        return;
    }
    let Ok(account) = account_for(&profile_name, &profile.jenkins_url) else {
        return;
    };
    let label = keychain.label();
    let token = profile.jenkins_api_token.expose().to_string();
    let stored = keychain
        .set_token(&account, &token)
        .and_then(|()| keychain.get_token(&account));
    match stored {
        Ok(Some(read_back)) if read_back == token => {}
        Ok(_) => {
            keychain.delete_token(&account);
            hint(format!(
                "Could not verify the migrated token in the {label}. Your plaintext config remains active."
            ));
            return;
        }
        Err(error) => {
            keychain.delete_token(&account);
            hint(format!(
                "Could not migrate the token to the {label} ({error}). Your plaintext config remains active."
            ));
            return;
        }
    }

    let mut next = config.clone();
    next.profiles.insert(
        profile_name.clone(),
        ProfileConfig {
            jenkins_api_token: Secret::from(KEYCHAIN_TOKEN_SENTINEL),
            token_storage: Some(TokenStorage::Keychain),
            secure_storage_opt_out: false,
            ..profile.clone()
        },
    );
    if let Err(error) = write_config(&next, &paths.config_dir, &paths.config_file()) {
        keychain.delete_token(&account);
        hint(format!(
            "Could not update the profile after securing its token ({}). Your plaintext config remains active.",
            error.message
        ));
        return;
    }
    if report {
        output::print_ok(&format!(
            "Migrated the \"{profile_name}\" token to the {label}."
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> ProfileConfig {
        ProfileConfig {
            jenkins_url: "https://jenkins.example.com".to_string(),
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

    fn env(profile_name: Option<&str>) -> EnvConfig {
        EnvConfig {
            jenkins_url: "https://jenkins.example.com".to_string(),
            jenkins_user: "alice".to_string(),
            jenkins_api_token: crate::secret::Secret::from("plain"),
            profile_name: profile_name.map(str::to_string),
            branch_param_default: "BRANCH".to_string(),
            use_crumb: true,
            folder_depth: 3,
            timeout_ms: None,
            transport_retries: None,
            token_storage: None,
            protected_profile_name: None,
            confirm_protected: false,
        }
    }

    #[test]
    fn only_plaintext_profiles_from_the_config_migrate() {
        assert!(should_migrate_token(&env(Some("work")), Some(&profile())));
        assert!(!should_migrate_token(&env(None), Some(&profile())));
        assert!(!should_migrate_token(&env(Some("work")), None));
        let opted_out = ProfileConfig {
            secure_storage_opt_out: true,
            ..profile()
        };
        assert!(!should_migrate_token(&env(Some("work")), Some(&opted_out)));
        let keychain = ProfileConfig {
            token_storage: Some(TokenStorage::Keychain),
            ..profile()
        };
        assert!(!should_migrate_token(&env(Some("work")), Some(&keychain)));
    }
}
