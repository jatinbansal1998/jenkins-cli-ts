//! Command handlers, one module per command.

pub mod artifacts;
pub mod auth;
pub mod build;
pub mod cancel;
pub mod changes;
pub mod config;
pub mod create;
pub mod history;
pub mod input;
pub mod lint;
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
pub mod trigger;
pub mod wait;

use crate::cli::args::{GlobalArgs, JobArgs};
use crate::context::Context;
use crate::error::CliError;
use crate::session::Session;
use crate::watch::started_triggered_build;
use trigger::Triggered;

/// The build a menu's later actions follow: what a trigger returned, then
/// whatever a watch or the history browser moved on to.
#[derive(Debug, Clone)]
pub struct ActiveBuild {
    pub build_url: Option<String>,
    pub build_number: Option<i64>,
    pub queue_url: Option<String>,
    /// The trigger's baseline (`Triggered::baseline`), for finding its build.
    pub baseline: i64,
}

impl ActiveBuild {
    pub fn triggered(triggered: &Triggered) -> ActiveBuild {
        let result = &triggered.result;
        ActiveBuild {
            build_url: result.build_url.clone(),
            build_number: result.build_number,
            queue_url: result.queue_url.clone(),
            baseline: triggered.baseline,
        }
    }

    /// Leaves the build or its queue item known: when neither is, the build
    /// found by the baseline. Never the job: its running build or queue item
    /// may be someone else's.
    pub async fn locate(&mut self, session: &Session, job_url: &str) -> Result<(), CliError> {
        let present = |url: &Option<String>| url.clone().filter(|url| !url.trim().is_empty());
        self.build_url = present(&self.build_url);
        self.queue_url = present(&self.queue_url);
        if self.build_url.is_none() && self.queue_url.is_none() {
            let started = started_triggered_build(&session.client, job_url, self.baseline).await?;
            self.watched(Some(started.build_url), Some(started.build_number));
        }
        Ok(())
    }

    /// `--build-url=…` once the build is known, else `--queue-url=…`.
    pub async fn target_flag(
        &mut self,
        session: &Session,
        job_url: &str,
    ) -> Result<String, CliError> {
        self.locate(session, job_url).await?;
        Ok(match (&self.build_url, &self.queue_url) {
            (Some(url), _) => format!("--build-url={url}"),
            (None, Some(url)) => format!("--queue-url={url}"),
            (None, None) => unreachable!("locate leaves one known"),
        })
    }

    /// Moves on to what a watch learned.
    pub fn watched(&mut self, build_url: Option<String>, build_number: Option<i64>) {
        if build_url.is_some() {
            self.queue_url = None;
            self.build_url = build_url;
        }
        self.build_number = build_number.or(self.build_number);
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

/// The session for a command without `--jsonl`.
pub fn open_session(
    ctx: &Context,
    global: &GlobalArgs,
    command: &str,
) -> Result<Session, CliError> {
    Session::open(ctx, global, command, false)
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

/// The text of a file, or of stdin when `path` is `-`.
pub fn read_path_or_stdin(path: &str) -> std::io::Result<String> {
    if path != "-" {
        return std::fs::read_to_string(path);
    }
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut text).map(|_| text)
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
