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

use crate::cli::args::{GlobalArgs, JobArgs};
use crate::context::Context;
use crate::error::CliError;
use crate::jenkins::models::TriggerBuildResult;
use crate::session::{Session, is_interactive};

/// The build a menu's later actions follow: what a trigger returned, then
/// whatever a watch or the history browser moved on to.
#[derive(Debug, Clone, Default)]
pub struct ActiveBuild {
    pub build_url: Option<String>,
    pub build_number: Option<i64>,
    pub queue_url: Option<String>,
}

impl ActiveBuild {
    pub fn triggered(result: &TriggerBuildResult) -> ActiveBuild {
        ActiveBuild {
            build_url: result.build_url.clone(),
            build_number: result.build_number,
            queue_url: result.queue_url.clone(),
        }
    }

    /// The build once known, else its queue item, else the job.
    pub fn target_flag(&self, job_url: &str) -> String {
        let present = |url: &Option<String>| url.clone().filter(|url| !url.trim().is_empty());
        match (present(&self.build_url), present(&self.queue_url)) {
            (Some(url), _) => format!("--build-url={url}"),
            (None, Some(url)) => format!("--queue-url={url}"),
            (None, None) => format!("--job-url={job_url}"),
        }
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

/// `--non-interactive`, `--quiet`, which implies it, or no terminal to
/// prompt on: piped stdio, as agents and scripts run commands, would fail
/// the first prompt.
pub fn non_interactive(ctx: &Context, global: &GlobalArgs) -> bool {
    global.non_interactive || global.quiet || !ctx.stdin_is_tty || !ctx.stdout_is_tty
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
