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
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::session::{Session, is_interactive};

/// The error for a path whose TS behavior needs a prompt. Prompts arrive
/// with PR 2c; until then the non-interactive behavior is all that runs.
pub fn not_ported(feature: &str) -> CliError {
    CliError::new(
        ErrorCode::UnexpectedError,
        format!("'{feature}' is not ported to Rust yet."),
        vec!["Pass --non-interactive with the needed flags.".to_string()],
    )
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
