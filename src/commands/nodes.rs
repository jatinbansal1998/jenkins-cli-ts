//! `nodes`: agents with status, executor use and labels. Ported from
//! `src/commands/nodes.ts`. Read-only.

use super::open_session;
use crate::cli::args::{GlobalArgs, flag};
use crate::cli::commands::NodesArgs;
use crate::context::Context;
use crate::error::CliError;
use crate::format::json::json_nodes;
use crate::format::{format_table, js_float, truncate_cell};
use crate::jenkins::models::{NodeSummary, NodesSummary};
use crate::output::{emit_json_success, print_line, print_ok};
use crate::session::OutputMode;

const LABELS_COLUMN_WIDTH: usize = 40;
const STATUS_COLUMN_WIDTH: usize = 40;

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &NodesArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "nodes")?;
    let offline_only = flag(args.offline_only, args.no_offline_only) == Some(true);
    let summary = session.client.list_nodes().await?;
    let nodes: Vec<NodeSummary> = summary
        .nodes
        .iter()
        .filter(|node| !offline_only || node.offline || node.temporarily_offline)
        .cloned()
        .collect();
    if session.mode == OutputMode::Json {
        emit_json_success("nodes", &json_nodes(&summary, &nodes));
        return Ok(());
    }
    if nodes.is_empty() {
        print_ok(if offline_only {
            "no offline nodes"
        } else {
            "no nodes found"
        });
        return Ok(());
    }
    let mut rows = vec![
        ["Name", "Status", "Executors", "Labels"]
            .iter()
            .map(|cell| cell.to_string())
            .collect::<Vec<String>>(),
    ];
    for node in &nodes {
        let labels = node.labels.join(", ");
        rows.push(vec![
            truncate_cell(&node.display_name, 28),
            truncate_cell(&node_status(node), STATUS_COLUMN_WIDTH),
            format!(
                "{}/{}",
                js_float(node.busy_executors),
                js_float(node.total_executors)
            ),
            truncate_cell(
                if labels.is_empty() { "-" } else { &labels },
                LABELS_COLUMN_WIDTH,
            ),
        ]);
    }
    print_line(&format_table(&rows));
    print_ok(&format_summary(&summary));
    Ok(())
}

fn node_status(node: &NodeSummary) -> String {
    let reason = node
        .offline_cause_reason
        .as_deref()
        .filter(|reason| !reason.is_empty());
    let base = if node.temporarily_offline {
        "temp-offline"
    } else if node.offline {
        "offline"
    } else {
        return "online".to_string();
    };
    match reason {
        Some(reason) => format!("{base} ({reason})"),
        None => base.to_string(),
    }
}

fn format_summary(summary: &NodesSummary) -> String {
    let noun = if summary.total_nodes == 1 {
        "node"
    } else {
        "nodes"
    };
    format!(
        "{} {noun}, {} offline, {}/{} executors busy.",
        summary.total_nodes,
        summary.offline_nodes,
        js_float(summary.busy_executors),
        js_float(summary.total_executors)
    )
}
