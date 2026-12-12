//! A build's status as text.

use chrono::Utc;

use super::{bold, format_duration, format_local_time, js_float};
use crate::jenkins::models::{BuildParameter, BuildStatus, PipelineStage};

pub fn format_status_summary(
    job_label: &str,
    build_number: i64,
    result: &str,
    exact: bool,
) -> String {
    let subject = if exact { "Build" } else { "Last build" };
    format!(
        "{subject} for {job_label}: #{build_number} {}",
        bold(result)
    )
}

fn label_value(label: &str, value: &str) -> String {
    format!("{} {value}", bold(label))
}

fn duration_parts(status: &BuildStatus) -> Option<(&'static str, String)> {
    let duration = resolve_duration_ms(status);
    if duration <= 0 {
        return None;
    }
    let label = if status.building {
        "Elapsed:"
    } else {
        "Duration:"
    };
    let mut value = format_duration(duration);
    if status.building
        && let Some(est) = status.estimated_duration_ms.filter(|&e| e > 0)
    {
        value.push_str(&format!(" (est {})", format_duration(est)));
    }
    Some((label, value))
}

/// One line for a watch: `#12 RUNNING | [2/5] Build (IN_PROGRESS) | Elapsed: 1m`.
pub fn format_compact_status(
    build_number: Option<i64>,
    result: &str,
    status: &BuildStatus,
    known_total_stages: Option<f64>,
) -> String {
    let mut parts = Vec::with_capacity(4);
    if let Some(n) = build_number {
        parts.push(format!("#{n}"));
    }
    parts.push(result.to_string());
    if let Some(stage) = format_stage_text(
        status.stages.as_deref(),
        status.building,
        known_total_stages,
    ) {
        parts.push(stage);
    }
    if let Some((label, value)) = duration_parts(status) {
        parts.push(format!("{label} {value}"));
    }
    parts.join(" | ")
}

/// URL, timing, stage and parameter lines under the summary.
pub fn format_status_details(
    status: &BuildStatus,
    known_total_stages: Option<f64>,
    url: &str,
) -> String {
    let mut lines = vec![label_value("URL:", url)];
    let mut timing = Vec::new();
    if let Some(ts) = status.timestamp_ms {
        timing.push(label_value("Started:", &format_local_time(ts)));
    }
    if let Some(by) = status.triggered_by.as_deref().filter(|s| !s.is_empty()) {
        timing.push(label_value("By:", by));
    }
    if let Some(q) = status.queue_time_ms.filter(|&q| q > 0) {
        timing.push(label_value("Queue:", &format_duration(q)));
    }
    if let Some((label, value)) = duration_parts(status) {
        timing.push(label_value(label, &value));
    }
    if !timing.is_empty() {
        lines.push(timing.join(" | "));
    }
    if let Some(stage) = format_stage_text(
        status.stages.as_deref(),
        status.building,
        known_total_stages,
    ) {
        lines.push(label_value("Stage:", &stage));
    }
    lines.extend(format_params(status.parameters.as_deref()));
    lines.join("\n")
}

pub fn resolve_duration_ms(status: &BuildStatus) -> i64 {
    if status.building
        && let Some(ts) = status.timestamp_ms.filter(|&t| t > 0)
    {
        return (Utc::now().timestamp_millis() - ts).max(0);
    }
    status.duration_ms.unwrap_or(0)
}

fn format_params(params: Option<&[BuildParameter]>) -> Vec<String> {
    let Some(params) = params.filter(|p| !p.is_empty()) else {
        return Vec::new();
    };
    let entries: Vec<String> = params
        .iter()
        .map(|p| {
            let v = p.value.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("{}={v}", p.name)
        })
        .collect();
    entries
        .chunks(4)
        .enumerate()
        .map(|(i, chunk)| {
            let prefix = if i == 0 {
                format!("{} ", bold("Params:"))
            } else {
                "        ".into()
            };
            format!("{prefix}{}", chunk.join(", "))
        })
        .collect()
}

pub(crate) fn is_settled_stage_status(status: Option<&str>) -> bool {
    let s = status.unwrap_or_default().trim();
    ["SUCCESS", "UNSTABLE", "FAILED", "FAILURE", "ABORTED"]
        .iter()
        .any(|k| s.eq_ignore_ascii_case(k))
}

fn is_active(stage: &PipelineStage) -> bool {
    let s = stage.status.as_deref().unwrap_or_default().trim();
    s.eq_ignore_ascii_case("IN_PROGRESS") || s.eq_ignore_ascii_case("PAUSED_PENDING_INPUT")
}

/// `[2/5] Build (IN_PROGRESS)`; the prefix only when the total is known.
pub fn format_stage_text(
    stages: Option<&[PipelineStage]>,
    building: bool,
    known_total_stages: Option<f64>,
) -> Option<String> {
    let stages = stages?;
    let (index, number) = if let Some(i) = stages.iter().position(is_active) {
        (i, i + 1)
    } else {
        let mut count = 0;
        let mut last = None;
        for (i, s) in stages.iter().enumerate() {
            if is_settled_stage_status(s.status.as_deref()) {
                count += 1;
                last = Some(i);
            }
        }
        (last?, count.min(stages.len()))
    };
    let stage = &stages[index];
    let name = stage.name.as_deref().filter(|n| !n.is_empty())?;
    let status = stage
        .status
        .as_deref()
        .filter(|s| !s.is_empty())
        .map_or_else(String::new, |s| format!(" ({s})"));
    let total = if building {
        known_total_stages.filter(|&k| k > 0.0 && k >= stages.len() as f64 && k >= number as f64)
    } else {
        Some(stages.len() as f64)
    };
    match total {
        Some(total) if total > 1.0 => {
            Some(format!("[{number}/{}] {name}{status}", js_float(total)))
        }
        _ => Some(format!("{name}{status}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(name: &str, status: &str) -> PipelineStage {
        PipelineStage {
            name: Some(name.to_string()),
            status: Some(status.to_string()),
            ..PipelineStage::default()
        }
    }

    #[test]
    fn stage_text_shows_progress_against_the_known_total() {
        let stages = [stage("Build", "SUCCESS"), stage("Test", "IN_PROGRESS")];
        assert_eq!(
            format_stage_text(Some(&stages), true, Some(4.0)).as_deref(),
            Some("[2/4] Test (IN_PROGRESS)")
        );
        assert_eq!(
            format_stage_text(Some(&stages), true, None).as_deref(),
            Some("Test (IN_PROGRESS)")
        );
        let done = [stage("Build", "SUCCESS"), stage("Deploy", "FAILED")];
        assert_eq!(
            format_stage_text(Some(&done), false, None).as_deref(),
            Some("[2/2] Deploy (FAILED)")
        );
    }

    #[test]
    fn durations_read_like_ts() {
        assert_eq!(format_duration(850), "850ms");
        assert_eq!(format_duration(62_000), "1m 2s");
        assert_eq!(format_duration(3_723_000), "1h 2m 3s");
    }
}
