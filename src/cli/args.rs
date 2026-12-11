//! Global options and the option groups several commands share. Help strings
//! are 1.x's option descriptions verbatim: `help --json` must match the
//! frozen goldens in `tests/fixtures/ts-golden/` byte for byte.
//!
//! 1.x parsing conventions kept here:
//! - every boolean also has a hidden `--no-<flag>`; the later of the two wins
//!   (`overrides_with`), and `flag()` turns the pair into `Option<bool>`;
//! - every multi-word flag also answers to its hidden camelCase spelling;
//! - a command that redefines a global (`--json`, `wait --timeout`) declares
//!   it locally under the same id. clap then shows the local help text and
//!   shares the value with the global, as 1.x did.

use clap::Args;

use crate::jenkins::changes::{ChangeFilter, ChangeFilterValues};
use crate::secret::Secret;

/// `Some(true)` for `--x`, `Some(false)` for `--no-x`, `None` for neither.
/// `overrides_with` already cleared the earlier of the two.
pub fn flag(on: bool, off: bool) -> Option<bool> {
    if on {
        Some(true)
    } else if off {
        Some(false)
    } else {
        None
    }
}

/// A numeric option takes any text, as in 1.x: a non-number becomes NaN
/// and the command reports it ("Invalid --limit value.") instead of the parser.
pub fn yargs_number(value: &str) -> Result<f64, std::convert::Infallible> {
    Ok(crate::util::js_trim(value)
        .parse::<f64>()
        .unwrap_or(f64::NAN))
}

pub const JSON_HELP: &str = "Output a single JSON document (implies non-interactive)";

#[derive(Args, Debug, Clone, PartialEq)]
pub struct GlobalArgs {
    #[arg(
        long,
        global = true,
        alias = "nonInteractive",
        default_value_t = false,
        overrides_with = "no_non_interactive",
        help = "Disable prompts and fail fast"
    )]
    pub non_interactive: bool,
    #[arg(
        long,
        global = true,
        hide = true,
        alias = "no-nonInteractive",
        overrides_with = "non_interactive"
    )]
    pub no_non_interactive: bool,

    #[arg(
        long,
        global = true,
        default_value_t = false,
        overrides_with = "no_banner",
        help = "Show the interactive ASCII intro banner"
    )]
    pub banner: bool,
    #[arg(long, global = true, hide = true, overrides_with = "banner")]
    pub no_banner: bool,

    #[arg(
        long,
        global = true,
        default_value_t = false,
        overrides_with = "no_json",
        help = "Output structured JSON when supported (implies non-interactive)"
    )]
    pub json: bool,
    #[arg(long, global = true, hide = true, overrides_with = "json")]
    pub no_json: bool,

    #[arg(
        long,
        global = true,
        default_value_t = false,
        overrides_with = "no_quiet",
        help = "Print nothing except errors; read the result from the exit code (implies non-interactive)"
    )]
    pub quiet: bool,
    #[arg(long, global = true, hide = true, overrides_with = "quiet")]
    pub no_quiet: bool,

    #[arg(
        long,
        global = true,
        default_value_t = true,
        overrides_with = "no_color",
        help = "Color output on a terminal; --no-color turns it off (NO_COLOR and FORCE_COLOR are honored)"
    )]
    pub color: bool,
    #[arg(long, global = true, hide = true, overrides_with = "color")]
    pub no_color: bool,

    #[arg(
        long,
        global = true,
        overrides_with = "no_debug",
        help = "Log API requests and responses to api-<date>.log (kept for 7 days)"
    )]
    pub debug: bool,
    #[arg(long, global = true, hide = true, overrides_with = "debug")]
    pub no_debug: bool,

    #[arg(
        long,
        global = true,
        help = "Use credentials from a named profile in config"
    )]
    pub profile: Option<String>,

    #[arg(
        long,
        global = true,
        help = "One-off Jenkins base URL override for this command"
    )]
    pub url: Option<String>,

    #[arg(
        long,
        global = true,
        help = "One-off Jenkins username override for this command"
    )]
    pub user: Option<String>,

    #[arg(
        long,
        global = true,
        visible_alias = "api-token",
        alias = "apiToken",
        help = "One-off Jenkins API token override for this command"
    )]
    pub token: Option<Secret>,

    #[arg(long, global = true, alias = "folderDepth", value_parser = yargs_number, help = "Folder traversal depth for job discovery (default: 3, from config)")]
    pub folder_depth: Option<f64>,

    #[arg(
        long,
        global = true,
        help = "Per-request HTTP timeout, e.g. 30s or 2m; a bare number is ms (default: 10s, or JENKINS_TIMEOUT_MS / profile timeoutMs)"
    )]
    pub timeout: Option<String>,

    #[arg(
        long,
        global = true,
        help = "Transport retries for idempotent requests (default: 1, or JENKINS_RETRIES / profile retries); build triggers, creates, and input submits never retry"
    )]
    pub retries: Option<String>,

    #[arg(
        long,
        global = true,
        alias = "confirmProtected",
        overrides_with = "no_confirm_protected",
        help = "Allow builds, cancels, creates, config changes, reruns, replays, and input approvals on a read-only profile for this run"
    )]
    pub confirm_protected: bool,
    #[arg(
        long,
        global = true,
        hide = true,
        alias = "no-confirmProtected",
        overrides_with = "confirm_protected"
    )]
    pub no_confirm_protected: bool,

    /// The help renderer substitutes the running version into this text.
    #[arg(short = 'v', long, global = true, help = "Show version")]
    pub version: bool,

    #[arg(long, global = true, help = "Show help")]
    pub help: bool,
}

