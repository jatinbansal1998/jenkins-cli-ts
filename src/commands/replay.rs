//! `replay`: run a Pipeline build again with edited scripts. Ported from
//! `src/commands/replay.ts`.

use std::io::Read;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde::Serialize;

use super::logs::{DEFAULT_LOG_POLL_MS, follow_build, wait_for_queued_build};
use super::wait::{WaitOptions, wait_for_build};
use super::{job_query, open_session};
use crate::cli::args::{GlobalArgs, flag};
use crate::cli::commands::ReplayArgs;
use crate::config::resolve::assert_protected_mutation_allowed;
use crate::context::Context;
use crate::error::{CliError, ErrorCode, exit_code_for_build_result};
use crate::format::json::{JsonMutationTarget, json_trigger_target};
use crate::jenkins::http::{PostSubmission, RejectionKind};
use crate::jenkins::models::{ReplayScripts, TriggerBuildResult};
use crate::jobs::state::record_recent_job;
use crate::output::{emit_json_success, print_ok, print_warning, write_stdout};
use crate::session::{OutputMode, Session};
use crate::targets::{ResolvedTarget, SelectorArgs, parse_build_selection, resolve_build_selector};
use crate::watch::follow::FollowTarget;

/// How long to look for the build a replay started before giving up.
const LOCATE_TIMEOUT_MS: u64 = 10_000;
const LOCATE_POLL_MS: u64 = 500;

struct ReplayTarget {
    job_url: String,
    job_label: String,
    build_url: String,
    build_number: i64,
}

struct Replay {
    source: ReplayTarget,
    edited: bool,
    /// Where the new build is; `None` when it was not found in time.
    started: Option<TriggerBuildResult>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonSource {
    build_url: String,
    build_number: i64,
}

/// `result` is present when the build was followed.
#[derive(Debug, Serialize)]
struct ReplayReceipt {
    source: JsonSource,
    target: JsonMutationTarget,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<String>,
}

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &ReplayArgs) -> Result<u8, CliError> {
    let session = open_session(ctx, global, "replay")?;
    let selector = SelectorArgs {
        job: job_query(&args.target.job)?,
        job_url: args.target.job.job_url.clone(),
        build: parse_build_selection(args.target.build.build.as_deref())?,
        build_url: args.target.build_url.build_url.clone(),
        ..SelectorArgs::default()
    };
    let print_script = flag(args.print_script, args.no_print_script) == Some(true);
    let follow = flag(args.follow, args.no_follow) == Some(true);
    validate_options(
        args,
        &selector,
        print_script,
        follow,
        session.mode == OutputMode::Json,
    )?;
    let non_interactive = !session.interactive();
    if print_script || args.print_loaded.is_some() {
        let target = resolve_replay_target(&session, &selector, non_interactive).await?;
        let scripts = session.client.get_replay_scripts(&target.build_url).await?;
        match &args.print_loaded {
            None => write_stdout(&scripts.main_script),
            Some(name) => write_stdout(loaded_script(&scripts, name, &target)?),
        }
        return Ok(0);
    }
    let replay = submit_replay(&session, args, &selector, non_interactive).await?;
    if session.mode == OutputMode::Json {
        let source = JsonSource {
            build_url: replay.source.build_url.clone(),
            build_number: replay.source.build_number,
        };
        if !follow {
            let started = replay.started.unwrap_or_else(|| TriggerBuildResult {
                job_url: Some(replay.source.job_url.clone()),
                ..TriggerBuildResult::default()
            });
            emit_json_success(
                "replay",
                &ReplayReceipt {
                    source,
                    target: json_trigger_target(&started),
                    result: None,
                },
            );
            return Ok(0);
        }
        let (target, result) = wait_for_replay(ctx, &session, &replay).await?;
        let code = if result == "SUCCESS" {
            0
        } else {
            exit_code_for_build_result(&result)
        };
        emit_json_success(
            "replay",
            &ReplayReceipt {
                source,
                target: json_trigger_target(&target),
                result: Some(result),
            },
        );
        return Ok(code);
    }
    print_replay_result(&replay);
    if follow {
        return follow_replay(ctx, &session, &replay).await;
    }
    Ok(0)
}

