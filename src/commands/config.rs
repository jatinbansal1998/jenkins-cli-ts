//! `config`: print a job's or folder's raw config.xml, or replace it with
//! `--apply`. Ported from `src/commands/job-config.ts`. Applying is a
//! Jenkins write, so read-only profiles block it.

use std::io::Read;

use serde::Serialize;

use super::{job_query, open_session};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::ConfigArgs;
use crate::config::resolve::assert_protected_mutation_allowed;
use crate::context::Context;
use crate::error::CliError;
use crate::output::{emit_json_success, print_ok, write_stdout};
use crate::session::{OutputMode, Session};
use crate::targets::{JobTarget, resolve_job_target};

#[derive(Debug, Serialize)]
struct Applied {
    url: String,
}

pub async fn run(
    ctx: &Context,
    global: &GlobalArgs,
    args: &ConfigArgs,
    apply_count: usize,
) -> Result<(), CliError> {
    // A repeated --apply must not quietly pick one of the files.
    if apply_count > 1 {
        return Err(CliError::usage(
            "Pass --apply only once.",
            vec!["Remove the extra --apply and try again.".to_string()],
        ));
    }
    let session = open_session(ctx, global, "config")?;
    let job = job_query(&args.job)?;
    if job.as_deref().is_some_and(|job| !job.is_empty())
        && args
            .job
            .job_url
            .as_deref()
            .is_some_and(|url| !url.is_empty())
    {
        return Err(CliError::usage(
            "Provide either --job or --job-url, not both.",
            vec!["Remove one of the flags and try again.".to_string()],
        ));
    }
    let non_interactive = !session.interactive();
    let Some(path) = &args.apply else {
        if session.mode == OutputMode::Json {
            return Err(CliError::usage(
                "config prints raw XML; --json only works with --apply.",
                vec!["Drop --json to print the config, or pass --apply <file>.".to_string()],
            ));
        }
        let target = target(&session, job.as_deref(), args, non_interactive).await?;
        let xml = session.client.get_job_config_xml(&target.job_url).await?;
        write_stdout(&if xml.ends_with('\n') {
            xml
        } else {
            format!("{xml}\n")
        });
        return Ok(());
    };
    assert_protected_mutation_allowed(&session.env)?;
    // Read the file before contacting Jenkins so a typo fails fast.
    let config_xml = read_config_xml(path, "--apply")?;
    let target = target(&session, job.as_deref(), args, non_interactive).await?;
    session
        .client
        .update_job_config_xml(&target.job_url, &config_xml)
        .await?;
    if session.mode == OutputMode::Json {
        emit_json_success(
            "config",
            &Applied {
                url: target.job_url,
            },
        );
    } else {
        print_ok(&format!("Updated config of {}", target.job_url));
    }
    Ok(())
}

async fn target(
    session: &Session,
    job: Option<&str>,
    args: &ConfigArgs,
    non_interactive: bool,
) -> Result<JobTarget, CliError> {
    resolve_job_target(session, job, args.job.job_url.as_deref(), non_interactive).await
}

/// A config.xml from a file, or from stdin when `path` is `-`.
pub fn read_config_xml(path: &str, flag: &str) -> Result<String, CliError> {
    let from_stdin = path == "-";
    let read = if from_stdin {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).map(|_| text)
    } else {
        std::fs::read_to_string(path)
    };
    let text = read.map_err(|error| {
        CliError::usage(
            format!("Cannot read config file {path}."),
            vec![
                error.to_string(),
                format!("Pass {flag} with a readable config.xml path, or - for stdin."),
            ],
        )
    })?;
    if text.trim().is_empty() {
        let source = if from_stdin {
            "from stdin".to_string()
        } else {
            format!("file {path}")
        };
        return Err(CliError::usage(
            format!("Config {source} is empty."),
            vec![],
        ));
    }
    Ok(text)
}
