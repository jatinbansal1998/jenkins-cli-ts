//! `build`: trigger a job, optionally watching it to the end. Ported from
//! `src/commands/build.ts`: interactively, the job picker, branch and
//! parameter prompts, the watch question and the follow-up menu.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::time::Instant;

use indexmap::IndexMap;
use serde::Serialize;

use super::input::{PendingInputsTarget, run_pending_inputs_menu};
use super::{
    ActiveBuild, cancel, command_args, history, job_query, logs, non_interactive, open_session,
    rerun,
};
use crate::cli::args::{GlobalArgs, flag};
use crate::cli::commands::BuildArgs;
use crate::config::resolve::assert_protected_mutation_allowed;
use crate::context::Context;
use crate::error::{CliError, ErrorCode, exit_code_for_build_result};
use crate::flows::build_pre::{
    BRANCH_REMOVE_VALUE, BuildPreContext, BuildPreState, ParameterMode, run_build_pre_flow,
};
use crate::flows::job_parameters::{print_parameter_summary, prompt_for_discovered_parameters};
use crate::flows::job_picker::pick_job;
use crate::flows::{
    ActionEffect, MenuAction, Terminal, menu_action_result, print_menu_action_error,
    run_build_post_flow,
};
use crate::format::format_duration;
use crate::format::locale_compare;
use crate::format::status::{format_compact_status, format_status_details, format_status_summary};
use crate::jenkins::models::{JenkinsJob, TriggerBuildResult};
use crate::jenkins::normalize::{is_likely_sensitive_parameter_name, validate_build_parameters};
use crate::jenkins::urls::{are_same_job_urls, canonical_job_url, normalize_optional_job_url};
use crate::jobs::fuzzy::job_display_name;
use crate::jobs::state::{
    cached_branch_history, cached_branches, dedupe_case_insensitive, known_stage_total,
    record_branch_selection, record_known_stage_total, record_recent_job, remove_branch,
    remove_cached_branch,
};
use crate::jobs::{load_jobs, resolve_job_match_refreshing};
use crate::output::{
    emit_json_success, print_error, print_hint, print_line, print_ok, print_warning,
};
use crate::prompts::{self, PromptOption, Text, operation_cancelled};
use crate::session::Session;
use crate::targets::{UrlFlag, ensure_valid_url, normalize_controller_target_url};
use crate::watch::notify::notify_build_complete;
use crate::watch::output::{
    WatchSpinner, emit_watch_message, persist_watch_message, report_outage,
};
use crate::watch::{
    JenkinsOutage, WatchAction, WatchCancel, WatchControls, find_watched_build, next_watch_poll_ms,
    parse_watch_interval_ms, request_cancellation_for_watch_target, wait_for_poll_interval,
};

use super::auth::shell_escape;

/// The command name the "non-interactive equivalent" tip prints.
const SCRIPT_NAME: &str = "jenkins-cli";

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

/// What the interactive build starts from; the follow-up "Trigger another
/// build?" starts over from nothing.
struct InteractiveBuild {
    job: Option<String>,
    job_url: Option<String>,
    branch: Option<String>,
    custom_params: IndexMap<String, String>,
    branch_param: String,
    /// `--watch`/`--no-watch`; `None` asks.
    watch: Option<bool>,
    interval_ms: Option<u64>,
    /// Opened from another menu, which gets control back when done.
    return_to_caller: bool,
}

/// A finished watch: the result and the build it was for.
struct Watched {
    result: String,
    build_number: Option<i64>,
    build_url: Option<String>,
    /// Esc: the build may still be running.
    cancelled: bool,
    /// `c` asked Jenkins to stop the build.
    cancel_issued: bool,
}

impl Watched {
    fn ended(result: &str, build_number: Option<i64>) -> Watched {
        Watched {
            result: result.to_string(),
            build_number,
            build_url: None,
            cancelled: false,
            cancel_issued: false,
        }
    }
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
    let non_interactive = non_interactive(ctx, global) || global.json;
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
    // Only the typed flag is checked: a job URL from the cache is Jenkins'
    // own, whose root URL can differ from the profile's behind a proxy.
    let job_url = normalize_optional_job_url(args.job.job_url.as_deref())
        .map(|url| normalize_controller_target_url(&url, &session.env.jenkins_url, UrlFlag::JobUrl))
        .transpose()?;
    let branch_param = normalize_branch_param(&branch_param)?;
    let interval_ms = parse_watch_interval_ms(args.interval.interval.as_deref())?;
    let watch = flag(args.watch, args.no_watch);
    if !non_interactive {
        let exit_code = Cell::new(0);
        run_interactive(
            ctx,
            &session,
            global,
            InteractiveBuild {
                job,
                job_url: job_url.clone(),
                branch: args.branch.clone().filter(|branch| !branch.is_empty()),
                custom_params,
                branch_param,
                watch,
                interval_ms,
                return_to_caller: false,
            },
            &exit_code,
        )
        .await?;
        return Ok(exit_code.get());
    }
    let request = BuildRequest {
        job,
        job_url: job_url.clone(),
        branch,
        custom_params,
        default_branch,
        branch_param,
        watch: watch == Some(true),
        interval_ms,
        structured: global.json,
    };
    let (receipt, code) = run_build_once(ctx, &session, request).await?;
    if global.json {
        emit_json_success("build", &receipt);
    }
    Ok(code)
}

