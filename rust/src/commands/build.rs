//! `build`: trigger a job, optionally watching it to the end. Ported from
//! `src/commands/build.ts`. The interactive build flow (job picker, branch
//! picker, parameter prompts, follow-up menu) is PR 2c.

use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde::Serialize;

use super::watch_utils::{
    JenkinsOutage, find_watched_build, next_watch_poll_ms, parse_watch_interval_ms,
};
use super::{job_query, non_interactive, not_ported, open_session};
use crate::cli::args::{GlobalArgs, flag};
use crate::cli::commands::BuildArgs;
use crate::config::resolve::assert_protected_mutation_allowed;
use crate::context::Context;
use crate::error::{CliError, ErrorCode, exit_code_for_build_result};
use crate::format::format_duration;
use crate::format::status::{format_compact_status, format_status_details, format_status_summary};
use crate::jenkins::normalize::validate_build_parameters;
use crate::jenkins::urls::{canonical_job_url, normalize_optional_job_url};
use crate::jobs::fuzzy::{job_display_name, resolve_job_match};
use crate::jobs::load_jobs;
use crate::jobs::state::{
    known_stage_total, record_branch_selection, record_known_stage_total, record_recent_job,
};
use crate::notify::notify_build_complete;
use crate::output::{emit_json_success, print_error, print_hint, print_ok, print_warning};
use crate::session::Session;
use crate::targets::ensure_valid_url;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BuildReceipt {
    job: String,
    job_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    queue_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    queue_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_number: Option<i64>,
    queued: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<String>,
}

struct BuildRequest {
    job: Option<String>,
    job_url: Option<String>,
    branch: String,
    custom_params: IndexMap<String, String>,
    default_branch: bool,
    branch_param: String,
    watch: bool,
    interval_ms: Option<u64>,
    /// `--json`: nothing but the document on stdout.
    structured: bool,
}

/// A finished watch: the result and the build it was for.
struct Watched {
    result: String,
    build_number: Option<i64>,
    build_url: Option<String>,
}

pub async fn run(
    ctx: &Context,
    global: &GlobalArgs,
    args: &BuildArgs,
    // Typed `--branch-param`; otherwise the profile's default applies.
    branch_param_passed: bool,
) -> Result<u8, CliError> {
    let session = open_session(ctx, global, "build")?;
    let custom_params = parse_build_custom_params(&args.param)?;
    let non_interactive = non_interactive(global) || global.json;
    let without_params =
        flag(args.without_params, args.no_without_params) == Some(true) || args.default_branch;
    let branch_param = if branch_param_passed {
        args.branch_param.clone()
    } else {
        session.env.branch_param_default.clone()
    };
    assert_protected_mutation_allowed(&session.env)?;
    let job = job_query(&args.job)?;
    let branch = args.branch.clone().unwrap_or_default();
    let default_branch = non_interactive && without_params;
    validate_build_options(
        job.as_deref(),
        args.job.job_url.as_deref(),
        &branch,
        &custom_params,
        default_branch,
    )?;
    let branch_param = normalize_branch_param(&branch_param)?;
    let interval_ms = parse_watch_interval_ms(args.interval.interval.as_deref())?;
    if !non_interactive {
        return Err(not_ported("the interactive build flow"));
    }
    let request = BuildRequest {
        job,
        job_url: args.job.job_url.clone(),
        branch,
        custom_params,
        default_branch,
        branch_param,
        watch: flag(args.watch, args.no_watch) == Some(true),
        interval_ms,
        structured: global.json,
    };
    let (receipt, code) = run_build_once(ctx, &session, request).await?;
    if global.json {
        emit_json_success("build", &receipt);
    }
    Ok(code)
}

/// `--param KEY=VALUE`, each key once.
fn parse_build_custom_params(entries: &[String]) -> Result<IndexMap<String, String>, CliError> {
    let mut params = IndexMap::new();
    for entry in entries {
        let Some(equals) = entry.find('=').filter(|index| *index > 0) else {
            return Err(CliError::usage(
                "Invalid --param value.",
                vec!["Use --param KEY=VALUE (example: --param DEPLOY_ENV=staging).".to_string()],
            ));
        };
        let key = entry[..equals].trim();
        if key.is_empty() {
            return Err(CliError::usage(
                "Invalid --param value.",
                vec!["Parameter name cannot be empty.".to_string()],
            ));
        }
        if params.contains_key(key) {
            return Err(CliError::usage(
                format!("Duplicate --param key \"{key}\"."),
                vec!["Use unique parameter names when passing --param multiple times.".to_string()],
            ));
        }
        params.insert(key.to_string(), entry[equals + 1..].to_string());
    }
    Ok(params)
}

