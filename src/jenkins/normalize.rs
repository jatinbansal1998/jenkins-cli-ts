//! Turns Jenkins wire data into the CLI's models, including job parameter
//! definitions, branch detection and Pipeline inputs.

use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::Value;

use super::changes::short_branch_name;
use super::models::*;
use super::urls::{job_url_to_full_name, origin};
use crate::error::{CliError, ErrorCode};
use crate::git::normalize_remote_url;
use crate::util::normalize_optional_string;

const GIT_BUILD_DATA_CLASS: &str = "hudson.plugins.git.util.BuildData";
/// Affected paths reported per change before the CLI flags truncation.
pub const MAX_CHANGE_PATHS: usize = 100;
const MAX_INPUT_TEXT_CHARS: usize = 200;
const BRANCH_PARAM_CANDIDATES: [&str; 6] = [
    "BRANCH",
    "BRANCH_TAG",
    "GIT_BRANCH",
    "BRANCH_NAME",
    "REF",
    "TAG",
];

pub fn is_build_number(value: Option<i64>) -> bool {
    value.is_some_and(|number| number > 0)
}

pub fn normalize_job(job: &ApiJob, multibranch: bool) -> Option<JenkinsJob> {
    let (Some(name), Some(url)) = (&job.name, &job.url) else {
        return None;
    };
    let last_build_actions = job
        .last_build
        .as_ref()
        .and_then(|build| build.as_ref())
        .and_then(|build| build.actions.as_ref());
    let (remotes, last_built_branch) = extract_cached_git_info(last_build_actions);
    Some(JenkinsJob {
        name: name.clone(),
        full_name: job.full_name.clone(),
        url: url.clone(),
        disabled: job.disabled,
        // An absent `lastBuild` means Jenkins did not report activity at
        // all; it stays absent so the state reads "unknown", not "never built".
        last_build: job
            .last_build
            .as_ref()
            .map(|build| build.as_ref().and_then(normalize_job_last_build)),
        remotes,
        last_built_branch,
        multibranch: multibranch.then_some(true),
    })
}

/// Extracts normalized remote URLs and the short branch name from the actions
/// returned by the bulk job-list query (which omits `_class` and `SHA1` to
/// stay compact).
fn extract_cached_git_info(
    actions: Option<&Vec<ApiBuildAction>>,
) -> (Option<Vec<String>>, Option<String>) {
    let Some(actions) = actions else {
        return (None, None);
    };
    let mut remotes = Vec::new();
    let mut branch = None;
    for action in actions {
        for raw in action
            .remote_urls
            .iter()
            .flatten()
            .filter_map(|value| value.as_str())
        {
            if let Some(normalized) = normalize_remote_url(raw)
                && !remotes.contains(&normalized)
            {
                remotes.push(normalized);
            }
        }
        if branch.is_none()
            && let Some(raw_branch) = action
                .last_built_revision
                .as_ref()
                .and_then(|revision| revision.branch.as_ref())
                .and_then(|branches| branches.first())
                .and_then(|entry| entry.name.as_deref())
        {
            let short = short_branch_name(raw_branch).trim();
            if !short.is_empty() && short != "detached" {
                branch = Some(short.to_string());
            }
        }
    }
    let remotes = (!remotes.is_empty()).then_some(remotes);
    (remotes, branch)
}

fn normalize_job_last_build(build: &ApiBuild) -> Option<JobLastBuild> {
    let number = build.number.filter(|n| *n >= 0)?;
    let url = build.url.clone().filter(|u| !u.trim().is_empty())?;
    Some(JobLastBuild {
        number,
        url,
        result: build.result.clone(),
        building: build.building,
        timestamp_ms: build.timestamp,
        duration_ms: build.duration,
        estimated_duration_ms: build.estimated_duration,
    })
}

/// The build an executor runs, when its URL ends `/job/<name>/<number>/`.
/// A matrix configuration's run (`/job/m/axis=x/3/`) is skipped: its parent
/// build holds an executor of its own.
pub fn normalize_running_build(executable: &ApiBuild) -> Option<RunningBuild> {
    let build_number = executable.number.filter(|n| *n >= 0)?;
    let build_url = executable.url.clone().filter(|u| is_valid_http_url(u))?;
    let parsed = url::Url::parse(&build_url).ok()?;
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    let [.., "job", _, number] = segments.as_slice() else {
        return None;
    };
    if *number != build_number.to_string() {
        return None;
    }
    let full_job_name = job_url_to_full_name(&build_url)?;
    let job_name = full_job_name.rsplit('/').next()?.to_string();
    Some(RunningBuild {
        job_name,
        full_job_name: Some(full_job_name),
        build_number,
        build_url,
    })
}

pub fn is_valid_http_url(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|url| url.scheme() == "http" || url.scheme() == "https")
}

pub fn normalize_node_summary(computer: &ApiComputer) -> NodeSummary {
    let executors = computer.executors.clone().unwrap_or_default();
    let one_off = computer.one_off_executors.clone().unwrap_or_default();
    let busy = executors
        .iter()
        .chain(one_off.iter())
        .filter(|executor| executor.current_executable.is_some())
        .count() as f64;
    let num_executors = computer
        .num_executors
        .filter(|n| *n >= 0.0)
        .unwrap_or(executors.len() as f64);
    let labels = computer
        .assigned_labels
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|label| label.name.filter(|name| !name.is_empty()))
        .collect();
    NodeSummary {
        display_name: computer
            .display_name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "(unknown)".to_string()),
        offline: computer.offline == Some(true),
        temporarily_offline: computer.temporarily_offline == Some(true),
        offline_cause_reason: normalize_optional_string(computer.offline_cause_reason.as_deref()),
        num_executors,
        busy_executors: busy,
        total_executors: num_executors.max(busy),
        labels,
    }
}

/// `String(value)` for parameter values: strings as-is, objects as JSON.
pub fn serialize_unknown_value(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => js_number_text(number),
        Some(other) => other.to_string(),
    }
}

/// How JS prints a JSON number: integers without a fraction.
pub fn js_number_text(number: &serde_json::Number) -> String {
    if let Some(float) = number.as_f64()
        && number.is_f64()
        && float.fract() == 0.0
        && float.abs() < 1e21
    {
        return format!("{float:.0}");
    }
    number.to_string()
}

pub fn extract_build_parameters(
    actions: Option<&Vec<ApiBuildAction>>,
) -> Option<Vec<BuildParameter>> {
    let actions = actions?;
    let params: Vec<BuildParameter> = actions
        .iter()
        .filter_map(|action| action.parameters.as_ref())
        .flatten()
        .filter_map(|param| {
            Some(BuildParameter {
                name: param.name.clone()?,
                value: serialize_unknown_value(param.value.as_ref()),
                hidden: param
                    .class
                    .as_deref()
                    .is_some_and(|class| class.ends_with("PasswordParameterValue")),
            })
        })
        .collect();
    if params.is_empty() {
        None
    } else {
        Some(params)
    }
}

