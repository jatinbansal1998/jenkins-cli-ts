//! `history`: a page of a job's builds; interactively, a page browser with
//! per-build actions.

use indexmap::IndexMap;

use super::input::{PendingInputsTarget, run_pending_inputs_menu};
use super::trigger::{print_started, trigger};
use super::{
    ActiveBuild, build, check_job_exclusivity, command_args, dispatch_active_build_action,
    job_query, logs, open_session, parse_limit, rerun,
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
use crate::format::{
    format_duration, format_local_timestamp_or, format_table_raw, table_header, truncate_cell,
};
use crate::jenkins::changes::{ChangeFilter, resolve_branch, select_changes};
use crate::jenkins::client::{HistoryDetail, HistoryWindow};
use crate::jenkins::models::{BuildHistoryPage, BuildStatus};
use crate::jenkins::normalize::{extract_branch_from_params, to_param_record};
use crate::output::{JsonMeta, emit_json_success_with, print_line, print_ok};
use crate::prompts::{self, PromptOption};
use crate::session::{OutputMode, Session};
use crate::targets::{JobTarget, resolve_job_target};

pub const HISTORY_PAGE_SIZE: u64 = 5;
const HISTORY_CHANGE_LIMIT: u64 = 20;

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &HistoryArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "history")?;
    run_with(ctx, &session, args).await?;
    Ok(())
}

/// `run` on an open session, as the interactive menus call it.
pub async fn run_with(
    ctx: &Context,
    session: &Session,
    args: &HistoryArgs,
) -> Result<Option<ActiveBuild>, CliError> {
    let job = job_query(&args.job)?;
    let limit = parse_limit(Some(args.limit))?.map_or(HISTORY_PAGE_SIZE, |l| l as u64);
    let non_interactive = !session.interactive();
    check_job_exclusivity(job.as_deref(), args.job.job_url.as_deref())?;
    let target = resolve_job_target(
        session,
        job.as_deref(),
        args.job.job_url.as_deref(),
        non_interactive,
    )
    .await?;
    let filter = args.filter.filter();
    let offset = normalize_page_offset(args.offset);
    if !non_interactive {
        return browse(
            ctx,
            session,
            &target,
            Page {
                offset,
                size: limit,
                stages: args.stages,
                filter: &filter,
            },
        )
        .await;
    }
    let json = session.mode == OutputMode::Json;
    let page = session
        .client
        .list_build_history(
            &target.job_url,
            HistoryWindow { offset, limit },
            HistoryDetail {
                stages: args.stages,
                change_limit: (json && args.changes)
                    .then(|| filter.fetch_limit(HISTORY_CHANGE_LIMIT)),
            },
        )
        .await?;
    if json {
        let builds: Vec<JsonBuild> = page
            .builds
            .iter()
            .map(|b| history_json_build(b, &filter))
            .collect();
        emit_json_success_with(
            "history",
            JsonMeta {
                oldest_retained_build: page.oldest_retained_build,
                ..JsonMeta::default()
            },
            &builds,
        );
        return Ok(None);
    }
    render_build_history(&page, &target.job_label, &filter);
    Ok(None)
}

fn history_json_build(build: &BuildStatus, filter: &ChangeFilter) -> JsonBuild {
    let mut json = json_build(build);
    json.resolved_branch = resolve_branch(build, filter);
    if let Some(change_sets) = &build.change_sets {
        let selected = select_changes(change_sets, filter, HISTORY_CHANGE_LIMIT);
        json.change_sets = Some(selected.change_sets);
        json.changes_truncated = Some(selected.truncated);
    }
    json
}

const NEXT_PAGE_VALUE: &str = "__jenkins_cli_history_next__";
const PREVIOUS_PAGE_VALUE: &str = "__jenkins_cli_history_previous__";
const BACK_VALUE: &str = "__jenkins_cli_history_back__";
const REBUILD_VALUE: &str = "__jenkins_cli_history_rebuild__";
const RERUN_LAST_VALUE: &str = "__jenkins_cli_history_rerun_last__";
const LOGS_VALUE: &str = "__jenkins_cli_history_logs__";
const INPUTS_VALUE: &str = "__jenkins_cli_history_inputs__";
const URL_VALUE: &str = "__jenkins_cli_history_url__";

struct Page<'a> {
    offset: u64,
    size: u64,
    stages: bool,
    filter: &'a ChangeFilter,
}

async fn browse(
    ctx: &Context,
    session: &Session,
    target: &JobTarget,
    page_args: Page<'_>,
) -> Result<Option<ActiveBuild>, CliError> {
    let Page {
        mut offset,
        size: page_size,
        stages,
        filter,
    } = page_args;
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
                HistoryDetail {
                    stages,
                    change_limit: None,
                },
            )
            .await?;
        if page.builds.is_empty() {
            print_ok(&format!("No builds found for {}.", target.job_label));
            return Ok(latest_active);
        }
        render_build_history(&page, &target.job_label, filter);
        let mut options: Vec<PromptOption> = page
            .builds
            .iter()
            .map(|b| {
                PromptOption::new(
                    b.build_url.clone().unwrap_or_default(),
                    format!(
                        "#{} {} {}",
                        b.build_number.map_or("?".to_string(), |n| n.to_string()),
                        b.result_label(),
                        failed_step(b).unwrap_or("-")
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
            sel => {
                if let Some(build) = page
                    .builds
                    .iter()
                    .find(|b| b.build_url.as_deref() == Some(sel))
                    && let Some(active) = build_action(ctx, session, target, build).await?
                {
                    latest_active = Some(active);
                }
            }
        }
    }
}

async fn build_action(
    ctx: &Context,
    session: &Session,
    target: &JobTarget,
    build: &BuildStatus,
) -> Result<Option<ActiveBuild>, CliError> {
    let build_url = build.build_url.clone().unwrap_or_default();
    let number = build
        .build_number
        .map_or("?".to_string(), |n| n.to_string());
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
                logs::run_with(ctx, session, &args).await?;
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
                    (rerun.params, ActiveBuild::triggered(&rerun.triggered))
                } else {
                    let params = to_param_record(build.parameters.as_deref());
                    let triggered =
                        trigger(session, &target.job_url, &params, build.branch.as_deref()).await?;
                    let source = build
                        .build_number
                        .map_or_else(|| build_url.clone(), |n| format!("#{n}"));
                    print_ok(&format!("Rebuilding {} from {source}.", target.job_label));
                    print_started(&target.job_label, &target.job_url, &triggered);
                    (params, ActiveBuild::triggered(&triggered))
                };
                let branch = extract_branch_from_params(&params).or_else(|| build.branch.clone());
                let active =
                    rebuild_post_flow(ctx, session, target, &params, branch, active).await?;
                return Ok(Some(active));
            }
        }
    }
}