/// The menus' "Build": the interactive build of one job, then control goes
/// back to the menu. `Root` sends that menu back to its start. A failed
/// watched build sets `exit_code`, which the menu's command exits with, as
/// TS's `process.exitCode` outlived the return to the menu.
pub async fn run_from_menu(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    job_url: &str,
    exit_code: &Cell<u8>,
) -> Result<ActionEffect, CliError> {
    assert_protected_mutation_allowed(&session.env)?;
    let branch_param = normalize_branch_param(&session.env.branch_param_default)?;
    let root_requested = run_interactive(
        ctx,
        session,
        global,
        InteractiveBuild {
            job: None,
            job_url: Some(job_url.to_string()),
            branch: None,
            custom_params: IndexMap::new(),
            branch_param,
            watch: None,
            interval_ms: None,
            return_to_caller: true,
        },
        exit_code,
    )
    .await?;
    Ok(if root_requested {
        ActionEffect::Root
    } else {
        ActionEffect::Ok
    })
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

fn either_or(message: &str) -> CliError {
    CliError::usage(
        message,
        vec!["Remove one of the flags and try again.".to_string()],
    )
}

fn validate_build_options(
    job: Option<&str>,
    job_url: Option<&str>,
    branch: &str,
    custom_params: &IndexMap<String, String>,
    default_branch: bool,
) -> Result<(), CliError> {
    let present = |value: Option<&str>| value.is_some_and(|value| !value.is_empty());
    if present(job) && present(job_url) {
        return Err(either_or("Provide either --job or --job-url, not both."));
    }
    if !branch.is_empty() && default_branch {
        return Err(either_or(
            "Use either --branch or --without-params, not both.",
        ));
    }
    if !custom_params.is_empty() && default_branch {
        return Err(either_or(
            "Use either --param or --without-params, not both.",
        ));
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

/// Parameter keys trimmed; blank keys dropped.
fn clone_params(params: &IndexMap<String, String>) -> IndexMap<String, String> {
    params
        .iter()
        .filter(|(key, _)| !key.trim().is_empty())
        .map(|(key, value)| (key.trim().to_string(), value.clone()))
        .collect()
}

/// What a build is triggered with.
struct TriggerConfig {
    branch: String,
    custom_params: IndexMap<String, String>,
    /// Nothing to send: Jenkins uses the job's defaults.
    default_branch: bool,
    params: IndexMap<String, String>,
}

/// The branch under its parameter name plus the custom parameters, or none
/// at all.
fn resolve_trigger_config(
    branch: &str,
    custom_params: &IndexMap<String, String>,
    default_branch: bool,
    branch_param: &str,
) -> Result<TriggerConfig, CliError> {
    let branch = branch.trim().to_string();
    let custom_params = clone_params(custom_params);
    if default_branch {
        if !branch.is_empty() {
            return Err(either_or(
                "Use either --branch or --without-params, not both.",
            ));
        }
        if !custom_params.is_empty() {
            return Err(either_or(
                "Use either --param or --without-params, not both.",
            ));
        }
        return Ok(TriggerConfig {
            branch,
            custom_params,
            default_branch: true,
            params: IndexMap::new(),
        });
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
        params.insert(branch_param.to_string(), branch.clone());
    }
    let without_params = branch.is_empty() && custom_params.is_empty();
    Ok(TriggerConfig {
        branch,
        custom_params,
        default_branch: without_params,
        params: if without_params {
            IndexMap::new()
        } else {
            params
        },
    })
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
    let jobs = load_build_jobs(session).await?;
    let query = job.map(str::trim).unwrap_or_default();
    if query.is_empty() {
        return Err(CliError::usage(
            "Missing required --job.",
            vec!["Pass --job <name> or use --job-url <url>.".to_string()],
        ));
    }
    let selected = resolve_job_match_refreshing(
        &session.client,
        &session.job_cache_env(),
        &session.cache_dir,
        query,
        &jobs,
    )
    .await?;
    Ok((selected.url.clone(), job_display_name(&selected), true))
}

async fn load_build_jobs(session: &Session) -> Result<Vec<JenkinsJob>, CliError> {
    let jobs = load_jobs(
        &session.client,
        &session.job_cache_env(),
        &session.cache_dir,
        false,
    )
    .await?
    .jobs;
    if jobs.is_empty() {
        return Err(CliError::new(
            ErrorCode::JobCacheEmpty,
            "No jobs found in cache.",
            vec!["Run `jenkins-cli list --refresh` to fetch jobs from Jenkins.".to_string()],
        ));
    }
    Ok(jobs)
}

/// The job's last build number before a trigger. Best effort: without it
/// the watch still finds the build by its queue item. A folder URL fails
/// here, before the POST, which on a multibranch project starts a scan.
async fn last_build_number(session: &Session, job_url: &str) -> Result<Option<i64>, CliError> {
    match session.client.get_last_build(job_url).await {
        Ok(last) => Ok(last.map(|last| last.build_number)),
        Err(error) if error.code == ErrorCode::JobNotFound => Err(error),
        Err(_) => Ok(None),
    }
}

/// A triggered build makes its branch the first suggestion and the job
/// recent. The build is already queued; a cache write must not fail it.
async fn record_trigger(session: &Session, job_url: &str, branch: Option<&str>) {
    if let Some(branch) = branch.filter(|branch| !branch.is_empty()) {
        let _ = record_branch_selection(
            &session.cache_dir,
            &session.env.jenkins_url,
            job_url,
            branch,
        )
        .await;
    }
    record_recent_job(&session.cache_dir, &session.env.jenkins_url, job_url).await;
}

fn print_triggered(display: &str, job_url: &str, result: &TriggerBuildResult) {
    if let Some(build_url) = &result.build_url {
        print_ok(&format!("Build started at {build_url}."));
    } else if result.queue_url.is_some() {
        let tracking = result
            .job_url
            .as_deref()
            .filter(|url| !url.is_empty())
            .unwrap_or(job_url);
        print_ok(&format!("Build queued for {display}. Track at {tracking}."));
    } else {
        print_ok(&format!("Build triggered for {display}."));
    }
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
        ""
    } else {
        request.branch.as_str()
    };
    let trigger = resolve_trigger_config(
        branch,
        &request.custom_params,
        request.default_branch,
        &request.branch_param,
    )?;
    let mut params = trigger.params;
    // Only supplied values need checking; the trigger itself reads the
    // definitions when there are none.
    let definitions = if params.is_empty() {
        Vec::new()
    } else {
        match client.get_job_parameter_definitions(&job_url).await {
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
        }
    };
    // Jenkins drops a parameter the job does not define and builds its
    // default, so a misnamed branch parameter would build the wrong branch.
    if !trigger.branch.is_empty()
        && !definitions.is_empty()
        && !definitions.iter().any(|d| d.name == request.branch_param)
    {
        let names: Vec<&str> = definitions.iter().map(|d| d.name.as_str()).collect();
        return Err(CliError::usage(
            format!(
                "{display} has no parameter \"{}\" to take --branch.",
                request.branch_param
            ),
            vec![
                format!("Its parameters: {}.", names.join(", ")),
                format!(
                    "Name it with --branch-param <name>, or send it anyway with --param {}=<branch> instead of --branch.",
                    request.branch_param
                ),
            ],
        ));
    }
    if !definitions.is_empty() {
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

    let baseline = last_build_number(session, &job_url).await?;
    let result = client.trigger_build(&job_url, &params).await?;
    record_trigger(session, &job_url, Some(&trigger.branch)).await;

    let receipt_job_url = canonical_job_url(result.job_url.as_deref().unwrap_or(&job_url));
    if !structured {
        print_triggered(&display, &job_url, &result);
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
        watch_build_status(ctx, session, &display, start, false).await?
    };
    let code = finish_watch(ctx, &display, &watched).await.unwrap_or(0);
    let queued = result.queue_url.is_some() && result.build_url.is_none();
    Ok((
        BuildReceipt {
            job: display,
            job_url: receipt_job_url,
            queue_url: result.queue_url,
            queue_id: result.queue_id,
            build_url: if watched.cancelled {
                result.build_url
            } else {
                watched.build_url.or(result.build_url)
            },
            build_number: watched.build_number.or(result.build_number),
            queued: watched.cancelled && queued,
            result: Some(watched.result),
        },
        code,
    ))
}

/// Notifies about a build the watch saw finish and returns the exit code
/// its result sets; `None` when the watch stopped or cancelled the build,
/// or the build succeeded.
async fn finish_watch(ctx: &Context, display: &str, watched: &Watched) -> Option<u8> {
    if watched.cancelled || watched.cancel_issued {
        return None;
    }
    notify_build_complete(
        None,
        &notification_message(display, watched.build_number, &watched.result),
        ctx.logger.is_debug(),
    )
    .await;
    (watched.result != "SUCCESS").then(|| exit_code_for_build_result(&watched.result))
}

/// Pick the job and its parameters, trigger, optionally watch, then the
/// follow-up menu, until the user stops triggering builds. Each failed
/// watched build sets `exit_code`. Returns whether the calling menu goes
/// back to its start.
async fn run_interactive(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    mut request: InteractiveBuild,
    exit_code: &Cell<u8>,
) -> Result<bool, CliError> {
    loop {
        let selection = match resolve_interactive_build_selection(session, &request).await {
            Err(error) if error.code == ErrorCode::OperationCancelled => return Ok(false),
            selection => selection?,
        };
        let job_url = selection.job_url.clone();
        let display = selection.job_label.clone();
        let trigger = resolve_trigger_config(
            &selection.branch,
            &selection.custom_params,
            selection.default_branch,
            &request.branch_param,
        )?;
        if selection.matched_from_search {
            print_ok(&format!("Selected job: {display}."));
        }
        let baseline = last_build_number(session, &job_url).await?;
        let result = session
            .client
            .trigger_build(&job_url, &trigger.params)
            .await?;
        record_trigger(session, &job_url, Some(&trigger.branch)).await;
        print_triggered(&display, &job_url, &result);

        let should_watch = match request.watch {
            Some(watch) => watch,
            None => prompts::confirm("Watch build status until completion?", true)?
                .ok_or_else(operation_cancelled)?,
        };
        print_build_tip(&BuildTip {
            job_url: &job_url,
            branch: &trigger.branch,
            default_branch: trigger.default_branch,
            custom_params: &trigger.custom_params,
            sensitive_names: &selection.sensitive_names,
            branch_param: &request.branch_param,
            watch: should_watch,
        });
        let mut active = ActiveBuild::triggered(&result);
        if should_watch {
            let start = WatchStart {
                job_url: job_url.clone(),
                build_url: active.build_url.clone(),
                build_number: active.build_number,
                queue_url: active.queue_url.clone(),
                baseline,
                interval_ms: request.interval_ms,
            };
            let watched =
                watch_build_status(ctx, session, &display, start, ctx.stdout_is_tty).await?;
            if let Some(failed) = finish_watch(ctx, &display, &watched).await {
                exit_code.set(failed);
            }
        }

        // A failed rerun ends the command, as in TS, where it was not a
        // guarded menu action.
        let mut failure: Option<CliError> = None;
        let post = PostBuild {
            job_url: &job_url,
            display: &display,
            params: &trigger.params,
            sensitive_names: &selection.sensitive_names,
            branch_param: &request.branch_param,
            interval_ms: request.interval_ms,
        };
        let terminal =
            run_build_post_flow(
                &display,
                request.return_to_caller,
                async |action| match action {
                    MenuAction::Rerun | MenuAction::RerunLast => {
                        match post.rerun(session, action, &mut active).await {
                            Ok(()) => ActionEffect::Ok,
                            Err(error) => {
                                failure = Some(error);
                                ActionEffect::Exit
                            }
                        }
                    }
                    MenuAction::Watch => match post.watch(ctx, session, &active).await {
                        Ok(watched) if watched.cancelled => ActionEffect::WatchCancelled,
                        Ok(watched) => {
                            if let Some(failed) = finish_watch(ctx, &display, &watched).await {
                                exit_code.set(failed);
                            }
                            ActionEffect::Ok
                        }
                        Err(error) => menu_action_result(ctx, Err(error)),
                    },
                    _ => {
                        let result = post
                            .follow_up(ctx, session, global, action, &mut active)
                            .await;
                        menu_action_result(ctx, result)
                    }
                },
            )
            .await?;
        if let Some(error) = failure {
            return Err(error);
        }
        match terminal {
            Terminal::Repeat => {
                request = InteractiveBuild {
                    job: None,
                    job_url: None,
                    branch: None,
                    custom_params: IndexMap::new(),
                    ..request
                };
            }
            Terminal::ReturnToCallerRoot => return Ok(true),
            _ => return Ok(false),
        }
    }
}

/// The triggered build the post-build menu acts on.
struct PostBuild<'a> {
    job_url: &'a str,
    display: &'a str,
    /// What the build was triggered with; "Rerun same inputs" sends it again.
    params: &'a IndexMap<String, String>,
    /// The selection's sensitive parameters, which rerun tips redact too.
    sensitive_names: &'a BTreeSet<String>,
    branch_param: &'a str,
    interval_ms: Option<u64>,
}

impl PostBuild<'_> {
    async fn watch(
        &self,
        ctx: &Context,
        session: &Session,
        active: &ActiveBuild,
    ) -> Result<Watched, CliError> {
        let start = WatchStart {
            job_url: self.job_url.to_string(),
            build_url: active.build_url.clone(),
            build_number: active.build_number,
            queue_url: active.queue_url.clone(),
            baseline: None,
            interval_ms: self.interval_ms,
        };
        watch_build_status(ctx, session, self.display, start, ctx.stdout_is_tty).await
    }

    async fn rerun(
        &self,
        session: &Session,
        action: MenuAction,
        active: &mut ActiveBuild,
    ) -> Result<(), CliError> {
        let params = if action == MenuAction::RerunLast {
            let rerun = rerun::rerun_last_build(session, self.job_url, self.display).await?;
            *active = ActiveBuild::triggered(&rerun.result);
            rerun::print_rerun_result(self.display, self.job_url, "last build", &rerun);
            rerun.params
        } else {
            let result = session
                .client
                .trigger_build(self.job_url, self.params)
                .await?;
            *active = ActiveBuild::triggered(&result);
            let branch = self.params.get(self.branch_param).map(String::as_str);
            record_trigger(session, self.job_url, branch).await;
            if let Some(build_url) = &result.build_url {
                print_ok(&format!("Build started at {build_url}."));
            } else if result.queue_url.is_some() {
                print_ok(&format!("Build queued for {}.", self.display));
            } else {
                print_ok(&format!("Build triggered for {}.", self.display));
            }
            self.params.clone()
        };
        // The last build's parameters may not be the selection's, so their
        // names are checked as well.
        let mut sensitive_names = self.sensitive_names.clone();
        sensitive_names.extend(
            params
                .keys()
                .filter(|name| is_likely_sensitive_parameter_name(name))
                .cloned(),
        );
        let mut custom_params = clone_params(&params);
        let branch = custom_params.shift_remove(self.branch_param);
        print_build_tip(&BuildTip {
            job_url: self.job_url,
            default_branch: branch.is_none() && custom_params.is_empty(),
            branch: branch.as_deref().unwrap_or_default(),
            custom_params: &custom_params,
            sensitive_names: &sensitive_names,
            branch_param: self.branch_param,
            watch: false,
        });
        Ok(())
    }

    /// The read actions, cancel and pending inputs; each failure keeps the
    /// menu.
    async fn follow_up(
        &self,
        ctx: &Context,
        session: &Session,
        global: &GlobalArgs,
        action: MenuAction,
        active: &mut ActiveBuild,
    ) -> Result<ActionEffect, CliError> {
        match action {
            MenuAction::Logs => {
                let args = command_args(&[active.target_flag(self.job_url)]);
                logs::run_with(ctx, session, global, &args).await?;
            }
            MenuAction::History => {
                let args = command_args(&[format!("--job-url={}", self.job_url)]);
                if let Some(found) = history::run_with(ctx, session, global, &args).await? {
                    *active = found;
                }
            }
            MenuAction::PendingInputs => {
                let target = PendingInputsTarget {
                    job_url: self.job_url,
                    job_label: Some(self.display),
                    build_url: active.build_url.as_deref(),
                    queue_url: active.queue_url.as_deref(),
                };
                run_pending_inputs_menu(ctx, session, target).await?;
            }
            MenuAction::Cancel => {
                let args = command_args(&[active.target_flag(self.job_url)]);
                cancel::run_with(ctx, session, global, &args).await?;
            }
            _ => return Ok(ActionEffect::Error),
        }
        Ok(ActionEffect::Ok)
    }
}

/// What the build-pre flow chose.
struct Selection {
    job_url: String,
    job_label: String,
    matched_from_search: bool,
    branch: String,
    custom_params: IndexMap<String, String>,
    default_branch: bool,
    sensitive_names: BTreeSet<String>,
}

async fn resolve_interactive_build_selection(
    session: &Session,
    request: &InteractiveBuild,
) -> Result<Selection, CliError> {
    let provided_url = normalize_optional_job_url(request.job_url.as_deref());
    if let Some(url) = &provided_url {
        ensure_valid_url(url, "job-url")?;
    }
    let jobs = match provided_url {
        Some(_) => Vec::new(),
        None => load_build_jobs(session).await?,
    };
    let query = request.job.as_deref().map(str::trim).unwrap_or_default();
    let branch = request.branch.clone().unwrap_or_default();
    let parameter_mode = if !branch.is_empty() {
        Some(ParameterMode::Branch)
    } else if !request.custom_params.is_empty() {
        Some(ParameterMode::Custom)
    } else {
        None
    };
    let mut context = BuildPreContext {
        cache_dir: session.cache_dir.clone(),
        jenkins_url: session.env.jenkins_url.clone(),
        job_selection_locked: provided_url.is_some(),
        initial_query: (!query.is_empty()).then(|| query.to_string()),
        selected_job_url: provided_url.clone(),
        selected_job_label: provided_url.clone(),
        branch_param: request.branch_param.clone(),
        branch,
        custom_params: clone_params(&request.custom_params),
        parameter_mode,
        ..BuildPreContext::default()
    };
    let start = match provided_url {
        Some(_) => BuildPreState::PrepareBranch,
        None => BuildPreState::Entry,
    };
    let terminal = run_build_pre_flow(
        &mut context,
        start,
        async |initial_query| {
            pick_job(
                &session.cache_dir,
                &session.env.jenkins_url,
                &jobs,
                initial_query,
            )
        },
        async |job_url| session.client.get_job_parameter_definitions(job_url).await,
        async |definitions, context| {
            let job_url = context.selected_job_url.clone().unwrap_or_default();
            prompt_for_discovered_parameters(
                definitions,
                &context.branch_param,
                &context.branch,
                &context.custom_params,
                async || prompt_for_branch(session, &job_url).await,
            )
            .await
        },
    )
    .await?;
    if terminal != Terminal::Complete {
        return Err(operation_cancelled());
    }

    if context.default_branch
        && let Some(definitions) = context
            .parameter_definitions
            .as_ref()
            .filter(|definitions| !definitions.is_empty())
    {
        let sensitive: BTreeSet<String> = definitions
            .iter()
            .filter(|definition| definition.sensitive)
            .map(|definition| definition.name.clone())
            .collect();
        let mut defaults: IndexMap<String, String> = definitions
            .iter()
            .filter(|definition| !definition.sensitive)
            .filter_map(|definition| {
                let value = definition.default_value.as_ref()?;
                Some((definition.name.clone(), value.text()))
            })
            .collect();
        for definition in definitions {
            if !defaults.contains_key(&definition.name) {
                let shown = if definition.sensitive {
                    "<redacted>"
                } else {
                    "<Jenkins default>"
                };
                defaults.insert(definition.name.clone(), shown.to_string());
            }
        }
        print_parameter_summary(definitions, &defaults, &sensitive);
    }

    let Some(job_url) = normalize_optional_job_url(context.selected_job_url.as_deref()) else {
        return Err(CliError::usage("Job name is required.", vec![]));
    };
    let matched_from_search = provided_url
        .as_deref()
        .is_none_or(|provided| !are_same_job_urls(Some(&job_url), Some(provided)));
    let mut sensitive_names = context.sensitive_parameter_names.clone();
    sensitive_names.extend(
        context
            .custom_params
            .keys()
            .filter(|name| is_likely_sensitive_parameter_name(name))
            .cloned(),
    );
    Ok(Selection {
        job_label: context
            .selected_job_label
            .clone()
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| job_url.clone()),
        job_url,
        matched_from_search,
        branch: context.branch.trim().to_string(),
        custom_params: clone_params(&context.custom_params),
        default_branch: context.default_branch,
        sensitive_names,
    })
}