/// Who or what started the build: the user's display name, or Jenkins'
/// short description minus the redundant "Started by ".
pub fn extract_triggered_by(actions: Option<&Vec<ApiBuildAction>>) -> Option<String> {
    static STARTED_BY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^started by\s+").unwrap());
    for cause in actions?
        .iter()
        .filter_map(|action| action.causes.as_ref())
        .flatten()
    {
        let user = normalize_optional_string(cause.user_name.as_deref())
            .or_else(|| normalize_optional_string(cause.user_id.as_deref()));
        if let Some(user) = user {
            return Some(user);
        }
        if let Some(description) = normalize_optional_string(cause.short_description.as_deref()) {
            return Some(STARTED_BY.replace(&description, "").to_string());
        }
    }
    None
}

fn cause_type(class: Option<&str>) -> BuildCauseType {
    match class {
        Some("hudson.model.Cause$UserIdCause") | Some("hudson.model.Cause$UserCause") => {
            BuildCauseType::User
        }
        Some("hudson.model.Cause$UpstreamCause") => BuildCauseType::Upstream,
        Some("hudson.model.Cause$RemoteCause") => BuildCauseType::Remote,
        Some("hudson.triggers.TimerTrigger$TimerTriggerCause") => BuildCauseType::Timer,
        Some("hudson.triggers.SCMTrigger$SCMTriggerCause") => BuildCauseType::Scm,
        Some("org.jenkinsci.plugins.workflow.cps.replay.ReplayCause") => BuildCauseType::Replay,
        Some("com.sonyericsson.rebuild.RebuildCause") => BuildCauseType::Rebuild,
        Some("hudson.cli.BuildCommand$CLICause") => BuildCauseType::Cli,
        _ => BuildCauseType::Other,
    }
}

pub fn extract_build_causes(actions: Option<&Vec<ApiBuildAction>>) -> Vec<BuildCause> {
    let Some(actions) = actions else {
        return Vec::new();
    };
    actions
        .iter()
        .filter_map(|action| action.causes.as_ref())
        .flatten()
        .map(|cause| BuildCause {
            kind: cause_type(normalize_optional_string(cause.class.as_deref()).as_deref()),
            summary: normalize_optional_string(cause.short_description.as_deref()),
            user_id: normalize_optional_string(cause.user_id.as_deref()),
            user_name: normalize_optional_string(cause.user_name.as_deref()),
            upstream_job: normalize_optional_string(cause.upstream_project.as_deref()),
            upstream_build: cause.upstream_build,
        })
        .collect()
}

/// Whether a build or queue item is a replay of `source_build_number` by
/// `user`. The replay cause names its source only in its localized summary
/// ("Replayed #12"), so the number is read from the summary's digits.
pub fn is_replay_by(
    actions: Option<&Vec<ApiBuildAction>>,
    source_build_number: i64,
    user: &str,
) -> bool {
    let causes = extract_build_causes(actions);
    let source = source_build_number.to_string();
    causes.iter().any(|cause| {
        cause.kind == BuildCauseType::Replay
            && cause.summary.as_ref().is_some_and(|summary| {
                summary
                    .chars()
                    .filter(char::is_ascii_digit)
                    .collect::<String>()
                    == source
            })
    }) && causes.iter().any(|cause| {
        cause.kind == BuildCauseType::User
            && cause
                .user_id
                .as_ref()
                .is_some_and(|id| id.to_lowercase() == user.to_lowercase())
    })
}

/// Reads the main and `load`ed scripts from a Replay page's textareas.
pub fn parse_replay_page(page: &str) -> Option<ReplayScripts> {
    static TEXTAREA: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<textarea\b([^>]*)>(.*?)</textarea>").unwrap());
    static FIELD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\bname="_\.([^"]+)""#).unwrap());
    let mut main_script = None;
    let mut loaded_scripts = IndexMap::new();
    for caps in TEXTAREA.captures_iter(page) {
        let attributes = caps.get(1).map_or("", |m| m.as_str());
        let content = caps.get(2).map_or("", |m| m.as_str());
        let Some(field) = FIELD.captures(attributes).and_then(|f| f.get(1)) else {
            continue;
        };
        // HTML drops a newline right after <textarea>; Jenkins adds one when
        // the script itself starts with a newline.
        let content = content
            .strip_prefix("\r\n")
            .or_else(|| content.strip_prefix('\n'))
            .unwrap_or(content);
        let script = decode_html_text(content);
        if field.as_str() == "mainScript" {
            main_script = Some(script);
        } else {
            loaded_scripts.insert(decode_html_text(field.as_str()), script);
        }
    }
    Some(ReplayScripts {
        main_script: main_script?,
        loaded_scripts,
    })
}

/// Decodes the entities Jenkins escapes in text, in one pass.
pub fn decode_html_text(value: &str) -> String {
    static ENTITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)&(?:#x([0-9a-f]+)|#(\d+)|([a-z]+));").unwrap());
    ENTITY
        .replace_all(value, |caps: &regex::Captures| {
            let whole = caps[0].to_string();
            let code_point = if let Some(hex) = caps.get(1) {
                Some(u32::from_str_radix(hex.as_str(), 16).ok())
            } else {
                caps.get(2)
                    .map(|decimal| decimal.as_str().parse::<u32>().ok())
            };
            if let Some(code_point) = code_point {
                return code_point
                    .and_then(char::from_u32)
                    .map_or(whole, |c| c.to_string());
            }
            match caps.get(3).map(|m| m.as_str().to_lowercase()).as_deref() {
                Some("amp") => "&".to_string(),
                Some("apos") => "'".to_string(),
                Some("gt") => ">".to_string(),
                Some("lt") => "<".to_string(),
                Some("quot") => "\"".to_string(),
                _ => whole,
            }
        })
        .to_string()
}

fn malformed_changes() -> CliError {
    CliError::new(
        ErrorCode::ChangesMalformed,
        "Jenkins returned malformed change data for this build.",
        vec!["Check the job's SCM plugin, or view the build's changes in Jenkins.".to_string()],
    )
}

fn change_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Number(number) => Some(js_number_text(number)),
        Value::String(text) => normalize_optional_string(Some(text)),
        _ => None,
    }
}

/// Plugins disagree on the id field: git reports commitId, Subversion a
/// numeric revision, others only the generic Entry id.
fn item_id(item: &ApiChangeItem) -> Option<String> {
    [&item.commit_id, &item.id, &item.revision]
        .into_iter()
        .find_map(|candidate| change_id(candidate.as_ref()))
}

