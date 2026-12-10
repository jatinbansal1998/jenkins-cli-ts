//! `input list|approve|abort`: pending Pipeline `input` steps. Ported from
//! `src/commands/input.ts`. Every mutation re-reads the action right before
//! its single POST and reports success only on an accepted response.

use serde::Serialize;

use super::{job_query, non_interactive, open_session};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::{BuildTargetArgs, InputCommand, InputMutationArgs};
use crate::config::resolve::assert_protected_mutation_allowed;
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::flows::print_menu_action_error;
use crate::jenkins::client::{InputOperation, JenkinsClient};
use crate::jenkins::http::{PostSubmission, RejectionKind};
use crate::jenkins::models::{PendingInputAction, PendingInputParameter};
use crate::jenkins::normalize::sanitize_input_text;
use crate::jenkins::urls::{canonical_job_url, normalize_job_url};
use crate::output::{emit_json_success, print_line, print_ok};
use crate::prompts::{self, PromptOption, operation_cancelled};
use crate::session::Session;
use crate::targets::{ResolvedTarget, SelectorArgs, parse_build_selection, resolve_build_selector};

struct InputBuild {
    job_url: String,
    job_label: String,
    build_url: String,
    build_number: Option<i64>,
    building: bool,
    result: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonInputBuild {
    job_url: String,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    number: Option<i64>,
    building: bool,
    result: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonInputAction {
    id: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    proceed_text: Option<String>,
    /// `null` when Jenkins did not report parameter metadata.
    requires_parameters: Option<bool>,
    parameters: Option<Vec<PendingInputParameter>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proceed_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    abort_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    approval_url: Option<String>,
}

#[derive(Debug, Serialize)]
struct JsonInputList {
    build: JsonInputBuild,
    actions: Vec<JsonInputAction>,
}

#[derive(Debug, Serialize)]
struct JsonActionRef {
    id: String,
    message: String,
}

/// Receipt for a confirmed approve/abort. An unconfirmed submission is an
/// `INPUT_OUTCOME_UNKNOWN` error, never a receipt.
#[derive(Debug, Serialize)]
struct JsonInputReceipt {
    operation: &'static str,
    disposition: &'static str,
    build: JsonInputBuild,
    action: JsonActionRef,
}

/// A rejected submission's fields.
struct Rejection<'a> {
    http_status: u16,
    detail: Option<&'a str>,
    kind: RejectionKind,
}

fn verb(operation: InputOperation) -> &'static str {
    match operation {
        InputOperation::Approve => "approve",
        InputOperation::Abort => "abort",
    }
}

pub async fn run(
    ctx: &Context,
    global: &GlobalArgs,
    command: &InputCommand,
) -> Result<(), CliError> {
    match command {
        InputCommand::List(args) => run_list(ctx, global, args).await,
        InputCommand::Approve(args) => {
            run_mutation(ctx, global, args, InputOperation::Approve).await
        }
        InputCommand::Abort(args) => run_mutation(ctx, global, args, InputOperation::Abort).await,
    }
}

fn selector(args: &BuildTargetArgs) -> Result<SelectorArgs, CliError> {
    Ok(SelectorArgs {
        job: job_query(&args.job)?,
        job_url: args.job.job_url.clone(),
        build: parse_build_selection(args.build.build.as_deref())?,
        build_url: args.build_url.build_url.clone(),
        ..SelectorArgs::default()
    })
}

async fn run_list(
    ctx: &Context,
    global: &GlobalArgs,
    args: &BuildTargetArgs,
) -> Result<(), CliError> {
    let session = open_session(ctx, global, "input list")?;
    let selector = selector(args)?;
    let non_interactive = non_interactive(ctx, global) || global.json;
    let target = resolve_input_build(&session, &selector, non_interactive).await?;
    let actions = session
        .client
        .list_pending_input_actions(&target.build_url)
        .await?;
    if global.json {
        emit_json_success(
            "input list",
            &JsonInputList {
                build: json_input_build(&target),
                actions: actions.iter().map(json_input_action).collect(),
            },
        );
        return Ok(());
    }
    print_pending_inputs(&target, &actions);
    Ok(())
}

