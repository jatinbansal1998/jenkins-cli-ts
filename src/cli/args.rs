//! Global and shared option groups. Help strings match 1.x goldens verbatim.

use clap::{ArgAction, Args};

use crate::jenkins::changes::ChangeFilter;
use crate::secret::Secret;

/// Non-numbers become NaN so commands report invalid numeric flags themselves.
pub fn yargs_number(value: &str) -> Result<f64, std::convert::Infallible> {
    Ok(crate::util::js_trim(value)
        .parse::<f64>()
        .unwrap_or(f64::NAN))
}

pub const JSON_HELP: &str = "Output a single JSON document (implies non-interactive)";

#[derive(Args, Debug, Clone, PartialEq)]
pub struct GlobalArgs {
    /// Disable prompts and fail fast
    #[arg(long, global = true, action = ArgAction::Set, default_value_t = false)]
    pub non_interactive: bool,
    /// Show the interactive ASCII intro banner
    #[arg(long, global = true, action = ArgAction::Set, default_value_t = false)]
    pub banner: bool,
    /// Output structured JSON when supported (implies non-interactive)
    #[arg(long, global = true, action = ArgAction::Set, default_value_t = false)]
    pub json: bool,
    /// Print nothing except errors; read the result from the exit code (implies non-interactive)
    #[arg(long, global = true, action = ArgAction::Set, default_value_t = false)]
    pub quiet: bool,
    /// Color output on a terminal; --no-color turns it off (NO_COLOR and FORCE_COLOR are honored)
    #[arg(long, global = true, action = ArgAction::Set, default_value_t = true)]
    pub color: bool,
    /// Log API requests and responses to api-<date>.log (kept for 7 days)
    #[arg(long, global = true)]
    pub debug: Option<bool>,
    /// Use credentials from a named profile in config
    #[arg(long, global = true)]
    pub profile: Option<String>,
    /// One-off Jenkins base URL override for this command
    #[arg(long, global = true)]
    pub url: Option<String>,
    /// One-off Jenkins username override for this command
    #[arg(long, global = true)]
    pub user: Option<String>,
    /// One-off Jenkins API token override for this command
    #[arg(long, global = true, visible_alias = "api-token")]
    pub token: Option<Secret>,
    /// Folder traversal depth for job discovery (default: 3, from config)
    #[arg(long, global = true, value_parser = yargs_number)]
    pub folder_depth: Option<f64>,
    /// Per-request HTTP timeout, e.g. 30s or 2m; a bare number is ms (default: 10s, or JENKINS_TIMEOUT_MS / profile timeoutMs)
    #[arg(long, global = true)]
    pub timeout: Option<String>,
    /// Transport retries for idempotent requests (default: 1, or JENKINS_RETRIES / profile retries); build triggers, creates, and input submits never retry
    #[arg(long, global = true)]
    pub retries: Option<String>,
    /// Allow builds, cancels, creates, config changes, reruns, replays, and input approvals on a read-only profile for this run
    #[arg(long, global = true)]
    pub confirm_protected: Option<bool>,
    /// Show version
    #[arg(short = 'v', long, global = true)]
    pub version: Option<bool>,
    /// Show help
    #[arg(long, global = true)]
    pub help: Option<bool>,
}

impl GlobalArgs {
    pub fn debug(&self) -> Option<bool> {
        self.debug
    }

    pub fn confirm_protected(&self) -> bool {
        self.confirm_protected == Some(true)
    }
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct JsonArg {
    #[arg(long, action = ArgAction::Set, default_value_t = false, help = JSON_HELP)]
    pub json: bool,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct JobArgs {
    /// Job name or description
    #[arg(value_name = "job-name")]
    pub job_name: Option<String>,
    /// Job name or description
    #[arg(long)]
    pub job: Option<String>,
    /// Full Jenkins job URL
    #[arg(long)]
    pub job_url: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct BuildArg {
    /// Target a build number or lastSuccessful, lastStable, lastFailed, lastCompleted (with --job/--job-url)
    #[arg(long)]
    pub build: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct BuildUrlArg {
    /// Full Jenkins build URL
    #[arg(long)]
    pub build_url: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct ChangeFilterArgs {
    /// Keep commits from repos whose name or remote URL contains this (repeatable)
    #[arg(long, num_args = 1.., action = ArgAction::Append)]
    pub repo: Vec<String>,
    /// Drop commits from repos whose name or remote URL contains this (repeatable)
    #[arg(long, num_args = 1.., action = ArgAction::Append)]
    pub exclude_repo: Vec<String>,
    /// Keep commits whose author contains this (repeatable)
    #[arg(long, num_args = 1.., action = ArgAction::Append)]
    pub author: Vec<String>,
    /// Drop commits whose author contains this (repeatable)
    #[arg(long, num_args = 1.., action = ArgAction::Append)]
    pub exclude_author: Vec<String>,
    /// Keep commits whose message contains this (repeatable)
    #[arg(long, num_args = 1.., action = ArgAction::Append)]
    pub message: Vec<String>,
    /// Drop commits whose message contains this (repeatable)
    #[arg(long, num_args = 1.., action = ArgAction::Append)]
    pub exclude_message: Vec<String>,
}

impl ChangeFilterArgs {
    pub fn filter(&self) -> ChangeFilter {
        ChangeFilter {
            repo: self.repo.clone(),
            exclude_repo: self.exclude_repo.clone(),
            author: self.author.clone(),
            exclude_author: self.exclude_author.clone(),
            message: self.message.clone(),
            exclude_message: self.exclude_message.clone(),
        }
    }
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct QueueUrlArg {
    /// Full Jenkins queue item URL
    #[arg(long)]
    pub queue_url: Option<String>,
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct IntervalArg {
    /// Polling interval (e.g. 2s, 1m) [default: 1s rising to 5s]
    #[arg(long)]
    pub interval: Option<String>,
}