impl GlobalArgs {
    pub fn debug(&self) -> Option<bool> {
        flag(self.debug, self.no_debug)
    }

    pub fn confirm_protected(&self) -> bool {
        flag(self.confirm_protected, self.no_confirm_protected) == Some(true)
    }
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct JsonArg {
    #[arg(long, default_value_t = false, overrides_with = "no_json", help = JSON_HELP)]
    pub json: bool,
}

/// `[job-name]`, `--job` and `--job-url` (`addJobOptions`).
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct JobArgs {
    #[arg(value_name = "job-name", help = "Job name or description")]
    pub job_name: Option<String>,
    #[arg(long, help = "Job name or description")]
    pub job: Option<String>,
    #[arg(long, alias = "jobUrl", help = "Full Jenkins job URL")]
    pub job_url: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct BuildArg {
    #[arg(
        long,
        help = "Target a build number or lastSuccessful, lastStable, lastFailed, lastCompleted (with --job/--job-url)"
    )]
    pub build: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct BuildUrlArg {
    #[arg(long, alias = "buildUrl", help = "Full Jenkins build URL")]
    pub build_url: Option<String>,
}

/// Commit filters for `changes` and `history --json`.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ChangeFilterArgs {
    #[arg(long, num_args = 1.., action = clap::ArgAction::Append, help = "Keep commits from repos whose name or remote URL contains this (repeatable)")]
    pub repo: Vec<String>,
    #[arg(long, num_args = 1.., action = clap::ArgAction::Append, help = "Drop commits from repos whose name or remote URL contains this (repeatable)")]
    pub exclude_repo: Vec<String>,
    #[arg(long, num_args = 1.., action = clap::ArgAction::Append, help = "Keep commits whose author contains this (repeatable)")]
    pub author: Vec<String>,
    #[arg(long, num_args = 1.., action = clap::ArgAction::Append, help = "Drop commits whose author contains this (repeatable)")]
    pub exclude_author: Vec<String>,
    #[arg(long, num_args = 1.., action = clap::ArgAction::Append, help = "Keep commits whose message contains this (repeatable)")]
    pub message: Vec<String>,
    #[arg(long, num_args = 1.., action = clap::ArgAction::Append, help = "Drop commits whose message contains this (repeatable)")]
    pub exclude_message: Vec<String>,
}

impl ChangeFilterArgs {
    pub fn filter(&self) -> ChangeFilter {
        ChangeFilter::new(ChangeFilterValues {
            repo: &self.repo,
            exclude_repo: &self.exclude_repo,
            author: &self.author,
            exclude_author: &self.exclude_author,
            message: &self.message,
            exclude_message: &self.exclude_message,
        })
    }
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct QueueUrlArg {
    #[arg(long, alias = "queueUrl", help = "Full Jenkins queue item URL")]
    pub queue_url: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct IntervalArg {
    #[arg(
        long,
        help = "Polling interval (e.g. 2s, 1m) [default: 1s rising to 5s]"
    )]
    pub interval: Option<String>,
}