async fn run_mutation(
    ctx: &Context,
    global: &GlobalArgs,
    args: &InputMutationArgs,
    operation: InputOperation,
) -> Result<(), CliError> {
    let command = format!("input {}", verb(operation));
    let session = open_session(ctx, global, &command)?;
    let selector = selector(&args.target)?;
    assert_protected_mutation_allowed(&session.env)?;
    let non_interactive = non_interactive(ctx, global) || global.json;
    let yes = args.yes;
    if non_interactive && !yes {
        let verb = verb(operation);
        return Err(CliError::new(
            ErrorCode::InputConfirmationRequired,
            format!("Refusing to {verb} a pending input without confirmation."),
            vec![format!(
                "Pass --yes to {verb} non-interactively (--json and --non-interactive alone never submit)."
            )],
        ));
    }
    let target = resolve_input_build(&session, &selector, non_interactive).await?;
    let action = select_pending_input(
        &session.client,
        &target,
        args.id.as_deref(),
        non_interactive,
    )
    .await?;
    if operation == InputOperation::Approve {
        assert_parameterless_approval(&action)?;
    }
    if !yes {
        match confirm_settle(operation, &target, &action)? {
            Some(true) => {}
            Some(false) => {
                print_skipped(operation);
                return Ok(());
            }
            None => return Err(operation_cancelled()),
        }
    }
    let receipt = settle_pending_input(&session.client, operation, &target, &action).await?;
    if global.json {
        emit_json_success(&command, &receipt);
        return Ok(());
    }
    print_settled(&receipt, &target);
    Ok(())
}

/// Shows the build and input, then asks; `None` is Esc.
fn confirm_settle(
    operation: InputOperation,
    target: &InputBuild,
    action: &PendingInputAction,
) -> Result<Option<bool>, CliError> {
    let verb = match operation {
        InputOperation::Approve => "Approve",
        InputOperation::Abort => "Abort",
    };
    print_ok(&format!(
        "Build: {} ({})",
        build_label(target),
        target.build_url
    ));
    print_ok(&format!(
        "Input: {}: {}",
        display_id(action),
        display_message(action)
    ));
    prompts::confirm(
        &format!(
            "{verb} input \"{}\" on {}?",
            display_id(action),
            build_label(target)
        ),
        false,
    )
}

fn print_skipped(operation: InputOperation) {
    print_ok(match operation {
        InputOperation::Approve => "Approval skipped.",
        InputOperation::Abort => "Abort skipped.",
    });
}

fn print_settled(receipt: &JsonInputReceipt, target: &InputBuild) {
    let done = match receipt.disposition {
        "approved" => "Approved",
        _ => "Aborted",
    };
    print_ok(&format!(
        "{done} input \"{}\" on {}.",
        sanitize_input_text(&receipt.action.id),
        build_label(target)
    ));
    print_ok(&format!("Build URL: {}", target.build_url));
}

const BACK_VALUE: &str = "__jenkins_cli_input_back__";
const APPROVE_VALUE: &str = "approve";
const ABORT_VALUE: &str = "abort";

/// What a menu knows about the build to act on.
pub struct PendingInputsTarget<'a> {
    /// The job the menu was opened from; every build acted on must belong to it.
    pub job_url: &'a str,
    pub job_label: Option<&'a str>,
    pub build_url: Option<&'a str>,
    /// A build the caller triggered that may not have left the queue yet.
    pub queue_url: Option<&'a str>,
}

