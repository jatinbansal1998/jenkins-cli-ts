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

pub fn lenient<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    d: D,
) -> Result<Option<T>, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).ok())
}

/// Absent is `None` (via `#[serde(default)]`), `null` or wrong type is `Some(None)`.
pub fn lenient_nullable<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Ok(Some(lenient(d)?))
}

/// `null` -> `Some(None)` (never built); wrong shape -> `None` (unknown).
pub fn nullable_or_unknown<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(if v.is_null() {
        Some(None)
    } else {
        serde_json::from_value(v).ok().map(Some)
    })
}

/// List whose invalid elements are dropped one by one.
pub fn lenient_list<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    d: D,
) -> Result<Option<Vec<T>>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Array(items) => Some(
            items
                .into_iter()
                .filter_map(|v| serde_json::from_value(v).ok())
                .collect(),
        ),
        _ => None,
    })
}

fn id_text(v: serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub fn lenient_id<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(id_text(serde_json::Value::deserialize(d)?))
}

pub fn lenient_ids<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Array(items) => Some(items.into_iter().filter_map(id_text).collect()),
        _ => None,
    })
}

/// Wire-format `Deserialize` struct with `camelCase` and `lenient` fields by default.
/// Modifiers: `@list`, `@nullable`, `@id`, `@ids`, `@raw`, `@strict`, `@skip`, `@rename("...")`.
macro_rules! api_struct {
    ($(#[$meta:meta])* $vis:vis struct $name:ident { $($body:tt)* }) => {
        api_struct!(@f [$(#[$meta])* $vis struct $name] [] $($body)*);
    };
    (@f [$($hdr:tt)*] [$($acc:tt)*]) => {
        #[derive(Debug, Clone, Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        $($hdr)* { $($acc)* }
    };
    (@f $h:tt [$($a:tt)*] @rename($r:literal) $f:ident : $ty:ty, $($rest:tt)*) => {
        api_struct!(@f $h [$($a)* #[serde(rename = $r, deserialize_with = "lenient")] pub $f: Option<$ty>,] $($rest)*);
    };
    (@f $h:tt [$($a:tt)*] @list $f:ident : $ty:ty, $($rest:tt)*) => {
        api_struct!(@f $h [$($a)* #[serde(deserialize_with = "lenient_list")] pub $f: Option<Vec<$ty>>,] $($rest)*);
    };
    (@f $h:tt [$($a:tt)*] @nullable $f:ident : $ty:ty, $($rest:tt)*) => {
        api_struct!(@f $h [$($a)* #[serde(deserialize_with = "lenient_nullable")] pub $f: Option<Option<$ty>>,] $($rest)*);
    };
    (@f $h:tt [$($a:tt)*] @id $f:ident, $($rest:tt)*) => {
        api_struct!(@f $h [$($a)* #[serde(deserialize_with = "lenient_id")] pub $f: Option<String>,] $($rest)*);
    };
    (@f $h:tt [$($a:tt)*] @ids $f:ident, $($rest:tt)*) => {
        api_struct!(@f $h [$($a)* #[serde(deserialize_with = "lenient_ids")] pub $f: Option<Vec<String>>,] $($rest)*);
    };
    (@f $h:tt [$($a:tt)*] @raw $f:ident : $ty:ty, $($rest:tt)*) => {
        api_struct!(@f $h [$($a)* pub $f: Option<$ty>,] $($rest)*);
    };
    (@f $h:tt [$($a:tt)*] @skip $f:ident : $ty:ty, $($rest:tt)*) => {
        api_struct!(@f $h [$($a)* #[serde(skip)] pub $f: $ty,] $($rest)*);
    };
    (@f $h:tt [$($a:tt)*] $f:ident : $ty:ty, $($rest:tt)*) => {
        api_struct!(@f $h [$($a)* #[serde(deserialize_with = "lenient")] pub $f: Option<$ty>,] $($rest)*);
    };
}

/// Serialized `camelCase` model struct where `@opt` skips `None` and `@rename("...")` renames.
macro_rules! model_struct {
    ($(#[$meta:meta])* $vis:vis struct $name:ident { $($body:tt)* }) => {
        model_struct!(@f [$(#[$meta])* $vis struct $name] [] $($body)*);
    };
    (@f [$($hdr:tt)*] [$($acc:tt)*]) => {
        #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
        #[serde(rename_all = "camelCase")]
        $($hdr)* { $($acc)* }
    };
    (@f $h:tt [$($a:tt)*] @opt $f:ident : $ty:ty, $($rest:tt)*) => {
        model_struct!(@f $h [$($a)* #[serde(skip_serializing_if = "Option::is_none")] pub $f: Option<$ty>,] $($rest)*);
    };
    (@f $h:tt [$($a:tt)*] @opt_default $f:ident : $ty:ty, $($rest:tt)*) => {
        model_struct!(@f $h [$($a)* #[serde(default, skip_serializing_if = "Option::is_none")] pub $f: Option<$ty>,] $($rest)*);
    };
    (@f $h:tt [$($a:tt)*] @rename($r:literal) $f:ident : $ty:ty, $($rest:tt)*) => {
        model_struct!(@f $h [$($a)* #[serde(rename = $r)] pub $f: $ty,] $($rest)*);
    };
    (@f $h:tt [$($a:tt)*] @skip $f:ident : $ty:ty, $($rest:tt)*) => {
        model_struct!(@f $h [$($a)* #[serde(skip)] pub $f: $ty,] $($rest)*);
    };
    (@f $h:tt [$($a:tt)*] $f:ident : $ty:ty, $($rest:tt)*) => {
        model_struct!(@f $h [$($a)* pub $f: $ty,] $($rest)*);
    };
}

// ---------------------------------------------------------------------------
// Wire format
// ---------------------------------------------------------------------------

api_struct! {
    pub(crate) struct ApiJob {
        @rename("_class") class: String,
        name: String,
        full_name: String,
        url: String,
        disabled: bool,
        buildable: bool,
        @nullable description: String,
        @list jobs: ApiJob,
        @nullable last_build: ApiBuild,
    }
}

api_struct! {
    pub(crate) struct ApiBuildParameter {
        @rename("_class") class: String,
        name: String,
        @raw value: serde_json::Value,
    }
}

api_struct! {
    pub(crate) struct ApiName {
        name: String,
    }
}

api_struct! {
    pub(crate) struct ApiGitRevision {
        @rename("SHA1") sha1: String,
        @list branch: ApiName,
    }
}

api_struct! {
    pub(crate) struct ApiBuildCause {
        @rename("_class") class: String,
        short_description: String,
        user_id: String,
        user_name: String,
        upstream_project: String,
        upstream_build: i64,
    }
}

api_struct! {
    pub(crate) struct ApiBuildAction {
        @rename("_class") class: String,
        @list parameters: ApiBuildParameter,
        last_built_revision: ApiGitRevision,
        @list remote_urls: String,
        @list causes: ApiBuildCause,
    }
}

api_struct! {
    pub(crate) struct ApiBuild {
        number: i64,
        url: String,
        @nullable result: String,
        building: bool,
        timestamp: i64,
        duration: i64,
        estimated_duration: i64,
        queue_id: i64,
        @list actions: ApiBuildAction,
        @list artifacts: ApiArtifact,
        change_set: ApiChangeSet,
        change_sets: Vec<ApiChangeSet>,
    }
}

api_struct! {
    pub(crate) struct ApiBuildNumber {
        number: i64,
    }
}

api_struct! {
    pub(crate) struct ApiBuildsResponse {
        @list builds: ApiBuild,
        last_build: ApiBuildNumber,
        first_build: ApiBuildNumber,
    }
}

api_struct! {
    pub(crate) struct ApiArtifact {
        file_name: String,
        relative_path: String,
        display_path: String,
    }
}

api_struct! {
    pub(crate) struct ApiQueueItem {
        id: i64,
        url: String,
        why: String,
        in_queue_since: i64,
        blocked: bool,
        buildable: bool,
        stuck: bool,
        cancelled: bool,
        task: ApiJob,
        executable: ApiBuildNumber,
        @list actions: ApiBuildAction,
    }
}

api_struct! {
    pub(crate) struct ApiQueueItemsResponse {
        @list items: ApiQueueItem,
    }
}

api_struct! {
    pub(crate) struct ApiComputerExecutor {
        current_executable: ApiBuild,
    }
}

api_struct! {
    pub(crate) struct ApiComputer {
        display_name: String,
        offline: bool,
        temporarily_offline: bool,
        offline_cause_reason: String,
        num_executors: f64,
        @list assigned_labels: ApiName,
        @list executors: ApiComputerExecutor,
        @list one_off_executors: ApiComputerExecutor,
    }
}

api_struct! {
    pub(crate) struct ApiComputerResponse {
        busy_executors: f64,
        total_executors: f64,
        @list computer: ApiComputer,
    }
}

api_struct! {
    pub(crate) struct ApiChangeAuthor {
        full_name: String,
    }
}

api_struct! {
    pub(crate) struct ApiChangeItem {
        @raw commit_id: serde_json::Value,
        @raw id: serde_json::Value,
        @raw revision: serde_json::Value,
        author: ApiChangeAuthor,
        timestamp: f64,
        msg: String,
        comment: String,
        @list affected_paths: String,
    }
}

api_struct! {
    pub(crate) struct ApiChangeSet {
        kind: String,
        @raw items: Vec<ApiChangeItem>,
    }
}

api_struct! {
    pub(crate) struct ApiBuildChangesResponse {
        number: i64,
        @list actions: ApiBuildAction,
        @raw change_set: ApiChangeSet,
        @raw change_sets: Vec<ApiChangeSet>,
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApiTestCase {
    pub class_name: Option<String>,
    pub name: Option<String>,
    pub status: Option<String>,
    pub duration: Option<f64>,
    pub error_details: Option<String>,
    pub error_stack_trace: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ApiTestSuite {
    pub name: Option<String>,
    pub cases: Option<Vec<ApiTestCase>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ApiChildTestResult {
    pub suites: Option<Vec<ApiTestSuite>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ApiChildTestReport {
    pub result: Option<ApiChildTestResult>,
}

api_struct! {
    pub(crate) struct ApiTestReport {
        fail_count: f64,
        pass_count: f64,
        skip_count: f64,
        total_count: f64,
        @raw duration: serde_json::Value,
        @raw suites: Vec<ApiTestSuite>,
        @raw child_reports: Vec<ApiChildTestReport>,
    }
}

api_struct! {
    pub(crate) struct ApiParameterDefault {
        @raw value: serde_json::Value,
    }
}

api_struct! {
    pub(crate) struct ApiParameterDefinition {
        @rename("_class") class: String,
        @rename("type") kind: String,
        name: String,
        description: String,
        default_parameter_value: ApiParameterDefault,
        @raw default_value: serde_json::Value,
        @raw choices: serde_json::Value,
    }
}

api_struct! {
    pub(crate) struct ApiJobProperty {
        @list parameter_definitions: ApiParameterDefinition,
    }
}

api_struct! {
    pub(crate) struct ApiJobParametersResponse {
        @list property: ApiJobProperty,
    }
}

api_struct! {
    #[derive(PartialEq, Eq)]
    pub struct PipelineLink {
        href: String,
    }
}

api_struct! {
    #[derive(PartialEq, Eq)]
    pub struct PipelineLinks {
        @rename("self") self_link: PipelineLink,
        log: PipelineLink,
    }
}

api_struct! {
    #[derive(PartialEq, Eq)]
    pub struct ApiPipelineNodeError {
        message: String,
    }
}

api_struct! {
    #[derive(PartialEq, Eq)]
    pub struct ApiPipelineNode {
        @rename("_links") links: PipelineLinks,
        @id id,
        name: String,
        status: String,
        error: ApiPipelineNodeError,
        start_time_millis: i64,
        duration_millis: i64,
        @ids parent_nodes,
        @list stage_flow_nodes: ApiPipelineNode,
    }
}

api_struct! {
    #[derive(PartialEq, Eq)]
    pub struct PipelineInfo {
        queue_duration_millis: i64,
        @list stages: ApiPipelineNode,
        @skip failure: Option<BuildFailure>,
    }
}

api_struct! {
    pub struct ApiPipelineNodeLog {
        text: String,
        has_more: bool,
        console_url: String,
    }
}

api_struct! {
    pub(crate) struct ApiPendingInputParameter {
        @rename("type") kind: String,
        name: String,
        description: String,
    }
}

api_struct! {
    pub(crate) struct ApiPendingInputAction {
        id: String,
        proceed_text: String,
        message: String,
        inputs: Vec<serde_json::Value>,
        proceed_url: String,
        abort_url: String,
        redirect_approval_url: String,
    }
}

// ---------------------------------------------------------------------------
// Normalized models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildParameter {
    pub name: String,
    pub value: String,
    #[serde(skip)]
    pub hidden: bool,
}

model_struct! {
    #[derive(Deserialize)]
    pub struct Revision {
        @opt repo: String,
        @opt remote_url: String,
        remote_urls: Vec<String>,
        @opt branch: String,
        sha: String,
        @opt_default previous_sha: String,
        @opt_default changes_since_previous: ChangesSincePrevious,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChangesSincePrevious {
    Unchanged,
    Listed,
    Unlisted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedBranch {
    pub name: String,
    pub source: BranchSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum BranchSource {
    Parameter,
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
            Self::String => "string",
            Self::Text => "text",
            Self::Boolean => "boolean",
            Self::Choice => "choice",
            Self::Password => "password",
            Self::Unknown => "unknown",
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
            Self::Text(text) => text.clone(),
            Self::Flag(flag) => flag.to_string(),
        }
    }
}

model_struct! {
    pub struct JobParameterDefinition {
        name: String,
        @rename("type") kind: ParameterType,
        @opt description: String,
        @opt default_value: ParameterDefault,
        @opt choices: Vec<String>,
        sensitive: bool,
        @opt jenkins_class: String,
    }
}

pub type PipelineStage = ApiPipelineNode;

model_struct! {
    #[derive(Default)]
    pub struct BuildFailure {
        @opt stage_name: String,
        @opt step_name: String,
        @opt reason: String,
    }
}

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
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub remotes: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_built_branch: Option<String>,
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildStatus {
    pub build_number: Option<i64>,
    pub build_url: Option<String>,
    pub result: Option<String>,
    pub building: bool,
    pub timestamp_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub estimated_duration_ms: Option<i64>,
    pub queue_time_ms: Option<i64>,
    pub parameters: Option<Vec<BuildParameter>>,
    pub branch: Option<String>,
    pub revisions: Option<Vec<Revision>>,
    pub stages: Option<Vec<PipelineStage>>,
    pub triggered_by: Option<String>,
    pub disabled: Option<bool>,
    pub failure: Option<BuildFailure>,
    pub change_sets: Option<Vec<BuildChangeSet>>,
}

impl BuildStatus {
    pub fn result_or_unknown(&self) -> String {
        self.result
            .clone()
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| "UNKNOWN".to_string())
    }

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

model_struct! {
    pub struct TestFailure {
        @opt suite: String,
        @opt class_name: String,
        name: String,
        @opt duration_ms: i64,
        @opt message: String,
        @opt stack_trace: String,
    }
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

model_struct! {
    pub struct BuildCause {
        @rename("type") kind: BuildCauseType,
        @opt summary: String,
        @opt user_id: String,
        @opt user_name: String,
        @opt upstream_job: String,
        @opt upstream_build: i64,
    }
}

model_struct! {
    pub struct BuildChange {
        @opt id: String,
        @opt author: String,
        @opt timestamp_ms: i64,
        @opt message: String,
        @opt paths: Vec<String>,
        @opt paths_truncated: bool,
    }
}

model_struct! {
    pub struct BuildChangeSet {
        source_type: String,
        @opt revision: Revision,
        @skip head_listed: bool,
        changes: Vec<BuildChange>,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildChangesReport {
    pub build_number: Option<i64>,
    pub build_url: String,
    pub causes: Vec<BuildCause>,
    pub change_sets: Vec<BuildChangeSet>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildHistoryPage {
    pub builds: Vec<BuildStatus>,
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
            Self::LastCompletedBuild => "lastCompletedBuild",
            Self::LastFailedBuild => "lastFailedBuild",
            Self::LastStableBuild => "lastStableBuild",
            Self::LastSuccessfulBuild => "lastSuccessfulBuild",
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingInputParameter {
    pub name: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInputAction {
    pub id: String,
    pub message: String,
    pub proceed_text: Option<String>,
    pub parameters: Option<Vec<PendingInputParameter>>,
    pub proceed_url: Option<String>,
    pub abort_url: Option<String>,
    pub approval_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayScripts {
    pub main_script: String,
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
