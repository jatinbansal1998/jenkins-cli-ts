//! `cancel`: stop a running build or remove a queued one. Ported from
//! `src/commands/cancel.ts`; the running-build picker, batch cancel and the
//! confirmation prompt are PR 2c.

use serde::Serialize;

use super::wait::{WaitOptions, WaitTarget, wait_for_build};
use super::watch_utils::find_queue_item_for_job;
use super::{job_query, non_interactive, not_ported, open_session};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::CancelArgs;
use crate::config::resolve::assert_protected_mutation_allowed;
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::output::{emit_json_success, print_ok};
use crate::session::Session;
use crate::targets::{ResolvedTarget, SelectorArgs, parse_build_selection, resolve_build_selector};

enum CancelTarget {
    Build {
        build_url: String,
        build_number: Option<i64>,
        label: String,
    },
    Queue {
        queue_url: String,
    },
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
    if !global.json && !non_interactive(global) {
        return Err(not_ported(
            "interactive cancel (build picker and confirmation)",
        ));
    }
    let target = resolve_cancel_target(&session, &selector).await?;
    match target {
        CancelTarget::Build {
            build_url,
            build_number,
            label,
        } => {
            session.client.stop_build(&build_url).await?;
            if global.json {
                emit_json_success(
                    "cancel",
                    &CancelReceipt {
                        target_type: "build",
                        url: build_url,
                        build_number,
                    },
                );
                return Ok(());
            }
            print_ok(&format!("Cancellation requested for build: {build_url}"));
            // The result is shown; cancel itself succeeded whatever it is.
            wait_for_build(
                &session,
                WaitTarget {
                    job_url: None,
                    job_label: label,
                    build_url: Some(build_url),
                    build_number: None,
                    queue_url: None,
                },
                &WaitOptions {
                    interval_ms: None,
                    timeout_ms: None,
                    spinner: false,
                    suppress_output: false,
                },
            )
            .await?;
        }
        CancelTarget::Queue { queue_url } => {
            if !session.client.cancel_queue_item(&queue_url).await? {
                return Err(CliError::new(
                    ErrorCode::QueueItemNotFound,
                    "Queue item not found.",
                    vec!["The queue item may have already started or finished.".to_string()],
                ));
            }
            if global.json {
                emit_json_success(
                    "cancel",
                    &CancelReceipt {
                        target_type: "queue",
                        url: queue_url,
                        build_number: None,
                    },
                );
                return Ok(());
            }
            print_ok(&format!("Cancelled queue item: {queue_url}"));
        }
    }
    Ok(())
}

/// The selected build or queue item; for a job, its running build, else its
/// newest queue item.
async fn resolve_cancel_target(
    session: &Session,
    selector: &SelectorArgs,
) -> Result<CancelTarget, CliError> {
    let job = match resolve_build_selector(session, selector, true).await? {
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
        ResolvedTarget::Queue { queue_url, .. } => return Ok(CancelTarget::Queue { queue_url }),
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
        });
    }
    Err(CliError::new(
        ErrorCode::NoActiveBuild,
        format!("No running or queued build found for {}.", job.job_label),
        vec!["Trigger a build first, then try cancelling again.".to_string()],
    ))
}
