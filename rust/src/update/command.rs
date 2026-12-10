//! `jenkins-cli update [tag] [--check] [--channel ...]`, ported from
//! `src/commands/update.ts`.

use std::cmp::Ordering;
use std::path::Path;
use std::time::Duration;

use chrono::Utc;
use serde::Serialize;

use super::github::{GitHub, Release};
use super::install::{
    UPDATE_COMMAND_BREW, current_asset_name, describe_installed_binary, download_and_install,
    install_target, is_homebrew_managed_path, preferred_update_command,
};
use super::state::{UpdateState, read_update_state, update_update_state};
use super::version::{Channel, compare_versions, normalize_version_tag};
use crate::error::{CliError, ErrorCode};
use crate::logger::iso;
use crate::output::{print_hint, print_line, print_ok};

/// The whole update, download included. It runs detached from the
/// auto-update too, where nothing else would ever stop a stuck download.
const UPDATE_DEADLINE: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateOptions {
    pub tag: Option<String>,
    pub check: bool,
    pub channel: Option<String>,
}

/// `update --check --json` data, as `JsonUpdateCheck` in TS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheck {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub channel: Channel,
    pub checked_at: String,
}

/// A release is worth installing when it is newer, or when either tag isn't
/// strict SemVer: then there is no safe way to say "already current".
pub fn should_install(release: &Release, current_version: &str) -> bool {
    compare_versions(&release.tag_name, current_version)
        .is_none_or(|order| order == Ordering::Greater)
}

fn parse_channel(channel: Option<&str>) -> Result<Option<Channel>, CliError> {
    let Some(raw) = channel else {
        return Ok(None);
    };
    Channel::parse(raw).map(Some).ok_or_else(|| {
        CliError::usage(
            format!("Unknown update channel \"{raw}\"."),
            vec!["Use one of: stable, prerelease.".to_string()],
        )
    })
}

fn timed_out() -> CliError {
    CliError::new(
        ErrorCode::UpdateFailed,
        "Update timed out after 5 minutes.",
        vec!["Check your network connection and try again.".to_string()],
    )
}

pub async fn run_update(
    github: &GitHub<'_>,
    config_dir: &Path,
    current_version: &str,
    options: &UpdateOptions,
) -> Result<(), CliError> {
    tokio::time::timeout(
        UPDATE_DEADLINE,
        update(github, config_dir, current_version, options),
    )
    .await
    .unwrap_or_else(|_| Err(timed_out()))
}

pub async fn run_update_check_json(
    github: &GitHub<'_>,
    config_dir: &Path,
    current_version: &str,
    options: &UpdateOptions,
) -> Result<UpdateCheck, CliError> {
    tokio::time::timeout(
        UPDATE_DEADLINE,
        check_json(github, config_dir, current_version, options),
    )
    .await
    .unwrap_or_else(|_| Err(timed_out()))
}