fn normalize_change_item(item: &ApiChangeItem, include_paths: bool) -> BuildChange {
    let id = item_id(item);
    let timestamp_ms = item.timestamp.filter(|t| *t >= 0.0).map(|t| t as i64);
    // `comment` carries the full multiline message where `msg` is one line.
    let message = item
        .comment
        .as_ref()
        .or(item.msg.as_ref())
        .map(|text| text.trim_end().to_string())
        .filter(|text| !text.is_empty());
    let fetched_paths: Option<Vec<String>> = if include_paths {
        item.affected_paths.as_ref().map(|paths| {
            paths
                .iter()
                .filter_map(|path| path.as_str().map(str::to_string))
                .collect()
        })
    } else {
        None
    };
    // The tree request fetches one lookahead path past the cap, so a longer
    // list only proves Jenkins holds more than the CLI prints.
    let truncated = fetched_paths
        .as_ref()
        .is_some_and(|paths| paths.len() > MAX_CHANGE_PATHS);
    let paths = fetched_paths.map(|mut paths| {
        paths.truncate(MAX_CHANGE_PATHS);
        paths
    });
    BuildChange {
        id,
        author: item
            .author
            .as_ref()
            .and_then(|author| normalize_optional_string(author.full_name.as_deref())),
        timestamp_ms,
        message,
        paths,
        paths_truncated: truncated.then_some(true),
    }
}

/// Parses `api/json` change data strictly: a change set or item of the wrong
/// shape is `CHANGES_MALFORMED`.
pub fn parse_build_changes(body: &[u8]) -> Result<ApiBuildChangesResponse, CliError> {
    serde_json::from_slice::<ApiBuildChangesResponse>(body).map_err(|_| malformed_changes())
}

pub fn normalize_build_changes(
    payload: &ApiBuildChangesResponse,
    build_url: &str,
    include_paths: bool,
) -> BuildChangesReport {
    BuildChangesReport {
        build_number: payload.number,
        build_url: build_url.to_string(),
        causes: extract_build_causes(payload.actions.as_ref()),
        change_sets: normalize_change_sets(
            payload.actions.as_ref(),
            payload.change_set.as_ref(),
            payload.change_sets.as_ref(),
            include_paths,
        ),
    }
}

/// A build's change sets as Jenkins returned them, each git set matched to
/// the checkout it came from.
pub fn normalize_change_sets(
    actions: Option<&Vec<ApiBuildAction>>,
    change_set: Option<&ApiChangeSet>,
    change_sets: Option<&Vec<ApiChangeSet>>,
    include_paths: bool,
) -> Vec<BuildChangeSet> {
    let mut sets: Vec<BuildChangeSet> = raw_change_sets(change_set, change_sets)
        .into_iter()
        .map(|set| BuildChangeSet {
            source_type: normalize_optional_string(set.kind.as_deref())
                .unwrap_or_else(|| "unknown".to_string()),
            revision: None,
            head_listed: false,
            changes: set
                .items
                .iter()
                .flatten()
                .map(|item| normalize_change_item(item, include_paths))
                .collect(),
        })
        .collect();
    let ids = change_set_ids(change_set, change_sets);
    attribute_change_sets(&mut sets, &extract_git_revisions(actions), &ids);
    sets
}

/// Freestyle builds expose one change set, Pipeline builds one per checkout.
fn raw_change_sets<'a>(
    change_set: Option<&'a ApiChangeSet>,
    change_sets: Option<&'a Vec<ApiChangeSet>>,
) -> Vec<&'a ApiChangeSet> {
    match (change_set, change_sets) {
        (Some(set), _) => vec![set],
        (None, Some(sets)) => sets.iter().collect(),
        (None, None) => Vec::new(),
    }
}

/// Each change set's commit IDs, in the order `normalize_change_sets` lists
/// the sets.
pub fn change_set_ids(
    change_set: Option<&ApiChangeSet>,
    change_sets: Option<&Vec<ApiChangeSet>>,
) -> Vec<Vec<String>> {
    raw_change_sets(change_set, change_sets)
        .into_iter()
        .map(|set| set.items.iter().flatten().filter_map(item_id).collect())
        .collect()
}

fn is_git_set(set: &BuildChangeSet) -> bool {
    set.source_type.eq_ignore_ascii_case("git")
}

/// Whether a git set was cut at `limit` before its head commit: Jenkins lists
/// oldest first, so only the set's full commit IDs can tell its checkout.
/// Without checkouts there is nothing to tell.
pub fn cut_before_head(sets: &[BuildChangeSet], revisions: &[Revision], limit: u64) -> bool {
    !revisions.is_empty()
        && sets
            .iter()
            .any(|set| is_git_set(set) && !set.head_listed && set.changes.len() as u64 > limit)
}

/// Matches each git set to the checkout whose head commit `ids` (each set's
/// commit IDs, in set order) holds. Ignored unless there is one ID list per
/// set.
pub fn attribute_change_sets(
    sets: &mut [BuildChangeSet],
    revisions: &[Revision],
    ids: &[Vec<String>],
) {
    if ids.len() != sets.len() {
        return;
    }
    let mut used = vec![false; revisions.len()];
    for (set, ids) in sets.iter_mut().zip(ids) {
        set.revision = None;
        set.head_listed = false;
        if !is_git_set(set) {
            continue;
        }
        let matching: Vec<usize> = (0..revisions.len())
            .filter(|&i| {
                !used[i]
                    && ids
                        .iter()
                        .any(|id| id.eq_ignore_ascii_case(&revisions[i].sha))
            })
            .collect();
        if let [only] = matching[..] {
            used[only] = true;
            set.revision = Some(revisions[only].clone());
            set.head_listed = true;
        }
    }
    // Every other checkout has its set, so one set left without a head and
    // one checkout left without a set belong together. The set may still
    // list that head, if it was ambiguous above rather than cut.
    let unmatched: Vec<usize> = (0..sets.len())
        .filter(|&i| is_git_set(&sets[i]) && sets[i].revision.is_none())
        .collect();
    let unused: Vec<usize> = (0..revisions.len()).filter(|&i| !used[i]).collect();
    if let ([set], [revision]) = (&unmatched[..], &unused[..]) {
        let head = &revisions[*revision];
        sets[*set].head_listed = ids[*set]
            .iter()
            .any(|id| id.eq_ignore_ascii_case(&head.sha));
        sets[*set].revision = Some(head.clone());
    }
}

fn repo_name_from_remote_url(remote_url: &str) -> String {
    let trimmed = remote_url.trim_end_matches('/');
    let without_git = if trimmed.to_lowercase().ends_with(".git") {
        &trimmed[..trimmed.len() - 4]
    } else {
        trimmed
    };
    // ":" too, for SCP-style remotes (git@host:repo.git).
    let basename = without_git.rsplit(['/', ':']).next().unwrap_or("");
    if basename.is_empty() {
        remote_url.to_string()
    } else {
        basename.to_string()
    }
}

/// Strips userinfo from http(s) remotes so embedded credentials never reach
/// output. Other schemes (ssh's `git@` is load-bearing) pass through.
fn sanitize_remote_url(remote_url: &str) -> String {
    let lower = remote_url.to_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return remote_url.to_string();
    }
    match url::Url::parse(remote_url) {
        Ok(mut url) if !url.username().is_empty() || url.password().is_some() => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.to_string()
        }
        _ => remote_url.to_string(),
    }
}

