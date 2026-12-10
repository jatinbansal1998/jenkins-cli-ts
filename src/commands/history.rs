//! `history`: a page of a job's builds; interactively, a page browser with
//! per-build actions. Ported from `src/commands/history.ts`.

use chrono::{Local, TimeZone};

use indexmap::IndexMap;

use super::input::{PendingInputsTarget, run_pending_inputs_menu};
use super::wait::watch_from_menu;
use super::{
    ActiveBuild, cancel, command_args, job_query, logs, non_interactive, open_session, parse_limit,
    rerun,
};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::HistoryArgs;
use crate::config::resolve::assert_protected_mutation_allowed;
use crate::context::Context;
use crate::error::CliError;
use crate::flows::{
    ActionEffect, MenuAction, menu_action_result, print_menu_action_error, run_build_post_flow,
};
use crate::format::json::{JsonBuild, json_build};
use crate::format::status::resolve_duration_ms;
use crate::format::{format_duration, pad_end, truncate_cell};
use crate::jenkins::client::HistoryWindow;
use crate::jenkins::models::{BuildHistoryPage, BuildStatus};
use crate::jenkins::normalize::{extract_branch_from_params, to_param_record};
use crate::jobs::state::{record_branch_selection, record_recent_job};
use crate::output::{emit_json_success, print_line, print_ok};
use crate::prompts::{self, PromptOption};
use crate::session::Session;
use crate::targets::{JobTarget, resolve_job_target};

pub const HISTORY_PAGE_SIZE: u64 = 5;

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &HistoryArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "history")?;
    run_with(ctx, &session, global, args).await?;
    Ok(())
}

/// `run` on an open session, as the interactive menus call it. Returns the
/// last build a rebuild from the browser started, for the caller's menu.
pub async fn run_with(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    args: &HistoryArgs,
) -> Result<Option<ActiveBuild>, CliError> {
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
        session,
        job.as_deref(),
        args.job.job_url.as_deref(),
        non_interactive,
    )
    .await?;
    if !non_interactive {
        return browse(
            ctx,
            session,
            global,
            &target,
            normalize_page_offset(args.offset),
            limit,
        )
        .await;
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
        return Ok(None);
    }
    render_build_history(&page, &target.job_label);
    Ok(None)
}

const NEXT_PAGE_VALUE: &str = "__jenkins_cli_history_next__";
const PREVIOUS_PAGE_VALUE: &str = "__jenkins_cli_history_previous__";
const BACK_VALUE: &str = "__jenkins_cli_history_back__";
const REBUILD_VALUE: &str = "__jenkins_cli_history_rebuild__";
const RERUN_LAST_VALUE: &str = "__jenkins_cli_history_rerun_last__";
const LOGS_VALUE: &str = "__jenkins_cli_history_logs__";
const INPUTS_VALUE: &str = "__jenkins_cli_history_inputs__";
const URL_VALUE: &str = "__jenkins_cli_history_url__";

/// Pages through the builds until Back or Esc; returns the last build a
/// rebuild from here started.
async fn browse(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    target: &JobTarget,
    mut offset: u64,
    page_size: u64,
) -> Result<Option<ActiveBuild>, CliError> {
    let mut latest_active: Option<ActiveBuild> = None;
    loop {
        let page = session
            .client
            .list_build_history(
                &target.job_url,
                HistoryWindow {
                    offset,
                    limit: page_size,
                },
            )
            .await?;
        if page.builds.is_empty() {
            print_ok(&format!("No builds found for {}.", target.job_label));
            return Ok(latest_active);
        }
        render_build_history(&page, &target.job_label);
        let mut options: Vec<PromptOption> = page
            .builds
            .iter()
            .map(|build| {
                PromptOption::new(
                    build.build_url.clone().unwrap_or_default(),
                    format!(
                        "#{} {} {}",
                        build
                            .build_number
                            .map_or("?".to_string(), |number| number.to_string()),
                        result_label(build),
                        failed_step(build).unwrap_or_else(|| "-".to_string())
                    ),
                )
            })
            .collect();
        if page.has_previous {
            options.push(PromptOption::new(
                PREVIOUS_PAGE_VALUE,
                format!("Previous {page_size}"),
            ));
        }
        if page.has_next {
            options.push(PromptOption::new(
                NEXT_PAGE_VALUE,
                format!("Next {page_size}"),
            ));
        }
        options.push(PromptOption::new(BACK_VALUE, "Back"));
        let Some(selection) = prompts::select("Select a build or action", &options, None)? else {
            return Ok(latest_active);
        };
        match selection.as_str() {
            BACK_VALUE => return Ok(latest_active),
            NEXT_PAGE_VALUE => offset += page_size,
            PREVIOUS_PAGE_VALUE => offset = offset.saturating_sub(page_size),
            _ => {
                let Some(build) = page
                    .builds
                    .iter()
                    .find(|build| build.build_url.as_deref() == Some(selection.as_str()))
                else {
                    continue;
                };
                if let Some(active) = build_action(ctx, session, global, target, build).await? {
                    latest_active = Some(active);
                }
            }
        }
    }
}