async fn rebuild_post_flow(
    ctx: &Context,
    session: &Session,
    target: &JobTarget,
    params: &IndexMap<String, String>,
    branch: Option<String>,
    mut active: ActiveBuild,
) -> Result<ActiveBuild, CliError> {
    run_build_post_flow(&target.job_label, true, async |action| {
        let result: Result<ActionEffect, CliError> = async {
            match action {
                MenuAction::Watch => {
                    let waited = build::watch_active(
                        ctx,
                        session,
                        &target.job_label,
                        &target.job_url,
                        &active,
                        None,
                    )
                    .await?;
                    active.watched(waited.build_url, waited.build_number);
                    if waited.cancelled {
                        return Ok(ActionEffect::WatchCancelled);
                    }
                }
                MenuAction::RerunLast => {
                    let rerun =
                        rerun::rerun_last_build(session, &target.job_url, &target.job_label)
                            .await?;
                    active = ActiveBuild::triggered(&rerun.triggered);
                    rerun::print_rerun_result(
                        &target.job_label,
                        &target.job_url,
                        "last build",
                        &rerun,
                    );
                }
                MenuAction::History => {
                    let no_filter = ChangeFilter::default();
                    let page = Page {
                        offset: 0,
                        size: HISTORY_PAGE_SIZE,
                        stages: true,
                        filter: &no_filter,
                    };
                    if let Some(nested) = Box::pin(browse(ctx, session, target, page)).await? {
                        active = nested;
                    }
                }
                MenuAction::Rerun => {
                    let triggered =
                        trigger(session, &target.job_url, params, branch.as_deref()).await?;
                    print_started(&target.job_label, &target.job_url, &triggered);
                    active = ActiveBuild::triggered(&triggered);
                }
                _ => {
                    return dispatch_active_build_action(
                        ctx,
                        session,
                        action,
                        &target.job_url,
                        &target.job_label,
                        &mut active,
                    )
                    .await;
                }
            }
            Ok(ActionEffect::Ok)
        }
        .await;
        menu_action_result(ctx, result)
    })
    .await?;
    Ok(active)
}

fn normalize_page_offset(value: f64) -> u64 {
    if value.is_finite() && value >= 0.0 {
        value.floor() as u64
    } else {
        0
    }
}

fn render_build_history(page: &BuildHistoryPage, job_label: &str, filter: &ChangeFilter) {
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
    print_line(&format_history_table(&page.builds, filter));
    let details = format_failure_details(&page.builds);
    if !details.is_empty() {
        print_line("");
        print_line(&details);
    }
}

fn failed_step(build: &BuildStatus) -> Option<&str> {
    let f = build.failure.as_ref()?;
    f.step_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| f.stage_name.as_deref().filter(|s| !s.is_empty()))
}

fn format_history_table(builds: &[BuildStatus], filter: &ChangeFilter) -> String {
    let mut rows = vec![table_header(&[
        "#",
        "Status",
        "Started",
        "Duration",
        "Branch",
        "Failed Step",
    ])];
    for build in builds {
        let duration = resolve_duration_ms(build);
        rows.push(vec![
            build
                .build_number
                .map_or("-".to_string(), |n| n.to_string()),
            build.result_label(),
            format_local_timestamp_or(build.timestamp_ms, "-"),
            if duration <= 0 {
                "-".to_string()
            } else {
                format_duration(duration)
            },
            truncate_cell(
                &resolve_branch(build, filter).map_or("-".to_string(), |b| b.name),
                18,
            ),
            truncate_cell(failed_step(build).unwrap_or("-"), 24),
        ]);
    }
    format_table_raw(&rows)
}

fn format_failure_details(builds: &[BuildStatus]) -> String {
    let mut lines = Vec::new();
    for build in builds {
        let Some(failure) = &build.failure else {
            continue;
        };
        if lines.is_empty() {
            lines.push("Failed build details:".to_string());
        }
        let id = build.build_number.map_or_else(
            || build.build_url.clone().unwrap_or_default(),
            |n| format!("#{n}"),
        );
        let step = failed_step(build).unwrap_or("Unknown step");
        let reason = failure
            .reason
            .as_deref()
            .filter(|r| !r.is_empty())
            .unwrap_or("No failure reason returned by Jenkins.");
        lines.push(format!("{id} | {step}"));
        lines.push(format!("Reason: {reason}"));
        lines.push(format!(
            "URL: {}",
            build.build_url.as_deref().unwrap_or_default()
        ));
        lines.push(String::new());
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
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
            format_history_table(&builds, &ChangeFilter::default()),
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
