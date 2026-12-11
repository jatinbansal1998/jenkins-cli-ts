//! `queue`: the Jenkins build queue. Ported from `src/commands/queue.ts`.

use chrono::Utc;

use super::{cancel, command_args, non_interactive, open_session};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::QueueArgs;
use crate::context::Context;
use crate::error::CliError;
use crate::format::json::{JsonQueueItem, json_queue_item, queue_state};
use crate::format::{format_table, truncate_cell};
use crate::jenkins::models::QueueItemSummary;
use crate::jenkins::urls::job_url_to_full_name;
use crate::output::{emit_json_success, print_line, print_ok};
use crate::prompts::{self, PromptOption};
use crate::session::Session;

const WHY_COLUMN_WIDTH: usize = 48;
const BACK_VALUE: &str = "__jenkins_cli_queue_back__";
const CANCEL_VALUE: &str = "__jenkins_cli_queue_cancel__";
const URL_VALUE: &str = "__jenkins_cli_queue_url__";

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &QueueArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "queue")?;
    let filter = args
        .job
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    if !global.json && !non_interactive(ctx, global) {
        return run_menu(ctx, &session, global, &filter).await;
    }
    let items = load_queue_items(&session, &filter).await?;
    if global.json {
        let data: Vec<JsonQueueItem> = items.iter().map(json_queue_item).collect();
        emit_json_success("queue", &data);
        return Ok(());
    }
    render_queue(&items, &filter);
    Ok(())
}

/// Show the queue, act on a picked item, show it again; ends on an empty
/// queue, Back or Esc.
async fn run_menu(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    filter: &str,
) -> Result<(), CliError> {
    loop {
        let items = load_queue_items(session, filter).await?;
        render_queue(&items, filter);
        if items.is_empty() {
            return Ok(());
        }
        let mut options: Vec<PromptOption> = items
            .iter()
            .map(|item| {
                PromptOption::new(
                    item.id.to_string(),
                    format!(
                        "#{} {} [{}]",
                        item.id,
                        item.job_name.as_deref().unwrap_or("unknown"),
                        queue_state(item)
                    ),
                )
            })
            .collect();
        options.push(PromptOption::new(BACK_VALUE, "Back"));
        let Some(selection) = prompts::select("Select a queued item", &options, None)? else {
            return Ok(());
        };
        if selection == BACK_VALUE {
            return Ok(());
        }
        if let Some(item) = items.iter().find(|item| item.id.to_string() == selection) {
            run_item_action(ctx, session, global, item).await?;
        }
    }
}

async fn run_item_action(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    item: &QueueItemSummary,
) -> Result<(), CliError> {
    let job_name = item.job_name.as_deref().unwrap_or("unknown job");
    print_ok(&format!(
        "Queue item #{} for {job_name} ({}), queued {}.",
        item.id,
        queue_state(item),
        format_queued_for(item.in_queue_since, Utc::now().timestamp_millis())
    ));
    if let Some(reason) = item.reason.as_deref().filter(|reason| !reason.is_empty()) {
        print_line(&format!("Why: {reason}"));
    }
    let options = [
        PromptOption::new(CANCEL_VALUE, "Cancel"),
        PromptOption::new(URL_VALUE, "Open URL"),
        PromptOption::new(BACK_VALUE, "Back"),
    ];
    let message = format!("Queue item #{} ({job_name})", item.id);
    match prompts::select(&message, &options, None)?.as_deref() {
        Some(URL_VALUE) => print_ok(&format!("Queue item URL: {}", item.queue_url)),
        Some(CANCEL_VALUE) => {
            let args = command_args(&[format!("--queue-url={}", item.queue_url)]);
            cancel::run_with(ctx, session, global, &args).await?;
        }
        _ => {}
    }
    Ok(())
}

async fn load_queue_items(
    session: &Session,
    filter: &str,
) -> Result<Vec<QueueItemSummary>, CliError> {
    let needle = filter.to_lowercase();
    Ok(session
        .client
        .list_queue_items()
        .await?
        .into_iter()
        // Jenkins names a queued task by its short name (`main` for a
        // multibranch branch); its URL gives the full `folder/job` name.
        .filter(|item| {
            let name = item
                .job_url
                .as_deref()
                .and_then(job_url_to_full_name)
                .or_else(|| item.job_name.clone())
                .unwrap_or_default();
            needle.is_empty() || name.to_lowercase().contains(&needle)
        })
        .collect())
}

fn render_queue(items: &[QueueItemSummary], filter: &str) {
    if items.is_empty() {
        if filter.is_empty() {
            print_ok("queue is empty");
        } else {
            print_ok(&format!("No queued items match \"{filter}\"."));
        }
        return;
    }
    let now = Utc::now().timestamp_millis();
    let mut rows = vec![
        ["ID", "Job", "Queued", "State", "Why"]
            .iter()
            .map(|cell| cell.to_string())
            .collect::<Vec<String>>(),
    ];
    for item in items {
        rows.push(vec![
            item.id.to_string(),
            truncate_cell(item.job_name.as_deref().unwrap_or("-"), 30),
            format_queued_for(item.in_queue_since, now),
            queue_state(item).to_string(),
            truncate_cell(item.reason.as_deref().unwrap_or("-"), WHY_COLUMN_WIDTH),
        ]);
    }
    print_line(&format_table(&rows));
    if let [only] = items
        && let Some(reason) = only.reason.as_deref().filter(|reason| !reason.is_empty())
    {
        print_line("");
        print_line(&format!("Why: {reason}"));
    }
    let suffix = if filter.is_empty() {
        String::new()
    } else {
        format!(" matching \"{filter}\"")
    };
    let noun = if items.len() == 1 { "item" } else { "items" };
    print_ok(&format!("{} queued {noun}{suffix}.", items.len()));
}

/// `42s`, `3m 7s`, `2h 5m`, `1d 4h`.
fn format_queued_for(in_queue_since: Option<i64>, now: i64) -> String {
    let Some(since) = in_queue_since.filter(|since| *since > 0) else {
        return "-".to_string();
    };
    let total_seconds = (now - since).max(0) / 1000;
    if total_seconds < 60 {
        return format!("{total_seconds}s");
    }
    let days = total_seconds / 86_400;
    let hours = (total_seconds % 86_400) / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m {seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_for_reads_coarser_as_it_grows() {
        let now = 1_000_000_000;
        assert_eq!(format_queued_for(Some(now - 42_000), now), "42s");
        assert_eq!(format_queued_for(Some(now - 187_000), now), "3m 7s");
        assert_eq!(format_queued_for(Some(now - 90_061_000), now), "1d 1h");
        assert_eq!(format_queued_for(None, now), "-");
    }
}