fn validate_build_options(
    job: Option<&str>,
    job_url: Option<&str>,
    branch: &str,
    custom_params: &IndexMap<String, String>,
    default_branch: bool,
) -> Result<(), CliError> {
    let one_of = |message: &str| {
        CliError::usage(
            message,
            vec!["Remove one of the flags and try again.".to_string()],
        )
    };
    let present = |value: Option<&str>| value.is_some_and(|value| !value.is_empty());
    if present(job) && present(job_url) {
        return Err(one_of("Provide either --job or --job-url, not both."));
    }
    if !branch.is_empty() && default_branch {
        return Err(one_of("Use either --branch or --without-params, not both."));
    }
    if !custom_params.is_empty() && default_branch {
        return Err(one_of("Use either --param or --without-params, not both."));
    }
    Ok(())
}

fn normalize_branch_param(value: &str) -> Result<String, CliError> {
    let value = if value.is_empty() { "BRANCH" } else { value }.trim();
    if value.is_empty() {
        return Err(CliError::usage(
            "Invalid --branch-param value.",
            vec!["Provide a non-empty parameter name (e.g., BRANCH).".to_string()],
        ));
    }
    Ok(value.to_string())
}

/// The parameters to send: the branch under its parameter name plus any
/// `--param`, or none at all.
fn trigger_params(
    branch: &str,
    custom_params: &IndexMap<String, String>,
    default_branch: bool,
    branch_param: &str,
) -> Result<IndexMap<String, String>, CliError> {
    if default_branch {
        return Ok(IndexMap::new());
    }
    let mut params = custom_params.clone();
    if !branch.is_empty() {
        if params.contains_key(branch_param) {
            return Err(CliError::usage(
                format!("Parameter key \"{branch_param}\" conflicts with --branch."),
                vec![format!(
                    "Remove --param {branch_param}=... or omit --branch."
                )],
            ));
        }
        params.insert(branch_param.to_string(), branch.to_string());
    }
    Ok(params)
}

/// `--job-url` as given, else the cached job matching `--job`. Unlike other
/// commands, build reports which job a name matched.
async fn resolve_build_job(
    session: &Session,
    job: Option<&str>,
    job_url: Option<&str>,
) -> Result<(String, String, bool), CliError> {
    if let Some(url) = normalize_optional_job_url(job_url) {
        ensure_valid_url(&url, "job-url")?;
        return Ok((url.clone(), url, false));
    }
    let jobs = load_jobs(
        &session.client,
        &session.job_cache_env(),
        &session.cache_dir,
        false,
    )
    .await?;
    if jobs.is_empty() {
        return Err(CliError::new(
            ErrorCode::JobCacheEmpty,
            "No jobs found in cache.",
            vec!["Run `jenkins-cli list --refresh` to fetch jobs from Jenkins.".to_string()],
        ));
    }
    let query = job.map(str::trim).unwrap_or_default();
    if query.is_empty() {
        return Err(CliError::usage(
            "Missing required --job.",
            vec!["Pass --job <name> or use --job-url <url>.".to_string()],
        ));
    }
    let selected = resolve_job_match(query, &jobs)?;
    Ok((selected.url.clone(), job_display_name(&selected), true))
}

