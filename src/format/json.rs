//! `--json` document shapes shared by several commands. Field order matches
//! 1.x's output.

use serde::{Serialize, Serializer};

use crate::jenkins::changes::{ChangeFilter, resolve_branch};
use crate::jenkins::models::{
    BuildChangeSet, BuildFailure, BuildParameter, BuildStatus, NodeSummary, NodesSummary,
    PipelineStage, QueueItemSummary, ResolvedBranch, Revision, RunningBuild, TriggerBuildResult,
};
use crate::jenkins::urls::canonical_job_url;

/// A number as `JSON.stringify` writes it: `3`, not `3.0`.
pub fn js_number<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        serializer.serialize_i64(*value as i64)
    } else {
        serializer.serialize_f64(*value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonStage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonRunningBuild {
    pub job_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_job_name: Option<String>,
    pub number: i64,
    pub url: String,
}

pub fn json_running_build(build: &RunningBuild) -> JsonRunningBuild {
    JsonRunningBuild {
        job_name: build.job_name.clone(),
        full_job_name: build.full_job_name.clone(),
        number: build.build_number,
        url: build.build_url.clone(),
    }
}

/// What a write started: the `rerun` and `replay` target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonMutationTarget {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_number: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_url: Option<String>,
}

pub fn json_trigger_target(result: &TriggerBuildResult) -> JsonMutationTarget {
    JsonMutationTarget {
        queue_url: result.queue_url.clone(),
        queue_id: result
            .queue_id
            .or_else(|| result.queue_url.as_deref().and_then(queue_id_from_url)),
        build_url: result.build_url.clone(),
        build_number: result.build_number,
        job_url: result.job_url.as_deref().map(canonical_job_url),
    }
}

/// `.../queue/item/<id>/`, the id as a safe integer.
fn queue_id_from_url(url: &str) -> Option<i64> {
    let digits = url
        .strip_suffix('/')
        .unwrap_or(url)
        .rsplit_once("/queue/item/")?
        .1;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits
        .parse::<i64>()
        .ok()
        .filter(|id| *id <= 9_007_199_254_740_991)
}

/// One build, the same in `status`, `history` and `wait`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonBuild {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub result: Option<String>,
    pub building: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overhead_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_time_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// `branch`, else the branch the checkouts agree on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_branch: Option<ResolvedBranch>,
    /// `[]` means no git checkout; absent means the metadata was unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revisions: Option<Vec<Revision>>,
    /// History only, unless `--no-changes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_sets: Option<Vec<BuildChangeSet>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changes_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Vec<BuildParameter>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stages: Option<Vec<JsonStage>>,
    /// History only: the worst stage and the step that failed in it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<BuildFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triggered_by: Option<String>,
}

fn json_stages(stages: Option<&[PipelineStage]>) -> Option<Vec<JsonStage>> {
    let stages = stages.filter(|stages| !stages.is_empty())?;
    Some(
        stages
            .iter()
            .map(|stage| JsonStage {
                name: stage.name.clone(),
                status: stage.status.clone(),
                duration_ms: stage.duration_millis,
            })
            .collect(),
    )
}

pub fn json_build(build: &BuildStatus) -> JsonBuild {
    let stages = json_stages(build.stages.as_deref());
    // Time outside any stage: checkout, agent allocation, post steps.
    let overhead_ms = stages.as_ref().map(|stages| {
        let in_stages: i64 = stages
            .iter()
            .map(|stage| stage.duration_ms.unwrap_or(0))
            .sum();
        (build.duration_ms.unwrap_or(0) - in_stages).max(0)
    });
    JsonBuild {
        number: build.build_number,
        url: build.build_url.clone(),
        result: build.result.clone(),
        building: build.building,
        duration_ms: build.duration_ms,
        overhead_ms,
        timestamp_ms: build.timestamp_ms,
        estimated_duration_ms: build.estimated_duration_ms,
        queue_time_ms: build.queue_time_ms,
        branch: build.branch.clone(),
        resolved_branch: resolve_branch(build, &ChangeFilter::default()),
        revisions: build.revisions.clone(),
        change_sets: None,
        changes_truncated: None,
        parameters: build.parameters.clone(),
        stages,
        failure: build.failure.clone(),
        triggered_by: build.triggered_by.clone(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonQueueItem {
    pub id: i64,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_url: Option<String>,
    /// `stuck`, `blocked`, `buildable` or `waiting`, most urgent first.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_queue_since_ms: Option<i64>,
}

pub fn json_queue_item(item: &QueueItemSummary) -> JsonQueueItem {
    JsonQueueItem {
        id: item.id,
        url: item.queue_url.clone(),
        job_name: item.job_name.clone(),
        job_url: item.job_url.as_deref().map(canonical_job_url),
        state: queue_state(item),
        reason: item.reason.clone(),
        in_queue_since_ms: item.in_queue_since,
    }
}

pub fn queue_state(item: &QueueItemSummary) -> &'static str {
    if item.stuck == Some(true) {
        "stuck"
    } else if item.blocked == Some(true) {
        "blocked"
    } else if item.buildable == Some(true) {
        "buildable"
    } else {
        "waiting"
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JsonExecutors {
    #[serde(serialize_with = "js_number")]
    pub busy: f64,
    #[serde(serialize_with = "js_number")]
    pub total: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonNode {
    pub name: String,
    /// `online`, `offline` or `temporarily-offline`.
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offline_reason: Option<String>,
    pub labels: Vec<String>,
    pub executors: JsonExecutors,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonNodesSummary {
    pub total_nodes: usize,
    pub offline_nodes: usize,
    #[serde(serialize_with = "js_number")]
    pub busy_executors: f64,
    #[serde(serialize_with = "js_number")]
    pub total_executors: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JsonNodes {
    pub nodes: Vec<JsonNode>,
    pub summary: JsonNodesSummary,
}

pub fn node_status(node: &NodeSummary) -> &'static str {
    if node.temporarily_offline {
        "temporarily-offline"
    } else if node.offline {
        "offline"
    } else {
        "online"
    }
}

pub fn json_nodes(summary: &NodesSummary, nodes: &[NodeSummary]) -> JsonNodes {
    JsonNodes {
        nodes: nodes
            .iter()
            .map(|node| JsonNode {
                name: node.display_name.clone(),
                status: node_status(node),
                offline_reason: node.offline_cause_reason.clone(),
                labels: node.labels.clone(),
                executors: JsonExecutors {
                    busy: node.busy_executors,
                    total: node.total_executors,
                },
            })
            .collect(),
        summary: JsonNodesSummary {
            total_nodes: summary.total_nodes,
            offline_nodes: summary.offline_nodes,
            busy_executors: summary.busy_executors,
            total_executors: summary.total_executors,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_numbers_serialize_without_a_fraction() {
        let executors = JsonExecutors {
            busy: 1.0,
            total: 2.5,
        };
        assert_eq!(
            serde_json::to_string(&executors).unwrap(),
            r#"{"busy":1,"total":2.5}"#
        );
    }

    #[test]
    fn overhead_is_time_outside_stages() {
        let build = BuildStatus {
            duration_ms: Some(1_000),
            stages: Some(vec![PipelineStage {
                duration_millis: Some(700),
                ..PipelineStage::default()
            }]),
            ..BuildStatus::default()
        };
        let json = json_build(&build);
        assert_eq!(json.overhead_ms, Some(300));
    }
}