/// The branch for a job's branch parameter: picked from the cached
/// branches, or typed. Esc is `OPERATION_CANCELLED`.
async fn prompt_for_branch(session: &Session, job_url: &str) -> Result<String, CliError> {
    let cache_dir = &session.cache_dir;
    let jenkins_url = &session.env.jenkins_url;
    let cached = cached_branches(cache_dir, jenkins_url, job_url);
    if cached.is_empty() {
        let answer = prompts::text(Text {
            message: "Branch name",
            placeholder: Some("e.g. main"),
            ..Text::default()
        })?
        .ok_or_else(operation_cancelled)?;
        return Ok(answer.trim().to_string());
    }
    let mut choices = dedupe_case_insensitive(&cached);
    let mut removable =
        dedupe_case_insensitive(&cached_branch_history(cache_dir, jenkins_url, job_url));
    loop {
        let mut options: Vec<PromptOption> = choices
            .iter()
            .map(|branch| PromptOption::new(branch, branch))
            .collect();
        if !removable.is_empty() {
            options.push(PromptOption::new(
                BRANCH_REMOVE_VALUE,
                "Remove cached branch",
            ));
        }
        let response = prompts::branch_picker("Branch name", options, Some("e.g. main"))?
            .ok_or_else(operation_cancelled)?;
        if response == BRANCH_REMOVE_VALUE {
            let options: Vec<PromptOption> = removable
                .iter()
                .map(|branch| PromptOption::new(branch, branch))
                .collect();
            let picked = prompts::select("Remove cached branch", &options, None)?
                .ok_or_else(operation_cancelled)?;
            let picked = picked.trim();
            if remove_cached_branch(cache_dir, jenkins_url, job_url, picked).await? {
                removable = remove_branch(&removable, picked);
                choices = remove_branch(&choices, picked);
            }
            continue;
        }
        let branch = response.trim();
        if !branch.is_empty() {
            return Ok(branch.to_string());
        }
    }
}

