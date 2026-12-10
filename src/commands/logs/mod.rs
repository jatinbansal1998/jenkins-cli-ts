//! `logs`: print or follow a build's console, a Pipeline stage's node logs,
//! or a JSONL stream of either. Ported from `src/commands/logs.ts`.

pub mod filters;
pub mod pipeline;

use std::collections::VecDeque;

use chrono::Utc;
use fancy_regex::Regex;
use indexmap::IndexMap;

use super::{job_query, non_interactive};
use crate::cli::args::{GlobalArgs, flag};
use crate::cli::commands::LogsArgs;
use crate::context::Context;
use crate::error::{CliError, EXIT_INTERRUPTED, ErrorCode};
use crate::interrupt::CancelSignal;
use crate::jenkins::client::{HistoryWindow, JenkinsClient};
use crate::jenkins::models::{BuildStatus, ConsoleChunk};
use crate::output::{
    JsonLogEvent, JsonLogIdentity, emit_json_log_event, print_hint, print_warning, write_stdout,
};
use crate::prompts::{self, PromptOption, Text};
use crate::session::{Session, is_interactive};
use crate::targets::{ResolvedTarget, SelectorArgs, parse_build_selection, resolve_build_selector};
use crate::util::parse_duration_ms;
use crate::watch::JenkinsOutage;
use filters::{
    count_complete_lines, filter_timestamped_log, is_since_duration, parse_since_cutoff,
    parse_tail, parse_timestamp_response, split_log_lines, strip_line_ending, tail_log_lines,
    timestamp_capability_error, transform_log_line,
};
use pipeline::{
    PipelineLogIdentity, PipelineLogResolver, PipelineLogSelection, PipelineLogSelector,
    PipelineLogSource, is_settled_pipeline_status,
};

pub const DEFAULT_LOG_POLL_MS: u64 = 1_000;
/// Builds offered by the interactive build picker.
const INTERACTIVE_HISTORY_LIMIT: u64 = 10;
/// X-More-Data stays true for as long as a build writes, so without a floor
/// a busy log is re-read back to back. One read returns everything written so
/// far, so catch-up is still a single request.
pub const MIN_CHUNK_INTERVAL_MS: u64 = 200;
const TAIL_WINDOW_BYTES: u64 = 64 * 1024;

/// The options after validation, with the follow default applied.
struct Effective {
    follow: bool,
    tail: Option<usize>,
    since: Option<String>,
    stage: Option<String>,
    stage_id: Option<String>,
    failed: bool,
    plain: bool,
    /// Off a terminal Jenkins' hidden console notes are only noise.
    strip_notes: bool,
    no_timestamps: bool,
    grep: Option<Regex>,
    context: usize,
}

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &LogsArgs) -> Result<u8, CliError> {
    let jsonl = flag(args.jsonl, args.no_jsonl) == Some(true);
    let session = Session::open(ctx, global, "logs", is_interactive(ctx, global, jsonl))?;
    run_with(ctx, &session, global, args).await
}

/// `run` on an open session, as the interactive menus call it.
pub async fn run_with(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    args: &LogsArgs,
) -> Result<u8, CliError> {
    let jsonl = flag(args.jsonl, args.no_jsonl) == Some(true);
    let non_interactive = non_interactive(ctx, global) || jsonl;
    let mut effective = validate_options(ctx, args, jsonl)?;
    let poll_ms = match args.poll.as_deref().filter(|poll| !poll.trim().is_empty()) {
        Some(poll) => parse_duration_ms(poll, "--poll")?,
        None => DEFAULT_LOG_POLL_MS,
    };
    if poll_ms == 0 {
        return Err(CliError::usage(
            "Invalid --poll value.",
            vec!["Use an interval greater than 0ms (e.g. --poll 1s).".to_string()],
        ));
    }

    let interactive = !non_interactive && ctx.stdin_is_tty && ctx.stdout_is_tty;
    // A cancelled prompt ends the command quietly, as in TS.
    let Some((build_url, job_label)) =
        resolve_log_target(session, args, non_interactive, interactive, poll_ms).await?
    else {
        return Ok(0);
    };
    let status = session.client.get_build_status(&build_url).await?;
    if interactive {
        let has_explicit_mode = effective.tail.is_some()
            || effective.since.is_some()
            || effective.stage.is_some()
            || effective.stage_id.is_some()
            || effective.failed
            || effective.plain
            || effective.no_timestamps
            || effective.grep.is_some();
        if !has_explicit_mode && !choose_log_view(session, &build_url, &mut effective).await? {
            return Ok(0);
        }
        if status.building && flag(args.follow, args.no_follow).is_none() {
            match prompts::confirm(
                "This build is running. Continue following new log output?",
                true,
            )? {
                Some(follow) => effective.follow = follow,
                None => return Ok(0),
            }
        }
    }

    stream_build_logs(
        session,
        &build_url,
        &job_label,
        &effective,
        poll_ms,
        jsonl,
        non_interactive,
        status,
    )
    .await
}

