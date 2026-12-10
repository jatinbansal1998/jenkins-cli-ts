//! `queue`: the Jenkins build queue. Ported from `src/commands/queue.ts`;
//! the interactive cancel/open menu is PR 2c.

use chrono::Utc;

use super::{non_interactive, not_ported, open_session};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::QueueArgs;
use crate::context::Context;
use crate::error::CliError;
use crate::format::json::{JsonQueueItem, json_queue_item, queue_state};
use crate::format::{format_table, truncate_cell};
use crate::jenkins::models::QueueItemSummary;
use crate::output::{emit_json_success, print_line, print_ok};

const WHY_COLUMN_WIDTH: usize = 48;

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &QueueArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "queue")?;
    let filter = args
        .job
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    if !global.json && !non_interactive(global) {
        return Err(not_ported("the interactive queue menu"));
    }
    let needle = filter.to_lowercase();
    let items: Vec<QueueItemSummary> = session
        .client
        .list_queue_items()
        .await?
        .into_iter()
        .filter(|item| {
            needle.is_empty()
                || item
                    .job_name
                    .as_deref()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(&needle)
        })
        .collect();
    if global.json {
        let data: Vec<JsonQueueItem> = items.iter().map(json_queue_item).collect();
        emit_json_success("queue", &data);
        return Ok(());
    }
    render_queue(&items, &filter);
    Ok(())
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
