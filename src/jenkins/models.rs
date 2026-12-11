//! Jenkins data in two layers:
//! - `Api*` structs are the wire format. A field of the wrong type counts as
//!   absent instead of failing the whole response; the `lenient`
//!   deserializers do that.
//! - The rest are the normalized models commands use. Field order and
//!   `camelCase` names match 1.x's, because several are written to `--json`
//!   output and the job cache as they are.

use indexmap::IndexMap;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

/// Absent, `null` or the wrong type all read as `None`.
pub fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// For fields where `null` differs from absent: absent is `None` (via
/// `#[serde(default)]`), `null` or a value of the wrong type is `Some(None)`.
pub fn lenient_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(Some(serde_json::from_value(value).ok()))
}

/// For the job cache's `lastBuild`: `null` is `Some(None)` (never built), and
/// a value of the wrong shape is `None` (unknown). A wrong shape must not read
/// as "never built".
pub fn nullable_or_unknown<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(Some(None));
    }
    Ok(serde_json::from_value(value).ok().map(Some))
}

/// A list whose entries of the wrong shape are dropped one by one.
pub fn lenient_list<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Array(items) => Ok(Some(
            items
                .into_iter()
                .filter_map(|item| serde_json::from_value(item).ok())
                .collect(),
        )),
        _ => Ok(None),
    }
}

/// Pipeline ids are numbers on some controllers and strings on others.
pub fn lenient_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(id_text(&value))
}

fn id_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

