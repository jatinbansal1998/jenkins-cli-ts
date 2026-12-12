//! `build`: trigger a job, optionally watching it to the end; interactively,
//! the job picker, branch and parameter prompts, the watch question and the
//! follow-up menu.

use std::cell::Cell;
use std::collections::BTreeSet;

use indexmap::IndexMap;
use serde::Serialize;

use super::auth::shell_escape;
use super::trigger::{print_started, trigger};
use super::wait::{WaitOptions, WaitResult, WatchStyle, wait_for_build};
use super::{
    ActiveBuild, check_job_exclusivity, command_args, dispatch_active_build_action, history,
    job_query, open_session, rerun,
};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::BuildArgs;
use crate::config::resolve::assert_protected_mutation_allowed;
use crate::context::Context;
use crate::error::{CliError, ErrorCode, exit_code_for_build_result};
use crate::flows::build_pre::{
    BRANCH_REMOVE_VALUE, BuildPreContext, BuildPreState, ParameterMode, branch_choices_with_git,
    branch_picker_options, remove_branch_from_cache, run_build_pre_flow,
};
use crate::flows::job_parameters::{print_parameter_summary, prompt_for_discovered_parameters};
use crate::flows::job_picker::pick_job;
use crate::flows::{ActionEffect, MenuAction, Terminal, menu_action_result, run_build_post_flow};
use crate::format::locale_compare;
use crate::jenkins::normalize::{is_likely_sensitive_parameter_name, validate_build_parameters};
use crate::jenkins::urls::{are_same_job_urls, canonical_job_url, normalize_optional_job_url};
use crate::jobs::fuzzy::job_display_name;
use crate::jobs::resolve_job_match_refreshing;
use crate::jobs::state::{cached_branch_history, cached_branches, dedupe_case_insensitive};
use crate::output::{emit_json_success, print_hint, print_line, print_ok};
use crate::prompts::{self, PromptOption, Text, operation_cancelled};
use crate::session::{OutputMode, Session};
use crate::targets::{
    UrlFlag, ensure_valid_url, infer_job_non_interactive, load_jobs_non_empty,
    maybe_refresh_for_git_branch, normalize_controller_target_url, record_repo_recent_for_session,
};
use crate::watch::follow::FollowTarget;
use crate::watch::notify::notify_build_complete;
use crate::watch::parse_watch_interval_ms;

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
    watch: Option<bool>,
    interval_ms: Option<u64>,
    return_to_caller: bool,
}

pub async fn run(
    ctx: &Context,
    global: &GlobalArgs,
    args: &BuildArgs,
    branch_param_passed: bool,
) -> Result<u8, CliError> {
    let session = open_session(ctx, global, "build")?;
    let custom_params = parse_build_custom_params(&args.param)?;
    let branch_param = normalize_branch_param(if branch_param_passed {
        &args.branch_param
    } else {
        &session.env.branch_param_default
    })?;
    assert_protected_mutation_allowed(&session.env)?;
    let job = job_query(&args.job)?;
    let branch = args.branch.clone().unwrap_or_default();
    let default_branch = !session.interactive() && (args.without_params || args.default_branch);
    validate_build_options(
        job.as_deref(),
        args.job.job_url.as_deref(),
        &branch,
        &custom_params,
        default_branch,
    )?;
    let job_url = normalize_optional_job_url(args.job.job_url.as_deref())
        .map(|u| normalize_controller_target_url(&u, &session.env.jenkins_url, UrlFlag::JobUrl))
        .transpose()?;
    let request = BuildRequest {
        job,
        job_url,
        branch,
        custom_params,
        default_branch,
        branch_param,
        watch: args.watch,
        interval_ms: parse_watch_interval_ms(args.interval.interval.as_deref())?,
        return_to_caller: false,
    };
    if session.interactive() {
        let exit_code = Cell::new(0);
        run_interactive(ctx, &session, request, &exit_code).await?;
        return Ok(exit_code.get());
    }
    let (receipt, code) = run_build_once(ctx, &session, request).await?;
    if session.mode == OutputMode::Json {
        emit_json_success("build", &receipt);
    }
    Ok(code)
}