async fn run_build_once(
    ctx: &Context,
    session: &Session,
    request: BuildRequest,
) -> Result<(BuildReceipt, u8), CliError> {
    let client = &session.client;
    let structured = request.structured;
    let (job_url, job_label, matched) =
        resolve_build_job(session, request.job.as_deref(), request.job_url.as_deref()).await?;
    let display = if job_label.is_empty() {
        job_url.clone()
    } else {
        job_label
    };
    if matched && !structured {
        print_ok(&format!("Selected job: {display}."));
    }
    let branch = if request.default_branch {
        String::new()
    } else {
        request.branch.trim().to_string()
    };
    let mut params = trigger_params(
        &branch,
        &request.custom_params,
        request.default_branch,
        &request.branch_param,
    )?;
    let definitions = match client.get_job_parameter_definitions(&job_url).await {
        Ok(definitions) => definitions,
        Err(error) if error.code == ErrorCode::JenkinsAuthError => return Err(error),
        Err(_) => {
            if !structured {
                print_hint(
                    "Could not discover job parameters; continuing with the supplied parameters.",
                );
            }
            Vec::new()
        }
    };
    if !definitions.is_empty() && !params.is_empty() {
        let validated = validate_build_parameters(&definitions, &params)?;
        params = validated.params;
        if !structured {
            for name in validated.unknown {
                print_hint(&format!(
                    "Parameter \"{name}\" was not present in discovered Jenkins metadata; sending it unchanged."
                ));
            }
        }
    }

    // Best effort: without it the watch still finds the build by its queue item.
    let baseline = client
        .get_last_build(&job_url)
        .await
        .ok()
        .flatten()
        .map(|last| last.build_number);
    let result = client.trigger_build(&job_url, &params).await?;
    if !branch.is_empty() {
        // The build is already queued; a cache write must not fail it.
        let _ = record_branch_selection(
            &session.cache_dir,
            &session.env.jenkins_url,
            &job_url,
            &branch,
        )
        .await;
    }
    record_recent_job(&session.cache_dir, &session.env.jenkins_url, &job_url).await;

    let tracking_url = result.job_url.clone().unwrap_or_else(|| job_url.clone());
    let receipt_job_url = canonical_job_url(&tracking_url);
    if !structured {
        if let Some(build_url) = &result.build_url {
            print_ok(&format!("Build started at {build_url}."));
        } else if result.queue_url.is_some() {
            print_ok(&format!(
                "Build queued for {display}. Track at {tracking_url}."
            ));
        } else {
            print_ok(&format!("Build triggered for {display}."));
        }
    }

    if !request.watch {
        return Ok((
            BuildReceipt {
                job: display,
                job_url: receipt_job_url,
                queued: result.queue_url.is_some() && result.build_url.is_none(),
                queue_url: result.queue_url,
                queue_id: result.queue_id,
                build_url: result.build_url,
                build_number: result.build_number,
                result: None,
            },
            0,
        ));
    }
    let start = WatchStart {
        job_url: job_url.clone(),
        build_url: result.build_url.clone(),
        build_number: result.build_number,
        queue_url: result.queue_url.clone(),
        baseline,
        interval_ms: request.interval_ms,
    };
    let watched = if structured {
        watch_build_status_structured(session, start).await?
    } else {
        watch_build_status(session, &display, start).await?
    };
    notify_build_complete(
        None,
        &notification_message(&display, watched.build_number, &watched.result),
        ctx.logger.is_debug(),
    )
    .await;
    let code = exit_code_for_build_result(&watched.result);
    Ok((
        BuildReceipt {
            job: display,
            job_url: receipt_job_url,
            queue_url: result.queue_url,
            queue_id: result.queue_id,
            build_url: watched.build_url.or(result.build_url),
            build_number: watched.build_number.or(result.build_number),
            queued: false,
            result: Some(watched.result),
        },
        code,
    ))
}

fn notification_message(job_label: &str, build_number: Option<i64>, result: &str) -> String {
    let base = match build_number {
        Some(number) => format!("Build #{number} {result}"),
        None => format!("Build {result}"),
    };
    if job_label.is_empty() {
        base
    } else {
        format!("{base} ({job_label})")
    }
}

/// Where a watch starts: whatever the trigger already knew.
struct WatchStart {
    job_url: String,
    build_url: Option<String>,
    build_number: Option<i64>,
    queue_url: Option<String>,
    /// The job's last build number before the trigger; only a newer build
    /// can be the triggered one.
    baseline: Option<i64>,
    interval_ms: Option<u64>,
}

fn result_or_unknown(result: Option<&str>) -> String {
    result
        .filter(|result| !result.is_empty())
        .unwrap_or("UNKNOWN")
        .to_string()
}

/// What a poll leaves the watch loop to do.
enum Step {
    /// Poll again at once: the queue item became a build.
    Now,
    Sleep,
    Done(Watched),
}