/// The command line that repeats an interactive build.
struct BuildTip<'a> {
    job_url: &'a str,
    branch: &'a str,
    default_branch: bool,
    custom_params: &'a IndexMap<String, String>,
    sensitive_names: &'a BTreeSet<String>,
    branch_param: &'a str,
    watch: bool,
}

fn print_build_tip(tip: &BuildTip) {
    print_ok("TIP: Non-interactive equivalent:");
    print_line(&non_interactive_build_command(tip));
}

fn non_interactive_build_command(tip: &BuildTip) -> String {
    let mut parts = vec![
        SCRIPT_NAME.to_string(),
        "build".to_string(),
        "--non-interactive".to_string(),
        "--job-url".to_string(),
        shell_escape(tip.job_url),
    ];
    let branch = tip.branch.trim();
    if tip.default_branch || branch.is_empty() {
        if tip.custom_params.is_empty() {
            parts.push("--without-params".to_string());
        }
    } else {
        // A job may define its branch parameter as a password.
        let shown = if tip.sensitive_names.contains(tip.branch_param) {
            "<redacted>"
        } else {
            branch
        };
        parts.push("--branch".to_string());
        parts.push(shell_escape(shown));
        if !tip.branch_param.is_empty() && tip.branch_param != "BRANCH" {
            parts.push("--branch-param".to_string());
            parts.push(shell_escape(tip.branch_param));
        }
    }
    let mut entries: Vec<(&String, &String)> = tip.custom_params.iter().collect();
    entries.sort_by(|(left, _), (right, _)| locale_compare(left, right));
    for (key, value) in entries {
        let shown = if tip.sensitive_names.contains(key) {
            "<redacted>"
        } else {
            value
        };
        parts.push("--param".to_string());
        parts.push(shell_escape(&format!("{key}={shown}")));
    }
    if tip.watch {
        parts.push("--watch".to_string());
    }
    parts.join(" ")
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

/// What a poll leaves the watch loop to do.
enum Step {
    /// Poll again at once: the queue item became a build.
    Now,
    Sleep,
    Done(Watched),
}

/// Follows the build to its end, one status line per poll (a live spinner
/// when `spinner`), then prints its status. On a terminal, Esc stops the
/// watch and `c` cancels the build.
async fn watch_build_status(
    ctx: &Context,
    session: &Session,
    job_label: &str,
    start: WatchStart,
    spinner: bool,
) -> Result<Watched, CliError> {
    let mut spinner = spinner.then(WatchSpinner::on_terminal);
    let controls = WatchControls::listen(ctx);
    let prompt = if controls.is_some() {
        format!("Watching {job_label} (press Esc to stop, c to cancel)")
    } else {
        format!("Watching {job_label}")
    };
    if controls.is_some() {
        print_hint("Controls: Esc stops watching. Press c to cancel the build.");
    }
    if let Some(spinner) = spinner.as_mut() {
        spinner.start(&prompt);
    }
    let watched = follow_build(
        ctx,
        session,
        job_label,
        start,
        &mut spinner,
        controls.as_ref(),
        &prompt,
    )
    .await;
    if watched.is_err()
        && let Some(spinner) = spinner.as_mut()
    {
        spinner.error("Watch failed.");
    }
    watched
}

async fn follow_build(
    ctx: &Context,
    session: &Session,
    job_label: &str,
    start: WatchStart,
    spinner: &mut Option<WatchSpinner>,
    controls: Option<&WatchControls>,
    prompt: &str,
) -> Result<Watched, CliError> {
    let client = &session.client;
    let job_url = start.job_url.as_str();
    let mut build_url = start.build_url;
    let mut build_number = start.build_number;
    let mut queue_url = start.queue_url;
    let mut baseline = start.baseline;
    let mut cancel_issued = false;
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
        match controls.and_then(WatchControls::action) {
            Some(WatchAction::Stop) => {
                if let Some(spinner) = spinner.as_mut() {
                    spinner.stop("Watch stopped.");
                }
                return Ok(Watched {
                    cancelled: true,
                    ..Watched::ended("CANCELLED", build_number)
                });
            }
            Some(WatchAction::Cancel) => {
                if let Some(controls) = controls {
                    controls.clear();
                }
                match request_cancellation_for_watch_target(
                    session,
                    Some(job_url),
                    build_url.as_deref(),
                    queue_url.as_deref(),
                )
                .await
                {
                    Ok(WatchCancel::Build {
                        build_url: cancelled_url,
                        build_number: cancelled_number,
                        message,
                    }) => {
                        cancel_issued = true;
                        build_url = Some(cancelled_url);
                        build_number = cancelled_number.or(build_number);
                        queue_url = None;
                        persist_watch_message(spinner.as_mut(), prompt, &message);
                        continue;
                    }
                    Ok(WatchCancel::Queue { message }) => {
                        persist_watch_message(spinner.as_mut(), prompt, &message);
                        return Ok(Watched {
                            cancel_issued: true,
                            ..Watched::ended("ABORTED", build_number)
                        });
                    }
                    Err(error) => {
                        if let Some(spinner) = spinner.as_mut() {
                            spinner.stop("Cancel failed.");
                        }
                        print_menu_action_error(ctx, &error);
                        if let Some(spinner) = spinner.as_mut() {
                            spinner.start(prompt);
                        }
                    }
                }
            }
            None => {}
        }
        let poll: Result<Step, CliError> = async {
            if let Some(url) = build_url.clone() {
                let status = client.get_build_status(&url).await?;
                outage.recovered(&mut |message| report_outage(spinner.as_mut(), prompt, message));
                let number = status.build_number.or(build_number);
                let result = status.result_label();
                let message = format!(
                    "{job_label}: {}",
                    format_compact_status(number, &result, &status, known_total_stages)
                );
                emit_watch_message(spinner.as_mut(), &message, true);
                if status.building {
                    return Ok(Step::Sleep);
                }
                if let Some(spinner) = spinner.as_mut() {
                    spinner.stop("Build completed.");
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
                    cancel_issued,
                    ..Watched::ended(&result, number)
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
                    let message =
                        format!("Queue item for {job_label} was cancelled before it started.");
                    match spinner.as_mut() {
                        Some(spinner) => spinner.error(&message),
                        None => print_error(&message),
                    }
                    return Ok(Step::Done(Watched::ended("ABORTED", build_number)));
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
                let message = format!(
                    "{job_label}: Queued | Waiting for executor | Elapsed: {}",
                    elapsed(started_at)
                );
                emit_watch_message(spinner.as_mut(), &message, true);
                return Ok(Step::Sleep);
            }
            // Once the build is known, the build-URL branch reports its status.
            if let Some(watched) = find_watched_build(client, job_url, baseline).await? {
                build_number = Some(watched.build_number);
                build_url = Some(watched.build_url);
                return Ok(Step::Now);
            }
            let message = format!(
                "{job_label}: Waiting for build to start | Elapsed: {}",
                elapsed(started_at)
            );
            emit_watch_message(spinner.as_mut(), &message, true);
            Ok(Step::Sleep)
        }
        .await;
        match poll {
            Ok(Step::Done(watched)) => return Ok(watched),
            Ok(Step::Now) => continue,
            Ok(Step::Sleep) => {}
            Err(error) => {
                let delay = outage.retry_delay_ms(error, &mut |message| {
                    report_outage(spinner.as_mut(), prompt, message)
                })?;
                wait_for_poll_interval(controls, delay).await;
                continue;
            }
        }
        outage.recovered(&mut |message| report_outage(spinner.as_mut(), prompt, message));
        wait_for_poll_interval(
            controls,
            next_watch_poll_ms(completed_polls, start.interval_ms),
        )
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
                        return Ok(Some(Watched::ended("ABORTED", build_number)));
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
                        build_url: Some(status.build_url.unwrap_or(url)),
                        ..Watched::ended(
                            status.result.as_deref().unwrap_or("UNKNOWN"),
                            status.build_number.or(build_number),
                        )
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
                        build_url: build_url.clone(),
                        ..Watched::ended(
                            watched.result.as_deref().unwrap_or("UNKNOWN"),
                            build_number,
                        )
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
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                continue;
            }
        }
        outage.recovered(&mut print_warning);
        tokio::time::sleep(std::time::Duration::from_millis(next_watch_poll_ms(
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
    fn the_build_tip_redacts_sensitive_values_and_keeps_the_rest() {
        let params: IndexMap<String, String> = [
            ("API_TOKEN".to_string(), "tok".to_string()),
            ("ENV".to_string(), "prod".to_string()),
        ]
        .into_iter()
        .collect();
        let sensitive: BTreeSet<String> = ["API_TOKEN".to_string(), "DEPLOY_KEY".to_string()]
            .into_iter()
            .collect();
        let tip = |branch_param: &'static str| BuildTip {
            job_url: "https://ci.example/job/app/",
            branch: "s3cr3t-or-branch",
            default_branch: false,
            custom_params: &params,
            sensitive_names: &sensitive,
            branch_param,
            watch: false,
        };
        assert_eq!(
            non_interactive_build_command(&tip("BRANCH")),
            "jenkins-cli build --non-interactive --job-url 'https://ci.example/job/app/' \
             --branch 's3cr3t-or-branch' --param 'API_TOKEN=<redacted>' --param 'ENV=prod'"
        );
        // A branch parameter defined as a password is redacted like any other.
        assert_eq!(
            non_interactive_build_command(&tip("DEPLOY_KEY")),
            "jenkins-cli build --non-interactive --job-url 'https://ci.example/job/app/' \
             --branch '<redacted>' --branch-param 'DEPLOY_KEY' \
             --param 'API_TOKEN=<redacted>' --param 'ENV=prod'"
        );
    }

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