/// The menus' "Build": interactive build of one job, returning control to caller.
pub async fn run_from_menu(
    ctx: &Context,
    session: &Session,
    job_url: &str,
    exit_code: &Cell<u8>,
) -> Result<ActionEffect, CliError> {
    assert_protected_mutation_allowed(&session.env)?;
    let request = BuildRequest {
        job: None,
        job_url: Some(job_url.to_string()),
        branch: String::new(),
        custom_params: IndexMap::new(),
        default_branch: false,
        branch_param: normalize_branch_param(&session.env.branch_param_default)?,
        watch: None,
        interval_ms: None,
        return_to_caller: true,
    };
    let root = run_interactive(ctx, session, request, exit_code).await?;
    Ok(if root {
        ActionEffect::Root
    } else {
        ActionEffect::Ok
    })
}

/// `--param KEY=VALUE`, each key once.
fn parse_build_custom_params(entries: &[String]) -> Result<IndexMap<String, String>, CliError> {
    let mut params = IndexMap::new();
    for entry in entries {
        let Some(equals) = entry.find('=').filter(|&i| i > 0) else {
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
    check_job_exclusivity(job, job_url)?;
    if default_branch && !branch.is_empty() {
        return Err(either_or(
            "Use either --branch or --without-params, not both.",
        ));
    }
    if default_branch && !custom_params.is_empty() {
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

fn clone_params(params: &IndexMap<String, String>) -> IndexMap<String, String> {
    params
        .iter()
        .filter(|(k, _)| !k.trim().is_empty())
        .map(|(k, v)| (k.trim().to_string(), v.clone()))
        .collect()
}

struct TriggerConfig {
    branch: String,
    custom_params: IndexMap<String, String>,
    default_branch: bool,
    params: IndexMap<String, String>,
}

fn resolve_trigger_config(
    branch: &str,
    custom_params: &IndexMap<String, String>,
    default_branch: bool,
    branch_param: &str,
) -> Result<TriggerConfig, CliError> {
    let branch = branch.trim().to_string();
    let custom_params = clone_params(custom_params);
    if default_branch {
        validate_build_options(None, None, &branch, &custom_params, true)?;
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
    let without = branch.is_empty() && custom_params.is_empty();
    Ok(TriggerConfig {
        branch,
        custom_params,
        default_branch: without,
        params: if without { IndexMap::new() } else { params },
    })
}

async fn resolve_build_job(
    session: &Session,
    job: Option<&str>,
    job_url: Option<&str>,
) -> Result<(String, String, bool), CliError> {
    if let Some(url) = normalize_optional_job_url(job_url) {
        ensure_valid_url(&url, "job-url")?;
        record_repo_recent_for_session(session, &url).await;
        return Ok((url.clone(), url, false));
    }
    let (jobs, freshly_fetched) = load_jobs_non_empty(session).await?;
    let query = job.map(str::trim).unwrap_or_default();
    let (selected, matched) = if query.is_empty() {
        (
            infer_job_non_interactive(session, &jobs, freshly_fetched).await?,
            false,
        )
    } else {
        (
            resolve_job_match_refreshing(
                &session.client,
                &session.job_cache_env(),
                &session.cache_dir,
                query,
                &jobs,
            )
            .await?,
            true,
        )
    };
    record_repo_recent_for_session(session, &selected.url).await;
    Ok((selected.url.clone(), job_display_name(&selected), matched))
}

async fn run_build_once(
    ctx: &Context,
    session: &Session,
    request: BuildRequest,
) -> Result<(BuildReceipt, u8), CliError> {
    let structured = session.mode == OutputMode::Json;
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
    let config = resolve_trigger_config(
        branch,
        &request.custom_params,
        request.default_branch,
        &request.branch_param,
    )?;
    let mut params = config.params;
    let definitions = if params.is_empty() {
        Vec::new()
    } else {
        match session.client.get_job_parameter_definitions(&job_url).await {
            Ok(defs) => defs,
            Err(e) if e.code == ErrorCode::JenkinsAuthError => return Err(e),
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
    if !config.branch.is_empty()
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

    let triggered = trigger(session, &job_url, &params, Some(&config.branch)).await?;
    if !structured {
        print_started(&display, &job_url, &triggered);
    }
    let active = ActiveBuild::triggered(&triggered);
    let result = triggered.result;
    let receipt_job_url = canonical_job_url(result.job_url.as_deref().unwrap_or(&job_url));
    let initially_queued = result.queue_url.is_some() && result.build_url.is_none();

    if request.watch != Some(true) {
        return Ok((
            BuildReceipt {
                job: display,
                job_url: receipt_job_url,
                queued: initially_queued,
                queue_url: result.queue_url,
                queue_id: result.queue_id,
                build_url: result.build_url,
                build_number: result.build_number,
                result: None,
            },
            0,
        ));
    }
    let watched = watch_triggered(
        ctx,
        session,
        &display,
        &job_url,
        &active,
        request.interval_ms,
        false,
        structured,
    )
    .await?;
    let code = finish_watch(ctx, &display, &watched).await.unwrap_or(0);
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
            queued: watched.cancelled && initially_queued,
            result: Some(watched.result),
        },
        code,
    ))
}

async fn finish_watch(ctx: &Context, display: &str, watched: &WaitResult) -> Option<u8> {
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

async fn run_interactive(
    ctx: &Context,
    session: &Session,
    mut request: BuildRequest,
    exit_code: &Cell<u8>,
) -> Result<bool, CliError> {
    loop {
        let selection = match resolve_interactive_build_selection(session, &request).await {
            Err(e) if e.code == ErrorCode::OperationCancelled => return Ok(false),
            res => res?,
        };
        let job_url = selection.job_url.clone();
        let display = selection.job_label.clone();
        let config = resolve_trigger_config(
            &selection.branch,
            &selection.custom_params,
            selection.default_branch,
            &request.branch_param,
        )?;
        if selection.matched_from_search {
            print_ok(&format!("Selected job: {display}."));
        }
        let triggered = trigger(session, &job_url, &config.params, Some(&config.branch)).await?;
        print_started(&display, &job_url, &triggered);

        let should_watch = match request.watch {
            Some(watch) => watch,
            None => prompts::confirm("Watch build status until completion?", true)?
                .ok_or_else(operation_cancelled)?,
        };
        print_build_tip(&BuildTip {
            job_url: &job_url,
            branch: &config.branch,
            default_branch: config.default_branch,
            custom_params: &config.custom_params,
            sensitive_names: &selection.sensitive_names,
            branch_param: &request.branch_param,
            watch: should_watch,
        });
        let mut active = ActiveBuild::triggered(&triggered);
        if should_watch {
            let watched = watch_active(
                ctx,
                session,
                &display,
                &job_url,
                &active,
                request.interval_ms,
            )
            .await?;
            active.watched(watched.build_url.clone(), watched.build_number);
            if let Some(failed) = finish_watch(ctx, &display, &watched).await {
                exit_code.set(failed);
            }
        }

        let mut failure: Option<CliError> = None;
        let post = PostBuild {
            job_url: &job_url,
            display: &display,
            params: &config.params,
            sensitive_names: &selection.sensitive_names,
            branch_param: &request.branch_param,
        };
        let terminal =
            run_build_post_flow(
                &display,
                request.return_to_caller,
                async |action| match action {
                    MenuAction::Rerun | MenuAction::RerunLast => {
                        match post.rerun(session, action, &mut active).await {
                            Ok(()) => ActionEffect::Ok,
                            Err(e) => {
                                failure = Some(e);
                                ActionEffect::Exit
                            }
                        }
                    }
                    MenuAction::Watch => match watch_active(
                        ctx,
                        session,
                        &display,
                        &job_url,
                        &active,
                        request.interval_ms,
                    )
                    .await
                    {
                        Ok(watched) => {
                            active.watched(watched.build_url.clone(), watched.build_number);
                            if watched.cancelled {
                                ActionEffect::WatchCancelled
                            } else {
                                if let Some(failed) = finish_watch(ctx, &display, &watched).await {
                                    exit_code.set(failed);
                                }
                                ActionEffect::Ok
                            }
                        }
                        Err(e) => menu_action_result(ctx, Err(e)),
                    },
                    MenuAction::History => {
                        let args = command_args(&[format!("--job-url={job_url}")]);
                        let res = history::run_with(ctx, session, &args).await.map(|found| {
                            if let Some(found) = found {
                                active = found;
                            }
                            ActionEffect::Ok
                        });
                        menu_action_result(ctx, res)
                    }
                    _ => {
                        let res = dispatch_active_build_action(
                            ctx,
                            session,
                            action,
                            &job_url,
                            &display,
                            &mut active,
                        )
                        .await;
                        menu_action_result(ctx, res)
                    }
                },
            )
            .await?;
        if let Some(error) = failure {
            return Err(error);
        }
        match terminal {
            Terminal::Repeat => {
                request.job = None;
                request.job_url = None;
                request.branch.clear();
                request.custom_params.clear();
            }
            Terminal::ReturnToCallerRoot => return Ok(true),
            _ => return Ok(false),
        }
    }
}

struct PostBuild<'a> {
    job_url: &'a str,
    display: &'a str,
    params: &'a IndexMap<String, String>,
    sensitive_names: &'a BTreeSet<String>,
    branch_param: &'a str,
}

impl PostBuild<'_> {
    async fn rerun(
        &self,
        session: &Session,
        action: MenuAction,
        active: &mut ActiveBuild,
    ) -> Result<(), CliError> {
        let params = if action == MenuAction::RerunLast {
            let rerun = rerun::rerun_last_build(session, self.job_url, self.display).await?;
            *active = ActiveBuild::triggered(&rerun.triggered);
            rerun::print_rerun_result(self.display, self.job_url, "last build", &rerun);
            rerun.params
        } else {
            let branch = self.params.get(self.branch_param).map(String::as_str);
            let triggered = trigger(session, self.job_url, self.params, branch).await?;
            *active = ActiveBuild::triggered(&triggered);
            print_started(self.display, self.job_url, &triggered);
            self.params.clone()
        };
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
}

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
    request: &BuildRequest,
) -> Result<Selection, CliError> {
    let provided_url = normalize_optional_job_url(request.job_url.as_deref());
    if let Some(url) = &provided_url {
        ensure_valid_url(url, "job-url")?;
    }
    let query = request.job.as_deref().map(str::trim).unwrap_or_default();
    let jobs = match provided_url {
        Some(_) => Vec::new(),
        None => {
            let (jobs, freshly_fetched) = load_jobs_non_empty(session).await?;
            if query.is_empty() {
                maybe_refresh_for_git_branch(session, jobs, freshly_fetched).await?
            } else {
                jobs
            }
        }
    };
    let git_branch = session.git_context().and_then(|git| git.branch.clone());
    let parameter_mode = if !request.branch.is_empty() {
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
        branch: request.branch.clone(),
        custom_params: clone_params(&request.custom_params),
        parameter_mode,
        git_branch: git_branch.clone(),
        ..BuildPreContext::default()
    };
    let start = if provided_url.is_some() {
        BuildPreState::PrepareBranch
    } else {
        BuildPreState::Entry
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
                session.git_context(),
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
                async || prompt_for_branch(session, &job_url, git_branch.as_deref()).await,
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
            .filter(|d| !d.is_empty())
    {
        let sensitive: BTreeSet<String> = definitions
            .iter()
            .filter(|d| d.sensitive)
            .map(|d| d.name.clone())
            .collect();
        let defaults: IndexMap<String, String> = definitions
            .iter()
            .map(|d| {
                let v = if d.sensitive {
                    "<redacted>".to_string()
                } else {
                    d.default_value
                        .as_ref()
                        .map_or_else(|| "<Jenkins default>".to_string(), |v| v.text())
                };
                (d.name.clone(), v)
            })
            .collect();
        print_parameter_summary(definitions, &defaults, &sensitive);
    }

    let Some(job_url) = normalize_optional_job_url(context.selected_job_url.as_deref()) else {
        return Err(CliError::usage("Job name is required.", vec![]));
    };
    record_repo_recent_for_session(session, &job_url).await;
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

async fn prompt_for_branch(
    session: &Session,
    job_url: &str,
    git_branch: Option<&str>,
) -> Result<String, CliError> {
    let cache_dir = &session.cache_dir;
    let jenkins_url = &session.env.jenkins_url;
    let mut choices = branch_choices_with_git(
        &cached_branches(cache_dir, jenkins_url, job_url),
        git_branch,
    );
    if choices.is_empty() {
        let answer = prompts::text(Text {
            message: "Branch name",
            placeholder: Some("e.g. main"),
            ..Text::default()
        })?
        .ok_or_else(operation_cancelled)?;
        return Ok(answer.trim().to_string());
    }
    let mut removable =
        dedupe_case_insensitive(&cached_branch_history(cache_dir, jenkins_url, job_url));
    loop {
        let options = branch_picker_options(&choices, &removable, git_branch);
        let response = prompts::branch_picker("Branch name", options, Some("e.g. main"))?
            .ok_or_else(operation_cancelled)?;
        if response == BRANCH_REMOVE_VALUE {
            let options: Vec<PromptOption> =
                removable.iter().map(|b| PromptOption::new(b, b)).collect();
            let picked = prompts::select("Remove cached branch", &options, None)?
                .ok_or_else(operation_cancelled)?;
            remove_branch_from_cache(
                cache_dir,
                jenkins_url,
                job_url,
                picked.trim(),
                git_branch,
                &mut choices,
                &mut removable,
            )
            .await?;
            continue;
        }
        let branch = response.trim();
        if !branch.is_empty() {
            return Ok(branch.to_string());
        }
    }
}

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
        let shown = if tip.sensitive_names.contains(tip.branch_param) {
            "<redacted>"
        } else {
            branch
        };
        parts.extend(["--branch".to_string(), shell_escape(shown)]);
        if !tip.branch_param.is_empty() && tip.branch_param != "BRANCH" {
            parts.extend(["--branch-param".to_string(), shell_escape(tip.branch_param)]);
        }
    }
    let mut entries: Vec<(&String, &String)> = tip.custom_params.iter().collect();
    entries.sort_by(|(l, _), (r, _)| locale_compare(l, r));
    for (key, value) in entries {
        let shown = if tip.sensitive_names.contains(key) {
            "<redacted>"
        } else {
            value
        };
        parts.extend([
            "--param".to_string(),
            shell_escape(&format!("{key}={shown}")),
        ]);
    }
    if tip.watch {
        parts.push("--watch".to_string());
    }
    parts.join(" ")
}

fn notification_message(job_label: &str, build_number: Option<i64>, result: &str) -> String {
    let base = match build_number {
        Some(n) => format!("Build #{n} {result}"),
        None => format!("Build {result}"),
    };
    if job_label.is_empty() {
        base
    } else {
        format!("{base} ({job_label})")
    }
}

/// A post-build menu's "Watch" of the build a trigger started.
pub async fn watch_active(
    ctx: &Context,
    session: &Session,
    display: &str,
    job_url: &str,
    active: &ActiveBuild,
    interval_ms: Option<u64>,
) -> Result<WaitResult, CliError> {
    watch_triggered(
        ctx,
        session,
        display,
        job_url,
        active,
        interval_ms,
        ctx.stdout_is_tty,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn watch_triggered(
    ctx: &Context,
    session: &Session,
    label: &str,
    job_url: &str,
    active: &ActiveBuild,
    interval_ms: Option<u64>,
    spinner: bool,
    suppress_output: bool,
) -> Result<WaitResult, CliError> {
    wait_for_build(
        ctx,
        session,
        label,
        FollowTarget::Triggered {
            job_url: job_url.to_string(),
            build_url: active.build_url.clone(),
            build_number: active.build_number,
            queue_url: active.queue_url.clone(),
            baseline: active.baseline,
        },
        &WaitOptions {
            interval_ms,
            timeout_ms: None,
            spinner,
            suppress_output,
            style: WatchStyle::Build,
        },
    )
    .await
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
