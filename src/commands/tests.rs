//! `tests`: a completed build's JUnit summary and, with `--failed`, its
//! failing cases.

use serde::Serialize;

use super::{build_selector, open_session, resolve_completed_build};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::TestsArgs;
use crate::context::Context;
use crate::error::CliError;
use crate::format::format_duration;
use crate::jenkins::models::{BuildTestReport, TestFailure};
use crate::output::{emit_json_success, write_stdout};
use crate::session::OutputMode;
use crate::targets::resolve_build_selector;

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
    let selector = build_selector(
        &args.job,
        args.build.build.as_deref(),
        args.build_url.build_url.as_deref(),
        None,
    )?;
    let target = resolve_build_selector(&session, &selector, !session.interactive()).await?;
    let (build_url, _, build_number) =
        resolve_completed_build(&session, target, "Tests require a build or job target.").await?;
    let status = session.client.get_build_status(&build_url).await?;
    let report = session
        .client
        .get_test_report(
            &build_url,
            args.failed,
            status.build_number.or(build_number),
            status.result.clone(),
        )
        .await?;
    if session.mode == OutputMode::Json {
        emit_json_success("tests", &json_tests(report));
    } else {
        write_stdout(&render_test_report(&report));
    }
    Ok(())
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
    let build = report
        .build_number
        .filter(|&n| n != 0)
        .map_or_else(|| report.build_url.clone(), |n| format!("#{n}"));
    let result = report
        .build_result
        .as_deref()
        .filter(|r| !r.is_empty())
        .map_or_else(String::new, |r| format!(" ({r})"));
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
        failure.suite.as_deref(),
        failure.class_name.as_deref(),
        Some(failure.name.as_str()),
    ]
    .into_iter()
    .flatten()
    .filter(|p| !p.is_empty())
    .collect::<Vec<_>>()
    .join(" > ");
    let duration = failure
        .duration_ms
        .map_or_else(String::new, |d| format!(" ({})", format_duration(d)));
    let mut lines = vec![format!("FAIL {}: {identity}{duration}", index + 1)];
    if let Some(msg) = failure.message.as_deref().filter(|m| !m.is_empty()) {
        lines.push(msg.to_string());
    }
    if let Some(stack) = failure.stack_trace.as_deref().filter(|s| !s.is_empty()) {
        lines.push(stack.to_string());
    }
    lines.push(String::new());
    lines
}
