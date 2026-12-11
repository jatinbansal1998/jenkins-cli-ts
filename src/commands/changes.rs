//! `changes`: why a build ran and which commits it contains.

use chrono::{Local, TimeZone};
use serde::Serialize;

use super::{job_query, open_session};
use crate::cli::args::{GlobalArgs, flag};
use crate::cli::commands::ChangesArgs;
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::format::{format_table, truncate_cell};
use crate::jenkins::changes::{SelectedChanges, select_changes};
use crate::jenkins::models::{
    BuildCause, BuildCauseType, BuildChange, BuildChangeSet, BuildChangesReport,
};
use crate::output::{emit_json_success, write_stdout};
use crate::session::{OutputMode, Session};
use crate::targets::{ResolvedTarget, SelectorArgs, parse_build_selection, resolve_build_selector};

const MAX_CHANGES_LIMIT: f64 = 1_000.0;
const SUBJECT_WIDTH: usize = 72;

#[derive(Debug, Serialize)]
struct JsonChangesBuild {
    #[serde(skip_serializing_if = "Option::is_none")]
    number: Option<i64>,
    url: String,
}

#[derive(Debug, Serialize)]
struct JsonPagination {
    limit: u64,
    returned: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<u64>,
    truncated: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonChanges {
    build: JsonChangesBuild,
    causes: Vec<BuildCause>,
    change_sets: Vec<BuildChangeSet>,
    pagination: JsonPagination,
}

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &ChangesArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "changes")?;
    let job = job_query(&args.job)?;
    let build = parse_build_selection(args.build.build.as_deref())?;
    let limit = parse_limit(args.limit)?;
    let selector = SelectorArgs {
        job,
        job_url: args.job.job_url.clone(),
        build,
        build_url: args.build_url.build_url.clone(),
        ..SelectorArgs::default()
    };
    let target = resolve_build_selector(&session, &selector, !session.interactive()).await?;
    let build_url = match target {
        ResolvedTarget::Build { build_url, .. } => build_url,
        other => last_build_url(&session, other).await?,
    };
    let include_paths = flag(args.paths, args.no_paths) == Some(true);
    let filter = args.filter.filter();
    let report = session
        .client
        .get_build_changes(&build_url, filter.fetch_limit(limit), include_paths)
        .await?;
    let selected = select_changes(&report.change_sets, &filter, limit);
    if session.mode == OutputMode::Json {
        emit_json_success(
            "changes",
            &JsonChanges {
                build: JsonChangesBuild {
                    number: report.build_number,
                    url: report.build_url.clone(),
                },
                causes: report.causes.clone(),
                pagination: JsonPagination {
                    limit,
                    returned: selected.returned,
                    total: (!selected.truncated).then_some(selected.returned),
                    truncated: selected.truncated,
                },
                change_sets: selected.change_sets,
            },
        );
        return Ok(());
    }
    write_stdout(&render_changes(&report, &selected, limit));
    Ok(())
}

async fn last_build_url(session: &Session, target: ResolvedTarget) -> Result<String, CliError> {
    let ResolvedTarget::Job(target) = target else {
        return Err(CliError::usage(
            "Changes require a build or job target.",
            vec![],
        ));
    };
    match session.client.get_last_build(&target.job_url).await? {
        Some(last) => Ok(last.build_url),
        None => Err(CliError::new(
            ErrorCode::NoBuilds,
            format!("No builds found for {}.", target.job_label),
            vec![
                "Trigger a build first, or pass --build <number> or --build-url <url>.".to_string(),
            ],
        )),
    }
}

fn parse_limit(value: f64) -> Result<u64, CliError> {
    if value.fract() != 0.0 || value <= 0.0 || value > MAX_CHANGES_LIMIT {
        return Err(CliError::new(
            ErrorCode::InvalidLimit,
            "Invalid --limit value.",
            vec!["Provide a positive integer up to 1000.".to_string()],
        ));
    }
    Ok(value as u64)
}

