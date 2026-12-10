//! Command handlers. Each module is the port of the TS file of the same name
//! under `src/commands/`.

pub mod artifacts;
pub mod auth;
pub mod build;
pub mod cancel;
pub mod changes;
pub mod config;
pub mod create;
pub mod history;
pub mod input;
pub mod list;
pub mod logs;
pub mod nodes;
pub mod params;
pub mod queue;
pub mod refresh_job_cache;
pub mod replay;
pub mod rerun;
pub mod run;
pub mod status;
pub mod tests;
pub mod wait;
pub mod watch_output;
pub mod watch_utils;

use crate::cli::args::{GlobalArgs, JobArgs};
use crate::config::resolve::{EnvConfig, assert_protected_mutation_allowed};
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::flows::MenuAction;
use crate::session::{Session, is_interactive};

/// The error for a prompt path not yet wired into a write command.
pub fn not_ported(feature: &str) -> CliError {
    CliError::new(
        ErrorCode::UnexpectedError,
        format!("'{feature}' is not ported to Rust yet."),
        vec!["Pass --non-interactive with the needed flags.".to_string()],
    )
}

/// A menu action that runs a write command (build, rerun, cancel, wait,
/// input) whose interactive wiring is a follow-up to PR 2c. Those commands
/// refuse a protected profile before anything else, so that check runs here
/// as it will there; then the not-ported error. Remove when that wiring
/// lands (noted 2026-12-10).
pub fn menu_action_not_ported(env: &EnvConfig, action: MenuAction) -> CliError {
    let command = match action {
        MenuAction::Watch => return not_ported("watch (it runs `wait`)"),
        MenuAction::PendingInputs => return not_ported("pending inputs (it runs `input`)"),
        MenuAction::Build => "build",
        MenuAction::Cancel => "cancel",
        MenuAction::Rerun | MenuAction::RerunLast => "rerun",
        other => return not_ported(other.value()),
    };
    match assert_protected_mutation_allowed(env) {
        Err(error) => error,
        Ok(()) => not_ported(command),
    }
}

/// A command's arguments parsed from `argv`, so a menu that runs another
/// command gets the same clap defaults as typing it would.
pub fn command_args<T: clap::Args + clap::FromArgMatches>(argv: &[String]) -> T {
    let command = T::augment_args(clap::Command::new("menu").no_binary_name(true));
    command
        .try_get_matches_from(argv)
        .and_then(|matches| T::from_arg_matches(&matches))
        .expect("menu arguments parse")
}

/// The raw flag, as the TS commands read it: `--non-interactive`, or
/// `--quiet`, which implies it. Not the terminal check `is_interactive` does.
pub fn non_interactive(global: &GlobalArgs) -> bool {
    global.non_interactive || global.quiet
}

/// The session for a command without `--jsonl`.
pub fn open_session(
    ctx: &Context,
    global: &GlobalArgs,
    command: &str,
) -> Result<Session, CliError> {
    Session::open(ctx, global, command, is_interactive(ctx, global, false))
}

/// `[job-name]` and `--job` name the same thing; both must agree.
pub fn job_query(args: &JobArgs) -> Result<Option<String>, CliError> {
    let positional = args.job_name.clone().filter(|name| !name.is_empty());
    let option = args.job.clone().filter(|name| !name.is_empty());
    if let (Some(positional), Some(option)) = (&positional, &option)
        && positional != option
    {
        return Err(CliError::usage(
            format!("Positional job \"{positional}\" conflicts with --job \"{option}\"."),
            vec!["Pass the job once, or use the same value for both forms.".to_string()],
        ));
    }
    Ok(positional.or(option))
}

/// `--limit`: a positive whole number.
pub fn parse_limit(value: Option<f64>) -> Result<Option<usize>, CliError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.fract() != 0.0 || value <= 0.0 || value > 9_007_199_254_740_991.0 {
        return Err(CliError::usage(
            "Invalid --limit value.",
            vec!["Provide a positive integer, for example --limit 20.".to_string()],
        ));
    }
    Ok(Some(value as usize))
}
