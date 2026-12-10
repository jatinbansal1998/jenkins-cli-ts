//! A build's status as text. Ported from `src/status-format.ts`.

use chrono::Utc;

use super::{bold, format_duration, format_local_time, js_float};
use crate::jenkins::models::{BuildParameter, BuildStatus, PipelineStage};

/// `Last build for <job>: #<n> <RESULT>`; `Build for ...` for an exact build.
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

/// One line for a watch: `#12 RUNNING | [2/5] Build (IN_PROGRESS) | Elapsed: 1m`.
pub fn format_compact_status(
    build_number: Option<i64>,
    result: &str,
    status: &BuildStatus,
    known_total_stages: Option<f64>,
) -> String {
    let mut parts = Vec::new();
    if let Some(number) = build_number {
        parts.push(format!("#{number}"));
    }
    parts.push(result.to_string());
    if let Some(stage) = format_stage_text(
        status.stages.as_deref(),
        status.building,
        known_total_stages,
    ) {
        parts.push(stage);
    }
    let duration = resolve_duration_ms(status);
    if duration > 0 {
        let label = if status.building {
            "Elapsed"
        } else {
            "Duration"
        };
        let mut value = format_duration(duration);
        if status.building
            && let Some(estimate) = status
                .estimated_duration_ms
                .filter(|estimate| *estimate > 0)
        {
            value.push_str(&format!(" (est {})", format_duration(estimate)));
        }
        parts.push(format!("{label}: {value}"));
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
    let mut timing: Vec<String> = Vec::new();
    if let Some(timestamp) = status.timestamp_ms {
        timing.push(label_value("Started:", &format_local_time(timestamp)));
    }
    if let Some(by) = status.triggered_by.as_deref().filter(|by| !by.is_empty()) {
        timing.push(label_value("By:", by));
    }
    if let Some(queue) = status.queue_time_ms.filter(|queue| *queue > 0) {
        timing.push(label_value("Queue:", &format_duration(queue)));
    }
    if let Some(duration) = duration_text(status) {
        timing.push(duration);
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

/// `Elapsed: 1m 2s (est 5m 0s)` while building, `Duration: ...` after.
fn duration_text(status: &BuildStatus) -> Option<String> {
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
        && let Some(estimate) = status
            .estimated_duration_ms
            .filter(|estimate| *estimate > 0)
    {
        value.push_str(&format!(" (est {})", format_duration(estimate)));
    }
    Some(label_value(label, &value))
}

/// Elapsed time while building, else the recorded duration.
pub fn resolve_duration_ms(status: &BuildStatus) -> i64 {
    if status.building
        && let Some(timestamp) = status.timestamp_ms.filter(|timestamp| *timestamp > 0)
    {
        return (Utc::now().timestamp_millis() - timestamp).max(0);
    }
    status.duration_ms.unwrap_or(0)
}

/// Parameters four to a line, values on one line each.
fn format_params(params: Option<&[BuildParameter]>) -> Vec<String> {
    let Some(params) = params.filter(|params| !params.is_empty()) else {
        return vec![];
    };
    let entries: Vec<String> = params
        .iter()
        .map(|param| {
            let value = param.value.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("{}={value}", param.name)
        })
        .filter(|entry| !entry.is_empty())
        .collect();
    let prefix_label = "Params:";
    let indent = " ".repeat(prefix_label.len() + 1);
    entries
        .chunks(4)
        .enumerate()
        .map(|(index, chunk)| {
            let label = if index == 0 {
                format!("{} ", bold(prefix_label))
            } else {
                indent.clone()
            };
            format!("{label}{}", chunk.join(", "))
        })
        .collect()
}

fn normalized_status(stage: &PipelineStage) -> String {
    stage
        .status
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_uppercase()
}

fn is_active(stage: &PipelineStage) -> bool {
    matches!(
        normalized_status(stage).as_str(),
        "IN_PROGRESS" | "PAUSED_PENDING_INPUT"
    )
}

fn is_completed(stage: &PipelineStage) -> bool {
    matches!(
        normalized_status(stage).as_str(),
        "SUCCESS" | "UNSTABLE" | "FAILED" | "FAILURE" | "ABORTED"
    )
}

struct StageDisplay {
    index: usize,
    number: usize,
    total: usize,
}

/// The running stage, else the last one that ran.
fn resolve_stage_display(stages: &[PipelineStage]) -> Option<StageDisplay> {
    if let Some(index) = stages.iter().position(is_active) {
        return Some(StageDisplay {
            index,
            number: index + 1,
            total: stages.len(),
        });
    }
    let executed: Vec<usize> = (0..stages.len())
        .filter(|index| is_active(&stages[*index]) || is_completed(&stages[*index]))
        .collect();
    let completed = executed
        .iter()
        .filter(|index| is_completed(&stages[**index]))
        .count();
    let last = executed
        .iter()
        .rev()
        .find(|index| {
            let stage = &stages[**index];
            stage.name.as_deref().is_some_and(|name| !name.is_empty())
                || stage
                    .status
                    .as_deref()
                    .is_some_and(|status| !status.is_empty())
        })
        .or(executed.last())?;
    Some(StageDisplay {
        index: *last,
        number: if completed > 0 {
            completed.min(stages.len())
        } else {
            1
        },
        total: stages.len(),
    })
}

/// A remembered total is only trusted when it covers what this build shows.
fn resolve_known_total(known: Option<f64>, observed: usize, stage_number: usize) -> Option<f64> {
    let known = known.filter(|known| *known > 0.0)?;
    if known < observed as f64 || known < stage_number as f64 {
        return None;
    }
    Some(known)
}

/// `[2/5] Build (IN_PROGRESS)`; the prefix only when the total is known.
pub fn format_stage_text(
    stages: Option<&[PipelineStage]>,
    building: bool,
    known_total_stages: Option<f64>,
) -> Option<String> {
    let stages = stages?;
    let display = resolve_stage_display(stages)?;
    let stage = &stages[display.index];
    let name = stage.name.as_deref().filter(|name| !name.is_empty())?;
    let status = match stage.status.as_deref().filter(|status| !status.is_empty()) {
        Some(status) => format!(" ({status})"),
        None => String::new(),
    };
    let total = if building {
        resolve_known_total(known_total_stages, stages.len(), display.number)
    } else {
        Some(display.total as f64)
    };
    match total {
        Some(total) if total > 1.0 => Some(format!(
            "[{}/{}] {name}{status}",
            display.number,
            js_float(total)
        )),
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