fn render_changes(report: &BuildChangesReport, selected: &SelectedChanges, limit: u64) -> String {
    let build = match report.build_number.filter(|number| *number != 0) {
        Some(number) => format!("#{number}"),
        None => report.build_url.clone(),
    };
    let mut lines = vec![format!("Build: {build} ({})", report.build_url)];
    if report.causes.is_empty() {
        lines.push("Caused by: unknown".to_string());
    } else {
        lines.push("Caused by:".to_string());
        lines.extend(
            report
                .causes
                .iter()
                .map(|cause| format!("  {}", render_cause(cause))),
        );
    }
    lines.push(String::new());
    if selected.change_sets.is_empty() {
        let listed = report.change_sets.iter().any(|set| !set.changes.is_empty());
        lines.push(if listed {
            "No changes match the filters.".to_string()
        } else {
            "No changes in this build.".to_string()
        });
    } else {
        let count = if selected.truncated {
            format!("first {}", selected.returned)
        } else {
            selected.returned.to_string()
        };
        lines.push(format!("Changes ({count}):"));
        for (index, change_set) in selected.change_sets.iter().enumerate() {
            if index > 0 {
                lines.push(String::new());
            }
            lines.push(scm_heading(change_set, index));
            let mut rows = vec![
                ["ID", "AUTHOR", "DATE", "SUBJECT"]
                    .iter()
                    .map(|cell| cell.to_string())
                    .collect::<Vec<String>>(),
            ];
            rows.extend(change_set.changes.iter().map(change_row));
            lines.push(format_table(&rows));
            render_affected_paths(&mut lines, &change_set.changes);
        }
    }
    if selected.truncated {
        lines.push(String::new());
        lines.push(if selected.returned == 0 {
            format!("More changes exist than the {limit} searched. Raise --limit to search more.")
        } else {
            format!("More changes exist; showing the first {limit}. Raise --limit to see more.")
        });
    }
    format!("{}\n", lines.join("\n"))
}

fn scm_heading(change_set: &BuildChangeSet, index: usize) -> String {
    let scm = match change_set
        .revision
        .as_ref()
        .and_then(|revision| revision.repo.as_deref())
        .filter(|repo| !repo.is_empty())
    {
        Some(repo) => format!("SCM: {repo}"),
        None => format!("SCM {}", index + 1),
    };
    format!("{scm} ({})", change_set.source_type)
}

/// A short-SHA style prefix: cut without an ellipsis so it stays usable.
fn short_id(change: &BuildChange) -> String {
    match change.id.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => id.chars().take(12).collect(),
        None => "-".to_string(),
    }
}

fn render_affected_paths(lines: &mut Vec<String>, changes: &[BuildChange]) {
    let with_paths: Vec<&BuildChange> = changes
        .iter()
        .filter(|change| change.paths.as_ref().is_some_and(|paths| !paths.is_empty()))
        .collect();
    if with_paths.is_empty() {
        return;
    }
    lines.push(String::new());
    lines.push("Affected paths:".to_string());
    for change in with_paths {
        let paths = change.paths.clone().unwrap_or_default();
        lines.push(format!("  {}:", short_id(change)));
        lines.extend(paths.iter().map(|path| format!("    {path}")));
        if change.paths_truncated == Some(true) {
            lines.push(format!(
                "    (more paths exist; showing the first {}; see the build's changes in Jenkins)",
                paths.len()
            ));
        }
    }
}

fn cause_type(kind: BuildCauseType) -> &'static str {
    match kind {
        BuildCauseType::User => "user",
        BuildCauseType::Upstream => "upstream",
        BuildCauseType::Timer => "timer",
        BuildCauseType::Scm => "scm",
        BuildCauseType::Remote => "remote",
        BuildCauseType::Replay => "replay",
        BuildCauseType::Rebuild => "rebuild",
        BuildCauseType::Cli => "cli",
        BuildCauseType::Other => "other",
    }
}

fn render_cause(cause: &BuildCause) -> String {
    let summary = cause.summary.clone().or_else(|| {
        if cause.kind != BuildCauseType::Upstream {
            return None;
        }
        let job = cause
            .upstream_job
            .as_deref()
            .filter(|job| !job.is_empty())?;
        let build = cause
            .upstream_build
            .map_or("?".to_string(), |build| build.to_string());
        Some(format!("Upstream {job} #{build}"))
    });
    match summary {
        Some(summary) => format!("{}: {summary}", cause_type(cause.kind)),
        None => cause_type(cause.kind).to_string(),
    }
}

fn change_row(change: &BuildChange) -> Vec<String> {
    let subject = change
        .message
        .as_deref()
        .unwrap_or_default()
        .split('\n')
        .next()
        .unwrap_or_default();
    let subject = truncate_cell(subject, SUBJECT_WIDTH);
    vec![
        short_id(change),
        change.author.clone().unwrap_or_else(|| "-".to_string()),
        format_change_timestamp(change.timestamp_ms),
        if subject.is_empty() {
            "-".to_string()
        } else {
            subject
        },
    ]
}

fn format_change_timestamp(timestamp_ms: Option<i64>) -> String {
    let Some(timestamp) = timestamp_ms.filter(|timestamp| *timestamp > 0) else {
        return "-".to_string();
    };
    match Local.timestamp_millis_opt(timestamp).single() {
        Some(time) => time.format("%Y-%m-%d %H:%M").to_string(),
        None => "-".to_string(),
    }
}
