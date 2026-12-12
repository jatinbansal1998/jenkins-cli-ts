//! `--json` document shapes shared by several commands. Field order matches
//! 1.x's output.

use serde::{Serialize, Serializer};

use crate::jenkins::changes::{ChangeFilter, resolve_branch};
#[cfg(test)]
use crate::jenkins::models::PipelineStage;
use crate::jenkins::models::{
    BuildChangeSet, BuildFailure, BuildParameter, BuildStatus, NodeSummary, NodesSummary,
    QueueItemSummary, ResolvedBranch, Revision, RunningBuild, TriggerBuildResult,
};
use crate::jenkins::urls::canonical_job_url;

pub fn js_number<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        serializer.serialize_i64(*value as i64)
    } else {
        serializer.serialize_f64(*value)
    }
}

/// Emits a `#[derive(Serialize)]` `camelCase` struct where `@opt` fields skip `None`
/// and `@js` fields serialize via `js_number`.
macro_rules! json_struct {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident $(<$lt:lifetime>)? {
            $($body:tt)*
        }
    ) => {
        json_struct!(@fields [$(#[$meta])* $vis struct $name $(<$lt>)?] [] $($body)*);
    };
    (@fields [$($hdr:tt)*] [$($acc:tt)*]) => {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        $($hdr)* { $($acc)* }
    };
    (@fields $hdr:tt [$($acc:tt)*] $(#[$m:meta])* $v:vis $f:ident : @opt $ty:ty, $($rest:tt)*) => {
        json_struct!(@fields $hdr [
            $($acc)* $(#[$m])* #[serde(skip_serializing_if = "Option::is_none")] $v $f: Option<$ty>,
        ] $($rest)*);
    };
    (@fields $hdr:tt [$($acc:tt)*] $(#[$m:meta])* $v:vis $f:ident : @js $ty:ty, $($rest:tt)*) => {
        json_struct!(@fields $hdr [
            $($acc)* $(#[$m])* #[serde(serialize_with = "js_number")] $v $f: $ty,
        ] $($rest)*);
    };
    (@fields $hdr:tt [$($acc:tt)*] $(#[$m:meta])* $v:vis $f:ident : $ty:ty, $($rest:tt)*) => {
        json_struct!(@fields $hdr [$($acc)* $(#[$m])* $v $f: $ty,] $($rest)*);
    };
}

json_struct! {
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct JsonStage {
        pub name: @opt String,
        pub status: @opt String,
        pub duration_ms: @opt i64,
    }
}

json_struct! {
    pub struct JsonRunningBuild<'a> {
        pub job_name: &'a str,
        pub full_job_name: @opt &'a str,
        pub number: i64,
        pub url: &'a str,
    }
}

pub fn json_running_build(build: &RunningBuild) -> JsonRunningBuild<'_> {
    JsonRunningBuild {
        job_name: &build.job_name,
        full_job_name: build.full_job_name.as_deref(),
        number: build.build_number,
        url: &build.build_url,
    }
}

json_struct! {
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct JsonMutationTarget {
        pub queue_url: @opt String,
        pub queue_id: @opt i64,
        pub build_url: @opt String,
        pub build_number: @opt i64,
        pub job_url: @opt String,
    }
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

fn queue_id_from_url(url: &str) -> Option<i64> {
    let digits = url.trim_end_matches('/').rsplit_once("/queue/item/")?.1;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse::<i64>().ok())
        .flatten()
        .filter(|&id| id <= 9_007_199_254_740_991)
}

json_struct! {
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct JsonBuild {
        pub number: @opt i64,
        pub url: @opt String,
        pub result: Option<String>,
        pub building: bool,
        pub duration_ms: @opt i64,
        pub overhead_ms: @opt i64,
        pub timestamp_ms: @opt i64,
        pub estimated_duration_ms: @opt i64,
        pub queue_time_ms: @opt i64,
        pub branch: @opt String,
        pub resolved_branch: @opt ResolvedBranch,
        pub revisions: @opt Vec<Revision>,
        pub change_sets: @opt Vec<BuildChangeSet>,
        pub changes_truncated: @opt bool,
        pub parameters: @opt Vec<BuildParameter>,
        pub stages: @opt Vec<JsonStage>,
        pub failure: @opt BuildFailure,
        pub triggered_by: @opt String,
    }
}

pub fn json_build(build: &BuildStatus) -> JsonBuild {
    let stages = build.stages.as_deref().filter(|s| !s.is_empty()).map(|s| {
        s.iter()
            .map(|st| JsonStage {
                name: st.name.clone(),
                status: st.status.clone(),
                duration_ms: st.duration_millis,
            })
            .collect::<Vec<_>>()
    });
    let overhead_ms = stages.as_ref().map(|s| {
        let in_stages: i64 = s.iter().map(|st| st.duration_ms.unwrap_or(0)).sum();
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

json_struct! {
    pub struct JsonQueueItem<'a> {
        pub id: i64,
        pub url: &'a str,
        pub job_name: @opt &'a str,
        pub job_url: @opt String,
        pub state: &'static str,
        pub reason: @opt &'a str,
        pub in_queue_since_ms: @opt i64,
    }
}

pub fn json_queue_item(item: &QueueItemSummary) -> JsonQueueItem<'_> {
    JsonQueueItem {
        id: item.id,
        url: &item.queue_url,
        job_name: item.job_name.as_deref(),
        job_url: item.job_url.as_deref().map(canonical_job_url),
        state: queue_state(item),
        reason: item.reason.as_deref(),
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

json_struct! {
    pub struct JsonExecutors {
        pub busy: @js f64,
        pub total: @js f64,
    }
}

json_struct! {
    pub struct JsonNode<'a> {
        pub name: &'a str,
        pub status: &'static str,
        pub offline_reason: @opt &'a str,
        pub labels: &'a [String],
        pub executors: JsonExecutors,
    }
}

json_struct! {
    pub struct JsonNodesSummary {
        pub total_nodes: usize,
        pub offline_nodes: usize,
        pub busy_executors: @js f64,
        pub total_executors: @js f64,
    }
}

json_struct! {
    pub struct JsonNodes<'a> {
        pub nodes: Vec<JsonNode<'a>>,
        pub summary: JsonNodesSummary,
    }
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

pub fn json_nodes<'a>(summary: &NodesSummary, nodes: &'a [NodeSummary]) -> JsonNodes<'a> {
    JsonNodes {
        nodes: nodes
            .iter()
            .map(|n| JsonNode {
                name: &n.display_name,
                status: node_status(n),
                offline_reason: n.offline_cause_reason.as_deref(),
                labels: &n.labels,
                executors: JsonExecutors {
                    busy: n.busy_executors,
                    total: n.total_executors,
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