struct MergedRevision {
    remote_urls: Vec<String>,
    branch: Option<String>,
    sha: String,
}

/// Checkout evidence from git BuildData actions. Jenkins may attach several
/// for the same checkout, in no contractual order, so entries sharing a SHA
/// and an overlapping remote set (or no remotes) are merged.
pub fn extract_git_revisions(actions: Option<&Vec<ApiBuildAction>>) -> Vec<Revision> {
    let Some(actions) = actions else {
        return Vec::new();
    };
    let mut merged: Vec<MergedRevision> = Vec::new();
    for action in actions {
        if action.class.as_deref() != Some(GIT_BUILD_DATA_CLASS) {
            continue;
        }
        let Some(sha) = action
            .last_built_revision
            .as_ref()
            .and_then(|r| r.sha1.clone())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let remote_urls: Vec<String> = action
            .remote_urls
            .iter()
            .flatten()
            .filter_map(|url| {
                url.as_str()
                    .filter(|u| !u.is_empty())
                    .map(sanitize_remote_url)
            })
            .collect();
        let branch = action
            .last_built_revision
            .as_ref()
            .and_then(|r| r.branch.as_ref())
            .and_then(|branches| branches.first())
            .and_then(|b| b.name.clone())
            .filter(|name| !name.is_empty());
        let existing = merged.iter_mut().find(|candidate| {
            candidate.sha == sha
                && (candidate.remote_urls.is_empty()
                    || remote_urls.is_empty()
                    || remote_urls
                        .iter()
                        .any(|u| candidate.remote_urls.contains(u)))
        });
        match existing {
            None => merged.push(MergedRevision {
                remote_urls,
                branch,
                sha,
            }),
            Some(existing) => {
                for url in remote_urls {
                    if !existing.remote_urls.contains(&url) {
                        existing.remote_urls.push(url);
                    }
                }
                if existing.branch.is_none() {
                    existing.branch = branch;
                }
            }
        }
    }
    // A later action can bridge two earlier entries; coalesce until stable.
    let mut i = 0;
    while i < merged.len() {
        let mut j = i + 1;
        while j < merged.len() {
            let bridges = merged[j].sha == merged[i].sha
                && merged[j]
                    .remote_urls
                    .iter()
                    .any(|u| merged[i].remote_urls.contains(u));
            if bridges {
                let candidate = merged.remove(j);
                for url in candidate.remote_urls {
                    if !merged[i].remote_urls.contains(&url) {
                        merged[i].remote_urls.push(url);
                    }
                }
                if merged[i].branch.is_none() {
                    merged[i].branch = candidate.branch;
                }
                j = i + 1;
            } else {
                j += 1;
            }
        }
        i += 1;
    }
    merged
        .into_iter()
        .map(|entry| {
            let remote_url = entry.remote_urls.first().cloned();
            Revision {
                repo: remote_url.as_deref().map(repo_name_from_remote_url),
                remote_url,
                remote_urls: entry.remote_urls,
                branch: entry.branch,
                sha: entry.sha,
                previous_sha: None,
                changes_since_previous: None,
            }
        })
        .collect()
}

/// Parameters, branch input, checkout evidence and trigger of one build.
pub struct BuildMetadata {
    pub parameters: Option<Vec<BuildParameter>>,
    pub branch: Option<String>,
    pub revisions: Option<Vec<Revision>>,
    pub triggered_by: Option<String>,
}

/// All fields are `None` when the build could not be fetched, so callers
/// never report "no checkout" for a build they know nothing about.
pub fn extract_build_metadata(build: Option<&ApiBuild>) -> BuildMetadata {
    let Some(build) = build else {
        return BuildMetadata {
            parameters: None,
            branch: None,
            revisions: None,
            triggered_by: None,
        };
    };
    let parameters = extract_build_parameters(build.actions.as_ref());
    BuildMetadata {
        branch: extract_branch_param(parameters.as_deref()),
        parameters,
        revisions: Some(extract_git_revisions(build.actions.as_ref())),
        triggered_by: extract_triggered_by(build.actions.as_ref()),
    }
}

/// The branch a build was asked for: a well-known parameter name first,
/// then any parameter whose name mentions "branch".
pub fn extract_branch_param(params: Option<&[BuildParameter]>) -> Option<String> {
    let params = params?;
    for key in BRANCH_PARAM_CANDIDATES {
        if let Some(param) = params.iter().find(|p| p.name == key && !p.value.is_empty()) {
            return Some(param.value.clone());
        }
    }
    params
        .iter()
        .find(|p| p.name.to_lowercase().contains("branch") && !p.value.is_empty())
        .map(|p| p.value.clone())
}

/// [`extract_branch_param`] for parameters already keyed by name.
pub fn extract_branch_from_params(params: &IndexMap<String, String>) -> Option<String> {
    for key in BRANCH_PARAM_CANDIDATES {
        if let Some(value) = params.get(key).filter(|value| !value.is_empty()) {
            return Some(value.clone());
        }
    }
    params
        .iter()
        .find(|(name, value)| name.to_lowercase().contains("branch") && !value.is_empty())
        .map(|(_, value)| value.clone())
}

/// A build's recorded parameters by name, the later of a repeated name
/// winning. Hidden values are left out so a rerun gets the job's default
/// rather than an empty secret.
pub fn to_param_record(params: Option<&[BuildParameter]>) -> IndexMap<String, String> {
    let mut record = IndexMap::new();
    for param in params
        .unwrap_or_default()
        .iter()
        .filter(|param| !param.hidden)
    {
        let key = param.name.trim();
        if !key.is_empty() {
            record.insert(key.to_string(), param.value.clone());
        }
    }
    record
}

/// Parameters checked against the job's definitions, with booleans
/// normalized; the names Jenkins did not report; the names whose values
/// must not be shown.
pub struct ValidatedBuildParameters {
    pub params: IndexMap<String, String>,
    pub unknown: Vec<String>,
    pub sensitive_names: std::collections::BTreeSet<String>,
}

/// Checks `--param` values against the job's definitions: choices must be
/// listed and booleans readable. A name Jenkins did not report is sent
/// unchanged and listed in `unknown`.
pub fn validate_build_parameters(
    definitions: &[JobParameterDefinition],
    input: &IndexMap<String, String>,
) -> Result<ValidatedBuildParameters, CliError> {
    let mut params = IndexMap::new();
    let mut unknown = Vec::new();
    let mut sensitive_names: std::collections::BTreeSet<String> = definitions
        .iter()
        .filter(|definition| definition.sensitive)
        .map(|definition| definition.name.clone())
        .collect();
    for (name, value) in input {
        let Some(definition) = definitions.iter().find(|d| &d.name == name) else {
            if is_likely_sensitive_parameter_name(name) {
                sensitive_names.insert(name.clone());
            }
            unknown.push(name.clone());
            params.insert(name.clone(), value.clone());
            continue;
        };
        if definition.kind == ParameterType::Choice
            && let Some(choices) = definition.choices.as_ref().filter(|c| !c.is_empty())
            && !choices.contains(value)
        {
            return Err(CliError::usage(
                format!("Invalid value for choice parameter \"{name}\"."),
                vec![format!("Allowed values: {}.", choices.join(", "))],
            ));
        }
        if definition.kind == ParameterType::Boolean {
            let Some(parsed) = parse_boolean_parameter(value) else {
                return Err(CliError::usage(
                    format!("Invalid boolean value for parameter \"{name}\"."),
                    vec!["Use true/false, yes/no, on/off, or 1/0.".to_string()],
                ));
            };
            params.insert(name.clone(), parsed.to_string());
            continue;
        }
        params.insert(name.clone(), value.clone());
    }
    Ok(ValidatedBuildParameters {
        params,
        unknown,
        sensitive_names,
    })
}