/// Prints one line per poll until the build finishes, then its status.
async fn watch_build_status(
    session: &Session,
    job_label: &str,
    start: WatchStart,
) -> Result<Watched, CliError> {
    let client = &session.client;
    let job_url = start.job_url.as_str();
    let mut build_url = start.build_url;
    let mut build_number = start.build_number;
    let mut queue_url = start.queue_url;
    let mut baseline = start.baseline;
    let started_at = Instant::now();
    let mut outage = JenkinsOutage::new(start.interval_ms);
    let stage_total = |build_url: Option<&str>| {
        known_stage_total(
            &session.cache_dir,
            &session.env.jenkins_url,
            Some(job_url),
            build_url,
        )
    };
    let mut known_total_stages = stage_total(build_url.as_deref());
    if build_url.is_none() && baseline.is_none() {
        let last = client.get_last_build(job_url).await?;
        baseline = last.as_ref().map(|last| last.build_number);
        // A queued build has not started, so a running build is never it.
        if let Some(last) = last.filter(|last| last.building && queue_url.is_none()) {
            build_url = Some(last.build_url);
            build_number = Some(last.build_number);
        }
    }
    let elapsed = |started_at: Instant| format_duration(started_at.elapsed().as_millis() as i64);
    let mut completed_polls = 0;
    loop {
        let poll: Result<Step, CliError> = async {
            if let Some(url) = build_url.clone() {
                let status = client.get_build_status(&url).await?;
                outage.recovered(&mut print_warning);
                let number = status.build_number.or(build_number);
                let result = if status.building {
                    "RUNNING".to_string()
                } else {
                    result_or_unknown(status.result.as_deref())
                };
                print_ok(&format!(
                    "{job_label}: {}",
                    format_compact_status(number, &result, &status, known_total_stages)
                ));
                if status.building {
                    return Ok(Step::Sleep);
                }
                let summary = match number {
                    Some(number) => format_status_summary(job_label, number, &result, false),
                    None => format!("Build for {job_label} completed: {result}"),
                };
                let final_url = status
                    .build_url
                    .clone()
                    .filter(|url| !url.is_empty())
                    .unwrap_or(url);
                if result == "SUCCESS" {
                    record_known_stage_total(
                        &session.cache_dir,
                        &session.env.jenkins_url,
                        Some(job_url),
                        Some(&final_url),
                        status.stages.as_ref().map_or(0, Vec::len),
                    )
                    .await;
                }
                let details = format_status_details(&status, known_total_stages, &final_url);
                print_ok(&if details.is_empty() {
                    summary
                } else {
                    format!("{summary}\n{details}")
                });
                // Like the TS watch, the result carries no URL: the receipt
                // keeps the trigger's.
                return Ok(Step::Done(Watched {
                    result,
                    build_number: number,
                    build_url: None,
                }));
            }
            if let Some(queued_url) = queue_url.clone() {
                let item = client.get_queue_build(&queued_url).await?;
                if let Some(item) = &item
                    && let Some(started) = &item.build_url
                {
                    build_url = Some(started.clone());
                    build_number = item.build_number;
                    if known_total_stages.is_none() {
                        known_total_stages = stage_total(build_url.as_deref());
                    }
                    return Ok(Step::Now);
                }
                if item.as_ref().is_some_and(|item| item.cancelled) {
                    print_error(&format!(
                        "Queue item for {job_label} was cancelled before it started."
                    ));
                    return Ok(Step::Done(Watched {
                        result: "ABORTED".to_string(),
                        build_number,
                        build_url: None,
                    }));
                }
                // The job's build is only a fallback once the queue item is gone.
                if item.is_none()
                    && let Some(watched) = find_watched_build(client, job_url, baseline).await?
                {
                    queue_url = None;
                    build_number = Some(watched.build_number);
                    build_url = Some(watched.build_url);
                    return Ok(Step::Now);
                }
                print_ok(&format!(
                    "{job_label}: Queued | Waiting for executor | Elapsed: {}",
                    elapsed(started_at)
                ));
                return Ok(Step::Sleep);
            }
            // Once the build is known, the build-URL branch reports its status.
            if let Some(watched) = find_watched_build(client, job_url, baseline).await? {
                build_number = Some(watched.build_number);
                build_url = Some(watched.build_url);
                return Ok(Step::Now);
            }
            print_ok(&format!(
                "{job_label}: Waiting for build to start | Elapsed: {}",
                elapsed(started_at)
            ));
            Ok(Step::Sleep)
        }
        .await;
        match poll {
            Ok(Step::Done(watched)) => return Ok(watched),
            Ok(Step::Now) => continue,
            Ok(Step::Sleep) => {}
            Err(error) => {
                let delay = outage.retry_delay_ms(error, &mut print_warning)?;
                tokio::time::sleep(Duration::from_millis(delay)).await;
                continue;
            }
        }
        outage.recovered(&mut print_warning);
        tokio::time::sleep(Duration::from_millis(next_watch_poll_ms(
            completed_polls,
            start.interval_ms,
        )))
        .await;
        completed_polls += 1;
    }
}