/// One build's menu. Rebuilding leaves it for the post-build menu.
async fn build_action(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    target: &JobTarget,
    build: &BuildStatus,
) -> Result<Option<ActiveBuild>, CliError> {
    let build_url = build.build_url.clone().unwrap_or_default();
    let number = build
        .build_number
        .map_or("?".to_string(), |number| number.to_string());
    let options = [
        PromptOption::new(REBUILD_VALUE, "Rebuild selected build"),
        PromptOption::new(RERUN_LAST_VALUE, "Rerun last build for job"),
        PromptOption::new(LOGS_VALUE, "Logs"),
        PromptOption::new(INPUTS_VALUE, "Pending inputs"),
        PromptOption::new(URL_VALUE, "Show URL"),
        PromptOption::new(BACK_VALUE, "Back"),
    ];
    loop {
        let message = format!("Build #{number} for {}", target.job_label);
        let Some(selection) = prompts::select(&message, &options, None)? else {
            return Ok(None);
        };
        match selection.as_str() {
            BACK_VALUE => return Ok(None),
            URL_VALUE => print_ok(&format!("Build URL: {build_url}")),
            LOGS_VALUE => {
                let args = command_args(&[format!("--build-url={build_url}")]);
                logs::run_with(ctx, session, global, &args).await?;
            }
            INPUTS_VALUE => {
                let opened_from = PendingInputsTarget {
                    job_url: &target.job_url,
                    job_label: Some(&target.job_label),
                    build_url: Some(&build_url),
                    queue_url: None,
                };
                if let Err(error) = run_pending_inputs_menu(ctx, session, opened_from).await {
                    print_menu_action_error(ctx, &error);
                }
            }
            _ => {
                // Stay on this build's menu so its read actions remain.
                if let Err(error) = assert_protected_mutation_allowed(&session.env) {
                    print_menu_action_error(ctx, &error);
                    continue;
                }
                let (params, active) = if selection == RERUN_LAST_VALUE {
                    let rerun =
                        rerun::rerun_last_build(session, &target.job_url, &target.job_label)
                            .await?;
                    rerun::print_rerun_result(
                        &target.job_label,
                        &target.job_url,
                        "last build",
                        &rerun,
                    );
                    (rerun.params, ActiveBuild::triggered(&rerun.result))
                } else {
                    let params = to_param_record(build.parameters.as_deref());
                    let result = session
                        .client
                        .trigger_build(&target.job_url, &params)
                        .await?;
                    record_rebuild(session, &target.job_url, build.branch.as_deref()).await;
                    let source = match build.build_number {
                        Some(number) => format!("#{number}"),
                        None => build_url.clone(),
                    };
                    print_ok(&format!("Rebuilding {} from {source}.", target.job_label));
                    if let Some(started) = &result.build_url {
                        print_ok(&format!("Build started at {started}."));
                    } else if let Some(queued) = &result.queue_url {
                        print_ok(&format!(
                            "Build queued for {}. Track at {queued}.",
                            target.job_label
                        ));
                    } else {
                        print_ok(&format!("Build triggered for {}.", target.job_label));
                    }
                    (params, ActiveBuild::triggered(&result))
                };
                let branch = extract_branch_from_params(&params).or_else(|| build.branch.clone());
                let active =
                    rebuild_post_flow(ctx, session, global, target, &params, branch, active)
                        .await?;
                return Ok(Some(active));
            }
        }
    }
}