pub fn lenient_ids<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Array(items) => Ok(Some(items.iter().filter_map(id_text).collect())),
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Wire format
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiJob {
    #[serde(rename = "_class", default, deserialize_with = "lenient")]
    pub class: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub name: Option<String>,
    #[serde(rename = "fullName", default, deserialize_with = "lenient")]
    pub full_name: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub url: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub disabled: Option<bool>,
    #[serde(default, deserialize_with = "lenient_list")]
    pub jobs: Option<Vec<ApiJob>>,
    /// Absent means "activity unknown"; `null` means "never built".
    #[serde(rename = "lastBuild", default, deserialize_with = "lenient_nullable")]
    pub last_build: Option<Option<ApiBuild>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiJobsResponse {
    #[serde(default, deserialize_with = "lenient_list")]
    pub jobs: Option<Vec<ApiJob>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiBuildParameter {
    #[serde(rename = "_class", default, deserialize_with = "lenient")]
    pub class: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub name: Option<String>,
    /// Any JSON: password parameters report an object, booleans a bool.
    #[serde(default)]
    pub value: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiGitBranch {
    #[serde(default, deserialize_with = "lenient")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiGitRevision {
    #[serde(rename = "SHA1", default, deserialize_with = "lenient")]
    pub sha1: Option<String>,
    #[serde(default, deserialize_with = "lenient_list")]
    pub branch: Option<Vec<ApiGitBranch>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiBuildCause {
    #[serde(rename = "_class", default, deserialize_with = "lenient")]
    pub class: Option<String>,
    #[serde(rename = "shortDescription", default, deserialize_with = "lenient")]
    pub short_description: Option<String>,
    #[serde(rename = "userId", default, deserialize_with = "lenient")]
    pub user_id: Option<String>,
    #[serde(rename = "userName", default, deserialize_with = "lenient")]
    pub user_name: Option<String>,
    #[serde(rename = "upstreamProject", default, deserialize_with = "lenient")]
    pub upstream_project: Option<String>,
    #[serde(rename = "upstreamBuild", default, deserialize_with = "lenient")]
    pub upstream_build: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiBuildAction {
    #[serde(rename = "_class", default, deserialize_with = "lenient")]
    pub class: Option<String>,
    #[serde(default, deserialize_with = "lenient_list")]
    pub parameters: Option<Vec<ApiBuildParameter>>,
    #[serde(rename = "lastBuiltRevision", default, deserialize_with = "lenient")]
    pub last_built_revision: Option<ApiGitRevision>,
    /// Kept raw: entries that are not strings are skipped one by one.
    #[serde(rename = "remoteUrls", default, deserialize_with = "lenient")]
    pub remote_urls: Option<Vec<serde_json::Value>>,
    #[serde(default, deserialize_with = "lenient_list")]
    pub causes: Option<Vec<ApiBuildCause>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiBuild {
    #[serde(default, deserialize_with = "lenient")]
    pub number: Option<i64>,
    #[serde(default, deserialize_with = "lenient")]
    pub url: Option<String>,
    #[serde(default, deserialize_with = "lenient_nullable")]
    pub result: Option<Option<String>>,
    #[serde(default, deserialize_with = "lenient")]
    pub building: Option<bool>,
    #[serde(default, deserialize_with = "lenient")]
    pub timestamp: Option<i64>,
    #[serde(default, deserialize_with = "lenient")]
    pub duration: Option<i64>,
    #[serde(rename = "estimatedDuration", default, deserialize_with = "lenient")]
    pub estimated_duration: Option<i64>,
    #[serde(rename = "queueId", default, deserialize_with = "lenient")]
    pub queue_id: Option<i64>,
    #[serde(default, deserialize_with = "lenient_list")]
    pub actions: Option<Vec<ApiBuildAction>>,
    /// Requested only by `history --json`; malformed change data drops the
    /// commits, not the build.
    #[serde(rename = "changeSet", default, deserialize_with = "lenient")]
    pub change_set: Option<ApiChangeSet>,
    #[serde(rename = "changeSets", default, deserialize_with = "lenient")]
    pub change_sets: Option<Vec<ApiChangeSet>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiBuildNumber {
    #[serde(default, deserialize_with = "lenient")]
    pub number: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiBuildsResponse {
    #[serde(default, deserialize_with = "lenient_list")]
    pub builds: Option<Vec<ApiBuild>>,
    #[serde(rename = "lastBuild", default, deserialize_with = "lenient")]
    pub last_build: Option<ApiBuildNumber>,
    /// The oldest build the controller still keeps.
    #[serde(rename = "firstBuild", default, deserialize_with = "lenient")]
    pub first_build: Option<ApiBuildNumber>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiJobStatusResponse {
    #[serde(default, deserialize_with = "lenient")]
    pub disabled: Option<bool>,
    /// `null` for a job never built; absent when the URL names a folder.
    #[serde(rename = "lastBuild", default, deserialize_with = "lenient_nullable")]
    pub last_build: Option<Option<ApiBuild>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiArtifact {
    #[serde(rename = "fileName", default, deserialize_with = "lenient")]
    pub file_name: Option<String>,
    #[serde(rename = "relativePath", default, deserialize_with = "lenient")]
    pub relative_path: Option<String>,
    #[serde(rename = "displayPath", default, deserialize_with = "lenient")]
    pub display_path: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiArtifactsResponse {
    #[serde(default, deserialize_with = "lenient")]
    pub number: Option<i64>,
    #[serde(default, deserialize_with = "lenient_list")]
    pub artifacts: Option<Vec<ApiArtifact>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiQueueTask {
    #[serde(default, deserialize_with = "lenient")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiQueueItem {
    #[serde(default, deserialize_with = "lenient")]
    pub id: Option<i64>,
    #[serde(default, deserialize_with = "lenient")]
    pub url: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub why: Option<String>,
    #[serde(rename = "inQueueSince", default, deserialize_with = "lenient")]
    pub in_queue_since: Option<i64>,
    #[serde(default, deserialize_with = "lenient")]
    pub blocked: Option<bool>,
    #[serde(default, deserialize_with = "lenient")]
    pub buildable: Option<bool>,
    #[serde(default, deserialize_with = "lenient")]
    pub stuck: Option<bool>,
    #[serde(default, deserialize_with = "lenient")]
    pub cancelled: Option<bool>,
    #[serde(default, deserialize_with = "lenient")]
    pub task: Option<ApiQueueTask>,
    #[serde(default, deserialize_with = "lenient")]
    pub executable: Option<ApiBuildNumber>,
    #[serde(default, deserialize_with = "lenient_list")]
    pub actions: Option<Vec<ApiBuildAction>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiQueueItemsResponse {
    #[serde(default, deserialize_with = "lenient_list")]
    pub items: Option<Vec<ApiQueueItem>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiComputerExecutor {
    /// `null` on an idle executor.
    #[serde(rename = "currentExecutable", default, deserialize_with = "lenient")]
    pub current_executable: Option<ApiBuild>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiLabel {
    #[serde(default, deserialize_with = "lenient")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiComputer {
    #[serde(rename = "displayName", default, deserialize_with = "lenient")]
    pub display_name: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub offline: Option<bool>,
    #[serde(rename = "temporarilyOffline", default, deserialize_with = "lenient")]
    pub temporarily_offline: Option<bool>,
    #[serde(rename = "offlineCauseReason", default, deserialize_with = "lenient")]
    pub offline_cause_reason: Option<String>,
    #[serde(rename = "numExecutors", default, deserialize_with = "lenient")]
    pub num_executors: Option<f64>,
    #[serde(rename = "assignedLabels", default, deserialize_with = "lenient_list")]
    pub assigned_labels: Option<Vec<ApiLabel>>,
    #[serde(default, deserialize_with = "lenient_list")]
    pub executors: Option<Vec<ApiComputerExecutor>>,
    #[serde(rename = "oneOffExecutors", default, deserialize_with = "lenient_list")]
    pub one_off_executors: Option<Vec<ApiComputerExecutor>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiComputerResponse {
    #[serde(rename = "busyExecutors", default, deserialize_with = "lenient")]
    pub busy_executors: Option<f64>,
    #[serde(rename = "totalExecutors", default, deserialize_with = "lenient")]
    pub total_executors: Option<f64>,
    #[serde(default, deserialize_with = "lenient_list")]
    pub computer: Option<Vec<ApiComputer>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiChangeAuthor {
    #[serde(rename = "fullName", default, deserialize_with = "lenient")]
    pub full_name: Option<String>,
}

/// Change data is validated strictly (a malformed set fails with
/// `CHANGES_MALFORMED`), so only scalar fields are lenient.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiChangeItem {
    #[serde(rename = "commitId", default)]
    pub commit_id: Option<serde_json::Value>,
    #[serde(default)]
    pub id: Option<serde_json::Value>,
    #[serde(default)]
    pub revision: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "lenient")]
    pub author: Option<ApiChangeAuthor>,
    #[serde(default, deserialize_with = "lenient")]
    pub timestamp: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    pub msg: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub comment: Option<String>,
    #[serde(rename = "affectedPaths", default, deserialize_with = "lenient")]
    pub affected_paths: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiChangeSet {
    #[serde(default, deserialize_with = "lenient")]
    pub kind: Option<String>,
    pub items: Option<Vec<ApiChangeItem>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiBuildChangesResponse {
    #[serde(default, deserialize_with = "lenient")]
    pub number: Option<i64>,
    #[serde(default, deserialize_with = "lenient_list")]
    pub actions: Option<Vec<ApiBuildAction>>,
    #[serde(rename = "changeSet", default)]
    pub change_set: Option<ApiChangeSet>,
    #[serde(rename = "changeSets", default)]
    pub change_sets: Option<Vec<ApiChangeSet>>,
}

/// Test reports are validated strictly: any type mismatch is reported as a
/// malformed report.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiTestCase {
    #[serde(rename = "className")]
    pub class_name: Option<String>,
    pub name: Option<String>,
    pub status: Option<String>,
    pub duration: Option<f64>,
    #[serde(rename = "errorDetails")]
    pub error_details: Option<String>,
    #[serde(rename = "errorStackTrace")]
    pub error_stack_trace: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiTestSuite {
    pub name: Option<String>,
    pub cases: Option<Vec<ApiTestCase>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiChildTestResult {
    pub suites: Option<Vec<ApiTestSuite>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiChildTestReport {
    pub result: Option<ApiChildTestResult>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiTestReport {
    #[serde(rename = "failCount", default, deserialize_with = "lenient")]
    pub fail_count: Option<f64>,
    #[serde(rename = "passCount", default, deserialize_with = "lenient")]
    pub pass_count: Option<f64>,
    #[serde(rename = "skipCount", default, deserialize_with = "lenient")]
    pub skip_count: Option<f64>,
    #[serde(rename = "totalCount", default, deserialize_with = "lenient")]
    pub total_count: Option<f64>,
    /// Kept raw: a present duration of the wrong type is a malformed report.
    #[serde(default)]
    pub duration: Option<serde_json::Value>,
    pub suites: Option<Vec<ApiTestSuite>>,
    #[serde(rename = "childReports")]
    pub child_reports: Option<Vec<ApiChildTestReport>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiParameterDefault {
    #[serde(default)]
    pub value: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiParameterDefinition {
    #[serde(rename = "_class", default, deserialize_with = "lenient")]
    pub class: Option<String>,
    #[serde(rename = "type", default, deserialize_with = "lenient")]
    pub kind: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub description: Option<String>,
    #[serde(
        rename = "defaultParameterValue",
        default,
        deserialize_with = "lenient"
    )]
    pub default_parameter_value: Option<ApiParameterDefault>,
    #[serde(rename = "defaultValue", default)]
    pub default_value: Option<serde_json::Value>,
    #[serde(default)]
    pub choices: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiJobProperty {
    #[serde(
        rename = "parameterDefinitions",
        default,
        deserialize_with = "lenient_list"
    )]
    pub parameter_definitions: Option<Vec<ApiParameterDefinition>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiJobParametersResponse {
    #[serde(default, deserialize_with = "lenient_list")]
    pub property: Option<Vec<ApiJobProperty>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineLink {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub href: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineLinks {
    #[serde(
        rename = "self",
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub self_link: Option<PipelineLink>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub log: Option<PipelineLink>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub changesets: Option<PipelineLink>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ApiPipelineNodeError {
    #[serde(default, deserialize_with = "lenient")]
    pub message: Option<String>,
}

/// One node of `wfapi/describe` (a stage) or of a stage's `describe`
/// (its steps, in `stageFlowNodes`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ApiPipelineNode {
    #[serde(rename = "_links", default, deserialize_with = "lenient")]
    pub links: Option<PipelineLinks>,
    #[serde(default, deserialize_with = "lenient_id")]
    pub id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub name: Option<String>,
    #[serde(rename = "execNode", default, deserialize_with = "lenient")]
    pub exec_node: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub status: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub error: Option<ApiPipelineNodeError>,
    #[serde(rename = "startTimeMillis", default, deserialize_with = "lenient")]
    pub start_time_millis: Option<i64>,
    #[serde(rename = "durationMillis", default, deserialize_with = "lenient")]
    pub duration_millis: Option<i64>,
    #[serde(rename = "pauseDurationMillis", default, deserialize_with = "lenient")]
    pub pause_duration_millis: Option<i64>,
    #[serde(rename = "parentNodes", default, deserialize_with = "lenient_ids")]
    pub parent_nodes: Option<Vec<String>>,
    #[serde(rename = "stageFlowNodes", default, deserialize_with = "lenient_list")]
    pub stage_flow_nodes: Option<Vec<ApiPipelineNode>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiPipelineDescribe {
    #[serde(rename = "_links", default, deserialize_with = "lenient")]
    pub links: Option<PipelineLinks>,
    #[serde(default, deserialize_with = "lenient_id")]
    pub id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub status: Option<String>,
    #[serde(rename = "startTimeMillis", default, deserialize_with = "lenient")]
    pub start_time_millis: Option<i64>,
    #[serde(rename = "endTimeMillis", default, deserialize_with = "lenient")]
    pub end_time_millis: Option<i64>,
    #[serde(rename = "durationMillis", default, deserialize_with = "lenient")]
    pub duration_millis: Option<i64>,
    #[serde(rename = "queueDurationMillis", default, deserialize_with = "lenient")]
    pub queue_duration_millis: Option<i64>,
    #[serde(rename = "pauseDurationMillis", default, deserialize_with = "lenient")]
    pub pause_duration_millis: Option<i64>,
    #[serde(default, deserialize_with = "lenient_list")]
    pub stages: Option<Vec<ApiPipelineNode>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiPipelineNodeLog {
    #[serde(default, deserialize_with = "lenient")]
    pub text: Option<String>,
    #[serde(rename = "hasMore", default, deserialize_with = "lenient")]
    pub has_more: Option<bool>,
    #[serde(rename = "consoleUrl", default, deserialize_with = "lenient")]
    pub console_url: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiPendingInputParameter {
    #[serde(rename = "type", default, deserialize_with = "lenient")]
    pub kind: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiPendingInputAction {
    #[serde(default, deserialize_with = "lenient")]
    pub id: Option<String>,
    #[serde(rename = "proceedText", default, deserialize_with = "lenient")]
    pub proceed_text: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub message: Option<String>,
    /// `None` when absent or not a list: Jenkins gave no parameter metadata.
    /// Entries that are not objects become unnamed parameters.
    #[serde(default, deserialize_with = "lenient")]
    pub inputs: Option<Vec<serde_json::Value>>,
    #[serde(rename = "proceedUrl", default, deserialize_with = "lenient")]
    pub proceed_url: Option<String>,
    #[serde(rename = "abortUrl", default, deserialize_with = "lenient")]
    pub abort_url: Option<String>,
    #[serde(rename = "redirectApprovalUrl", default, deserialize_with = "lenient")]
    pub redirect_approval_url: Option<String>,
}

// ---------------------------------------------------------------------------
// Normalized models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildParameter {
    pub name: String,
    pub value: String,
    /// Jenkins does not report the value (a password parameter), so `value`
    /// is a placeholder, not what the build ran with.
    #[serde(skip)]
    pub hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Revision {
    /// Basename of `remote_url`; a convenience label that can collide.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// First remote URL Jenkins reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
    pub remote_urls: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub sha: String,
    /// History only: this repo's SHA in the next older build on the page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_sha: Option<String>,
    /// History only: whether the build's commit list covers
    /// `previous_sha..sha`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes_since_previous: Option<ChangesSincePrevious>,
}

/// How a build's commit list relates to the previous build's checkout of
/// the same repo. The git plugin lists commits since the last build of the
/// same branch, so after a branch switch its list (if any) has another base.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChangesSincePrevious {
    /// Same commit as the previous build.
    Unchanged,
    /// The build's change set for this repo is exactly what is new.
    Listed,
    /// The commit moved but Jenkins listed nothing for that range: compare
    /// `previous_sha..sha` on the git host.
    Unlisted,
}

/// The branch a build ran, and where the CLI read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedBranch {
    pub name: String,
    pub source: BranchSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum BranchSource {
    /// A build parameter, as `branch` reports it.
    Parameter,
    /// The git checkout recorded by the git plugin.
    Revision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ParameterType {
    String,
    Text,
    Boolean,
    Choice,
    Password,
    Unknown,
}

impl ParameterType {
    pub fn as_str(self) -> &'static str {
        match self {
            ParameterType::String => "string",
            ParameterType::Text => "text",
            ParameterType::Boolean => "boolean",
            ParameterType::Choice => "choice",
            ParameterType::Password => "password",
            ParameterType::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ParameterDefault {
    Text(String),
    Flag(bool),
}

impl ParameterDefault {
    pub fn text(&self) -> String {
        match self {
            ParameterDefault::Text(text) => text.clone(),
            ParameterDefault::Flag(flag) => flag.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobParameterDefinition {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: ParameterType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_value: Option<ParameterDefault>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<String>>,
    pub sensitive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jenkins_class: Option<String>,
}

/// A Pipeline stage as `wfapi/describe` reports it.
pub type PipelineStage = ApiPipelineNode;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildFailure {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A job's last build as bulk discovery reports it. Stored in the job cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobLastBuild {
    pub number: i64,
    pub url: String,
    #[serde(
        default,
        deserialize_with = "lenient_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub result: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub building: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_duration_ms: Option<i64>,
}

/// Job metadata. `disabled` and `last_build` are absent when the activity
/// state is unknown (a cache written before they were collected);
/// `last_build: Some(None)` means Jenkins reported the job was never built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JenkinsJob {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_name: Option<String>,
    pub url: String,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub disabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "nullable_or_unknown",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_build: Option<Option<JobLastBuild>>,
    /// Normalized git remote URLs seen in the job's builds (job cache only).
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub remotes: Option<Vec<String>>,
    /// Short branch name from the job's last build (job cache only).
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_built_branch: Option<String>,
    /// True when the job is a direct branch leaf of a multibranch project (job cache only).
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub multibranch: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningBuild {
    pub job_name: String,
    pub full_job_name: Option<String>,
    pub build_number: i64,
    pub build_url: String,
}

/// One build, the shape shared by build status, job status (its last build)
/// and history entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildStatus {
    pub build_number: Option<i64>,
    pub build_url: Option<String>,
    /// `None` while building or when Jenkins reported no result.
    pub result: Option<String>,
    pub building: bool,
    pub timestamp_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub estimated_duration_ms: Option<i64>,
    pub queue_time_ms: Option<i64>,
    pub parameters: Option<Vec<BuildParameter>>,
    pub branch: Option<String>,
    /// `Some(vec![])` means no git checkout; `None` means unknown.
    pub revisions: Option<Vec<Revision>>,
    pub stages: Option<Vec<PipelineStage>>,
    pub triggered_by: Option<String>,
    /// Job status only.
    pub disabled: Option<bool>,
    /// History only: where the build failed, when Pipeline data says.
    pub failure: Option<BuildFailure>,
    /// History only: the commits Jenkins listed, uncapped by the CLI;
    /// `None` when not requested.
    pub change_sets: Option<Vec<BuildChangeSet>>,
}

impl BuildStatus {
    /// Jenkins' result, or `UNKNOWN` when it reported none.
    pub fn result_or_unknown(&self) -> String {
        self.result
            .clone()
            .filter(|result| !result.is_empty())
            .unwrap_or_else(|| "UNKNOWN".to_string())
    }

    /// `RUNNING` while building, else [`Self::result_or_unknown`].
    pub fn result_label(&self) -> String {
        if self.building {
            "RUNNING".to_string()
        } else {
            self.result_or_unknown()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactEntry {
    pub file_name: String,
    pub relative_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildArtifacts {
    pub build_number: Option<i64>,
    pub build_url: String,
    pub artifacts: Vec<ArtifactEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestFailure {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suite: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack_trace: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildTestReport {
    pub build_number: Option<i64>,
    pub build_url: String,
    pub build_result: Option<String>,
    pub total: u64,
    pub passed: u64,
    pub failed: u64,
    pub skipped: u64,
    pub duration_ms: Option<i64>,
    pub report_url: String,
    pub failures: Option<Vec<TestFailure>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BuildCauseType {
    User,
    Upstream,
    Timer,
    Scm,
    Remote,
    Replay,
    Rebuild,
    Cli,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildCause {
    #[serde(rename = "type")]
    pub kind: BuildCauseType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_job: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_build: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<i64>,
    /// Full commit message; multiline text is preserved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths_truncated: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildChangeSet {
    pub source_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    /// `revision` was matched by its head commit in Jenkins' list, so the
    /// list reaches it; a set matched by elimination may stop short.
    #[serde(skip)]
    pub head_listed: bool,
    pub changes: Vec<BuildChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildChangesReport {
    pub build_number: Option<i64>,
    pub build_url: String,
    pub causes: Vec<BuildCause>,
    /// As Jenkins returned them: at most limit + 1 commits per set.
    pub change_sets: Vec<BuildChangeSet>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildHistoryPage {
    pub builds: Vec<BuildStatus>,
    /// The oldest build the controller keeps; older ones were discarded.
    pub oldest_retained_build: Option<i64>,
    pub offset: u64,
    pub limit: u64,
    pub has_next: bool,
    pub has_previous: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueItemSummary {
    pub id: i64,
    pub queue_url: String,
    pub job_name: Option<String>,
    pub job_url: Option<String>,
    pub reason: Option<String>,
    pub in_queue_since: Option<i64>,
    pub blocked: Option<bool>,
    pub buildable: Option<bool>,
    pub stuck: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueBuildReference {
    pub build_url: Option<String>,
    pub build_number: Option<i64>,
    /// Jenkins keeps a cancelled item, without an executable, for a while.
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodeSummary {
    pub display_name: String,
    pub offline: bool,
    pub temporarily_offline: bool,
    pub offline_cause_reason: Option<String>,
    pub num_executors: f64,
    pub busy_executors: f64,
    pub total_executors: f64,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodesSummary {
    pub nodes: Vec<NodeSummary>,
    pub total_nodes: usize,
    pub offline_nodes: usize,
    pub busy_executors: f64,
    pub total_executors: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastBuildSummary {
    pub build_url: String,
    pub build_number: i64,
    pub building: bool,
    pub result: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildPermalink {
    LastCompletedBuild,
    LastFailedBuild,
    LastStableBuild,
    LastSuccessfulBuild,
}

impl BuildPermalink {
    pub fn as_str(self) -> &'static str {
        match self {
            BuildPermalink::LastCompletedBuild => "lastCompletedBuild",
            BuildPermalink::LastFailedBuild => "lastFailedBuild",
            BuildPermalink::LastStableBuild => "lastStableBuild",
            BuildPermalink::LastSuccessfulBuild => "lastSuccessfulBuild",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildReference {
    pub build_url: String,
    pub build_number: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleChunk {
    pub text: String,
    pub next_start: u64,
    pub has_more: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TriggerBuildResult {
    pub queue_url: Option<String>,
    pub queue_id: Option<i64>,
    pub job_url: Option<String>,
    pub build_url: Option<String>,
    pub build_number: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PipelineInfo {
    pub links: Option<PipelineLinks>,
    pub id: Option<String>,
    pub name: Option<String>,
    pub status: Option<String>,
    pub start_time_millis: Option<i64>,
    pub end_time_millis: Option<i64>,
    pub duration_millis: Option<i64>,
    pub queue_duration_millis: Option<i64>,
    pub pause_duration_millis: Option<i64>,
    /// `None` when Jenkins reported no stages.
    pub stages: Option<Vec<PipelineStage>>,
    pub failure: Option<BuildFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingInputParameter {
    pub name: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A Pipeline `input` step waiting for a decision. URLs are absolute,
/// validated to sit under the owning build, and absent when Jenkins gave no
/// usable link for that operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInputAction {
    pub id: String,
    pub message: String,
    pub proceed_text: Option<String>,
    /// `None` when Jenkins omitted parameter metadata, so approval cannot be
    /// proven parameterless.
    pub parameters: Option<Vec<PendingInputParameter>>,
    pub proceed_url: Option<String>,
    pub abort_url: Option<String>,
    pub approval_url: Option<String>,
}

/// The scripts a Pipeline build ran, as its Replay page shows them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayScripts {
    pub main_script: String,
    /// Scripts loaded with `load`, keyed by their Replay form field
    /// (`Script1`), in page order.
    pub loaded_scripts: IndexMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrong_types_read_as_absent() {
        let job: ApiJob = serde_json::from_str(
            r#"{"name":"a","url":5,"disabled":"no","jobs":[{"name":"b"},3],"lastBuild":null}"#,
        )
        .unwrap();
        assert_eq!(job.name.as_deref(), Some("a"));
        assert_eq!(job.url, None);
        assert_eq!(job.disabled, None);
        assert_eq!(job.jobs.map(|jobs| jobs.len()), Some(1));
        assert!(matches!(job.last_build, Some(None)));
        let absent: ApiJob = serde_json::from_str(r#"{"name":"a"}"#).unwrap();
        assert!(absent.last_build.is_none());
    }

    #[test]
    fn cached_jobs_keep_null_and_absent_apart() {
        let never: JenkinsJob =
            serde_json::from_str(r#"{"name":"a","url":"u","lastBuild":null}"#).unwrap();
        assert_eq!(never.last_build, Some(None));
        assert_eq!(
            serde_json::to_string(&never).unwrap(),
            r#"{"name":"a","url":"u","lastBuild":null}"#
        );
        let unknown: JenkinsJob = serde_json::from_str(r#"{"name":"a","url":"u"}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&unknown).unwrap(),
            r#"{"name":"a","url":"u"}"#
        );
    }

    #[test]
    fn pipeline_ids_accept_numbers() {
        let node: ApiPipelineNode =
            serde_json::from_str(r#"{"id":12,"parentNodes":["3",4,null]}"#).unwrap();
        assert_eq!(node.id.as_deref(), Some("12"));
        assert_eq!(
            node.parent_nodes,
            Some(vec!["3".to_string(), "4".to_string()])
        );
    }
}
