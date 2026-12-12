//! `nodes`: agents with status, executor use and labels. Read-only.

use super::open_session;
use crate::cli::args::GlobalArgs;
use crate::cli::commands::NodesArgs;
use crate::context::Context;
use crate::error::CliError;
use crate::format::json::json_nodes;
use crate::format::{format_table, js_float, plural_s, table_header, truncate_cell};
use crate::jenkins::models::NodeSummary;
use crate::output::{emit_json_success, print_line, print_ok};
use crate::session::OutputMode;

const LABELS_COLUMN_WIDTH: usize = 40;
const STATUS_COLUMN_WIDTH: usize = 40;

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &NodesArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "nodes")?;
    let summary = session.client.list_nodes().await?;
    let nodes: Vec<NodeSummary> = summary
        .nodes
        .iter()
        .filter(|n| !args.offline_only || n.offline || n.temporarily_offline)
        .cloned()
        .collect();
    if session.mode == OutputMode::Json {
        emit_json_success("nodes", &json_nodes(&summary, &nodes));
        return Ok(());
    }
    if nodes.is_empty() {
        print_ok(if args.offline_only {
            "no offline nodes"
        } else {
            "no nodes found"
        });
        return Ok(());
    }
    let mut rows = vec![table_header(&["Name", "Status", "Executors", "Labels"])];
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
    print_ok(&format!(
        "{} node{}, {} offline, {}/{} executors busy.",
        summary.total_nodes,
        plural_s(summary.total_nodes),
        summary.offline_nodes,
        js_float(summary.busy_executors),
        js_float(summary.total_executors)
    ));
    Ok(())
}

fn node_status(node: &NodeSummary) -> String {
    let base = if node.temporarily_offline {
        "temp-offline"
    } else if node.offline {
        "offline"
    } else {
        return "online".to_string();
    };
    match node
        .offline_cause_reason
        .as_deref()
        .filter(|r| !r.is_empty())
    {
        Some(reason) => format!("{base} ({reason})"),
        None => base.to_string(),
    }
}