pub fn normalize_artifact(artifact: &ApiArtifact) -> Option<ArtifactEntry> {
    let relative = artifact
        .relative_path
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_string();
    let file_name = artifact
        .file_name
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_string();
    let display = artifact
        .display_path
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_string();
    let resolved = [&relative, &file_name, &display]
        .into_iter()
        .find(|value| !value.is_empty())?
        .clone();
    let resolved_name = if !file_name.is_empty() {
        file_name
    } else {
        resolved
            .rsplit('/')
            .next()
            .filter(|segment| !segment.is_empty())
            .unwrap_or(&resolved)
            .to_string()
    };
    Some(ArtifactEntry {
        file_name: resolved_name,
        relative_path: resolved,
    })
}

pub fn normalize_history_entry(build: &ApiBuild, job_url: &str) -> Option<BuildStatus> {
    let number = build.number.filter(|n| *n > 0)?;
    let metadata = extract_build_metadata(Some(build));
    Some(BuildStatus {
        build_number: Some(number),
        build_url: Some(format!("{}/{number}/", job_url.trim_end_matches('/'))),
        result: build.result.clone().flatten(),
        building: build.building.unwrap_or(false),
        timestamp_ms: build.timestamp,
        duration_ms: build.duration,
        estimated_duration_ms: build.estimated_duration,
        parameters: metadata.parameters,
        branch: metadata.branch,
        revisions: metadata.revisions,
        triggered_by: metadata.triggered_by,
        change_sets: (build.change_set.is_some() || build.change_sets.is_some()).then(|| {
            normalize_change_sets(
                build.actions.as_ref(),
                build.change_set.as_ref(),
                build.change_sets.as_ref(),
                false,
            )
        }),
        ..BuildStatus::default()
    })
}

pub fn find_failed_pipeline_node(node: &ApiPipelineNode) -> Option<&ApiPipelineNode> {
    for child in node.stage_flow_nodes.iter().flatten() {
        if let Some(nested) = find_failed_pipeline_node(child) {
            return Some(nested);
        }
    }
    is_failure_status(node.status.as_deref()).then_some(node)
}

pub fn is_failure_status(status: Option<&str>) -> bool {
    failure_rank(status).is_some()
}

/// Worst first: an error, then test failures (UNSTABLE), then an abort, so
/// the stage named as failed is the one most likely to explain the result.
/// `None` for a status that is not a failure.
pub fn failure_rank(status: Option<&str>) -> Option<u8> {
    match status.unwrap_or("").trim().to_uppercase().as_str() {
        "FAILED" | "FAILURE" => Some(0),
        "UNSTABLE" => Some(1),
        "ABORTED" => Some(2),
        _ => None,
    }
}

pub fn status_to_reason(status: Option<&str>) -> Option<String> {
    let normalized = status.unwrap_or("").trim();
    if normalized.is_empty() {
        None
    } else {
        Some(format!("Pipeline step status: {normalized}"))
    }
}

pub fn malformed_test_report() -> CliError {
    CliError::new(
        ErrorCode::TestReportMalformed,
        "Jenkins returned a malformed or incomplete test report.",
        vec![
            "Check the configured test-report publisher and try the report in Jenkins.".to_string(),
        ],
    )
}

fn test_count(value: Option<f64>) -> Option<u64> {
    value
        .filter(|n| *n >= 0.0 && n.fract() == 0.0 && *n <= 9_007_199_254_740_991.0)
        .map(|n| n as u64)
}

fn test_duration_ms(value: f64) -> Option<i64> {
    (value.is_finite() && value >= 0.0).then(|| (value * 1_000.0).round() as i64)
}

/// `Some(Ok(ms))` for a valid duration, `Some(Err)` for a present value of
/// the wrong kind, `None` when absent or null.
fn optional_duration(value: Option<&Value>) -> Option<Result<i64, CliError>> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => Some(
            number
                .as_f64()
                .and_then(test_duration_ms)
                .ok_or_else(malformed_test_report),
        ),
        Some(_) => Some(Err(malformed_test_report())),
    }
}

pub struct TestReportContext {
    pub build_url: String,
    pub build_number: Option<i64>,
    pub build_result: Option<String>,
    pub report_url: String,
    pub include_failures: bool,
}

/// Checks the counts agree before trusting them, and with failures asked for,
/// that every failed case is listed.
pub fn normalize_test_report(
    payload: &ApiTestReport,
    context: TestReportContext,
) -> Result<BuildTestReport, CliError> {
    let reported_total = test_count(payload.total_count);
    let reported_passed = test_count(payload.pass_count);
    let failed = test_count(payload.fail_count).ok_or_else(malformed_test_report)?;
    let skipped = test_count(payload.skip_count).ok_or_else(malformed_test_report)?;
    let total = reported_total
        .or(reported_passed.map(|passed| passed + failed + skipped))
        .ok_or_else(malformed_test_report)?;
    if failed + skipped > total {
        return Err(malformed_test_report());
    }
    let passed = total - failed - skipped;
    if reported_passed.is_some_and(|reported| reported != passed) {
        return Err(malformed_test_report());
    }
    let duration_ms = optional_duration(payload.duration.as_ref()).transpose()?;
    let mut report = BuildTestReport {
        build_number: context.build_number,
        build_url: context.build_url,
        build_result: context.build_result,
        total,
        passed,
        failed,
        skipped,
        duration_ms,
        report_url: context.report_url,
        failures: None,
    };
    if !context.include_failures {
        return Ok(report);
    }
    let mut suites: Vec<&ApiTestSuite> = payload.suites.iter().flatten().collect();
    for child in payload.child_reports.iter().flatten() {
        suites.extend(child.result.iter().flat_map(|r| r.suites.iter().flatten()));
    }
    let non_empty = |value: &Option<String>| value.clone().filter(|text| !text.is_empty());
    let mut failures = Vec::new();
    for suite in suites {
        for case in suite.cases.iter().flatten() {
            let status = non_empty(&case.status).map(|s| s.to_uppercase());
            let is_failed = matches!(status.as_deref(), Some("FAILED") | Some("REGRESSION"))
                || non_empty(&case.error_details).is_some()
                || non_empty(&case.error_stack_trace).is_some();
            if !is_failed {
                continue;
            }
            let name = non_empty(&case.name).ok_or_else(malformed_test_report)?;
            let duration_ms = match case.duration {
                None => None,
                Some(value) => Some(test_duration_ms(value).ok_or_else(malformed_test_report)?),
            };
            failures.push(TestFailure {
                suite: non_empty(&suite.name),
                class_name: non_empty(&case.class_name),
                name,
                duration_ms,
                message: non_empty(&case.error_details),
                stack_trace: non_empty(&case.error_stack_trace),
            });
        }
    }
    if (failures.len() as u64) < failed {
        return Err(malformed_test_report());
    }
    report.failures = Some(failures);
    Ok(report)
}