/// The sub-menu the list, build, status and history menus open: the build's
/// pending inputs, then an operation, a confirmation and the submission.
/// Back, Esc, a declined confirmation or a failed submission return to the
/// inputs; listing and selecting never submit anything.
pub async fn run_pending_inputs_menu(
    ctx: &Context,
    session: &Session,
    opened_from: PendingInputsTarget<'_>,
) -> Result<(), CliError> {
    let client = &session.client;
    let mut build_url = opened_from.build_url.map(str::to_string);
    if build_url.is_none()
        && let Some(queue_url) = opened_from.queue_url
    {
        // Never fall back to the job's latest build for a queued trigger:
        // that could be the previous run. Wait for the queue item to start.
        let Some(started) = client
            .get_queue_build(queue_url)
            .await?
            .and_then(|queued| queued.build_url)
        else {
            print_ok(&format!(
                "{} is still queued; pending inputs appear once the build starts.",
                opened_from.job_label.unwrap_or(queue_url)
            ));
            return Ok(());
        };
        build_url = Some(started);
    }
    let selector = match build_url {
        Some(url) => SelectorArgs {
            build_url: Some(assert_build_belongs_to_job(
                &url,
                opened_from.job_url,
                opened_from.job_label,
            )?),
            ..SelectorArgs::default()
        },
        None => SelectorArgs {
            job_url: Some(opened_from.job_url.to_string()),
            ..SelectorArgs::default()
        },
    };
    let mut target = resolve_input_build(session, &selector, true).await?;
    if let Some(label) = opened_from.job_label {
        target.job_label = label.to_string();
    }
    loop {
        let actions = client.list_pending_input_actions(&target.build_url).await?;
        if actions.is_empty() {
            print_ok(&format!(
                "No pending input actions for {}.",
                build_label(&target)
            ));
            return Ok(());
        }
        let mut options: Vec<PromptOption> = actions
            .iter()
            .map(|action| PromptOption::new(&action.id, action_label(action)))
            .collect();
        options.push(PromptOption::new(BACK_VALUE, "Back"));
        let message = format!("Pending inputs for {}", build_label(&target));
        let Some(selected) = prompts::select(&message, &options, None)? else {
            return Ok(());
        };
        if selected == BACK_VALUE {
            return Ok(());
        }
        let Some(action) = actions.iter().find(|action| action.id == selected) else {
            continue;
        };
        // Only what Jenkins returned a usable link for. A parameterized
        // approval stays visible, labelled unsupported, so the user gets the
        // stable error and the Jenkins link instead of a missing option.
        let mut operations = Vec::new();
        if action.proceed_url.is_some() {
            operations.push(PromptOption::new(APPROVE_VALUE, approve_label(action)));
        }
        if action.abort_url.is_some() {
            operations.push(PromptOption::new(ABORT_VALUE, "Abort"));
        }
        operations.push(PromptOption::new(BACK_VALUE, "Back"));
        let message = format!(
            "Input \"{}\" on {}: {}",
            display_id(action),
            build_label(&target),
            display_message(action)
        );
        let operation = match prompts::select(&message, &operations, None)?.as_deref() {
            Some(APPROVE_VALUE) => InputOperation::Approve,
            Some(ABORT_VALUE) => InputOperation::Abort,
            _ => continue,
        };
        // Stay on this build's inputs so the user can retry or pick another.
        if let Err(error) = settle_from_menu(session, operation, &target, action).await {
            print_menu_action_error(ctx, &error);
        }
    }
}

async fn settle_from_menu(
    session: &Session,
    operation: InputOperation,
    target: &InputBuild,
    action: &PendingInputAction,
) -> Result<(), CliError> {
    assert_protected_mutation_allowed(&session.env)?;
    if operation == InputOperation::Approve {
        assert_parameterless_approval(action)?;
    }
    match confirm_settle(operation, target, action)? {
        None => {
            print_ok("Operation cancelled.");
            return Ok(());
        }
        Some(false) => {
            print_skipped(operation);
            return Ok(());
        }
        Some(true) => {}
    }
    let receipt = settle_pending_input(&session.client, operation, target, action).await?;
    print_settled(&receipt, target);
    Ok(())
}