/// The post-build menu after a rebuild; returns the build it ended on.
async fn rebuild_post_flow(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    target: &JobTarget,
    params: &IndexMap<String, String>,
    branch: Option<String>,
    active: ActiveBuild,
) -> Result<ActiveBuild, CliError> {
    let mut active = active;
    run_build_post_flow(&target.job_label, true, async |action| {
        let result: Result<ActionEffect, CliError> = async {
            match action {
                MenuAction::Watch => {
                    let flag = active.target_flag(&target.job_url);
                    let waited = watch_from_menu(ctx, session, flag, None).await?;
                    active = ActiveBuild {
                        queue_url: if waited.build_url.is_some() {
                            None
                        } else {
                            active.queue_url.clone()
                        },
                        build_url: waited.build_url.or(active.build_url.clone()),
                        build_number: waited.build_number.or(active.build_number),
                    };
                    if waited.cancelled {
                        return Ok(ActionEffect::WatchCancelled);
                    }
                }
                MenuAction::Logs => {
                    let flag = active.target_flag(&target.job_url);
                    logs::run_with(ctx, session, global, &command_args(&[flag])).await?;
                }
                MenuAction::PendingInputs => {
                    let opened_from = PendingInputsTarget {
                        job_url: &target.job_url,
                        job_label: Some(&target.job_label),
                        build_url: active.build_url.as_deref(),
                        queue_url: active.queue_url.as_deref(),
                    };
                    run_pending_inputs_menu(ctx, session, opened_from).await?;
                }
                MenuAction::Cancel => {
                    let flag = active.target_flag(&target.job_url);
                    cancel::run_with(ctx, session, global, &command_args(&[flag])).await?;
                }
                MenuAction::RerunLast => {
                    let rerun =
                        rerun::rerun_last_build(session, &target.job_url, &target.job_label)
                            .await?;
                    active = ActiveBuild::triggered(&rerun.result);
                    rerun::print_rerun_result(
                        &target.job_label,
                        &target.job_url,
                        "last build",
                        &rerun,
                    );
                }
                MenuAction::History => {
                    // Boxed: history can open this menu again.
                    let nested =
                        Box::pin(browse(ctx, session, global, target, 0, HISTORY_PAGE_SIZE));
                    if let Some(nested) = nested.await? {
                        active = nested;
                    }
                }
                MenuAction::Rerun => {
                    let rerun = session
                        .client
                        .trigger_build(&target.job_url, params)
                        .await?;
                    record_rebuild(session, &target.job_url, branch.as_deref()).await;
                    if let Some(started) = &rerun.build_url {
                        print_ok(&format!("Build started at {started}."));
                    } else if rerun.queue_url.is_some() {
                        print_ok(&format!("Build queued for {}.", target.job_label));
                    } else {
                        print_ok(&format!("Build triggered for {}.", target.job_label));
                    }
                    active = ActiveBuild::triggered(&rerun);
                }
                _ => return Ok(ActionEffect::Error),
            }
            Ok(ActionEffect::Ok)
        }
        .await;
        menu_action_result(ctx, result)
    })
    .await?;
    Ok(active)
}

/// A rebuild makes the job recent and its branch the first suggestion;
/// a failed cache write does not fail the rebuild.
async fn record_rebuild(session: &Session, job_url: &str, branch: Option<&str>) {
    record_recent_job(&session.cache_dir, &session.env.jenkins_url, job_url).await;
    if let Some(branch) = branch.filter(|branch| !branch.is_empty()) {
        let _ = record_branch_selection(
            &session.cache_dir,
            &session.env.jenkins_url,
            job_url,
            branch,
        )
        .await;
    }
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