/// Normalizes the core and plugin parameter shapes Jenkins exposes.
pub fn normalize_job_parameter_definitions(
    response: &ApiJobParametersResponse,
) -> Vec<JobParameterDefinition> {
    response
        .property
        .iter()
        .flatten()
        .flat_map(|property| property.parameter_definitions.iter().flatten())
        .filter_map(normalize_parameter_definition)
        .collect()
}

fn normalize_parameter_definition(raw: &ApiParameterDefinition) -> Option<JobParameterDefinition> {
    let name = raw.name.as_deref().unwrap_or("").trim().to_string();
    if name.is_empty() {
        return None;
    }
    let jenkins_class = normalize_optional_string(raw.class.as_deref())
        .or_else(|| normalize_optional_string(raw.kind.as_deref()));
    let kind = classify_parameter_type(jenkins_class.as_deref());
    let sensitive =
        kind == ParameterType::Password || is_secret_identifier(jenkins_class.as_deref());
    let description = normalize_optional_string(raw.description.as_deref());
    let choices = normalize_choices(raw.choices.as_ref());
    let default_value = if sensitive {
        None
    } else {
        let raw_default = raw
            .default_parameter_value
            .as_ref()
            .and_then(|d| d.value.clone())
            .filter(|v| !v.is_null())
            .or_else(|| raw.default_value.clone());
        normalize_default_value(raw_default.as_ref(), kind)
    };
    Some(JobParameterDefinition {
        name,
        kind,
        description,
        default_value,
        choices: if choices.is_empty() {
            None
        } else {
            Some(choices)
        },
        sensitive,
        jenkins_class,
    })
}

fn is_secret_identifier(identifier: Option<&str>) -> bool {
    let value = identifier.unwrap_or("").to_lowercase();
    value.contains("password") || value.contains("secret") || value.contains("credential")
}

fn classify_parameter_type(identifier: Option<&str>) -> ParameterType {
    let value = identifier.unwrap_or("").to_lowercase();
    if is_secret_identifier(Some(&value)) {
        ParameterType::Password
    } else if value.contains("choice") {
        ParameterType::Choice
    } else if value.contains("boolean") {
        ParameterType::Boolean
    } else if value.contains("textparameter") {
        ParameterType::Text
    } else if value.contains("stringparameter") {
        ParameterType::String
    } else {
        ParameterType::Unknown
    }
}

fn normalize_default_value(value: Option<&Value>, kind: ParameterType) -> Option<ParameterDefault> {
    let value = value?;
    if kind == ParameterType::Boolean {
        return match value {
            Value::Bool(flag) => Some(ParameterDefault::Flag(*flag)),
            Value::String(text) => parse_boolean_parameter(text).map(ParameterDefault::Flag),
            _ => None,
        };
    }
    match value {
        Value::String(text) => Some(ParameterDefault::Text(text.clone())),
        Value::Number(number) => Some(ParameterDefault::Text(js_number_text(number))),
        _ => None,
    }
}

fn normalize_choices(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) => text
            .split('\n')
            .map(|line| line.trim_end_matches('\r').to_string())
            .collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

pub fn parse_boolean_parameter(value: &str) -> Option<bool> {
    match value.trim().to_lowercase().as_str() {
        "true" | "1" | "yes" | "y" | "on" => Some(true),
        "false" | "0" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
}

static SENSITIVE_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)password|passwd|secret|token|credential|api[_-]?key").expect("valid regex")
});

pub fn is_likely_sensitive_parameter_name(name: &str) -> bool {
    SENSITIVE_NAME.is_match(name)
}

/// Resolves `href` against `build_url` and keeps it only on the same origin
/// under the build path, so a tampered controller can never make the CLI
/// POST elsewhere. Credentials and fragments are rejected; a query is
/// allowed because Jenkins carries the input id there.
pub fn resolve_build_scoped_url(href: Option<&str>, build_url: &str) -> Option<String> {
    let href = href?.trim();
    if href.is_empty() {
        return None;
    }
    let base = if build_url.ends_with('/') {
        build_url.to_string()
    } else {
        format!("{build_url}/")
    };
    let build = url::Url::parse(&base).ok()?;
    let target = build.join(href).ok()?;
    if origin(&target) != origin(&build)
        || !target.username().is_empty()
        || target.password().is_some()
        || target.fragment().is_some()
        || !target.path().starts_with(build.path())
    {
        return None;
    }
    Some(target.to_string())
}

/// Entries without a string id are skipped because nothing can be submitted
/// for them. Missing `inputs` metadata becomes `None`, not "no parameters".
pub fn normalize_pending_input_actions(
    entries: &[ApiPendingInputAction],
    build_url: &str,
) -> Vec<PendingInputAction> {
    entries
        .iter()
        .filter_map(|entry| {
            let id = entry.id.as_deref().unwrap_or("").trim().to_string();
            if id.is_empty() {
                return None;
            }
            Some(PendingInputAction {
                id,
                message: entry.message.clone().unwrap_or_default(),
                proceed_text: entry.proceed_text.clone().filter(|t| !t.trim().is_empty()),
                parameters: entry.inputs.as_ref().map(|inputs| {
                    inputs
                        .iter()
                        .map(|input| {
                            let parsed: ApiPendingInputParameter =
                                serde_json::from_value(input.clone()).unwrap_or_default();
                            PendingInputParameter {
                                name: parsed
                                    .name
                                    .filter(|n| !n.trim().is_empty())
                                    .unwrap_or_else(|| "(unnamed)".to_string()),
                                kind: parsed.kind,
                                description: parsed.description,
                            }
                        })
                        .collect()
                }),
                proceed_url: resolve_build_scoped_url(entry.proceed_url.as_deref(), build_url),
                abort_url: resolve_build_scoped_url(entry.abort_url.as_deref(), build_url),
                approval_url: resolve_build_scoped_url(
                    entry.redirect_approval_url.as_deref(),
                    build_url,
                ),
            })
        })
        .collect()
}

