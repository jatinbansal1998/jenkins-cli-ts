//! `cancel`: stop a running build or remove a queued one. Ported from
//! `src/commands/cancel.ts`.

use chrono::Utc;
use serde::Serialize;

use super::run::running_build_label;
use super::wait::{WaitOptions, WaitTarget, wait_for_build};
use super::watch_utils::find_queue_item_for_job;
use super::{job_query, non_interactive, open_session};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::CancelArgs;
use crate::config::resolve::assert_protected_mutation_allowed;
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::jenkins::models::RunningBuild;
use crate::output::{emit_json_success, print_error, print_hint, print_ok};
use crate::prompts::{self, PromptOption, operation_cancelled};
use crate::session::Session;
use crate::targets::{ResolvedTarget, SelectorArgs, parse_build_selection, resolve_build_selector};

const MULTIPLE_VALUE: &str = "__jenkins_cli_cancel_multiple__";
const ALL_VALUE: &str = "__jenkins_cli_cancel_all__";
const SEARCH_VALUE: &str = "__jenkins_cli_cancel_search__";

enum CancelTarget {
    Build {
        build_url: String,
        build_number: Option<i64>,
        label: String,
    },
    Queue {
        queue_url: String,
        label: String,
    },
}

impl CancelTarget {
    fn label(&self) -> &str {
        match self {
            CancelTarget::Build { label, .. } | CancelTarget::Queue { label, .. } => label,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CancelReceipt {
    target_type: &'static str,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_number: Option<i64>,
}

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &CancelArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "cancel")?;
    run_with(ctx, &session, global, args).await
}

/// `run` on an open session, as the interactive menus call it.
pub async fn run_with(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    args: &CancelArgs,
) -> Result<(), CliError> {
    let selector = SelectorArgs {
        job: job_query(&args.job)?,
        job_url: args.job.job_url.clone(),
        build: parse_build_selection(args.build.build.as_deref())?,
        build_url: args.build_url.build_url.clone(),
        queue_url: args.queue_url.queue_url.clone(),
        allow_queue: true,
        ..SelectorArgs::default()
    };
    assert_protected_mutation_allowed(&session.env)?;
    if global.json {
        return run_json(session, &selector).await;
    }
    let non_interactive = non_interactive(global);
    let mut targets = resolve_cancel_targets(session, &selector, non_interactive).await?;
    if targets.len() > 1 {
        return cancel_build_batch(ctx, session, &targets, non_interactive).await;
    }
    let Some(target) = targets.pop() else {
        return Err(no_target_selected());
    };
    if !non_interactive {
        let message = format!("Cancel {}?", target.label());
        if !prompts::confirm(&message, true)?.ok_or_else(operation_cancelled)? {
            print_ok("Cancel skipped.");
            return Ok(());
        }
    }
    match target {
        CancelTarget::Build {
            build_url, label, ..
        } => {
            session.client.stop_build(&build_url).await?;
            print_ok(&format!("Cancellation requested for build: {build_url}"));
            // The result is shown; cancel itself succeeded whatever it is.
            wait_for_cancelled(ctx, session, &label, build_url, non_interactive).await?;
        }
        CancelTarget::Queue { queue_url, .. } => {
            cancel_queue_item(session, &queue_url).await?;
            print_ok(&format!("Cancelled queue item: {queue_url}"));
        }
    }
    Ok(())
}

async fn run_json(session: &Session, selector: &SelectorArgs) -> Result<(), CliError> {
    let receipt = match resolve_cancel_target(session, selector, true).await? {
        CancelTarget::Build {
            build_url,
            build_number,
            ..
        } => {
            session.client.stop_build(&build_url).await?;
            CancelReceipt {
                target_type: "build",
                url: build_url,
                build_number,
            }
        }
        CancelTarget::Queue { queue_url, .. } => {
            cancel_queue_item(session, &queue_url).await?;
            CancelReceipt {
                target_type: "queue",
                url: queue_url,
                build_number: None,
            }
        }
    };
    emit_json_success("cancel", &receipt);
    Ok(())
}

fn no_target_selected() -> CliError {
    CliError::new(
        ErrorCode::NoActiveBuild,
        "No cancellation target selected.",
        vec![],
    )
}

async fn cancel_queue_item(session: &Session, queue_url: &str) -> Result<(), CliError> {
    if session.client.cancel_queue_item(queue_url).await? {
        return Ok(());
    }
    Err(CliError::new(
        ErrorCode::QueueItemNotFound,
        "Queue item not found.",
        vec!["The queue item may have already started or finished.".to_string()],
    ))
}

async fn wait_for_cancelled(
    ctx: &Context,
    session: &Session,
    label: &str,
    build_url: String,
    non_interactive: bool,
) -> Result<(), CliError> {
    wait_for_build(
        ctx,
        session,
        WaitTarget {
            job_label: label.to_string(),
            build_url: Some(build_url),
            ..WaitTarget::default()
        },
        &WaitOptions {
            interval_ms: None,
            timeout_ms: None,
            spinner: !non_interactive && ctx.stdout_is_tty,
            suppress_output: false,
        },
    )
    .await?;
    Ok(())
}

/// Without an explicit target, an interactive cancel offers the running
/// builds: one, several, all, or a search of every job.
async fn resolve_cancel_targets(
    session: &Session,
    selector: &SelectorArgs,
    non_interactive: bool,
) -> Result<Vec<CancelTarget>, CliError> {
    if non_interactive || has_explicit_target(selector) {
        return Ok(vec![
            resolve_cancel_target(session, selector, non_interactive).await?,
        ]);
    }
    let running = match session.client.list_running_builds().await {
        Ok(running) => running,
        Err(error) if error.code == ErrorCode::JenkinsAuthError => return Err(error),
        Err(_) => {
            print_hint("Could not load running builds; searching all jobs instead.");
            return Ok(vec![resolve_cancel_target(session, selector, false).await?]);
        }
    };
    if running.is_empty() {
        return Ok(vec![resolve_cancel_target(session, selector, false).await?]);
    }
    let build_options: Vec<PromptOption> = running
        .iter()
        .map(|build| PromptOption::new(&build.build_url, running_build_label(build)))
        .collect();
    let mut options = build_options.clone();
    options.extend([
        PromptOption::new(MULTIPLE_VALUE, "Select multiple running builds"),
        PromptOption::new(ALL_VALUE, "Select all running builds"),
        PromptOption::new(SEARCH_VALUE, "Search all jobs"),
    ]);
    loop {
        let selection = prompts::select("Select a running build to cancel", &options, None)?
            .ok_or_else(operation_cancelled)?;
        match selection.as_str() {
            SEARCH_VALUE => match resolve_cancel_target(session, selector, false).await {
                Err(error) if error.code == ErrorCode::OperationCancelled => continue,
                target => return Ok(vec![target?]),
            },
            ALL_VALUE => return Ok(running.iter().map(running_cancel_target).collect()),
            MULTIPLE_VALUE => {
                let Some(picked) =
                    prompts::multiselect("Select running builds to cancel", &build_options, false)?
                else {
                    continue;
                };
                let picked: Vec<CancelTarget> = running
                    .iter()
                    .filter(|build| picked.contains(&build.build_url))
                    .map(running_cancel_target)
                    .collect();
                if !picked.is_empty() {
                    return Ok(picked);
                }
            }
            url => {
                if let Some(build) = running.iter().find(|build| build.build_url == url) {
                    return Ok(vec![running_cancel_target(build)]);
                }
            }
        }
    }
}

fn has_explicit_target(selector: &SelectorArgs) -> bool {
    let given = |value: &Option<String>| value.as_deref().is_some_and(|v| !v.trim().is_empty());
    given(&selector.job)
        || given(&selector.job_url)
        || selector.build.is_some()
        || given(&selector.build_url)
        || given(&selector.queue_url)
}

fn running_cancel_target(build: &RunningBuild) -> CancelTarget {
    CancelTarget::Build {
        build_url: build.build_url.clone(),
        build_number: Some(build.build_number),
        label: format!("running build for {}", running_build_label(build)),
    }
}

/// Stops every build, then waits for each; one failure does not stop the rest.
async fn cancel_build_batch(
    ctx: &Context,
    session: &Session,
    targets: &[CancelTarget],
    non_interactive: bool,
) -> Result<(), CliError> {
    let builds: Vec<(&str, &str)> = targets
        .iter()
        .filter_map(|target| match target {
            CancelTarget::Build {
                build_url, label, ..
            } => Some((build_url.as_str(), label.as_str())),
            CancelTarget::Queue { .. } => None,
        })
        .collect();
    let message = format!("Cancel {} running builds?", builds.len());
    if !prompts::confirm(&message, true)?.ok_or_else(operation_cancelled)? {
        print_ok("Cancel skipped.");
        return Ok(());
    }
    let mut requested = Vec::new();
    let mut failed = 0;
    for (build_url, label) in builds {
        match session.client.stop_build(build_url).await {
            Ok(()) => {
                print_ok(&format!("Cancellation requested for build: {build_url}"));
                requested.push((build_url, label));
            }
            Err(error) => {
                ctx.logger.log_cli_error(&error, Utc::now());
                failed += 1;
                print_error(&format!("Failed to cancel {label}: {}", error.message));
            }
        }
    }
    let mut succeeded = 0;
    for (build_url, label) in requested {
        match wait_for_cancelled(ctx, session, label, build_url.to_string(), non_interactive).await
        {
            Ok(()) => succeeded += 1,
            Err(error) => {
                ctx.logger.log_cli_error(&error, Utc::now());
                failed += 1;
                print_error(&format!(
                    "Failed while waiting for {label}: {}",
                    error.message
                ));
            }
        }
    }
    print_ok(&format!(
        "Cancellation summary: {succeeded} succeeded, {failed} failed."
    ));
    if failed > 0 {
        return Err(CliError::new(
            ErrorCode::CancelIncomplete,
            "One or more running builds could not be cancelled.",
            vec![],
        ));
    }
    Ok(())
}

/// The selected build or queue item; for a job, its running build, else its
/// newest queue item.
async fn resolve_cancel_target(
    session: &Session,
    selector: &SelectorArgs,
    non_interactive: bool,
) -> Result<CancelTarget, CliError> {
    let job = match resolve_build_selector(session, selector, non_interactive).await? {
        ResolvedTarget::Build {
            build_url,
            build_number,
            ..
        } => {
            return Ok(CancelTarget::Build {
                label: format!("build {build_url}"),
                build_url,
                build_number: Some(build_number as i64),
            });
        }
        ResolvedTarget::Queue { queue_url, .. } => {
            return Ok(CancelTarget::Queue {
                label: format!("queue item {queue_url}"),
                queue_url,
            });
        }
        ResolvedTarget::Job(job) => job,
    };
    if let Some(last) = session.client.get_last_build(&job.job_url).await?
        && last.building
    {
        return Ok(CancelTarget::Build {
            build_url: last.build_url,
            build_number: Some(last.build_number),
            label: format!("running build for {}", job.job_label),
        });
    }
    let items = session.client.list_queue_items().await?;
    if let Some(item) = find_queue_item_for_job(&items, &job.job_url) {
        return Ok(CancelTarget::Queue {
            queue_url: item.queue_url.clone(),
            label: format!("queued build for {}", job.job_label),
        });
    }
    Err(CliError::new(
        ErrorCode::NoActiveBuild,
        format!("No running or queued build found for {}.", job.job_label),
        vec!["Trigger a build first, then try cancelling again.".to_string()],
    ))
}
