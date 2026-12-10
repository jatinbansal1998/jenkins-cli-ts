//! The hourly background update check that runs beside ordinary commands,
//! ported from `kickOffAutoUpdate` in `src/update.ts`.

use std::time::Duration;

use chrono::{TimeDelta, Utc};

use super::command::should_install;
use super::github::{GITHUB_API_BASE, GitHub, Release};
use super::install::{current_executable, install_target, is_homebrew_managed_path};
use super::state::{UpdateState, is_due, update_update_state};
use crate::cli::startup::StartupFlags;
use crate::context::Context;
use crate::logger::iso;
use crate::output::print_hint;
use crate::process::spawn_detached;

const CHECK_INTERVAL: TimeDelta = TimeDelta::hours(1);
/// Short, because the command the user ran may finish first and then waits
/// for this check before exiting.
const CHECK_TIMEOUT: Duration = Duration::from_millis(800);

/// Scripted and structured runs never change the binary under them, and
/// `update` itself must not race a second update.
pub fn should_skip(args: &[String], startup: &StartupFlags) -> bool {
    const SKIP_FLAGS: [&str; 6] = [
        "--help",
        "-h",
        "--version",
        "-v",
        "--non-interactive",
        "--nonInteractive",
    ];
    startup.json
        || startup.jsonl
        || startup.quiet
        || args
            .iter()
            .any(|arg| SKIP_FLAGS.contains(&arg.as_str()) || arg == "update")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Up to date, or the user was already told about this release.
    Nothing,
    /// Homebrew and Windows can't be replaced in place: print the command.
    Notify,
    /// Run `update <tag>` in the background.
    Install,
}

pub fn decide(
    release: &Release,
    current_version: &str,
    homebrew: bool,
    windows: bool,
    last_notified: Option<&str>,
) -> Action {
    if !should_install(release, current_version) {
        return Action::Nothing;
    }
    let manual = homebrew || windows;
    if manual && last_notified == Some(release.tag_name.as_str()) {
        Action::Nothing
    } else if manual {
        Action::Notify
    } else {
        Action::Install
    }
}

/// Best effort: every failure is ignored, and a failed check is retried on
/// the next run because `lastCheckedAt` is only written after a check.
pub async fn run(ctx: &Context, current_version: &str, state: &UpdateState) {
    if !is_due(state.last_checked_at.as_deref(), Utc::now(), CHECK_INTERVAL) {
        return;
    }
    let Ok(github) = GitHub::new(
        GITHUB_API_BASE,
        current_version,
        Some(CHECK_TIMEOUT),
        &ctx.logger,
    ) else {
        return;
    };
    let Ok(release) = github.latest_release(state.channel()).await else {
        return;
    };
    let config_dir = &ctx.paths.config_dir;
    let checked_at = iso(Utc::now());
    let homebrew = current_executable().is_some_and(|path| is_homebrew_managed_path(&path));
    let action = decide(
        &release,
        current_version,
        homebrew,
        cfg!(windows),
        state.last_notified_version.as_deref(),
    );
    let tag = release.tag_name;
    let _ = match action {
        Action::Nothing => {
            update_update_state(config_dir, |saved| saved.last_checked_at = Some(checked_at))
        }
        Action::Notify => {
            let command = if homebrew {
                super::install::UPDATE_COMMAND_BREW
            } else {
                super::install::UPDATE_COMMAND_SELF
            };
            print_hint(&format!("New version available: {tag}. Run `{command}`."));
            update_update_state(config_dir, |saved| {
                saved.last_checked_at = Some(checked_at);
                saved.last_notified_version = Some(tag.clone());
            })
        }
        Action::Install => {
            let result =
                update_update_state(config_dir, |saved| saved.last_checked_at = Some(checked_at));
            // A cargo build can't be replaced with a release binary.
            if install_target().is_ok() {
                let _ = spawn_detached(&["update", &tag]);
            }
            result
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(args: &[&str]) -> (Vec<String>, StartupFlags) {
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let flags = StartupFlags::scan(&args);
        (args, flags)
    }

    #[test]
    fn skips_structured_scripted_and_update_runs() {
        for args in [
            &["list", "--json"][..],
            &["logs", "--jsonl"],
            &["--quiet", "status"],
            &["--help"],
            &["-v"],
            &["build", "--non-interactive"],
            &["build", "--nonInteractive"],
            &["update", "--check"],
            &["--profile", "x", "update"],
        ] {
            let (args, flags) = scan(args);
            assert!(should_skip(&args, &flags), "{args:?}");
        }
        let (args, flags) = scan(&["status", "--json=false"]);
        assert!(!should_skip(&args, &flags));
    }

    fn release(tag: &str) -> Release {
        Release {
            tag_name: tag.to_string(),
            assets: vec![],
            prerelease: false,
            draft: false,
        }
    }

    #[test]
    fn installs_in_place_or_notifies_once() {
        let newer = release("v1.2.0");
        assert_eq!(
            decide(&release("v1.1.1"), "1.1.1", false, false, None),
            Action::Nothing
        );
        assert_eq!(decide(&newer, "1.1.1", false, false, None), Action::Install);
        // A standalone install updates even after a notification.
        assert_eq!(
            decide(&newer, "1.1.1", false, false, Some("v1.2.0")),
            Action::Install
        );
        assert_eq!(decide(&newer, "1.1.1", true, false, None), Action::Notify);
        assert_eq!(
            decide(&newer, "1.1.1", false, true, Some("v1.1.9")),
            Action::Notify
        );
        assert_eq!(
            decide(&newer, "1.1.1", true, false, Some("v1.2.0")),
            Action::Nothing
        );
        assert_eq!(
            decide(&newer, "1.1.1", false, true, Some("v1.2.0")),
            Action::Nothing
        );
    }
}