/// Jenkins-authored text made safe for one terminal line: no ANSI or
/// control characters (a message cannot move the cursor or fake output),
/// whitespace collapsed, long messages truncated.
pub fn sanitize_input_text(value: &str) -> String {
    let stripped = console::strip_ansi_codes(value);
    let printable: String = stripped
        .chars()
        .filter_map(|c| match c {
            '\t' | '\n' | '\r' => Some(' '),
            c if (c as u32) < 32 || c == '\u{7f}' => None,
            c => Some(c),
        })
        .collect();
    let collapsed = printable.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_INPUT_TEXT_CHARS {
        return collapsed;
    }
    let mut cut: String = collapsed.chars().take(MAX_INPUT_TEXT_CHARS - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actions(json: &str) -> Vec<ApiBuildAction> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn git_revisions_merge_bridged_entries_and_hide_credentials() {
        let actions = actions(
            r#"[
            {"_class":"hudson.plugins.git.util.BuildData","lastBuiltRevision":{"SHA1":"abc","branch":[{"name":"origin/main"}]},"remoteUrls":["https://u:p@git/a.git"]},
            {"_class":"hudson.plugins.git.util.BuildData","lastBuiltRevision":{"SHA1":"abc"},"remoteUrls":["git@host:b.git"]},
            {"_class":"hudson.plugins.git.util.BuildData","lastBuiltRevision":{"SHA1":"abc"},"remoteUrls":["https://u:p@git/a.git","git@host:b.git"]},
            {"_class":"other","lastBuiltRevision":{"SHA1":"zzz"}}
        ]"#,
        );
        let revisions = extract_git_revisions(Some(&actions));
        assert_eq!(revisions.len(), 1);
        assert_eq!(revisions[0].repo.as_deref(), Some("a"));
        assert_eq!(
            revisions[0].remote_urls,
            vec![
                "https://git/a.git".to_string(),
                "git@host:b.git".to_string()
            ]
        );
        assert_eq!(revisions[0].branch.as_deref(), Some("origin/main"));
    }

    #[test]
    fn parameters_and_triggers_read_like_ts() {
        let actions = actions(
            r#"[{"parameters":[{"name":"BRANCH","value":"main"},{"name":"N","value":3},{"name":"P","value":{"x":1}},{"value":"x"}]},
               {"causes":[{"shortDescription":"Started by timer"}]}]"#,
        );
        let params = extract_build_parameters(Some(&actions)).unwrap();
        assert_eq!(
            params.iter().map(|p| p.value.as_str()).collect::<Vec<_>>(),
            ["main", "3", "{\"x\":1}"]
        );
        assert_eq!(extract_branch_param(Some(&params)).as_deref(), Some("main"));
        assert_eq!(
            extract_triggered_by(Some(&actions)).as_deref(),
            Some("timer")
        );
    }

    #[test]
    fn test_reports_must_add_up() {
        let report = |json: &str, failures: bool| {
            let payload: ApiTestReport = serde_json::from_str(json).unwrap();
            normalize_test_report(
                &payload,
                TestReportContext {
                    build_url: "b".to_string(),
                    build_number: Some(1),
                    build_result: None,
                    report_url: "r".to_string(),
                    include_failures: failures,
                },
            )
        };
        let ok = report(
            r#"{"failCount":1,"passCount":2,"skipCount":0,"duration":1.5}"#,
            false,
        )
        .unwrap();
        assert_eq!((ok.total, ok.passed, ok.duration_ms), (3, 2, Some(1500)));
        assert!(
            report(
                r#"{"failCount":1,"skipCount":0,"totalCount":3,"passCount":1}"#,
                false
            )
            .is_err()
        );
        assert!(
            report(
                r#"{"failCount":1,"skipCount":0,"totalCount":3,"duration":"x"}"#,
                false
            )
            .is_err()
        );
        let listed = report(
            r#"{"failCount":1,"skipCount":0,"totalCount":2,"suites":[{"name":"s","cases":[{"name":"t","status":"REGRESSION","duration":0.25},{"name":"u","status":"PASSED"}]}]}"#,
            true,
        )
        .unwrap();
        let failures = listed.failures.unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].duration_ms, Some(250));
        assert!(
            report(
                r#"{"failCount":2,"skipCount":0,"totalCount":2,"suites":[]}"#,
                true
            )
            .is_err(),
            "an unlisted failure is malformed"
        );
    }

    #[test]
    fn a_set_cut_before_its_head_still_names_its_checkout() {
        // Jenkins lists commits oldest first, so a capped request drops the
        // service head (s9); infra's set still names infra's head.
        let payload = parse_build_changes(
            br#"{"actions":[
              {"_class":"hudson.plugins.git.util.BuildData","lastBuiltRevision":{"SHA1":"i2","branch":[{"name":"origin/main"}]},"remoteUrls":["/r/infra.git"]},
              {"_class":"hudson.plugins.git.util.BuildData","lastBuiltRevision":{"SHA1":"s9","branch":[{"name":"origin/main"}]},"remoteUrls":["/r/service.git"]}
            ],"changeSets":[
              {"kind":"git","items":[{"commitId":"s1"},{"commitId":"s2"}]},
              {"kind":"git","items":[{"commitId":"i2"}]}
            ]}"#,
        )
        .unwrap();
        let report = normalize_build_changes(&payload, "u", false);
        let named: Vec<_> = report
            .change_sets
            .iter()
            .map(|set| set.revision.as_ref().map(|r| r.sha.as_str()))
            .collect();
        assert_eq!(named, [Some("s9"), Some("i2")]);
    }

    #[test]
    fn a_set_matched_by_elimination_still_lists_a_head_it_holds() {
        // The first set holds both heads, so only elimination matches it to
        // a; its list reaches a all the same.
        let payload = parse_build_changes(
            br#"{"actions":[
              {"_class":"hudson.plugins.git.util.BuildData","lastBuiltRevision":{"SHA1":"a","branch":[{"name":"origin/main"}]},"remoteUrls":["/r/a.git"]},
              {"_class":"hudson.plugins.git.util.BuildData","lastBuiltRevision":{"SHA1":"b","branch":[{"name":"origin/main"}]},"remoteUrls":["/r/b.git"]}
            ],"changeSets":[
              {"kind":"git","items":[{"commitId":"b"},{"commitId":"a"}]},
              {"kind":"git","items":[{"commitId":"b"}]}
            ]}"#,
        )
        .unwrap();
        let sets = normalize_build_changes(&payload, "u", false).change_sets;
        assert_eq!(sets[0].revision.as_ref().map(|r| r.sha.as_str()), Some("a"));
        assert!(sets[0].head_listed);
        assert!(sets[1].head_listed);
    }

    #[test]
    fn a_cut_set_is_matched_by_its_full_commit_list() {
        // Only infra changed, and the request cut its set before the head
        // (i3); with service's checkout also unmatched, elimination cannot
        // decide, so the full commit IDs must.
        let payload = parse_build_changes(
            br#"{"actions":[
              {"_class":"hudson.plugins.git.util.BuildData","lastBuiltRevision":{"SHA1":"i3","branch":[{"name":"origin/main"}]},"remoteUrls":["/r/infra.git"]},
              {"_class":"hudson.plugins.git.util.BuildData","lastBuiltRevision":{"SHA1":"s1","branch":[{"name":"origin/main"}]},"remoteUrls":["/r/service.git"]}
            ],"changeSets":[{"kind":"git","items":[{"commitId":"i1"},{"commitId":"i2"}]}]}"#,
        )
        .unwrap();
        let mut sets = normalize_build_changes(&payload, "u", false).change_sets;
        let revisions = extract_git_revisions(payload.actions.as_ref());
        assert_eq!(sets[0].revision, None);
        assert!(cut_before_head(&sets, &revisions, 1));
        assert!(!cut_before_head(&sets, &revisions, 2));
        assert!(!cut_before_head(&sets, &[], 1));
        let full: ApiBuildChangesResponse = serde_json::from_str(
            r#"{"changeSets":[{"items":[{"commitId":"i1"},{"commitId":"i2"},{"commitId":"I3"}]}]}"#,
        )
        .unwrap();
        let ids = change_set_ids(full.change_set.as_ref(), full.change_sets.as_ref());
        attribute_change_sets(
            &mut sets,
            &extract_git_revisions(payload.actions.as_ref()),
            &ids,
        );
        assert_eq!(
            sets[0].revision.as_ref().map(|r| r.sha.as_str()),
            Some("i3")
        );
        assert!(sets[0].head_listed);
        assert!(!cut_before_head(&sets, &revisions, 1));
    }

    #[test]
    fn change_sets_keep_jenkins_order_and_message_subjects() {
        let payload = parse_build_changes(
            br#"{"number":7,"changeSets":[
              {"kind":"git","items":[{"commitId":"b","timestamp":20,"comment":"second\n"},{"commitId":"c","timestamp":30}]},
              {"kind":"svn","items":[{"revision":12,"timestamp":10,"msg":"first"}]}
            ]}"#,
        )
        .unwrap();
        let report = normalize_build_changes(&payload, "u", false);
        let ids: Vec<_> = report
            .change_sets
            .iter()
            .flat_map(|set| set.changes.iter().map(|c| c.id.clone().unwrap()))
            .collect();
        assert_eq!(ids, ["b", "c", "12"]);
        assert_eq!(
            report.change_sets[0].changes[0].message.as_deref(),
            Some("second")
        );
        assert!(parse_build_changes(br#"{"changeSets":[{"items":[1]}]}"#).is_err());
    }

    #[test]
    fn parameter_definitions_hide_secret_defaults() {
        let response: ApiJobParametersResponse = serde_json::from_str(
            r#"{"property":[{"parameterDefinitions":[
              {"_class":"hudson.model.PasswordParameterDefinition","name":"PW","defaultParameterValue":{"value":"x"}},
              {"_class":"hudson.model.BooleanParameterDefinition","name":"B","defaultParameterValue":{"value":"yes"}},
              {"_class":"hudson.model.ChoiceParameterDefinition","name":"C","choices":"a\r\nb"},
              {"name":"  "}
            ]}]}"#,
        )
        .unwrap();
        let defs = normalize_job_parameter_definitions(&response);
        assert_eq!(defs.len(), 3);
        assert!(defs[0].sensitive && defs[0].default_value.is_none());
        assert_eq!(defs[1].default_value, Some(ParameterDefault::Flag(true)));
        assert_eq!(
            defs[2].choices,
            Some(vec!["a".to_string(), "b".to_string()])
        );
    }

    #[test]
    fn input_urls_stay_under_the_build() {
        let build = "https://ci/jenkins/job/a/12/";
        assert_eq!(
            resolve_build_scoped_url(Some("/jenkins/job/a/12/wfapi/inputSubmit?inputId=R"), build)
                .as_deref(),
            Some("https://ci/jenkins/job/a/12/wfapi/inputSubmit?inputId=R")
        );
        assert_eq!(
            resolve_build_scoped_url(Some("/jenkins/job/b/1/x"), build),
            None
        );
        assert_eq!(
            resolve_build_scoped_url(Some("https://evil/jenkins/job/a/12/x"), build),
            None
        );
        assert_eq!(resolve_build_scoped_url(Some("x#frag"), build), None);
        assert_eq!(sanitize_input_text(" a\u{1b}[2J\tb\n\nc "), "a b c");
    }

    #[test]
    fn replay_pages_yield_scripts() {
        let page = r#"<textarea name="_.mainScript" class="x">
echo &quot;hi&quot; &amp;&#x26;</textarea><textarea name="_.Script1">
load</textarea>"#;
        let scripts = parse_replay_page(page).unwrap();
        assert_eq!(scripts.main_script, "echo \"hi\" &&");
        assert_eq!(
            scripts.loaded_scripts.get("Script1").map(String::as_str),
            Some("load")
        );
        assert!(parse_replay_page("<form action=\"rebuild\">").is_none());
    }

    #[test]
    fn nodes_count_busy_executors() {
        let computer: ApiComputer = serde_json::from_str(
            r#"{"displayName":" ","numExecutors":1,"executors":[{"currentExecutable":{"url":"x"}},{"currentExecutable":null}],"oneOffExecutors":[{"currentExecutable":{}}],"offlineCauseReason":" "}"#,
        )
        .unwrap();
        let node = normalize_node_summary(&computer);
        assert_eq!(node.display_name, "(unknown)");
        assert_eq!((node.busy_executors, node.total_executors), (2.0, 2.0));
        assert_eq!(node.offline_cause_reason, None);
    }

    #[test]
    fn normalize_job_extracts_git_remotes_short_branch_and_multibranch_flag() {
        let raw: ApiJob = serde_json::from_str(
            r#"{
              "name": "feature%2Finfer",
              "fullName": "demo-app-multibranch/feature%2Finfer",
              "url": "https://ci/job/demo-app-multibranch/job/feature%252Finfer/",
              "disabled": false,
              "lastBuild": {
                "number": 3,
                "url": "https://ci/job/demo-app-multibranch/job/feature%252Finfer/3/",
                "result": "SUCCESS",
                "building": false,
                "actions": [
                  {},
                  {
                    "remoteUrls": ["file:/run/jenkins-cli-integration/demo-app.git/"],
                    "lastBuiltRevision": { "branch": [{ "name": "refs/remotes/origin/feature/infer" }] }
                  },
                  {
                    "remoteUrls": ["https://github.com/Acme/Shared-Lib.git"]
                  }
                ]
              }
            }"#,
        )
        .unwrap();
        let job = normalize_job(&raw, true).unwrap();
        assert_eq!(job.multibranch, Some(true));
        assert_eq!(job.last_built_branch.as_deref(), Some("feature/infer"));
        assert_eq!(
            job.remotes,
            Some(vec![
                "/run/jenkins-cli-integration/demo-app".to_string(),
                "github.com/acme/shared-lib".to_string(),
            ])
        );
    }
}