/// Follows a build `replay` started, as `logs --build-url <url> --follow
/// --non-interactive` would.
pub async fn follow_build(
    ctx: &Context,
    session: &Session,
    build_url: &str,
) -> Result<u8, CliError> {
    let selector = SelectorArgs {
        build_url: Some(build_url.to_string()),
        ..SelectorArgs::default()
    };
    let (build_url, job_label) = match resolve_build_selector(session, &selector, true).await? {
        ResolvedTarget::Build {
            build_url,
            job_label,
            build_number,
            ..
        } => (build_url, format!("{job_label} #{build_number}")),
        _ => (build_url.to_string(), build_url.to_string()),
    };
    let status = session.client.get_build_status(&build_url).await?;
    let effective = Effective {
        follow: true,
        tail: None,
        since: None,
        stage: None,
        stage_id: None,
        failed: false,
        plain: false,
        strip_notes: !ctx.stdout_is_tty,
        no_timestamps: false,
        grep: None,
        context: 0,
    };
    stream_build_logs(
        session,
        &build_url,
        &job_label,
        &effective,
        DEFAULT_LOG_POLL_MS,
        false,
        true,
        status,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn stream_build_logs(
    session: &Session,
    build_url: &str,
    job_label: &str,
    effective: &Effective,
    poll_ms: u64,
    jsonl: bool,
    non_interactive: bool,
    status: BuildStatus,
) -> Result<u8, CliError> {
    let mut output = LogOutput::new(jsonl, effective);
    if !jsonl {
        print_hint(&format!("Reading logs for {job_label}."));
    }
    let cancel = CancelSignal::listen();
    let pipeline = effective.stage.is_some() || effective.stage_id.is_some() || effective.failed;
    let streamed = if pipeline && effective.since.is_some() {
        Err(timestamp_capability_error(
            "Jenkins Pipeline node logs do not expose per-line timestamps.",
        ))
    } else if pipeline {
        stream_pipeline_logs(
            &session.client,
            build_url,
            effective,
            poll_ms,
            &mut output,
            &cancel,
            status,
        )
        .await
    } else {
        stream_whole_build_logs(
            &session.client,
            build_url,
            effective,
            poll_ms,
            &mut output,
            &cancel,
            status,
        )
        .await
    };
    // Drains a buffered partial line on paths that never reach `complete`.
    output.flush();
    drop(cancel);

    if streamed? {
        if !jsonl {
            print_hint("Stopped local log following; the Jenkins build was not cancelled.");
        }
        if non_interactive {
            return Ok(EXIT_INTERRUPTED);
        }
    }
    Ok(0)
}

fn validate_options(ctx: &Context, args: &LogsArgs, jsonl: bool) -> Result<Effective, CliError> {
    let present = |value: &Option<String>| value.clone().filter(|text| !text.is_empty());
    let stage = present(&args.stage);
    let stage_id = present(&args.stage_id);
    let failed = flag(args.failed, args.no_failed) == Some(true);
    let plain = flag(args.plain, args.no_plain) == Some(true);
    // `timestamps` defaults to true, so `--no-timestamps` is read directly:
    // `overrides_with` resets the positive flag to that default.
    let no_timestamps = args.no_timestamps;
    let selectors = [stage.is_some(), stage_id.is_some(), failed]
        .iter()
        .filter(|set| **set)
        .count();
    if selectors > 1 {
        return Err(CliError::new(
            ErrorCode::InvalidLogSelector,
            "--stage, --stage-id, and --failed are mutually exclusive.",
            vec!["Choose exactly one Pipeline log selector.".to_string()],
        ));
    }
    if jsonl && (plain || no_timestamps || args.grep.is_some()) {
        return Err(CliError::usage(
            "Cannot combine --jsonl with --plain, --no-timestamps, or --grep.",
            vec![
                "The JSONL stream reports raw console text with exact byte offsets.".to_string(),
                "Filter it downstream (for example with jq), or drop --jsonl.".to_string(),
            ],
        ));
    }
    let tail = args.tail.map(parse_tail).transpose()?;
    if args
        .since
        .as_deref()
        .is_some_and(|since| since.trim().is_empty())
    {
        return Err(CliError::usage(
            "Invalid --since value.",
            vec!["Use a duration like 30m or an ISO-8601 timestamp.".to_string()],
        ));
    }
    // fancy-regex, not `regex`: JavaScript patterns may use look-around and
    // back-references, which `regex` rejects.
    let grep = match args.grep.as_deref() {
        Some(pattern) => Some(Regex::new(pattern).map_err(|error| {
            CliError::usage(
                format!("Invalid --grep regular expression \"{pattern}\"."),
                vec![error.to_string()],
            )
        })?),
        None => None,
    };
    let context = match args.context {
        None => 0,
        Some(context) => {
            if context.fract() != 0.0 || !(0.0..=9_007_199_254_740_991.0).contains(&context) {
                return Err(CliError::usage(
                    "Invalid --context value.",
                    vec![
                        "Provide a non-negative integer number of lines, for example --context 2."
                            .to_string(),
                    ],
                ));
            }
            if grep.is_none() {
                return Err(CliError::usage(
                    "--context requires --grep.",
                    vec!["Provide a regular expression with --grep <regex>.".to_string()],
                ));
            }
            context as usize
        }
    };
    Ok(Effective {
        follow: flag(args.follow, args.no_follow).unwrap_or(ctx.stdout_is_tty),
        tail,
        since: present(&args.since),
        stage,
        stage_id,
        failed,
        plain,
        strip_notes: !ctx.stdout_is_tty,
        no_timestamps,
        grep,
        context,
    })
}

/// Full log, last lines, the failed section or one stage; `false` when the
/// user backed out.
async fn choose_log_view(
    session: &Session,
    build_url: &str,
    effective: &mut Effective,
) -> Result<bool, CliError> {
    let pipeline = session.client.get_pipeline_info(build_url, false).await?;
    let stages = pipeline.and_then(|info| info.stages).unwrap_or_default();
    let mut options = vec![
        PromptOption::new("full", "Full logs"),
        PromptOption::new("tail", "Last N lines"),
    ];
    if !stages.is_empty() {
        options.push(PromptOption::new("failed", "Failed section"));
        options.push(PromptOption::new("stage", "Pipeline stage"));
    }
    let Some(mode) = prompts::select("Choose log view", &options, None)? else {
        return Ok(false);
    };
    match mode.as_str() {
        "tail" => {
            let Some(value) = prompts::text(Text {
                message: "Number of existing lines",
                default: Some("100"),
                ..Text::default()
            })?
            else {
                return Ok(false);
            };
            effective.tail = Some(parse_tail(value.trim().parse().unwrap_or(f64::NAN))?);
        }
        "failed" => effective.failed = true,
        "stage" => {
            let options: Vec<PromptOption> = stages
                .iter()
                .map(|stage| {
                    let id = stage.id.clone().unwrap_or_default();
                    let name = stage.name.clone().unwrap_or_else(|| format!("Stage {id}"));
                    PromptOption::new(&id, format!("{name} (id {id})"))
                })
                .collect();
            let Some(stage_id) = prompts::select("Select a Pipeline stage", &options, None)? else {
                return Ok(false);
            };
            effective.stage_id = Some(stage_id);
        }
        _ => {}
    }
    Ok(true)
}

/// The build to read and how to name it in the "Reading logs" hint; `None`
/// when the user backed out of the build picker.
async fn resolve_log_target(
    session: &Session,
    args: &LogsArgs,
    non_interactive: bool,
    interactive: bool,
    poll_ms: u64,
) -> Result<Option<(String, String)>, CliError> {
    let selector = SelectorArgs {
        job: job_query(&args.job)?,
        job_url: args.job.job_url.clone(),
        build: parse_build_selection(args.build.build.as_deref())?,
        build_url: args.build_url.build_url.clone(),
        queue_url: args.queue_url.queue_url.clone(),
        allow_queue: true,
        ..SelectorArgs::default()
    };
    match resolve_build_selector(session, &selector, non_interactive).await? {
        ResolvedTarget::Build {
            build_url,
            job_label,
            build_number,
            ..
        } => Ok(Some((build_url, format!("{job_label} #{build_number}")))),
        ResolvedTarget::Queue { queue_url, .. } => {
            let build_url = wait_for_queued_build(&session.client, &queue_url, poll_ms).await?;
            Ok(Some((build_url.clone(), build_url)))
        }
        ResolvedTarget::Job(target) => {
            let no_builds = || {
                CliError::new(
                    ErrorCode::NoBuilds,
                    format!("No builds found for {}.", target.job_label),
                    vec!["Trigger a build first, then run logs again.".to_string()],
                )
            };
            if interactive {
                return pick_build(session, &target.job_url, &target.job_label, no_builds).await;
            }
            match session.client.get_last_build(&target.job_url).await? {
                Some(last) => Ok(Some((last.build_url, target.job_label))),
                None => Err(no_builds()),
            }
        }
    }
}

/// The job's recent builds to choose from, latest first.
async fn pick_build(
    session: &Session,
    job_url: &str,
    job_label: &str,
    no_builds: impl Fn() -> CliError,
) -> Result<Option<(String, String)>, CliError> {
    let page = session
        .client
        .list_build_history(
            job_url,
            HistoryWindow {
                offset: 0,
                limit: INTERACTIVE_HISTORY_LIMIT,
            },
        )
        .await?;
    if page.builds.is_empty() {
        return Err(no_builds());
    }
    let options: Vec<PromptOption> = page
        .builds
        .iter()
        .enumerate()
        .map(|(index, build)| {
            let prefix = if build.building {
                "Running"
            } else if index == 0 {
                "Latest"
            } else {
                "Recent"
            };
            let result = if build.building {
                "running".to_string()
            } else {
                build
                    .result
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string())
            };
            let number = build
                .build_number
                .map_or("?".to_string(), |number| number.to_string());
            PromptOption::new(
                build.build_url.clone().unwrap_or_default(),
                format!("{prefix}: #{number} ({result})"),
            )
        })
        .collect();
    let message = format!("Select a build for {job_label}");
    let Some(selected) = prompts::select(&message, &options, None)? else {
        return Ok(None);
    };
    let Some(build) = page
        .builds
        .iter()
        .find(|build| build.build_url.as_deref() == Some(selected.as_str()))
    else {
        return Err(CliError::new(
            ErrorCode::BuildNotFound,
            "Selected build is no longer available.",
            vec![],
        ));
    };
    let number = build
        .build_number
        .map_or("?".to_string(), |number| number.to_string());
    Ok(Some((selected.clone(), format!("{job_label} #{number}"))))
}

/// Polls a queue item until Jenkins starts its build. Ctrl-C here exits like
/// any other command: no log is being followed yet.
pub async fn wait_for_queued_build(
    client: &JenkinsClient,
    queue_url: &str,
    poll_ms: u64,
) -> Result<String, CliError> {
    let mut outage = JenkinsOutage::new(Some(poll_ms));
    loop {
        let queue_build = match client.get_queue_build(queue_url).await {
            Ok(queue_build) => queue_build,
            Err(error) => {
                let delay = outage.retry_delay_ms(error, &mut print_warning)?;
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                continue;
            }
        };
        outage.recovered(&mut print_warning);
        if let Some(queue_build) = queue_build {
            if let Some(build_url) = queue_build.build_url {
                return Ok(build_url);
            }
            if queue_build.cancelled {
                return Err(CliError::new(
                    ErrorCode::NoActiveBuild,
                    format!("Queue item {queue_url} was cancelled before its build started."),
                    vec![],
                ));
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(poll_ms)).await;
    }
}

/// `complete.result`: absent while building, else Jenkins' result or null.
fn final_result(status: &BuildStatus) -> Option<Option<String>> {
    if status.building {
        None
    } else {
        Some(status.result.clone())
    }
}

async fn stream_whole_build_logs(
    client: &JenkinsClient,
    build_url: &str,
    effective: &Effective,
    poll_ms: u64,
    output: &mut LogOutput,
    cancel: &CancelSignal,
    initial: BuildStatus,
) -> Result<bool, CliError> {
    let source = LogSource::Build(build_url.to_string());
    let mut offset = 0;
    // X-More-Data stays true until Jenkins closes the log, so the follow loop
    // asks for build status only once the log says it is finished.
    let mut log_open = true;
    output.start(
        initial.build_url.as_deref().unwrap_or(build_url),
        initial.build_number,
        offset,
        None,
    );

    let snapshot = if let Some(since) = &effective.since {
        Some(read_since_snapshot(client, build_url, since, initial.building, cancel).await?)
    } else if let Some(tail) = effective.tail {
        Some(read_tail_snapshot(client, build_url, tail, output, cancel).await?)
    } else {
        None
    };
    if let Some(snapshot) = snapshot {
        if snapshot.cancelled {
            return Ok(true);
        }
        offset = snapshot.offset;
        log_open = snapshot.has_more;
        if !snapshot.text.is_empty() {
            let event = ChunkEvent {
                text: snapshot.text,
                offset: snapshot.skipped_bytes,
                next_offset: offset,
                more: effective.follow || snapshot.has_more,
                identity: None,
            };
            match effective.tail {
                Some(tail) => output.chunk_tail(event, tail),
                None => output.chunk(event),
            }
        }
    } else if !effective.follow {
        let streamed =
            read_available_chunks(client, &source, offset, cancel, &mut |chunk, start| {
                output.chunk(ChunkEvent {
                    text: chunk.text.clone(),
                    offset: start,
                    next_offset: chunk.next_start,
                    more: chunk.has_more,
                    identity: None,
                });
            })
            .await?;
        if streamed.cancelled {
            return Ok(true);
        }
        offset = streamed.offset;
        log_open = streamed.has_more;
    }

    let mut outage = JenkinsOutage::new(Some(poll_ms));
    // Without a snapshot, the first pass reads the log written so far, so an
    // outage during that catch-up is retried too.
    if effective.follow {
        // Only a finished build or Ctrl-C ends the loop; both return.
        loop {
            if cancel.is_cancelled() {
                return Ok(true);
            }
            let attempt: Result<Option<bool>, CliError> = async {
                // A proxy that strips X-More-Data makes every read look final; the
                // status check then keeps the loop going while the build runs.
                if !log_open {
                    let status = client.get_build_status(build_url).await?;
                    if !status.building {
                        outage.recovered(&mut print_warning);
                        output.complete(
                            status.build_url.as_deref().unwrap_or(build_url),
                            offset,
                            Some(status.result.clone()),
                            None,
                        );
                        return Ok(Some(false));
                    }
                }
                let streamed =
                    read_available_chunks(client, &source, offset, cancel, &mut |chunk, start| {
                        output.chunk(ChunkEvent {
                            text: chunk.text.clone(),
                            offset: start,
                            next_offset: chunk.next_start,
                            more: true,
                            identity: None,
                        });
                        // A read that fails later resumes after the output emitted so far.
                        offset = chunk.next_start;
                    })
                    .await?;
                if streamed.cancelled {
                    return Ok(Some(true));
                }
                offset = streamed.offset;
                log_open = streamed.has_more;
                Ok(None)
            }
            .await;
            match attempt {
                Ok(Some(cancelled)) => return Ok(cancelled),
                Ok(None) => {}
                Err(error) => {
                    let delay = outage.retry_delay_ms(error, &mut print_warning)?;
                    if wait_for_poll(delay, cancel).await {
                        return Ok(true);
                    }
                    continue;
                }
            }
            outage.recovered(&mut print_warning);
            if wait_for_poll(poll_ms, cancel).await {
                return Ok(true);
            }
        }
    }

    let status = client.get_build_status(build_url).await?;
    output.complete(
        status.build_url.as_deref().unwrap_or(build_url),
        offset,
        final_result(&status),
        None,
    );
    Ok(false)
}

/// One node log being read, keyed by node id in insertion order.
struct SourceState {
    source: PipelineLogSource,
    offset: u64,
    complete_emitted: bool,
    /// Read to the end after the node finished; later polls skip it.
    drained: bool,
}

fn merge_sources(states: &mut IndexMap<String, SourceState>, sources: Vec<PipelineLogSource>) {
    for source in sources {
        match states.get_mut(&source.identity.node_id) {
            Some(existing) => existing.source = source,
            None => {
                states.insert(
                    source.identity.node_id.clone(),
                    SourceState {
                        source,
                        offset: 0,
                        complete_emitted: false,
                        drained: false,
                    },
                );
            }
        }
    }
}

fn selection_identity(selection: &PipelineLogSelection) -> PipelineLogIdentity {
    PipelineLogIdentity {
        stage_id: selection.stage.id.clone(),
        stage_name: selection.stage.name.clone(),
        node_id: selection.selected.id.clone(),
        node_name: selection.selected.name.clone(),
        path: selection.selected.path.clone(),
    }
}

async fn stream_pipeline_logs(
    client: &JenkinsClient,
    build_url: &str,
    effective: &Effective,
    poll_ms: u64,
    output: &mut LogOutput,
    cancel: &CancelSignal,
    initial: BuildStatus,
) -> Result<bool, CliError> {
    let mut resolver = PipelineLogResolver::new(
        build_url,
        PipelineLogSelector {
            stage: effective.stage.clone(),
            stage_id: effective.stage_id.clone(),
            failed: effective.failed,
        },
    );
    let mut status = initial;
    let selection = resolver.resolve(client, status.stages.as_deref()).await?;
    let identity = selection_identity(&selection);
    output.start(
        status.build_url.as_deref().unwrap_or(build_url),
        status.build_number,
        0,
        Some(&identity),
    );
    if let Some(reason) = &selection.failure_reason {
        print_hint(&format!("Pipeline failure: {reason}"));
    }

    let mut states: IndexMap<String, SourceState> = IndexMap::new();
    merge_sources(&mut states, selection.sources);
    let mut emitted_bytes: u64 = 0;

    if let Some(tail) = effective.tail {
        let mut snapshot_text = String::new();
        for state in states.values_mut() {
            let snapshot = read_pipeline_source_snapshot(client, state, cancel).await?;
            if snapshot.cancelled {
                return Ok(true);
            }
            state.offset = snapshot.offset;
            snapshot_text.push_str(&snapshot.text);
        }
        if !snapshot_text.is_empty() {
            let bytes = snapshot_text.len() as u64;
            output.chunk_tail(
                ChunkEvent {
                    text: snapshot_text,
                    offset: 0,
                    next_offset: bytes,
                    more: effective.follow,
                    identity: Some(identity.clone()),
                },
                tail,
            );
            emitted_bytes = bytes;
        }
    } else if !effective.follow || !status.building {
        for state in states.values_mut() {
            let more = effective.follow;
            if stream_pipeline_source(client, state, cancel, more, &mut emitted_bytes, output)
                .await?
            {
                return Ok(true);
            }
        }
    }

    let mut outage = JenkinsOutage::new(Some(poll_ms));
    // Without a snapshot, the first pass reads the log written so far, so an
    // outage during that catch-up is retried too. Each later poll reads status
    // once; it carries the wfapi stage list too, so it doubles as the stage
    // discovery input.
    let mut caught_up = effective.tail.is_some();
    while effective.follow && status.building {
        if caught_up {
            if states
                .values()
                .any(|state| state.source.console_url.is_none())
            {
                return Err(CliError::new(
                    ErrorCode::PipelineStageLogUnavailable,
                    "Jenkins exposes only a completed Pipeline node log for this running build.",
                    vec!["Retry after the node completes, or omit --follow.".to_string()],
                ));
            }
            if wait_for_poll(poll_ms, cancel).await {
                return Ok(true);
            }
        }
        let attempt: Result<bool, CliError> = async {
            if caught_up {
                status = client.get_build_status(build_url).await?;
                let selection = resolver.resolve(client, status.stages.as_deref()).await?;
                merge_sources(&mut states, selection.sources);
            }
            // Read after the status check, so the final pass also catches
            // output written between the last poll and the build finishing.
            for state in states.values_mut() {
                if stream_pipeline_source(client, state, cancel, true, &mut emitted_bytes, output)
                    .await?
                {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        .await;
        match attempt {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(error) => {
                let delay = outage.retry_delay_ms(error, &mut print_warning)?;
                if wait_for_poll(delay, cancel).await {
                    return Ok(true);
                }
                continue;
            }
        }
        caught_up = true;
        outage.recovered(&mut print_warning);
    }

    output.complete(
        status.build_url.as_deref().unwrap_or(build_url),
        emitted_bytes,
        final_result(&status),
        Some(&identity),
    );
    Ok(false)
}

/// Emits a node's new text. Node offsets restart per node, so the stream's
/// offsets count bytes emitted across all nodes.
fn emit_pipeline_text(
    output: &mut LogOutput,
    emitted_bytes: &mut u64,
    text: &str,
    more: bool,
    identity: &PipelineLogIdentity,
) {
    let start = *emitted_bytes;
    *emitted_bytes += text.len() as u64;
    output.chunk(ChunkEvent {
        text: text.to_string(),
        offset: start,
        next_offset: *emitted_bytes,
        more,
        identity: Some(identity.clone()),
    });
}

/// Returns whether Ctrl-C stopped the read.
async fn stream_pipeline_source(
    client: &JenkinsClient,
    state: &mut SourceState,
    cancel: &CancelSignal,
    more: bool,
    emitted_bytes: &mut u64,
    output: &mut LogOutput,
) -> Result<bool, CliError> {
    let identity = state.source.identity.clone();
    if let Some(text) = state.source.complete_text.clone() {
        if !state.complete_emitted && !text.is_empty() {
            emit_pipeline_text(output, emitted_bytes, &text, more, &identity);
        }
        state.complete_emitted = true;
        state.offset = text.len() as u64;
        return Ok(false);
    }
    if state.drained {
        return Ok(false);
    }
    let settled_before_read = is_settled_pipeline_status(state.source.status.as_deref());
    let source = LogSource::Node(state.source.console_url.clone().unwrap_or_default());
    // A read that fails later resumes after the output emitted so far.
    let mut resume_offset = state.offset;
    let streamed = read_available_chunks(client, &source, state.offset, cancel, &mut |chunk, _| {
        emit_pipeline_text(output, emitted_bytes, &chunk.text, more, &identity);
        resume_offset = chunk.next_start;
    })
    .await;
    state.offset = resume_offset;
    let streamed = streamed?;
    state.offset = streamed.offset;
    state.drained = settled_before_read && !streamed.has_more && !streamed.cancelled;
    Ok(streamed.cancelled)
}

async fn read_pipeline_source_snapshot(
    client: &JenkinsClient,
    state: &mut SourceState,
    cancel: &CancelSignal,
) -> Result<Snapshot, CliError> {
    if let Some(text) = state.source.complete_text.clone() {
        state.complete_emitted = true;
        return Ok(Snapshot {
            offset: text.len() as u64,
            text,
            has_more: false,
            cancelled: false,
            skipped_bytes: 0,
        });
    }
    let source = LogSource::Node(state.source.console_url.clone().unwrap_or_default());
    read_snapshot(client, &source, cancel, 0).await
}

/// Where progressive log chunks come from.
enum LogSource {
    /// A build URL: its whole console.
    Build(String),
    /// A Pipeline node's console URL.
    Node(String),
}

async fn fetch_chunk(
    client: &JenkinsClient,
    source: &LogSource,
    start: u64,
) -> Result<ConsoleChunk, CliError> {
    match source {
        LogSource::Build(build_url) => client.get_console_chunk(build_url, start).await,
        LogSource::Node(console_url) => {
            client
                .get_pipeline_node_console_chunk(console_url, start)
                .await
        }
    }
}

/// A read of the log so far. `skipped_bytes` is where `text` starts when a
/// filter dropped the lines before it.
struct Snapshot {
    text: String,
    offset: u64,
    has_more: bool,
    cancelled: bool,
    skipped_bytes: u64,
}

/// Reads backwards from the end in growing windows, so the download is sized
/// to the requested lines rather than to the whole log. Returns whole lines,
/// at least `line_count` of them as `output` would show them unless the log
/// has fewer; the caller cuts the tail.
async fn read_tail_snapshot(
    client: &JenkinsClient,
    build_url: &str,
    line_count: usize,
    output: &LogOutput,
    cancel: &CancelSignal,
) -> Result<Snapshot, CliError> {
    let size = client.get_console_text_size(build_url).await?;
    let source = LogSource::Build(build_url.to_string());
    let mut window = TAIL_WINDOW_BYTES;
    loop {
        let start = size.saturating_sub(window);
        let snapshot = read_snapshot(client, &source, cancel, start).await?;
        if snapshot.cancelled {
            return Ok(snapshot);
        }
        // A window opening mid-log may cut its first line, so only the lines
        // after its first break count.
        let cut = match split_log_lines(&snapshot.text).first() {
            _ if start == 0 => 0,
            Some(first) if first.ends_with(['\n', '\r']) => first.len(),
            _ => snapshot.text.len(),
        };
        let whole_lines = &snapshot.text[cut..];
        if start == 0 || output.kept_line_count(whole_lines) >= line_count {
            return Ok(Snapshot {
                text: whole_lines.to_string(),
                skipped_bytes: start + cut as u64,
                ..snapshot
            });
        }
        window *= 4;
    }
}

/// The controller's clock for a relative `--since`, so a skewed local clock
/// does not shift the window; this machine's clock for an absolute time.
async fn controller_now(
    client: &JenkinsClient,
    build_url: &str,
    since: &str,
) -> Result<Option<i64>, CliError> {
    if !is_since_duration(since) {
        return Ok(Some(Utc::now().timestamp_millis()));
    }
    let response = client
        .get_console_timestamps(build_url, None, true, false)
        .await?;
    Ok(parse_timestamp_response(response.as_deref()))
}

async fn read_since_snapshot(
    client: &JenkinsClient,
    build_url: &str,
    since: &str,
    building: bool,
    cancel: &CancelSignal,
) -> Result<Snapshot, CliError> {
    let (log, now, timestamps) = if building {
        // A running log grows between requests. Only a snapshot ties the
        // offset that --follow resumes from to the line count the timestamps
        // cover.
        let log =
            read_snapshot(client, &LogSource::Build(build_url.to_string()), cancel, 0).await?;
        if log.cancelled {
            return Ok(log);
        }
        let complete_lines = count_complete_lines(&split_log_lines(&log.text)) as i64;
        let (now, timestamps) = tokio::try_join!(
            controller_now(client, build_url, since),
            client.get_console_timestamps(build_url, Some(complete_lines), false, true),
        )?;
        (log, now, timestamps)
    } else {
        // A finished log no longer changes, so the appendLog text alone
        // carries every line and the size probe gives the end offset.
        let (now, timestamps, size) = tokio::try_join!(
            controller_now(client, build_url, since),
            client.get_console_timestamps(build_url, None, false, true),
            client.get_console_text_size(build_url),
        )?;
        let log = Snapshot {
            text: String::new(),
            offset: size,
            has_more: false,
            cancelled: false,
            skipped_bytes: 0,
        };
        (log, now, timestamps)
    };
    let (Some(now), Some(timestamps)) = (now, timestamps) else {
        return Err(timestamp_capability_error(
            "Jenkins timestamp metadata is unavailable for this build.",
        ));
    };
    let filtered = filter_timestamped_log(&timestamps, parse_since_cutoff(since, now)?)?;
    Ok(Snapshot {
        text: filtered.text,
        skipped_bytes: filtered.skipped_bytes,
        ..log
    })
}

async fn read_snapshot(
    client: &JenkinsClient,
    source: &LogSource,
    cancel: &CancelSignal,
    start: u64,
) -> Result<Snapshot, CliError> {
    let mut offset = start;
    let mut text = String::new();
    loop {
        if cancel.is_cancelled() {
            return Ok(Snapshot {
                text,
                offset,
                has_more: false,
                cancelled: true,
                skipped_bytes: 0,
            });
        }
        let chunk = fetch_chunk(client, source, offset).await?;
        text.push_str(&chunk.text);
        let previous = offset;
        offset = chunk.next_start;
        if !chunk.has_more || (offset <= previous && chunk.text.is_empty()) {
            return Ok(Snapshot {
                text,
                offset,
                has_more: chunk.has_more,
                cancelled: false,
                skipped_bytes: 0,
            });
        }
        cancel.sleep(MIN_CHUNK_INTERVAL_MS).await;
    }
}

struct ChunkRead {
    offset: u64,
    has_more: bool,
    cancelled: bool,
}

/// Reads until Jenkins says the log has no more for now, handing each
/// non-empty chunk and its start offset to `on_chunk`.
async fn read_available_chunks(
    client: &JenkinsClient,
    source: &LogSource,
    offset: u64,
    cancel: &CancelSignal,
    on_chunk: &mut dyn FnMut(&ConsoleChunk, u64),
) -> Result<ChunkRead, CliError> {
    let mut offset = offset;
    loop {
        if cancel.is_cancelled() {
            return Ok(ChunkRead {
                offset,
                has_more: true,
                cancelled: true,
            });
        }
        let start = offset;
        let chunk = fetch_chunk(client, source, offset).await?;
        if !chunk.text.is_empty() {
            on_chunk(&chunk, start);
        }
        offset = chunk.next_start;
        if !chunk.has_more || (offset <= start && chunk.text.is_empty()) {
            return Ok(ChunkRead {
                offset,
                has_more: chunk.has_more,
                cancelled: false,
            });
        }
        cancel.sleep(MIN_CHUNK_INTERVAL_MS).await;
    }
}

/// Returns whether Ctrl-C ended the wait.
async fn wait_for_poll(ms: u64, cancel: &CancelSignal) -> bool {
    cancel.sleep(ms).await;
    cancel.is_cancelled()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChunkEvent {
    text: String,
    offset: u64,
    next_offset: u64,
    more: bool,
    identity: Option<PipelineLogIdentity>,
}

/// Where log events go: raw text on stdout, or JSONL events. `--plain`,
/// `--no-timestamps`, `--grep` and console-note stripping rewrite them line
/// by line first.
struct LogOutput {
    jsonl: bool,
    filter: Option<LineFilter>,
}

impl LogOutput {
    fn new(jsonl: bool, effective: &Effective) -> LogOutput {
        let filter = (effective.plain
            || effective.strip_notes
            || effective.no_timestamps
            || effective.grep.is_some())
        .then(|| LineFilter {
            plain: effective.plain,
            strip_notes: effective.strip_notes,
            no_timestamps: effective.no_timestamps,
            grep: effective.grep.clone(),
            context: effective.context,
            partials: IndexMap::new(),
            before: VecDeque::new(),
            after: 0,
            pending: Vec::new(),
        });
        LogOutput { jsonl, filter }
    }

    fn start(
        &self,
        build_url: &str,
        build_number: Option<i64>,
        offset: u64,
        identity: Option<&PipelineLogIdentity>,
    ) {
        if self.jsonl {
            emit_json_log_event(&JsonLogEvent::Start {
                build_url: build_url.to_string(),
                build_number: build_number.map(|number| number as u64),
                offset,
                stage: identity.map(json_identity),
            });
        }
    }

    fn chunk(&mut self, event: ChunkEvent) {
        let event = match &mut self.filter {
            Some(filter) => filter.chunk(event),
            None => Some(event),
        };
        if let Some(event) = event {
            emit_chunk(self.jsonl, &event);
        }
    }

    /// The last `count` lines of `event`, which is the command's first
    /// output. A filter that drops lines runs before the cut, so `--tail`
    /// counts the lines printed; such filters never reach JSONL, so the
    /// event's offsets do not matter there.
    fn chunk_tail(&mut self, event: ChunkEvent, count: usize) {
        let Some(filter) = self.filter.as_mut().filter(|filter| filter.drops_lines()) else {
            let tailed = tail_log_lines(&event.text, count);
            self.chunk(ChunkEvent {
                text: tailed.text,
                offset: event.offset + tailed.skipped_bytes,
                ..event
            });
            return;
        };
        let text = filter.filter_all(event.clone());
        let tailed = tail_log_lines(&text, count);
        if !tailed.text.is_empty() {
            emit_chunk(
                self.jsonl,
                &ChunkEvent {
                    text: tailed.text,
                    ..event
                },
            );
        }
    }

    /// How many lines of `text` the output would show, to size a `--tail`
    /// read.
    fn kept_line_count(&self, text: &str) -> usize {
        match self.filter.as_ref().filter(|filter| filter.drops_lines()) {
            // Only asked before any output, so a copy starts from the same
            // empty state as the filter.
            Some(filter) => split_log_lines(&filter.clone().filter_all(ChunkEvent {
                text: text.to_string(),
                offset: 0,
                next_offset: 0,
                more: false,
                identity: None,
            }))
            .len(),
            None => split_log_lines(text).len(),
        }
    }

    fn flush(&mut self) {
        let events = self
            .filter
            .as_mut()
            .map(LineFilter::flush)
            .unwrap_or_default();
        for event in events {
            emit_chunk(self.jsonl, &event);
        }
    }

    fn complete(
        &mut self,
        build_url: &str,
        offset: u64,
        result: Option<Option<String>>,
        identity: Option<&PipelineLogIdentity>,
    ) {
        self.flush();
        if self.jsonl {
            emit_json_log_event(&JsonLogEvent::Complete {
                build_url: build_url.to_string(),
                offset,
                result,
                stage: identity.map(json_identity),
            });
        }
    }
}

fn json_identity(identity: &PipelineLogIdentity) -> JsonLogIdentity {
    JsonLogIdentity {
        stage_id: identity.stage_id.clone(),
        stage_name: identity.stage_name.clone(),
        node_id: Some(identity.node_id.clone()),
        node_name: Some(identity.node_name.clone()),
        path: identity.path.clone(),
    }
}

fn emit_chunk(jsonl: bool, event: &ChunkEvent) {
    if jsonl {
        emit_json_log_event(&JsonLogEvent::Chunk {
            offset: event.offset,
            next_offset: event.next_offset,
            text: event.text.clone(),
            more: event.more,
            stage: event.identity.as_ref().map(json_identity),
        });
    } else if !event.text.is_empty() {
        write_stdout(&event.text);
    }
}

/// Line rewriting for output.
///
/// Pipeline streaming interleaves chunks from several node logs. A line
/// belongs to exactly one node, so partial-line assembly is keyed per node;
/// grep context is shared because within a stage every step is its own node
/// and context must span adjacent steps. Surviving lines are batched into one
/// chunk per incoming chunk, whose offsets span the source bytes of those
/// lines: from where the first one starts to where the last one ends, so a
/// line finished after another node's chunk spans that chunk too. JSONL gets
/// only filters that keep every line.
#[derive(Clone)]
struct LineFilter {
    plain: bool,
    strip_notes: bool,
    no_timestamps: bool,
    grep: Option<Regex>,
    context: usize,
    /// Per node: the line still being written, the offset it starts at,
    /// and the chunk it ended.
    partials: IndexMap<String, (String, u64, ChunkEvent)>,
    before: VecDeque<String>,
    after: usize,
    pending: Vec<String>,
}

impl LineFilter {
    fn drops_lines(&self) -> bool {
        self.plain || self.grep.is_some()
    }

    fn chunk(&mut self, event: ChunkEvent) -> Option<ChunkEvent> {
        let key = event
            .identity
            .as_ref()
            .map(|identity| identity.node_id.clone())
            .unwrap_or_default();
        let (mut text, offset) = match self.partials.shift_remove(&key) {
            Some((line, start, _)) => (line, start),
            None => (String::new(), event.offset),
        };
        text.push_str(&event.text);
        let lines = split_log_lines(&text);
        let last = lines.len().saturating_sub(1);
        let mut partial_bytes = 0;
        for (index, line) in lines.into_iter().enumerate() {
            // The final line is carried even when it ends in a lone \r: the
            // \n half of a \r\n pair may arrive in the next chunk.
            if index < last || line.ends_with('\n') {
                self.process_line(&line);
            } else {
                partial_bytes = line.len() as u64;
                // Only a line after a break starts in this chunk.
                let start = if index == 0 {
                    offset
                } else {
                    event.next_offset.saturating_sub(partial_bytes)
                };
                self.partials
                    .insert(key.clone(), (line, start, event.clone()));
            }
        }
        let next_offset = event.next_offset.saturating_sub(partial_bytes);
        self.take_pending(ChunkEvent {
            offset,
            next_offset,
            ..event
        })
    }

    /// Each node's unfinished line, as the end of that node's output.
    fn flush(&mut self) -> Vec<ChunkEvent> {
        let partials: Vec<(String, u64, ChunkEvent)> = self
            .partials
            .drain(..)
            .map(|(_, partial)| partial)
            .collect();
        partials
            .into_iter()
            .filter_map(|(line, start, event)| {
                self.process_line(&line);
                self.take_pending(ChunkEvent {
                    offset: start,
                    ..event
                })
            })
            .collect()
    }

    /// The text `event` and everything before it leaves once it is final.
    fn filter_all(&mut self, event: ChunkEvent) -> String {
        let more = event.more;
        let mut text = self.chunk(event).map(|kept| kept.text).unwrap_or_default();
        if !more {
            for kept in self.flush() {
                text.push_str(&kept.text);
            }
        }
        text
    }

    fn take_pending(&mut self, template: ChunkEvent) -> Option<ChunkEvent> {
        let pending = std::mem::take(&mut self.pending);
        if pending.is_empty() {
            return None;
        }
        Some(ChunkEvent {
            text: pending.concat(),
            ..template
        })
    }

    fn process_line(&mut self, line: &str) {
        let Some(transformed) =
            transform_log_line(line, self.plain, self.strip_notes, self.no_timestamps)
        else {
            return;
        };
        let Some(grep) = &self.grep else {
            self.pending.push(transformed);
            return;
        };
        // An error means the backtracking limit was hit; JS would keep going
        // (or hang), so the line counts as a non-match rather than failing.
        if grep
            .is_match(strip_line_ending(&transformed))
            .unwrap_or(false)
        {
            self.pending.extend(self.before.drain(..));
            self.pending.push(transformed);
            self.after = self.context;
            return;
        }
        if self.after > 0 {
            self.pending.push(transformed);
            self.after -= 1;
            return;
        }
        if self.context > 0 {
            self.before.push_back(transformed);
            if self.before.len() > self.context {
                self.before.pop_front();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(grep: &str, context: usize) -> LineFilter {
        LineFilter {
            plain: false,
            strip_notes: false,
            no_timestamps: false,
            grep: Some(Regex::new(grep).unwrap()),
            context,
            partials: IndexMap::new(),
            before: VecDeque::new(),
            after: 0,
            pending: Vec::new(),
        }
    }

    fn event(text: &str) -> ChunkEvent {
        ChunkEvent {
            text: text.to_string(),
            offset: 0,
            next_offset: 0,
            more: true,
            identity: None,
        }
    }

    #[test]
    fn grep_keeps_context_and_joins_lines_split_across_chunks() {
        let mut filter = filter("ERR", 1);
        let first = filter.chunk(event("a\nb\nER"));
        assert_eq!(first, None);
        let second = filter.chunk(event("R x\nc\nd\n")).unwrap();
        assert_eq!(second.text, "b\nERR x\nc\n");
        assert_eq!(filter.flush(), vec![]);
    }

    #[test]
    fn grep_accepts_javascript_look_around_and_back_references() {
        let mut filter = filter(r"ERROR(?!.*two)|(\w)\1x", 0);
        let kept = filter
            .chunk(event("ERROR one\nERROR two\naax\nabx\n"))
            .unwrap();
        assert_eq!(kept.text, "ERROR one\naax\n");
    }

    /// TS #147: partial lines are assembled per Pipeline node, and a CRLF
    /// split across two chunks stays one line.
    #[test]
    fn partial_lines_join_per_node_and_across_a_split_crlf() {
        let node_event = |node: Option<&str>, text: &str| ChunkEvent {
            identity: node.map(|node| PipelineLogIdentity {
                stage_id: "6".to_string(),
                stage_name: "Build".to_string(),
                node_id: node.to_string(),
                node_name: format!("step {node}"),
                path: "Build".to_string(),
            }),
            ..event(text)
        };
        struct Case {
            name: &'static str,
            grep: &'static str,
            context: usize,
            /// Each chunk's Pipeline node, if any, and its text.
            chunks: &'static [(Option<&'static str>, &'static str)],
            expected: &'static str,
        }
        let cases = [
            Case {
                name: "another node's line between a node's chunks",
                grep: "line",
                context: 0,
                chunks: &[
                    (Some("7"), "seven line, no newline yet"),
                    (Some("8"), "eight line\n"),
                    (Some("7"), " ends\n"),
                ],
                expected: "eight line\nseven line, no newline yet ends\n",
            },
            Case {
                name: "CR in one chunk, LF in the next",
                grep: "one",
                context: 1,
                chunks: &[(None, "line one\r"), (None, "\nline two\nline three\n")],
                expected: "line one\r\nline two\n",
            },
        ];
        for Case {
            name,
            grep,
            context,
            chunks,
            expected,
        } in cases
        {
            let mut filter = filter(grep, context);
            let mut stdout = String::new();
            for (node, text) in chunks {
                if let Some(kept) = filter.chunk(node_event(*node, text)) {
                    stdout.push_str(&kept.text);
                }
            }
            for kept in filter.flush() {
                stdout.push_str(&kept.text);
            }
            assert_eq!(stdout, expected, "{name}");
        }
    }

    /// Off a terminal JSONL gets the notes stripped too, so a chunk's
    /// offsets must still cover exactly the source bytes of its lines.
    #[test]
    fn stripped_notes_leave_offsets_on_the_source_bytes() {
        let mut filter = LineFilter {
            strip_notes: true,
            grep: None,
            ..filter("", 0)
        };
        let first = "\u{1b}[8mha:////AAA\u{1b}[0m[Pipeline] echo\nhal";
        let end = 10 + first.len() as u64;
        let kept = filter
            .chunk(ChunkEvent {
                offset: 10,
                next_offset: end,
                ..event(first)
            })
            .unwrap();
        assert_eq!(kept.text, "[Pipeline] echo\n");
        assert_eq!((kept.offset, kept.next_offset), (10, end - 3));
        let kept = filter
            .chunk(ChunkEvent {
                offset: end,
                next_offset: end + 2,
                ..event("f\n")
            })
            .unwrap();
        assert_eq!(kept.text, "half\n");
        assert_eq!((kept.offset, kept.next_offset), (end - 3, end + 2));
    }

    /// Pipeline offsets count bytes across every node, so a line one node
    /// finishes after another node's chunk starts where its first part did.
    #[test]
    fn a_line_finished_after_another_nodes_chunk_starts_at_its_first_part() {
        let mut filter = LineFilter {
            strip_notes: true,
            grep: None,
            ..filter("", 0)
        };
        let node_event = |node: &str, text: &str, offset: u64| ChunkEvent {
            offset,
            next_offset: offset + text.len() as u64,
            identity: Some(PipelineLogIdentity {
                stage_id: "6".to_string(),
                stage_name: "Build".to_string(),
                node_id: node.to_string(),
                node_name: format!("step {node}"),
                path: "Build".to_string(),
            }),
            ..event(text)
        };
        assert_eq!(filter.chunk(node_event("7", "hal", 0)), None);
        let other = filter.chunk(node_event("8", "other\n", 3)).unwrap();
        assert_eq!((other.offset, other.next_offset), (3, 9));
        let joined = filter.chunk(node_event("7", "f\n", 9)).unwrap();
        assert_eq!(joined.text, "half\n");
        assert_eq!((joined.offset, joined.next_offset), (0, 11));
    }

    #[test]
    fn a_trailing_partial_line_is_emitted_on_flush() {
        let mut filter = filter("tail", 0);
        assert_eq!(filter.chunk(event("tail without newline")), None);
        assert_eq!(filter.flush()[0].text, "tail without newline");
    }
}