async fn update(
    github: &GitHub<'_>,
    config_dir: &Path,
    current_version: &str,
    options: &UpdateOptions,
) -> Result<(), CliError> {
    let requested_channel = parse_channel(options.channel.as_deref());
    if options.check && options.tag.as_deref().is_some_and(|tag| !tag.is_empty()) {
        return Err(CliError::usage(
            "Cannot use --check with a version tag.",
            vec![],
        ));
    }
    let requested_channel = requested_channel?;

    let mut state = read_update_state(config_dir);
    if let Some(channel) = requested_channel {
        state.update_channel = Some(channel);
        update_update_state(config_dir, |saved| saved.update_channel = Some(channel))?;
        if !options.check && options.tag.is_none() {
            print_channel(&state);
            return Ok(());
        }
    }

    let channel = state.channel();
    let requested_tag = options
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|tag| !tag.is_empty());
    print_line(&format!("Current version: {current_version}"));
    match (requested_tag, channel) {
        (Some(tag), _) => print_line(&format!(
            "Checking for version {}...",
            normalize_version_tag(tag)
        )),
        (None, Channel::Prerelease) => print_line("Checking for updates on prerelease channel..."),
        (None, Channel::Stable) => print_line("Checking for updates to latest version..."),
    }

    if options.check {
        let latest = github.latest_release(channel).await?;
        let checked_at = iso(Utc::now());
        update_update_state(config_dir, |saved| saved.last_checked_at = Some(checked_at))?;
        if should_install(&latest, current_version) {
            print_ok(&format!("Latest version is {}.", latest.tag_name));
            print_hint(&format!(
                "Run `{}` to install it.",
                preferred_update_command()
            ));
        } else {
            print_ok(&format!("Already on latest version ({current_version})."));
        }
        print_channel(&state);
        return Ok(());
    }

    let release = match requested_tag {
        Some(tag) => github.release_by_tag(&normalize_version_tag(tag)).await?,
        None => github.latest_release(channel).await?,
    };
    // An explicit tag installs even if older: that is how users roll back.
    if requested_tag.is_none() && !should_install(&release, current_version) {
        print_ok(&format!("Already on latest version ({current_version})."));
        return Ok(());
    }

    let asset_name = current_asset_name()?;
    let target = install_target()?;
    if is_homebrew_managed_path(&target) {
        return Err(CliError::new(
            ErrorCode::UpdateFailed,
            "This jenkins-cli installation is managed by Homebrew.",
            vec![
                format!("Use `{UPDATE_COMMAND_BREW}` to update."),
                if requested_tag.is_some() {
                    "Installing a specific tag is not supported via Homebrew installs."
                } else {
                    "Homebrew keeps the installed binary and metadata in sync."
                }
                .to_string(),
            ],
        ));
    }
    let target_version = release
        .tag_name
        .strip_prefix('v')
        .unwrap_or(&release.tag_name)
        .to_string();
    print_line(&format!("Updating to {target_version}..."));
    download_and_install(github, &release, asset_name, &target).await?;

    let installed_tag = release.tag_name.clone();
    update_update_state(config_dir, |saved| {
        saved.last_checked_at = Some(iso(Utc::now()));
        saved.last_notified_version = Some(installed_tag);
    })?;
    let description = describe_installed_binary(&target)
        .await
        .unwrap_or(target_version);
    print_ok(&format!(
        "Successfully updated from {current_version} to version {description}."
    ));
    Ok(())
}

async fn check_json(
    github: &GitHub<'_>,
    config_dir: &Path,
    current_version: &str,
    options: &UpdateOptions,
) -> Result<UpdateCheck, CliError> {
    if !options.check {
        return Err(CliError::usage(
            "--json is supported only with update --check.",
            vec!["Pass --check to inspect update availability without installing.".to_string()],
        ));
    }
    if options.tag.as_deref().is_some_and(|tag| !tag.is_empty()) {
        return Err(CliError::usage(
            "--json --check cannot be combined with a version tag.",
            vec![],
        ));
    }
    let requested_channel = parse_channel(options.channel.as_deref())?;
    let state = read_update_state(config_dir);
    let channel = requested_channel.unwrap_or(state.channel());
    let latest = github.latest_release(channel).await?;
    let checked_at = iso(Utc::now());
    let saved_at = checked_at.clone();
    update_update_state(config_dir, |saved| {
        if let Some(channel) = requested_channel {
            saved.update_channel = Some(channel);
        }
        saved.last_checked_at = Some(saved_at);
    })?;
    Ok(UpdateCheck {
        current_version: current_version.to_string(),
        update_available: should_install(&latest, current_version),
        latest_version: latest.tag_name,
        channel,
        checked_at,
    })
}

fn print_channel(state: &UpdateState) {
    print_ok(&format!("Update channel: {}.", state.channel().as_str()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str) -> Release {
        Release {
            tag_name: tag.to_string(),
            assets: vec![],
            prerelease: false,
            draft: false,
        }
    }

    #[test]
    fn installs_only_newer_or_unparseable_releases() {
        assert!(should_install(&release("v1.2.0"), "1.1.1"));
        assert!(!should_install(&release("v1.1.1"), "1.1.1"));
        assert!(!should_install(&release("v1.1.0"), "1.1.1"));
        assert!(should_install(&release("nightly"), "1.1.1"));
        assert!(!should_install(&release("v2.0.0-rc.1"), "2.0.0"));
        assert!(should_install(&release("v2.0.0"), "2.0.0-rc.1"));
    }
}