/// Menus hand over build URLs that came from Jenkins (queue items, history
/// entries, status). Only a numeric build directly under the originating job
/// is accepted, so a stray URL can never move the action to another job.
fn assert_build_belongs_to_job(
    build_url: &str,
    job_url: &str,
    job_label: Option<&str>,
) -> Result<String, CliError> {
    let job_prefix = format!("{}/", normalize_job_url(job_url));
    let normalized = build_url.trim().trim_end_matches('/');
    match normalized.strip_prefix(&job_prefix) {
        Some(rest) if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) => {
            Ok(format!("{job_prefix}{rest}/"))
        }
        _ => Err(CliError::new(
            ErrorCode::PipelineInputInvalidResponse,
            format!(
                "Build URL {} does not belong to {}.",
                sanitize_input_text(build_url),
                job_label.unwrap_or(job_url)
            ),
            vec!["Pending inputs are only acted on for builds of the selected job.".to_string()],
        )),
    }
}

fn action_label(action: &PendingInputAction) -> String {
    format!("{}: {}", display_id(action), display_message(action))
}

fn approve_label(action: &PendingInputAction) -> String {
    match &action.parameters {
        None => "Approve (parameter metadata unavailable)".to_string(),
        Some(parameters) if !parameters.is_empty() => format!(
            "Approve (requires {} parameter{}, unsupported)",
            parameters.len(),
            if parameters.len() == 1 { "" } else { "s" }
        ),
        Some(_) => match action
            .proceed_text
            .as_deref()
            .filter(|text| !text.is_empty())
        {
            Some(text) => format!("Approve ({})", sanitize_input_text(text)),
            None => "Approve".to_string(),
        },
    }
}

async fn resolve_input_build(
    session: &Session,
    selector: &SelectorArgs,
    non_interactive: bool,
) -> Result<InputBuild, CliError> {
    let job = match resolve_build_selector(session, selector, non_interactive).await? {
        ResolvedTarget::Queue { .. } => {
            return Err(CliError::usage(
                "Queue items cannot have pending inputs.",
                vec![
                    "Wait for the build to start, then target it with --build or --build-url."
                        .to_string(),
                ],
            ));
        }
        ResolvedTarget::Build {
            job_url,
            job_label,
            build_url,
            build_number,
        } => {
            // The selector validated this URL against the active controller.
            // Jenkins' own `url` field is display data and must never
            // replace it, or every later request would trust the server.
            let status = session.client.get_build_status(&build_url).await?;
            return Ok(InputBuild {
                job_url,
                job_label,
                build_url,
                build_number: Some(build_number as i64),
                building: status.building,
                result: status.result,
            });
        }
        ResolvedTarget::Job(job) => job,
    };
    let Some(last) = session.client.get_last_build(&job.job_url).await? else {
        return Err(CliError::new(
            ErrorCode::NoBuilds,
            format!("No builds found for {}.", job.job_label),
            vec!["Pending inputs only exist on a running Pipeline build.".to_string()],
        ));
    };
    // Only the number is taken from Jenkins; the URL is rebuilt under the
    // validated job URL so a hostile response cannot redirect authenticated
    // requests elsewhere.
    if last.build_number <= 0 || last.build_number > 9_007_199_254_740_991 {
        return Err(CliError::new(
            ErrorCode::PipelineInputInvalidResponse,
            format!(
                "Unexpected Jenkins response while trying to resolve the latest build of {}: invalid build number.",
                job.job_label
            ),
            vec!["Retry with an explicit --build or --build-url.".to_string()],
        ));
    }
    Ok(InputBuild {
        build_url: format!("{}/{}/", normalize_job_url(&job.job_url), last.build_number),
        job_url: job.job_url,
        job_label: job.job_label,
        build_number: Some(last.build_number),
        building: last.building,
        result: last.result,
    })
}