fn validate_options(
    args: &ReplayArgs,
    selector: &SelectorArgs,
    print_script: bool,
    follow: bool,
    json: bool,
) -> Result<(), CliError> {
    let printing = print_script || args.print_loaded.is_some();
    let submitting = args.script.is_some() || !args.loaded.is_empty();
    if print_script && args.print_loaded.is_some() {
        return Err(invalid_usage(
            "Pass either --print-script or --print-loaded, not both.",
        ));
    }
    if printing && submitting {
        return Err(invalid_usage(
            "--print-script and --print-loaded only read; do not combine them with --script or --loaded.",
        ));
    }
    if printing && (follow || json) {
        return Err(invalid_usage(
            "--print-script and --print-loaded write the raw script; do not combine them with --follow or --json.",
        ));
    }
    if !printing && !submitting {
        return Err(invalid_usage(
            "Pass --script <file> to replay with an edited script, or --print-script to read the build's script.",
        ));
    }
    let build_url = selector
        .build_url
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();
    if selector.build.is_none() && build_url.is_empty() {
        return Err(invalid_usage(
            "Replay needs an exact build: pass --build <n|alias> with the job, or --build-url.",
        ));
    }
    Ok(())
}

fn invalid_usage(message: &str) -> CliError {
    CliError::usage(
        message,
        vec![
            "Example: jenkins-cli replay --job api --build 25 --print-script > Jenkinsfile"
                .to_string(),
            "Then: jenkins-cli replay --job api --build 25 --script Jenkinsfile --follow"
                .to_string(),
        ],
    )
}

async fn resolve_replay_target(
    session: &Session,
    selector: &SelectorArgs,
    non_interactive: bool,
) -> Result<ReplayTarget, CliError> {
    match resolve_build_selector(session, selector, non_interactive).await? {
        ResolvedTarget::Build {
            job_url,
            job_label,
            build_url,
            build_number,
        } => Ok(ReplayTarget {
            job_url,
            job_label,
            build_url,
            build_number: build_number as i64,
        }),
        _ => Err(invalid_usage("Replay needs an exact build.")),
    }
}

async fn submit_replay(
    session: &Session,
    args: &ReplayArgs,
    selector: &SelectorArgs,
    non_interactive: bool,
) -> Result<Replay, CliError> {
    assert_protected_mutation_allowed(&session.env)?;
    // Local files are read before Jenkins is contacted so a typo fails fast.
    let main_script = args
        .script
        .as_deref()
        .map(|path| read_script_file(path, "--script"))
        .transpose()?;
    let replacements = read_loaded_replacements(&args.loaded)?;

    let client = &session.client;
    let source = resolve_replay_target(session, selector, non_interactive).await?;
    let original = client.get_replay_scripts(&source.build_url).await?;
    // A name the build never loaded fails before anything is posted.
    for name in replacements.keys() {
        loaded_script(&original, name, &source)?;
    }
    let mut loaded_scripts = original.loaded_scripts.clone();
    for (name, text) in &replacements {
        loaded_scripts.insert(name.clone(), text.clone());
    }
    let scripts = ReplayScripts {
        main_script: main_script.unwrap_or_else(|| original.main_script.clone()),
        loaded_scripts,
    };
    let edited = scripts.main_script != original.main_script
        || replacements
            .iter()
            .any(|(name, text)| original.loaded_scripts.get(name) != Some(text));

    // Build numbers and queue ids only grow, so anything newer than these
    // baselines was created after the POST.
    let (last_build, queue_items) = tokio::join!(
        client.get_last_build(&source.job_url),
        client.list_queue_items()
    );
    let after_build_number = last_build?.map_or(source.build_number, |last| last.build_number);
    let after_queue_id = queue_items?.iter().map(|item| item.id).fold(0, i64::max);

    let submission = client
        .replay_build(&source.build_url, &source.job_url, &scripts)
        .await?;
    let started = match &submission {
        PostSubmission::Accepted => {
            locate_replayed_build(session, &source, after_build_number, after_queue_id).await?
        }
        // A Jenkins-authored 4xx proves nothing was queued.
        PostSubmission::Rejected {
            http_status,
            detail,
            kind: RejectionKind::HttpError,
        } if *http_status < 500 => {
            return Err(rejection_error(*http_status, detail.as_deref(), &source));
        }
        // The replay may still have run; only its build proves it did.
        PostSubmission::Rejected {
            http_status,
            detail,
            ..
        } => {
            let started =
                locate_replayed_build(session, &source, after_build_number, after_queue_id).await?;
            if started.is_none() {
                return Err(rejection_error(*http_status, detail.as_deref(), &source));
            }
            started
        }
        PostSubmission::Unconfirmed { reason } => {
            let started =
                locate_replayed_build(session, &source, after_build_number, after_queue_id).await?;
            if started.is_none() {
                return Err(unknown_outcome_error(reason, &source));
            }
            started
        }
    };
    record_recent_job(
        &session.cache_dir,
        &session.env.jenkins_url,
        &source.job_url,
    )
    .await;
    Ok(Replay {
        source,
        edited,
        started,
    })
}