/// `--json --watch`: the same wait, silent but for outage warnings.
async fn watch_build_status_structured(
    session: &Session,
    start: WatchStart,
) -> Result<Watched, CliError> {
    let client = &session.client;
    let mut build_url = start.build_url;
    let mut build_number = start.build_number;
    let mut queue_url = start.queue_url;
    let mut outage = JenkinsOutage::new(start.interval_ms);
    let mut completed_polls = 0;
    loop {
        let poll: Result<Option<Watched>, CliError> = async {
            if build_url.is_none()
                && let Some(queued_url) = queue_url.clone()
            {
                let item = client.get_queue_build(&queued_url).await?;
                match &item {
                    Some(item) if item.build_url.is_some() => {
                        build_url = item.build_url.clone();
                        build_number = item.build_number;
                    }
                    Some(item) if item.cancelled => {
                        return Ok(Some(Watched {
                            result: "ABORTED".to_string(),
                            build_number,
                            build_url: None,
                        }));
                    }
                    Some(_) => {}
                    // The job's build is only a fallback once the queue item is gone.
                    None => queue_url = None,
                }
            }
            if let Some(url) = build_url.clone() {
                let status = client.get_build_status(&url).await?;
                if !status.building {
                    return Ok(Some(Watched {
                        result: status.result.unwrap_or_else(|| "UNKNOWN".to_string()),
                        build_number: status.build_number.or(build_number),
                        build_url: Some(status.build_url.unwrap_or(url)),
                    }));
                }
            } else if queue_url.is_none()
                && let Some(watched) =
                    find_watched_build(client, &start.job_url, start.baseline).await?
            {
                build_number = Some(watched.build_number);
                build_url = Some(watched.build_url.clone());
                if !watched.building {
                    return Ok(Some(Watched {
                        result: watched.result.unwrap_or_else(|| "UNKNOWN".to_string()),
                        build_number,
                        build_url: build_url.clone(),
                    }));
                }
            }
            Ok(None)
        }
        .await;
        match poll {
            Ok(Some(watched)) => {
                outage.recovered(&mut print_warning);
                return Ok(watched);
            }
            Ok(None) => {}
            Err(error) => {
                let delay = outage.retry_delay_ms(error, &mut print_warning)?;
                tokio::time::sleep(Duration::from_millis(delay)).await;
                continue;
            }
        }
        outage.recovered(&mut print_warning);
        tokio::time::sleep(Duration::from_millis(next_watch_poll_ms(
            completed_polls,
            start.interval_ms,
        )))
        .await;
        completed_polls += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_params_are_key_value_pairs_with_unique_keys() {
        type Case = (
            &'static [&'static str],
            Result<&'static [(&'static str, &'static str)], &'static str>,
        );
        let cases: &[Case] = &[
            (&["A=1", " B =x=y"], Ok(&[("A", "1"), ("B", "x=y")])),
            (&["A="], Ok(&[("A", "")])),
            (&["=1"], Err("Invalid --param value.")),
            (&["A"], Err("Invalid --param value.")),
            (&[" =1"], Err("Invalid --param value.")),
            (&["A=1", "A=2"], Err("Duplicate --param key \"A\".")),
        ];
        for (input, expected) in cases {
            let entries: Vec<String> = input.iter().map(|s| s.to_string()).collect();
            let actual = parse_build_custom_params(&entries);
            match expected {
                Ok(pairs) => {
                    let pairs: Vec<(String, String)> = pairs
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect();
                    let actual: Vec<(String, String)> = actual.unwrap().into_iter().collect();
                    assert_eq!(actual, pairs, "{input:?}");
                }
                Err(message) => assert_eq!(actual.unwrap_err().message, *message, "{input:?}"),
            }
        }
    }
}