async fn select_pending_input(
    client: &JenkinsClient,
    target: &InputBuild,
    id: Option<&str>,
    non_interactive: bool,
) -> Result<PendingInputAction, CliError> {
    let mut actions = client.list_pending_input_actions(&target.build_url).await?;
    let label = build_label(target);
    if actions.is_empty() {
        return Err(CliError::new(
            ErrorCode::InputNotPending,
            format!("No pending input actions for {label}."),
            vec![
                if target.building {
                    "The build is running but not paused at an input step right now."
                } else {
                    "The build has finished, so any input it had is already settled."
                }
                .to_string(),
            ],
        ));
    }
    let pending_ids = || {
        format!(
            "Pending ids: {}.",
            actions
                .iter()
                .map(display_id)
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    if let Some(requested) = id.map(str::trim).filter(|id| !id.is_empty()) {
        let Some(index) = actions.iter().position(|action| action.id == requested) else {
            return Err(CliError::new(
                ErrorCode::InputActionNotFound,
                format!(
                    "No pending input action with id \"{}\" on {label}.",
                    sanitize_input_text(requested)
                ),
                vec![pending_ids()],
            ));
        };
        return Ok(actions.swap_remove(index));
    }
    if actions.len() == 1 {
        return Ok(actions.remove(0));
    }
    if non_interactive {
        return Err(CliError::new(
            ErrorCode::InputActionAmbiguous,
            format!(
                "{label} has {} pending input actions; pass --id to choose one.",
                actions.len()
            ),
            vec![pending_ids()],
        ));
    }
    let options: Vec<PromptOption> = actions
        .iter()
        .map(|action| PromptOption::new(&action.id, action_label(action)))
        .collect();
    let selected = prompts::select(
        &format!("Select a pending input on {label}"),
        &options,
        None,
    )?
    .ok_or_else(operation_cancelled)?;
    let index = actions
        .iter()
        .position(|action| action.id == selected)
        .ok_or_else(operation_cancelled)?;
    Ok(actions.swap_remove(index))
}

/// Refreshes the action, submits once through the Jenkins-provided URL, and
/// turns the response into a receipt or a stable error.
async fn settle_pending_input(
    client: &JenkinsClient,
    operation: InputOperation,
    target: &InputBuild,
    selected: &PendingInputAction,
) -> Result<JsonInputReceipt, CliError> {
    // Re-read right before submitting so a settled action, or one that
    // gained parameters, is caught.
    let refreshed = client.list_pending_input_actions(&target.build_url).await?;
    let Some(action) = refreshed
        .into_iter()
        .find(|candidate| candidate.id == selected.id)
    else {
        return Err(stale_action_error(&selected.id, target, operation, None));
    };
    if operation == InputOperation::Approve {
        assert_parameterless_approval(&action)?;
    }
    let url = match operation {
        InputOperation::Approve => action.proceed_url.as_deref(),
        InputOperation::Abort => action.abort_url.as_deref(),
    };
    let Some(url) = url else {
        let mut hints = vec!["The link was missing or pointed outside this build on the active controller, so nothing was submitted.".to_string()];
        hints.push(inspect_hint(&action, target));
        return Err(CliError::new(
            ErrorCode::InputActionUrlInvalid,
            format!(
                "Jenkins did not return a usable {} URL for input \"{}\".",
                verb(operation),
                display_id(&action)
            ),
            hints,
        ));
    };
    let submission = client.submit_pending_input(url, operation).await?;
    let (http_status, detail, kind) = match &submission {
        PostSubmission::Accepted => {
            return Ok(JsonInputReceipt {
                operation: verb(operation),
                disposition: match operation {
                    InputOperation::Approve => "approved",
                    InputOperation::Abort => "aborted",
                },
                build: json_input_build(target),
                action: JsonActionRef {
                    id: action.id.clone(),
                    message: action.message.clone(),
                },
            });
        }
        PostSubmission::Unconfirmed { reason } => {
            let still_pending = is_still_pending(client, &target.build_url, &action.id).await;
            return Err(unknown_outcome_error(
                operation,
                &action,
                target,
                reason,
                still_pending,
            ));
        }
        PostSubmission::Rejected {
            http_status,
            detail,
            kind,
        } => (*http_status, detail.as_deref(), *kind),
    };
    let rejection = Rejection {
        http_status,
        detail,
        kind,
    };
    let still_pending = is_still_pending(client, &target.build_url, &action.id).await;
    if still_pending == Some(false) {
        // Only a Jenkins-authored 4xx proves the request was refused before
        // anything committed. A server error, a redirect or an HTML page
        // could follow an accepted POST, so an action gone afterwards has no
        // authoritative disposition.
        if rejection.kind != RejectionKind::HttpError || rejection.http_status >= 500 {
            let reason = format!(
                "{} and the action is no longer pending",
                describe_rejection(&rejection)
            );
            return Err(unknown_outcome_error(
                operation,
                &action,
                target,
                &reason,
                still_pending,
            ));
        }
        return Err(stale_action_error(
            &action.id,
            target,
            operation,
            Some(&rejection),
        ));
    }
    Err(rejection_error(operation, &action, target, &rejection))
}

fn describe_rejection(rejection: &Rejection) -> String {
    let detail = rejection
        .detail
        .map(|d| format!(" ({d})"))
        .unwrap_or_default();
    let status = rejection.http_status;
    match rejection.kind {
        RejectionKind::Redirect => {
            format!("Jenkins redirected the request with HTTP {status}{detail}")
        }
        RejectionKind::HtmlPage => {
            format!("Jenkins answered HTTP {status} with an HTML page{detail}")
        }
        RejectionKind::HttpError => format!("Jenkins returned HTTP {status}{detail}"),
    }
}

fn unknown_outcome_error(
    operation: InputOperation,
    action: &PendingInputAction,
    target: &InputBuild,
    reason: &str,
    still_pending: Option<bool>,
) -> CliError {
    let first = match still_pending {
        Some(true) => {
            "The input was still pending when re-read, but the request may still be processed. Inspect the build in Jenkins before retrying."
        }
        Some(false) => {
            "The input is no longer pending, but that alone does not prove this request settled it. Inspect the build in Jenkins before taking further action."
        }
        None => {
            "Pending inputs could not be re-read afterwards. Inspect the build in Jenkins before taking further action."
        }
    };
    CliError::new(
        ErrorCode::InputOutcomeUnknown,
        format!(
            "The {} request for input \"{}\" on {} could not be confirmed: {reason}",
            verb(operation),
            display_id(action),
            build_label(target)
        ),
        vec![first.to_string(), inspect_hint(action, target)],
    )
}

fn assert_parameterless_approval(action: &PendingInputAction) -> Result<(), CliError> {
    let Some(parameters) = &action.parameters else {
        return Err(CliError::new(
            ErrorCode::InputParametersUnknown,
            format!(
                "Jenkins did not report whether input \"{}\" requires parameters, so it cannot be approved from the CLI.",
                display_id(action)
            ),
            vec![
                "Approve it in Jenkins instead; aborting from the CLI is still supported."
                    .to_string(),
            ],
        ));
    };
    if parameters.is_empty() {
        return Ok(());
    }
    let count = parameters.len();
    let names: Vec<&str> = parameters.iter().map(|p| p.name.as_str()).collect();
    let mut hints = vec![
        "Approve it in Jenkins to supply the values; aborting from the CLI is still supported."
            .to_string(),
    ];
    if let Some(url) = &action.approval_url {
        hints.push(format!("Open {url}"));
    }
    Err(CliError::new(
        ErrorCode::InputParametersUnsupported,
        format!(
            "Input \"{}\" requires {count} parameter{} ({}); parameterized approval is not supported by the CLI.",
            display_id(action),
            if count == 1 { "" } else { "s" },
            names.join(", ")
        ),
        hints,
    ))
}

/// `None` when the actions could not be re-read.
async fn is_still_pending(client: &JenkinsClient, build_url: &str, id: &str) -> Option<bool> {
    let actions = client.list_pending_input_actions(build_url).await.ok()?;
    Some(actions.iter().any(|action| action.id == id))
}

fn stale_action_error(
    id: &str,
    target: &InputBuild,
    operation: InputOperation,
    rejection: Option<&Rejection>,
) -> CliError {
    let verb = verb(operation);
    let rejected = rejection
        .map(|r| {
            let detail = r.detail.map(|d| format!(" ({d})")).unwrap_or_default();
            format!(
                " Jenkins rejected this {verb} with HTTP {}{detail}.",
                r.http_status
            )
        })
        .unwrap_or_default();
    CliError::new(
        ErrorCode::InputActionStale,
        format!(
            "Input \"{}\" on {} is no longer pending; another user, a timeout, or a build cancellation settled it, so this {verb} was not applied.{rejected}",
            sanitize_input_text(id),
            build_label(target)
        ),
        vec!["Run `input list` to see the build's current pending inputs.".to_string()],
    )
}

fn rejection_error(
    operation: InputOperation,
    action: &PendingInputAction,
    target: &InputBuild,
    rejection: &Rejection,
) -> CliError {
    let verb = verb(operation);
    let detail = rejection.detail.unwrap_or_default();
    let lower = detail.to_lowercase();
    let status = rejection.http_status;
    let place = format!(
        "input \"{}\" on {}",
        display_id(action),
        build_label(target)
    );
    let inspect = inspect_hint(action, target);
    match rejection.kind {
        RejectionKind::Redirect => {
            return CliError::new(
                ErrorCode::JenkinsLoginRedirect,
                format!("The Jenkins API request was redirected to another page while trying to {verb} {place}; nothing was submitted."),
                vec!["Jenkins or a proxy in front of it probably sent the request to a login page. Check credentials with `auth status`.".to_string()],
            );
        }
        RejectionKind::HtmlPage => {
            return CliError::new(
                ErrorCode::PipelineInputInvalidResponse,
                format!("Unexpected Jenkins response while trying to {verb} {place}: received an HTML page instead of a Jenkins response, so the input was not settled by this command."),
                vec![
                    "A login page or proxy intercepted the request. Check the controller URL and credentials with `auth status`.".to_string(),
                    inspect,
                ],
            );
        }
        RejectionKind::HttpError => {}
    }
    if lower.contains("crumb") {
        return CliError::new(
            ErrorCode::JenkinsCrumbRejected,
            format!("Jenkins rejected the {verb} for {place} with HTTP {status} because the CSRF crumb was missing or invalid."),
            vec!["CSRF crumbs are on by default. If this profile set useCrumb to false, remove that or set JENKINS_USE_CRUMB=true and retry.".to_string()],
        );
    }
    if lower.contains("you need to be") || lower.contains("you need to have") {
        return CliError::new(
            ErrorCode::InputPermissionDenied,
            format!("Jenkins denied the {verb} for {place}: {detail}"),
            vec![
                match operation {
                    InputOperation::Approve => "Approving needs Job/Build permission or membership in the input's submitter list; you may still be allowed to abort.",
                    InputOperation::Abort => "Aborting needs Job/Cancel permission or membership in the input's submitter list.",
                }
                .to_string(),
                inspect,
            ],
        );
    }
    if lower.contains("already been given") || lower.contains("does not have an input with an id") {
        return stale_action_error(&action.id, target, operation, Some(rejection));
    }
    let tail = if detail.is_empty() {
        ".".to_string()
    } else {
        format!(": {detail}")
    };
    let first = if status == 401 || status == 403 {
        "Jenkins did not say whether this was a permission or CSRF rejection. Check credentials with `auth status` and crumb settings, and confirm you may settle this input.".to_string()
    } else {
        format!(
            "Jenkins rejected the request, so the input was not {} by this command. Check that you may settle it, then retry.",
            match operation {
                InputOperation::Approve => "approved",
                InputOperation::Abort => "aborted",
            }
        )
    };
    CliError::new(
        ErrorCode::InputSubmissionRejected,
        format!("Jenkins returned HTTP {status} while trying to {verb} {place}{tail}"),
        vec![first, inspect],
    )
}

fn inspect_hint(action: &PendingInputAction, target: &InputBuild) -> String {
    format!(
        "Inspect the build in Jenkins: {}",
        action.approval_url.as_deref().unwrap_or(&target.build_url)
    )
}

fn print_pending_inputs(target: &InputBuild, actions: &[PendingInputAction]) {
    let state = if target.building {
        "RUNNING"
    } else {
        target
            .result
            .as_deref()
            .filter(|r| !r.is_empty())
            .unwrap_or("UNKNOWN")
    };
    print_ok(&format!(
        "Build: {} ({state}) {}",
        build_label(target),
        target.build_url
    ));
    if actions.is_empty() {
        print_ok("No pending input actions.");
        return;
    }
    print_ok(&format!(
        "{} pending input action{}:",
        actions.len(),
        if actions.len() == 1 { "" } else { "s" }
    ));
    for action in actions {
        print_line(&format!(
            "  - {}: {}",
            display_id(action),
            display_message(action)
        ));
        let parameters = match &action.parameters {
            None => "unknown".to_string(),
            Some(parameters) if parameters.is_empty() => "none".to_string(),
            Some(parameters) => parameters
                .iter()
                .map(|p| sanitize_input_text(&p.name))
                .collect::<Vec<_>>()
                .join(", "),
        };
        let mut operations = Vec::new();
        if action.proceed_url.is_some() {
            operations.push("approve");
        }
        if action.abort_url.is_some() {
            operations.push("abort");
        }
        let proceed = action
            .proceed_text
            .as_deref()
            .filter(|text| !text.is_empty())
            .map(sanitize_input_text)
            .unwrap_or_else(|| "Proceed".to_string());
        print_line(&format!(
            "    proceed: {proceed} | parameters: {parameters} | actions: {}",
            if operations.is_empty() {
                "none".to_string()
            } else {
                operations.join(", ")
            }
        ));
    }
}

/// Terminal-safe copy of the id; the raw id stays authoritative for matching
/// and URLs.
fn display_id(action: &PendingInputAction) -> String {
    let id = sanitize_input_text(&action.id);
    if id.is_empty() {
        "(unprintable id)".to_string()
    } else {
        id
    }
}

fn display_message(action: &PendingInputAction) -> String {
    let message = sanitize_input_text(&action.message);
    if message.is_empty() {
        "(no message)".to_string()
    } else {
        message
    }
}

fn build_label(target: &InputBuild) -> String {
    match target.build_number {
        Some(number) => format!("{} #{number}", target.job_label),
        None => target.build_url.clone(),
    }
}

fn json_input_build(target: &InputBuild) -> JsonInputBuild {
    JsonInputBuild {
        job_url: canonical_job_url(&target.job_url),
        url: target.build_url.clone(),
        number: target.build_number,
        building: target.building,
        result: target.result.clone(),
    }
}

fn json_input_action(action: &PendingInputAction) -> JsonInputAction {
    JsonInputAction {
        id: action.id.clone(),
        message: action.message.clone(),
        proceed_text: action.proceed_text.clone(),
        requires_parameters: action.parameters.as_ref().map(|p| !p.is_empty()),
        parameters: action.parameters.clone(),
        proceed_url: action.proceed_url.clone(),
        abort_url: action.abort_url.clone(),
        approval_url: action.approval_url.clone(),
    }
}
