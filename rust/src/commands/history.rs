//! `history`: a page of a job's builds. Ported from
//! `src/commands/history.ts`; the interactive page browser is PR 2c.

use chrono::{Local, TimeZone};

use super::{job_query, non_interactive, not_ported, open_session, parse_limit};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::HistoryArgs;
use crate::context::Context;
use crate::error::CliError;
use crate::format::json::{JsonBuild, json_build};
use crate::format::status::resolve_duration_ms;
use crate::format::{format_duration, pad_end, truncate_cell};
use crate::jenkins::client::HistoryWindow;
use crate::jenkins::models::{BuildHistoryPage, BuildStatus};
use crate::output::{emit_json_success, print_line, print_ok};
use crate::targets::resolve_job_target;

pub const HISTORY_PAGE_SIZE: u64 = 5;

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &HistoryArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "history")?;
    let job = job_query(&args.job)?;
    let limit = parse_limit(Some(args.limit))?.map_or(HISTORY_PAGE_SIZE, |limit| limit as u64);
    let non_interactive = non_interactive(global) || global.json;
    if job.as_deref().is_some_and(|job| !job.is_empty())
        && args
            .job
            .job_url
            .as_deref()
            .is_some_and(|url| !url.is_empty())
    {
        return Err(CliError::usage(
            "Provide either --job or --job-url, not both.",
            vec!["Remove one of the flags and try again.".to_string()],
        ));
    }
    let target = resolve_job_target(
        &session,
        job.as_deref(),
        args.job.job_url.as_deref(),
        non_interactive,
    )
    .await?;
    if !non_interactive {
        return Err(not_ported("the interactive history browser"));
    }
    let page = session
        .client
        .list_build_history(
            &target.job_url,
            HistoryWindow {
                offset: normalize_page_offset(args.offset),
                limit,
            },
        )
        .await?;
    if global.json {
        let builds: Vec<JsonBuild> = page.builds.iter().map(json_build).collect();
        emit_json_success("history", &builds);
        return Ok(());
    }
    render_build_history(&page, &target.job_label);
    Ok(())
}

/// A whole, non-negative offset; anything else reads as 0.
fn normalize_page_offset(value: f64) -> u64 {
    if value.is_finite() && value >= 0.0 {
        value.floor() as u64
    } else {
        0
    }
}

fn render_build_history(page: &BuildHistoryPage, job_label: &str) {
    if page.builds.is_empty() {
        print_ok(&format!("No builds found for {job_label}."));
        return;
    }
    let start = page.offset + 1;
    let end = page.offset + page.builds.len() as u64;
    let more = if page.has_next {
        " (more available)"
    } else {
        ""
    };
    print_ok(&format!(
        "Showing builds {start}-{end} for {job_label}{more}."
    ));
    print_line(&format_history_table(&page.builds));
    let details = format_failure_details(&page.builds);
    if !details.is_empty() {
        print_line("");
        print_line(&details);
    }
}

fn failed_step(build: &BuildStatus) -> Option<String> {
    let failure = build.failure.as_ref()?;
    failure
        .step_name
        .clone()
        .filter(|name| !name.is_empty())
        .or_else(|| failure.stage_name.clone().filter(|name| !name.is_empty()))
}

/// Unlike the shared table, this one keeps trailing spaces and sizes the
/// separator to the first data row, as the TS history table did.
fn format_history_table(builds: &[BuildStatus]) -> String {
    let mut rows: Vec<Vec<String>> = vec![
        [
            "#",
            "Status",
            "Started",
            "Duration",
            "Branch",
            "Failed Step",
        ]
        .iter()
        .map(|cell| cell.to_string())
        .collect(),
    ];
    for build in builds {
        rows.push(vec![
            build
                .build_number
                .map_or("-".to_string(), |number| number.to_string()),
            result_label(build),
            format_history_timestamp(build.timestamp_ms),
            format_history_duration(build),
            truncate_cell(
                build
                    .branch
                    .as_deref()
                    .filter(|branch| !branch.is_empty())
                    .unwrap_or("-"),
                18,
            ),
            truncate_cell(&failed_step(build).unwrap_or_else(|| "-".to_string()), 24),
        ]);
    }
    let widths: Vec<usize> = (0..rows[0].len())
        .map(|index| {
            rows.iter()
                .map(|row| row[index].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let lines: Vec<String> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let line = row
                .iter()
                .enumerate()
                .map(|(column, cell)| pad_end(cell, widths[column]))
                .collect::<Vec<_>>()
                .join("  ");
            if index == 1 {
                format!("{}\n{line}", "-".repeat(line.chars().count()))
            } else {
                line
            }
        })
        .collect();
    lines.join("\n")
}

fn format_failure_details(builds: &[BuildStatus]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for build in builds {
        let Some(failure) = &build.failure else {
            continue;
        };
        if lines.is_empty() {
            lines.push("Failed build details:".to_string());
        }
        let identifier = match build.build_number {
            Some(number) => format!("#{number}"),
            None => build.build_url.clone().unwrap_or_default(),
        };
        let step = failed_step(build).unwrap_or_else(|| "Unknown step".to_string());
        let reason = failure
            .reason
            .clone()
            .filter(|reason| !reason.is_empty())
            .unwrap_or_else(|| "No failure reason returned by Jenkins.".to_string());
        lines.push(format!("{identifier} | {step}"));
        lines.push(format!("Reason: {reason}"));
        lines.push(format!(
            "URL: {}",
            build.build_url.clone().unwrap_or_default()
        ));
        lines.push(String::new());
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

fn result_label(build: &BuildStatus) -> String {
    if build.building {
        return "RUNNING".to_string();
    }
    build
        .result
        .clone()
        .filter(|result| !result.is_empty())
        .unwrap_or_else(|| "UNKNOWN".to_string())
}

/// `2026-08-07 16:23` in local time.
fn format_history_timestamp(timestamp_ms: Option<i64>) -> String {
    let Some(timestamp) = timestamp_ms.filter(|timestamp| *timestamp > 0) else {
        return "-".to_string();
    };
    match Local.timestamp_millis_opt(timestamp).single() {
        Some(time) => time.format("%Y-%m-%d %H:%M").to_string(),
        None => "-".to_string(),
    }
}

fn format_history_duration(build: &BuildStatus) -> String {
    let duration = resolve_duration_ms(build);
    if duration <= 0 {
        "-".to_string()
    } else {
        format_duration(duration)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jenkins::models::BuildFailure;

    #[test]
    fn table_and_failure_details_match_ts_layout() {
        let builds = vec![
            BuildStatus {
                build_number: Some(12),
                build_url: Some("https://ci/job/a/12/".to_string()),
                result: Some("FAILURE".to_string()),
                duration_ms: Some(61_000),
                failure: Some(BuildFailure {
                    stage_name: Some("Test".to_string()),
                    step_name: None,
                    reason: None,
                }),
                ..BuildStatus::default()
            },
            BuildStatus {
                build_number: Some(11),
                result: Some("SUCCESS".to_string()),
                branch: Some("feature/very-long-branch-name".to_string()),
                ..BuildStatus::default()
            },
        ];
        assert_eq!(
            format_history_table(&builds),
            "#   Status   Started  Duration  Branch              Failed Step\n\
             ---------------------------------------------------------------\n\
             12  FAILURE  -        1m 1s     -                   Test       \n\
             11  SUCCESS  -        -         feature/very-lo...  -          "
        );
        assert_eq!(
            format_failure_details(&builds),
            "Failed build details:\n#12 | Test\nReason: No failure reason returned by Jenkins.\nURL: https://ci/job/a/12/"
        );
    }
}