fn read_script_file(path: &str, flag: &str) -> Result<String, CliError> {
    let from_stdin = path == "-";
    let read = if from_stdin {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).map(|_| text)
    } else {
        std::fs::read_to_string(path)
    };
    let script = read.map_err(|error| {
        CliError::usage(
            format!("Cannot read {flag} file {path}."),
            vec![error.to_string()],
        )
    })?;
    // Jenkins would run an empty script as a build that does nothing.
    if script.trim().is_empty() {
        let source = if from_stdin { "from stdin" } else { path };
        return Err(CliError::usage(
            format!("The {flag} script {source} is empty."),
            vec![
                "Print the original with --print-script, edit it, and pass that file.".to_string(),
            ],
        ));
    }
    Ok(script)
}

fn read_loaded_replacements(values: &[String]) -> Result<IndexMap<String, String>, CliError> {
    let mut replacements = IndexMap::new();
    for value in values {
        let parsed = value
            .split_once('=')
            .map(|(name, path)| (name.trim(), path.trim()))
            .filter(|(name, path)| !name.is_empty() && !path.is_empty());
        let Some((name, path)) = parsed else {
            return Err(invalid_usage(&format!(
                "Invalid --loaded value \"{value}\"; use NAME=file."
            )));
        };
        if path == "-" {
            return Err(invalid_usage(
                "--loaded cannot read stdin; pass a file path.",
            ));
        }
        replacements.insert(name.to_string(), read_script_file(path, "--loaded")?);
    }
    Ok(replacements)
}

fn loaded_script<'a>(
    scripts: &'a ReplayScripts,
    name: &str,
    target: &ReplayTarget,
) -> Result<&'a str, CliError> {
    if let Some(script) = scripts.loaded_scripts.get(name) {
        return Ok(script);
    }
    let names: Vec<&str> = scripts.loaded_scripts.keys().map(String::as_str).collect();
    Err(CliError::new(
        ErrorCode::ReplayScriptNotFound,
        format!(
            "Build {} #{} did not load a script named \"{name}\".",
            target.job_label, target.build_number
        ),
        vec![if names.is_empty() {
            "The build loaded no scripts; only --script can be replaced.".to_string()
        } else {
            format!("Loaded scripts: {}.", names.join(", "))
        }],
    ))
}

/// Jenkins does not say which build a replay queued, so look for a build or
/// queue item newer than the baselines whose cause is a replay of `source`.
async fn locate_replayed_build(
    session: &Session,
    source: &ReplayTarget,
    after_build_number: i64,
    after_queue_id: i64,
) -> Result<Option<TriggerBuildResult>, CliError> {
    let deadline = Instant::now() + Duration::from_millis(LOCATE_TIMEOUT_MS);
    loop {
        let found = session
            .client
            .find_replayed_build(
                &source.job_url,
                source.build_number,
                after_build_number,
                after_queue_id,
            )
            .await?;
        if found.is_some() || Instant::now() >= deadline {
            return Ok(found);
        }
        tokio::time::sleep(Duration::from_millis(LOCATE_POLL_MS)).await;
    }
}

fn rejection_error(http_status: u16, detail: Option<&str>, source: &ReplayTarget) -> CliError {
    let label = format!("{} #{}", source.job_label, source.build_number);
    let detail = detail.map_or(".".to_string(), |detail| format!(": {detail}"));
    match http_status {
        403 => CliError::new(
            ErrorCode::ReplayPermissionDenied,
            format!("Jenkins refused to replay {label}{detail}"),
            vec!["Replay needs the Run/Replay permission, which Job/Configure implies. A Pipeline that runs outside the Groovy sandbox also needs Overall/Administer.".to_string()],
        ),
        404 => CliError::new(
            ErrorCode::ReplayUnavailable,
            format!("Build {label} has no Replay page."),
            vec!["Replay works only for Pipeline builds, of a job that is enabled, with the Job/Build permission.".to_string()],
        ),
        _ => CliError::new(
            ErrorCode::ReplayRejected,
            format!("Jenkins rejected the replay of {label} with HTTP {http_status}{detail}"),
            vec!["Nothing was queued. Fix the cause and run the replay again.".to_string()],
        ),
    }
}

