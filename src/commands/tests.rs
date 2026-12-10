//! `tests`: a completed build's JUnit summary and, with `--failed`, its
//! failing cases. Ported from `src/commands/tests.ts`.

use serde::Serialize;

use super::{job_query, non_interactive, open_session};
use crate::cli::args::{GlobalArgs, flag};
use crate::cli::commands::TestsArgs;
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::format::format_duration;
use crate::jenkins::models::{BuildPermalink, BuildTestReport, TestFailure};
use crate::output::{emit_json_success, write_stdout};
use crate::session::Session;
use crate::targets::{ResolvedTarget, SelectorArgs, parse_build_selection, resolve_build_selector};

#[derive(Debug, Serialize)]
struct JsonTestsBuild {
    #[serde(skip_serializing_if = "Option::is_none")]
    number: Option<i64>,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonTestsSummary {
    total: u64,
    passed: u64,
    failed: u64,
    skipped: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonTests {
    build: JsonTestsBuild,
    summary: JsonTestsSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    failures: Option<Vec<TestFailure>>,
    report_url: String,
}

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &TestsArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "tests")?;
    let selector = SelectorArgs {
        job: job_query(&args.job)?,
        job_url: args.job.job_url.clone(),
        build: parse_build_selection(args.build.build.as_deref())?,
        build_url: args.build_url.build_url.clone(),
        ..SelectorArgs::default()
    };
    let target = resolve_build_selector(
        &session,
        &selector,
        non_interactive(ctx, global) || global.json,
    )
    .await?;
    let (build_url, build_number) = completed_build(&session, target).await?;
    let status = session.client.get_build_status(&build_url).await?;
    let report = session
        .client
        .get_test_report(
            &build_url,
            flag(args.failed, args.no_failed) == Some(true),
            status.build_number.or(build_number),
            status.result.clone(),
        )
        .await?;
    if global.json {
        emit_json_success("tests", &json_tests(report));
        return Ok(());
    }
    write_stdout(&render_test_report(&report));
    Ok(())
}

async fn completed_build(
    session: &Session,
    target: ResolvedTarget,
) -> Result<(String, Option<i64>), CliError> {
    match target {
        ResolvedTarget::Build {
            build_url,
            build_number,
            ..
        } => Ok((build_url, Some(build_number as i64).filter(|n| *n > 0))),
        ResolvedTarget::Job(target) => {
            match session
                .client
                .get_permalink_build(&target.job_url, BuildPermalink::LastCompletedBuild)
                .await?
            {
                Some(completed) => Ok((completed.build_url, Some(completed.build_number))),
                None => Err(CliError::new(
                    ErrorCode::NoCompletedBuild,
                    format!("No completed builds found for {}.", target.job_label),
                    vec![
                        "Trigger a build first, or pass --build <number> or --build-url <url>."
                            .to_string(),
                    ],
                )),
            }
        }
        ResolvedTarget::Queue { .. } => Err(CliError::usage(
            "Tests require a build or job target.",
            vec![],
        )),
    }
}

fn json_tests(report: BuildTestReport) -> JsonTests {
    JsonTests {
        build: JsonTestsBuild {
            number: report.build_number,
            url: report.build_url,
            result: report.build_result,
        },
        summary: JsonTestsSummary {
            total: report.total,
            passed: report.passed,
            failed: report.failed,
            skipped: report.skipped,
            duration_ms: report.duration_ms,
        },
        failures: report.failures,
        report_url: report.report_url,
    }
}

fn render_test_report(report: &BuildTestReport) -> String {
    let build = match report.build_number.filter(|number| *number != 0) {
        Some(number) => format!("#{number}"),
        None => report.build_url.clone(),
    };
    let result = match report.build_result.as_deref().filter(|r| !r.is_empty()) {
        Some(result) => format!(" ({result})"),
        None => String::new(),
    };
    let mut lines = vec![
        format!("Build: {build}{result}"),
        format!(
            "Tests: {} total | {} passed | {} failed | {} skipped",
            report.total, report.passed, report.failed, report.skipped
        ),
    ];
    if let Some(duration) = report.duration_ms {
        lines.push(format!("Duration: {}", format_duration(duration)));
    }
    lines.push(format!("Report: {}", report.report_url));
    if let Some(failures) = &report.failures {
        lines.push(String::new());
        if failures.is_empty() {
            lines.push("No failing tests.".to_string());
        } else {
            for (index, failure) in failures.iter().enumerate() {
                lines.extend(render_failure(failure, index));
            }
        }
    }
    format!("{}\n", lines.join("\n"))
}

fn render_failure(failure: &TestFailure, index: usize) -> Vec<String> {
    let identity = [
        failure.suite.clone(),
        failure.class_name.clone(),
        Some(failure.name.clone()),
    ]
    .into_iter()
    .flatten()
    .filter(|part| !part.is_empty())
    .collect::<Vec<String>>()
    .join(" > ");
    let duration = match failure.duration_ms {
        Some(duration) => format!(" ({})", format_duration(duration)),
        None => String::new(),
    };
    let mut lines = vec![format!("FAIL {}: {identity}{duration}", index + 1)];
    if let Some(message) = failure.message.clone().filter(|m| !m.is_empty()) {
        lines.push(message);
    }
    if let Some(stack) = failure.stack_trace.clone().filter(|s| !s.is_empty()) {
        lines.push(stack);
    }
    lines.push(String::new());
    lines
}