fn unknown_outcome_error(reason: &str, source: &ReplayTarget) -> CliError {
    CliError::new(
        ErrorCode::ReplayOutcomeUnknown,
        format!(
            "The replay of {} #{} could not be confirmed: {reason}",
            source.job_label, source.build_number
        ),
        vec![format!(
            "No replayed build appeared within {}s, but Jenkins may still start one. Check before replaying again: jenkins-cli history --job-url {}",
            LOCATE_TIMEOUT_MS / 1000,
            source.job_url
        )],
    )
}

fn print_replay_result(replay: &Replay) {
    let source = &replay.source;
    print_ok(&format!(
        "Replaying {} #{} with {} scripts. Parameters are copied from #{}.",
        source.job_label,
        source.build_number,
        if replay.edited {
            "edited"
        } else {
            "its original"
        },
        source.build_number
    ));
    let started = replay.started.as_ref();
    if let Some(build_url) = started.and_then(|s| s.build_url.as_deref()) {
        print_ok(&format!("Build started at {build_url}."));
    } else if let Some(queue_url) = started.and_then(|s| s.queue_url.as_deref()) {
        print_ok(&format!("Build queued at {queue_url}."));
    } else {
        print_warning(&format!(
            "Jenkins accepted the replay, but its build did not appear within {}s. Find it with: jenkins-cli history --job-url {}",
            LOCATE_TIMEOUT_MS / 1000,
            source.job_url
        ));
    }
}

fn not_found_to_follow(source: &ReplayTarget) -> CliError {
    CliError::new(
        ErrorCode::NoActiveBuild,
        "The replayed build cannot be followed because it was not found.",
        vec![format!(
            "Find it with: jenkins-cli history --job-url {}",
            source.job_url
        )],
    )
}

async fn follow_replay(ctx: &Context, session: &Session, replay: &Replay) -> Result<u8, CliError> {
    let started = replay.started.as_ref();
    let build_url = match started.and_then(|s| s.build_url.clone()) {
        Some(build_url) => build_url,
        None => match started.and_then(|s| s.queue_url.as_deref()) {
            Some(queue_url) => {
                wait_for_queued_build(session, queue_url, DEFAULT_LOG_POLL_MS).await?
            }
            None => return Err(not_found_to_follow(&replay.source)),
        },
    };
    let code = follow_build(ctx, session, &build_url).await?;
    let status = session.client.get_build_status(&build_url).await?;
    if status.building {
        // Following stopped early; logs already chose the exit code.
        return Ok(code);
    }
    let result = status.result.unwrap_or_else(|| "UNKNOWN".to_string());
    let number = status
        .build_number
        .map_or("?".to_string(), |number| number.to_string());
    print_ok(&format!("Build #{number} finished: {result}."));
    // Ctrl+C during the last log read keeps 130 even when the build then ends.
    if code == 0 && result != "SUCCESS" {
        return Ok(exit_code_for_build_result(&result));
    }
    Ok(code)
}

async fn wait_for_replay(
    ctx: &Context,
    session: &Session,
    replay: &Replay,
) -> Result<(TriggerBuildResult, String), CliError> {
    let Some(started) = &replay.started else {
        return Err(not_found_to_follow(&replay.source));
    };
    let job_url = Some(replay.source.job_url.clone());
    let target = match (&started.build_url, &started.queue_url) {
        (Some(build_url), _) => FollowTarget::Build {
            job_url,
            build_url: build_url.clone(),
            build_number: started.build_number,
        },
        (None, Some(queue_url)) => FollowTarget::Queue {
            queue_url: queue_url.clone(),
            job_url,
        },
        (None, None) => FollowTarget::Job {
            job_url: replay.source.job_url.clone(),
        },
    };
    let waited = wait_for_build(
        ctx,
        session,
        &replay.source.job_label,
        target,
        &WaitOptions {
            interval_ms: None,
            timeout_ms: None,
            spinner: false,
            suppress_output: true,
        },
    )
    .await?;
    let target = TriggerBuildResult {
        build_url: waited.build_url.or_else(|| started.build_url.clone()),
        build_number: waited.build_number.or(started.build_number),
        ..started.clone()
    };
    Ok((target, waited.result))
}
