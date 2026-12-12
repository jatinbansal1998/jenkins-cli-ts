//! Turns Jenkins wire data into the CLI's models, including job parameter
//! definitions, branch detection and Pipeline inputs.

use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::Value;

use super::changes::short_branch_name;
use super::http::truncate_with_ellipsis;
use super::models::*;
use super::urls::{canonical_job_url, job_url_to_full_name, origin};
use crate::error::{CliError, ErrorCode};
use crate::git::normalize_remote_url;
use crate::util::{normalize_optional_string, trimmed};

const GIT_BUILD_DATA_CLASS: &str = "hudson.plugins.git.util.BuildData";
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

pub(crate) fn is_build_number(value: Option<i64>) -> bool {
    value.is_some_and(|n| n > 0)
}

pub(crate) fn normalize_job(job: &ApiJob, multibranch: bool) -> Option<JenkinsJob> {
    let (Some(name), Some(url)) = (&job.name, &job.url) else {
        return None;
    };
    let actions = job
        .last_build
        .as_ref()
        .and_then(Option::as_ref)
        .and_then(|b| b.actions.as_deref());
    let (remotes, last_built_branch) = extract_cached_git_info(actions);
    Some(JenkinsJob {
        name: name.clone(),
        full_name: job.full_name.clone(),
        url: url.clone(),
        disabled: job.disabled,
        last_build: job
            .last_build
            .as_ref()
            .map(|b| b.as_ref().and_then(normalize_job_last_build)),
        remotes,
        last_built_branch,
        multibranch: multibranch.then_some(true),
    })
}

fn extract_cached_git_info(
    actions: Option<&[ApiBuildAction]>,
) -> (Option<Vec<String>>, Option<String>) {
    let Some(actions) = actions else {
        return (None, None);
    };
    let mut remotes = Vec::new();
    let mut branch = None;
    for action in actions {
        for raw in action.remote_urls.iter().flatten() {
            if let Some(norm) = normalize_remote_url(raw)
                && !remotes.contains(&norm)
            {
                remotes.push(norm);
            }
        }
        if branch.is_none()
            && let Some(raw) = first_branch_name(action)
        {
            let short = short_branch_name(raw).trim();
            if !short.is_empty() && short != "detached" {
                branch = Some(short.to_string());
            }
        }
    }
    ((!remotes.is_empty()).then_some(remotes), branch)
}

fn first_branch_name(action: &ApiBuildAction) -> Option<&str> {
    action
        .last_built_revision
        .as_ref()?
        .branch
        .as_deref()?
        .first()?
        .name
        .as_deref()
}

fn normalize_job_last_build(b: &ApiBuild) -> Option<JobLastBuild> {
    Some(JobLastBuild {
        number: b.number.filter(|&n| n >= 0)?,
        url: b.url.clone().filter(|u| !u.trim().is_empty())?,
        result: b.result.clone(),
        building: b.building,
        timestamp_ms: b.timestamp,
        duration_ms: b.duration,
        estimated_duration_ms: b.estimated_duration,
    })
}

/// Executor build when its URL ends `/job/<name>/<number>/` (skips matrix configs).
pub(crate) fn normalize_running_build(exec: &ApiBuild) -> Option<RunningBuild> {
    let build_number = exec.number.filter(|&n| n >= 0)?;
    let build_url = exec.url.as_deref()?;
    let parsed = url::Url::parse(build_url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    let [.., "job", _, num] = segs.as_slice() else {
        return None;
    };
    if *num != build_number.to_string() {
        return None;
    }
    let full = job_url_to_full_name(build_url)?;
    Some(RunningBuild {
        job_name: full.rsplit('/').next()?.to_string(),
        full_job_name: Some(full),
        build_number,
        build_url: build_url.to_string(),
    })
}

pub(crate) fn normalize_node_summary(c: &ApiComputer) -> NodeSummary {
    let execs = c.executors.as_deref().unwrap_or_default();
    let busy = execs
        .iter()
        .chain(c.one_off_executors.as_deref().unwrap_or_default())
        .filter(|e| e.current_executable.is_some())
        .count() as f64;
    let num = c
        .num_executors
        .filter(|&n| n >= 0.0)
        .unwrap_or(execs.len() as f64);
    NodeSummary {
        display_name: c
            .display_name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "(unknown)".to_string()),
        offline: c.offline == Some(true),
        temporarily_offline: c.temporarily_offline == Some(true),
        offline_cause_reason: normalize_optional_string(c.offline_cause_reason.as_deref()),
        num_executors: num,
        busy_executors: busy,
        total_executors: num.max(busy),
        labels: c
            .assigned_labels
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter_map(|l| l.name.clone().filter(|n| !n.is_empty()))
            .collect(),
    }
}

pub(crate) fn serialize_unknown_value(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => js_number_text(n),
        Some(other) => other.to_string(),
    }
}

pub(crate) fn js_number_text(n: &serde_json::Number) -> String {
    if let Some(f) = n.as_f64()
        && n.is_f64()
        && f.fract() == 0.0
        && f.abs() < 1e21
    {
        return format!("{f:.0}");
    }
    n.to_string()
}

fn causes_iter(actions: Option<&[ApiBuildAction]>) -> impl Iterator<Item = &ApiBuildCause> {
    actions
        .into_iter()
        .flatten()
        .filter_map(|a| a.causes.as_deref())
        .flatten()
}

pub(crate) fn extract_build_parameters(
    actions: Option<&[ApiBuildAction]>,
) -> Option<Vec<BuildParameter>> {
    let params: Vec<BuildParameter> = actions?
        .iter()
        .filter_map(|a| a.parameters.as_deref())
        .flatten()
        .filter_map(|p| {
            Some(BuildParameter {
                name: p.name.clone()?,
                value: serialize_unknown_value(p.value.as_ref()),
                hidden: p
                    .class
                    .as_deref()
                    .is_some_and(|c| c.ends_with("PasswordParameterValue")),
            })
        })
        .collect();
    (!params.is_empty()).then_some(params)
}

pub(crate) fn extract_triggered_by(actions: Option<&[ApiBuildAction]>) -> Option<String> {
    static STARTED_BY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^started by\s+").unwrap());
    for c in causes_iter(actions) {
        if let Some(u) = normalize_optional_string(c.user_name.as_deref())
            .or_else(|| normalize_optional_string(c.user_id.as_deref()))
        {
            return Some(u);
        }
        if let Some(desc) = normalize_optional_string(c.short_description.as_deref()) {
            return Some(STARTED_BY.replace(&desc, "").into_owned());
        }
    }
    None
}

fn cause_type(class: Option<&str>) -> BuildCauseType {
    match class {
        Some("hudson.model.Cause$UserIdCause" | "hudson.model.Cause$UserCause") => {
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

pub(crate) fn extract_build_causes(actions: Option<&[ApiBuildAction]>) -> Vec<BuildCause> {
    causes_iter(actions)
        .map(|c| BuildCause {
            kind: cause_type(normalize_optional_string(c.class.as_deref()).as_deref()),
            summary: normalize_optional_string(c.short_description.as_deref()),
            user_id: normalize_optional_string(c.user_id.as_deref()),
            user_name: normalize_optional_string(c.user_name.as_deref()),
            upstream_job: normalize_optional_string(c.upstream_project.as_deref()),
            upstream_build: c.upstream_build,
        })
        .collect()
}

pub(crate) fn is_replay_by(
    actions: Option<&[ApiBuildAction]>,
    source_build_number: i64,
    user: &str,
) -> bool {
    let source = source_build_number.to_string();
    let user_low = user.to_lowercase();
    let (mut has_replay, mut has_user) = (false, false);
    for c in causes_iter(actions) {
        match cause_type(normalize_optional_string(c.class.as_deref()).as_deref()) {
            BuildCauseType::Replay => {
                has_replay |= normalize_optional_string(c.short_description.as_deref())
                    .is_some_and(|s| {
                        s.chars().filter(char::is_ascii_digit).collect::<String>() == source
                    });
            }
            BuildCauseType::User => {
                has_user |= normalize_optional_string(c.user_id.as_deref())
                    .is_some_and(|id| id.to_lowercase() == user_low);
            }
            _ => {}
        }
    }
    has_replay && has_user
}

pub(crate) fn parse_replay_page(page: &str) -> Option<ReplayScripts> {
    static TEXTAREA: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<textarea\b([^>]*)>(.*?)</textarea>").unwrap());
    static FIELD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\bname="_\.([^"]+)""#).unwrap());
    let mut main_script = None;
    let mut loaded_scripts = IndexMap::new();
    for caps in TEXTAREA.captures_iter(page) {
        let Some(field) = FIELD.captures(&caps[1]).and_then(|f| f.get(1)) else {
            continue;
        };
        let raw = &caps[2];
        let body = raw
            .strip_prefix("\r\n")
            .or_else(|| raw.strip_prefix('\n'))
            .unwrap_or(raw);
        let script = decode_html_text(body);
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

pub(crate) fn decode_html_text(value: &str) -> String {
    static ENTITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)&(?:#x([0-9a-f]+)|#(\d+)|([a-z]+));").unwrap());
    ENTITY
        .replace_all(value, |caps: &regex::Captures| {
            let num = caps
                .get(1)
                .map(|m| u32::from_str_radix(m.as_str(), 16).ok())
                .or_else(|| caps.get(2).map(|m| m.as_str().parse::<u32>().ok()));
            if let Some(cp) = num {
                return cp
                    .and_then(char::from_u32)
                    .map_or_else(|| caps[0].to_string(), |c| c.to_string());
            }
            match caps.get(3).map(|m| m.as_str().to_lowercase()).as_deref() {
                Some("amp") => "&",
                Some("apos") => "'",
                Some("gt") => ">",
                Some("lt") => "<",
                Some("quot") => "\"",
                _ => &caps[0],
            }
            .to_string()
        })
        .into_owned()
}

fn item_id(item: &ApiChangeItem) -> Option<String> {
    [&item.commit_id, &item.id, &item.revision]
        .into_iter()
        .find_map(|c| match c.as_ref()? {
            Value::Number(n) => Some(js_number_text(n)),
            Value::String(s) => normalize_optional_string(Some(s)),
            _ => None,
        })
}

fn normalize_change_item(item: &ApiChangeItem, include_paths: bool) -> BuildChange {
    let fetched = include_paths.then(|| item.affected_paths.clone()).flatten();
    let truncated = fetched.as_ref().is_some_and(|p| p.len() > MAX_CHANGE_PATHS);
    let paths = fetched.map(|mut p| {
        p.truncate(MAX_CHANGE_PATHS);
        p
    });
    BuildChange {
        id: item_id(item),
        author: item
            .author
            .as_ref()
            .and_then(|a| normalize_optional_string(a.full_name.as_deref())),
        timestamp_ms: item.timestamp.filter(|&t| t >= 0.0).map(|t| t as i64),
        message: item
            .comment
            .as_deref()
            .or(item.msg.as_deref())
            .map(|t| t.trim_end().to_string())
            .filter(|t| !t.is_empty()),
        paths,
        paths_truncated: truncated.then_some(true),
    }
}

pub(crate) fn parse_build_changes(body: &[u8]) -> Result<ApiBuildChangesResponse, CliError> {
    serde_json::from_slice(body).map_err(|_| {
        CliError::new(
            ErrorCode::ChangesMalformed,
            "Jenkins returned malformed change data for this build.",
            "Check the job's SCM plugin, or view the build's changes in Jenkins.",
        )
    })
}

pub(crate) fn normalize_build_changes(
    payload: &ApiBuildChangesResponse,
    build_url: &str,
    include_paths: bool,
) -> BuildChangesReport {
    BuildChangesReport {
        build_number: payload.number,
        build_url: build_url.to_string(),
        causes: extract_build_causes(payload.actions.as_deref()),
        change_sets: normalize_change_sets(
            payload.actions.as_ref(),
            payload.change_set.as_ref(),
            payload.change_sets.as_ref(),
            include_paths,
        ),
    }
}

pub(crate) fn normalize_change_sets(
    actions: Option<&Vec<ApiBuildAction>>,
    change_set: Option<&ApiChangeSet>,
    change_sets: Option<&Vec<ApiChangeSet>>,
    include_paths: bool,
) -> Vec<BuildChangeSet> {
    let mut sets: Vec<BuildChangeSet> = raw_change_sets(change_set, change_sets.map(Vec::as_slice))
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
    let ids: Vec<Vec<String>> = sets
        .iter()
        .map(|s| s.changes.iter().filter_map(|c| c.id.clone()).collect())
        .collect();
    attribute_change_sets(&mut sets, &extract_git_revisions(actions), &ids);
    sets
}

fn raw_change_sets<'a>(
    change_set: Option<&'a ApiChangeSet>,
    change_sets: Option<&'a [ApiChangeSet]>,
) -> Vec<&'a ApiChangeSet> {
    match (change_set, change_sets) {
        (Some(set), _) => vec![set],
        (None, Some(sets)) => sets.iter().collect(),
        (None, None) => Vec::new(),
    }
}

pub(crate) fn change_set_ids(
    change_set: Option<&ApiChangeSet>,
    change_sets: Option<&Vec<ApiChangeSet>>,
) -> Vec<Vec<String>> {
    raw_change_sets(change_set, change_sets.map(Vec::as_slice))
        .into_iter()
        .map(|s| s.items.iter().flatten().filter_map(item_id).collect())
        .collect()
}

fn is_git_set(set: &BuildChangeSet) -> bool {
    set.source_type.eq_ignore_ascii_case("git")
}

pub(crate) fn cut_before_head(sets: &[BuildChangeSet], revisions: &[Revision], limit: u64) -> bool {
    !revisions.is_empty()
        && sets
            .iter()
            .any(|s| is_git_set(s) && !s.head_listed && s.changes.len() as u64 > limit)
}

pub(crate) fn attribute_change_sets(
    sets: &mut [BuildChangeSet],
    revisions: &[Revision],
    ids: &[Vec<String>],
) {
    if ids.len() != sets.len() {
        return;
    }
    let mut used = vec![false; revisions.len()];
    for (set, set_ids) in sets.iter_mut().zip(ids) {
        set.revision = None;
        set.head_listed = false;
        if !is_git_set(set) {
            continue;
        }
        let matching: Vec<usize> = (0..revisions.len())
            .filter(|&i| {
                !used[i]
                    && set_ids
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
    let unmatched: Vec<usize> = (0..sets.len())
        .filter(|&i| is_git_set(&sets[i]) && sets[i].revision.is_none())
        .collect();
    let unused: Vec<usize> = (0..revisions.len()).filter(|&i| !used[i]).collect();
    if let ([set], [rev]) = (&unmatched[..], &unused[..]) {
        let head = &revisions[*rev];
        sets[*set].head_listed = ids[*set]
            .iter()
            .any(|id| id.eq_ignore_ascii_case(&head.sha));
        sets[*set].revision = Some(head.clone());
    }
}

fn repo_name_from_remote_url(remote_url: &str) -> String {
    let t = remote_url.trim_end_matches('/');
    let without_git = if t
        .as_bytes()
        .last_chunk::<4>()
        .is_some_and(|s| s.eq_ignore_ascii_case(b".git"))
    {
        &t[..t.len() - 4]
    } else {
        t
    };
    let base = without_git.rsplit(['/', ':']).next().unwrap_or("");
    if base.is_empty() { remote_url } else { base }.to_string()
}

fn sanitize_remote_url(remote_url: &str) -> String {
    let low = remote_url.to_lowercase();
    if !(low.starts_with("http://") || low.starts_with("https://")) {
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

fn merge_revision(
    target: &mut (String, Vec<String>, Option<String>),
    urls: Vec<String>,
    branch: Option<String>,
) {
    for u in urls {
        if !target.1.contains(&u) {
            target.1.push(u);
        }
    }
    if target.2.is_none() {
        target.2 = branch;
    }
}

pub(crate) fn extract_git_revisions(actions: Option<&Vec<ApiBuildAction>>) -> Vec<Revision> {
    let Some(actions) = actions else {
        return Vec::new();
    };
    let mut merged: Vec<(String, Vec<String>, Option<String>)> = Vec::new();
    for action in actions
        .iter()
        .filter(|a| a.class.as_deref() == Some(GIT_BUILD_DATA_CLASS))
    {
        let Some(sha) = action
            .last_built_revision
            .as_ref()
            .and_then(|r| r.sha1.clone())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let urls: Vec<String> = action
            .remote_urls
            .iter()
            .flatten()
            .filter(|u| !u.is_empty())
            .map(|u| sanitize_remote_url(u))
            .collect();
        let branch = first_branch_name(action)
            .filter(|b| !b.is_empty())
            .map(str::to_string);
        if let Some(existing) = merged.iter_mut().find(|c| {
            c.0 == sha
                && (c.1.is_empty() || urls.is_empty() || urls.iter().any(|u| c.1.contains(u)))
        }) {
            merge_revision(existing, urls, branch);
        } else {
            merged.push((sha, urls, branch));
        }
    }
    let mut i = 0;
    while i < merged.len() {
        let mut j = i + 1;
        while j < merged.len() {
            if merged[j].0 == merged[i].0 && merged[j].1.iter().any(|u| merged[i].1.contains(u)) {
                let (_, urls, branch) = merged.remove(j);
                merge_revision(&mut merged[i], urls, branch);
                j = i + 1;
            } else {
                j += 1;
            }
        }
        i += 1;
    }
    merged
        .into_iter()
        .map(|(sha, remote_urls, branch)| {
            let remote_url = remote_urls.first().cloned();
            Revision {
                repo: remote_url.as_deref().map(repo_name_from_remote_url),
                remote_url,
                remote_urls,
                branch,
                sha,
                previous_sha: None,
                changes_since_previous: None,
            }
        })
        .collect()
}

fn find_branch<'a>(pairs: impl Iterator<Item = (&'a str, &'a str)> + Clone) -> Option<String> {
    for key in BRANCH_PARAM_CANDIDATES {
        if let Some((_, v)) = pairs.clone().find(|&(k, v)| k == key && !v.is_empty()) {
            return Some(v.to_string());
        }
    }
    pairs
        .into_iter()
        .find(|&(k, v)| k.to_lowercase().contains("branch") && !v.is_empty())
        .map(|(_, v)| v.to_string())
}

pub(crate) fn extract_branch_param(params: Option<&[BuildParameter]>) -> Option<String> {
    find_branch(params?.iter().map(|p| (p.name.as_str(), p.value.as_str())))
}

pub fn extract_branch_from_params(params: &IndexMap<String, String>) -> Option<String> {
    find_branch(params.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

pub fn to_param_record(params: Option<&[BuildParameter]>) -> IndexMap<String, String> {
    params
        .unwrap_or_default()
        .iter()
        .filter(|p| !p.hidden)
        .filter_map(|p| Some((trimmed(Some(&p.name))?.to_string(), p.value.clone())))
        .collect()
}

pub struct ValidatedBuildParameters {
    pub params: IndexMap<String, String>,
    pub unknown: Vec<String>,
    pub sensitive_names: std::collections::BTreeSet<String>,
}

pub fn validate_build_parameters(
    definitions: &[JobParameterDefinition],
    input: &IndexMap<String, String>,
) -> Result<ValidatedBuildParameters, CliError> {
    let mut params = IndexMap::new();
    let mut unknown = Vec::new();
    let mut sensitive_names: std::collections::BTreeSet<String> = definitions
        .iter()
        .filter(|d| d.sensitive)
        .map(|d| d.name.clone())
        .collect();
    for (name, value) in input {
        let Some(def) = definitions.iter().find(|d| &d.name == name) else {
            if is_likely_sensitive_parameter_name(name) {
                sensitive_names.insert(name.clone());
            }
            unknown.push(name.clone());
            params.insert(name.clone(), value.clone());
            continue;
        };
        if def.kind == ParameterType::Choice
            && let Some(choices) = def.choices.as_ref().filter(|c| !c.is_empty())
            && !choices.contains(value)
        {
            return Err(CliError::usage(
                format!("Invalid value for choice parameter \"{name}\"."),
                format!("Allowed values: {}.", choices.join(", ")),
            ));
        }
        if def.kind == ParameterType::Boolean {
            let parsed = parse_boolean_parameter(value).ok_or_else(|| {
                CliError::usage(
                    format!("Invalid boolean value for parameter \"{name}\"."),
                    "Use true/false, yes/no, on/off, or 1/0.",
                )
            })?;
            params.insert(name.clone(), parsed.to_string());
        } else {
            params.insert(name.clone(), value.clone());
        }
    }
    Ok(ValidatedBuildParameters {
        params,
        unknown,
        sensitive_names,
    })
}

pub(crate) fn normalize_artifact(a: &ApiArtifact) -> Option<ArtifactEntry> {
    let file_name = trimmed(a.file_name.as_deref());
    let relative = trimmed(a.relative_path.as_deref())
        .or(file_name)
        .or_else(|| trimmed(a.display_path.as_deref()))?;
    let name = file_name
        .or_else(|| relative.rsplit('/').next().filter(|s| !s.is_empty()))
        .unwrap_or(relative);
    Some(ArtifactEntry {
        file_name: name.to_string(),
        relative_path: relative.to_string(),
    })
}

pub(crate) fn build_status_from_api(
    build: &ApiBuild,
    build_url: Option<String>,
    details: Option<&ApiBuild>,
    pipeline: Option<PipelineInfo>,
    queue_time_ms: Option<i64>,
    disabled: Option<bool>,
) -> BuildStatus {
    let actions = details.and_then(|d| d.actions.as_deref());
    let parameters = extract_build_parameters(actions);
    BuildStatus {
        disabled,
        build_number: build.number,
        build_url,
        result: build.result.clone().flatten(),
        building: build.building.unwrap_or(false),
        timestamp_ms: build.timestamp,
        duration_ms: build.duration,
        estimated_duration_ms: build.estimated_duration,
        queue_time_ms,
        branch: extract_branch_param(parameters.as_deref()),
        parameters,
        revisions: details.map(|d| extract_git_revisions(d.actions.as_ref())),
        stages: pipeline.and_then(|p| p.stages),
        triggered_by: extract_triggered_by(actions),
        failure: None,
        change_sets: None,
    }
}

pub(crate) fn normalize_history_entry(build: &ApiBuild, job_url: &str) -> Option<BuildStatus> {
    let number = build.number.filter(|&n| n > 0)?;
    let mut status = build_status_from_api(
        build,
        Some(format!("{}/{number}/", job_url.trim_end_matches('/'))),
        Some(build),
        None,
        None,
        None,
    );
    status.change_sets = (build.change_set.is_some() || build.change_sets.is_some()).then(|| {
        normalize_change_sets(
            build.actions.as_ref(),
            build.change_set.as_ref(),
            build.change_sets.as_ref(),
            false,
        )
    });
    Some(status)
}

pub(crate) fn find_failed_pipeline_node(node: &ApiPipelineNode) -> Option<&ApiPipelineNode> {
    node.stage_flow_nodes
        .iter()
        .flatten()
        .find_map(find_failed_pipeline_node)
        .or_else(|| is_failure_status(node.status.as_deref()).then_some(node))
}

pub fn is_failure_status(status: Option<&str>) -> bool {
    failure_rank(status).is_some()
}

pub fn failure_rank(status: Option<&str>) -> Option<u8> {
    match status.unwrap_or("").trim().to_uppercase().as_str() {
        "FAILED" | "FAILURE" => Some(0),
        "UNSTABLE" => Some(1),
        "ABORTED" => Some(2),
        _ => None,
    }
}

pub(crate) fn status_to_reason(status: Option<&str>) -> Option<String> {
    trimmed(status).map(|s| format!("Pipeline step status: {s}"))
}

pub(crate) fn malformed_test_report() -> CliError {
    CliError::new(
        ErrorCode::TestReportMalformed,
        "Jenkins returned a malformed or incomplete test report.",
        "Check the configured test-report publisher and try the report in Jenkins.",
    )
}

fn test_count(v: Option<f64>) -> Option<u64> {
    v.filter(|&n| n >= 0.0 && n.fract() == 0.0 && n <= 9_007_199_254_740_991.0)
        .map(|n| n as u64)
}

fn test_duration_ms(v: f64) -> Option<i64> {
    (v.is_finite() && v >= 0.0).then(|| (v * 1_000.0).round() as i64)
}

pub(crate) struct TestReportContext {
    pub build_url: String,
    pub build_number: Option<i64>,
    pub build_result: Option<String>,
    pub report_url: String,
    pub include_failures: bool,
}

pub(crate) fn normalize_test_report(
    payload: &ApiTestReport,
    ctx: TestReportContext,
) -> Result<BuildTestReport, CliError> {
    let TestReportContext {
        build_url,
        build_number,
        build_result,
        report_url,
        include_failures,
    } = ctx;
    let reported_passed = test_count(payload.pass_count);
    let failed = test_count(payload.fail_count).ok_or_else(malformed_test_report)?;
    let skipped = test_count(payload.skip_count).ok_or_else(malformed_test_report)?;
    let total = test_count(payload.total_count)
        .or_else(|| reported_passed.map(|p| p + failed + skipped))
        .ok_or_else(malformed_test_report)?;
    if failed + skipped > total || reported_passed.is_some_and(|p| p != total - failed - skipped) {
        return Err(malformed_test_report());
    }
    let duration_ms = match payload.duration.as_ref() {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(
            n.as_f64()
                .and_then(test_duration_ms)
                .ok_or_else(malformed_test_report)?,
        ),
        Some(_) => return Err(malformed_test_report()),
    };
    let mut failures = None;
    if include_failures {
        let suites = payload.suites.iter().flatten().chain(
            payload
                .child_reports
                .iter()
                .flatten()
                .flat_map(|c| c.result.iter().flat_map(|r| r.suites.iter().flatten())),
        );
        let non_empty = |v: &Option<String>| v.clone().filter(|s| !s.is_empty());
        let mut list = Vec::new();
        for suite in suites {
            for case in suite.cases.iter().flatten() {
                let is_failed = non_empty(&case.status).is_some_and(|s| {
                    s.eq_ignore_ascii_case("FAILED") || s.eq_ignore_ascii_case("REGRESSION")
                }) || non_empty(&case.error_details).is_some()
                    || non_empty(&case.error_stack_trace).is_some();
                if !is_failed {
                    continue;
                }
                list.push(TestFailure {
                    suite: non_empty(&suite.name),
                    class_name: non_empty(&case.class_name),
                    name: non_empty(&case.name).ok_or_else(malformed_test_report)?,
                    duration_ms: case
                        .duration
                        .map(|d| test_duration_ms(d).ok_or_else(malformed_test_report))
                        .transpose()?,
                    message: non_empty(&case.error_details),
                    stack_trace: non_empty(&case.error_stack_trace),
                });
            }
        }
        if (list.len() as u64) < failed {
            return Err(malformed_test_report());
        }
        failures = Some(list);
    }
    Ok(BuildTestReport {
        build_number,
        build_url,
        build_result,
        total,
        passed: total - failed - skipped,
        failed,
        skipped,
        duration_ms,
        report_url,
        failures,
    })
}

pub(crate) fn normalize_job_parameter_definitions(
    response: &ApiJobParametersResponse,
) -> Vec<JobParameterDefinition> {
    response
        .property
        .iter()
        .flatten()
        .flat_map(|p| p.parameter_definitions.iter().flatten())
        .filter_map(normalize_parameter_definition)
        .collect()
}

fn normalize_parameter_definition(raw: &ApiParameterDefinition) -> Option<JobParameterDefinition> {
    let name = trimmed(raw.name.as_deref())?.to_string();
    let jenkins_class = normalize_optional_string(raw.class.as_deref())
        .or_else(|| normalize_optional_string(raw.kind.as_deref()));
    let low = jenkins_class.as_deref().unwrap_or("").to_lowercase();
    let kind = if low.contains("password") || low.contains("secret") || low.contains("credential") {
        ParameterType::Password
    } else if low.contains("choice") {
        ParameterType::Choice
    } else if low.contains("boolean") {
        ParameterType::Boolean
    } else if low.contains("textparameter") {
        ParameterType::Text
    } else if low.contains("stringparameter") {
        ParameterType::String
    } else {
        ParameterType::Unknown
    };
    let sensitive = kind == ParameterType::Password;
    let choices = match raw.choices.as_ref() {
        Some(Value::String(s)) => s
            .split('\n')
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };
    let raw_default = raw
        .default_parameter_value
        .as_ref()
        .and_then(|d| d.value.as_ref())
        .filter(|v| !v.is_null())
        .or(raw.default_value.as_ref());
    let default_value = (!sensitive)
        .then(|| match (kind, raw_default?) {
            (ParameterType::Boolean, Value::Bool(b)) => Some(ParameterDefault::Flag(*b)),
            (ParameterType::Boolean, Value::String(s)) => {
                parse_boolean_parameter(s).map(ParameterDefault::Flag)
            }
            (ParameterType::Boolean, _) => None,
            (_, Value::String(s)) => Some(ParameterDefault::Text(s.clone())),
            (_, Value::Number(n)) => Some(ParameterDefault::Text(js_number_text(n))),
            _ => None,
        })
        .flatten();
    Some(JobParameterDefinition {
        name,
        kind,
        description: normalize_optional_string(raw.description.as_deref()),
        default_value,
        choices: (!choices.is_empty()).then_some(choices),
        sensitive,
        jenkins_class,
    })
}

pub(crate) fn parse_boolean_parameter(value: &str) -> Option<bool> {
    match value.trim().to_lowercase().as_str() {
        "true" | "1" | "yes" | "y" | "on" => Some(true),
        "false" | "0" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
}

pub fn is_likely_sensitive_parameter_name(name: &str) -> bool {
    static SENSITIVE_NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)password|passwd|secret|token|credential|api[_-]?key").expect("valid regex")
    });
    SENSITIVE_NAME.is_match(name)
}

pub(crate) fn resolve_build_scoped_url(href: Option<&str>, build_url: &str) -> Option<String> {
    let build = url::Url::parse(&canonical_job_url(build_url)).ok()?;
    let target = build.join(trimmed(href)?).ok()?;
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

pub(crate) fn normalize_pending_input_actions(
    entries: &[ApiPendingInputAction],
    build_url: &str,
) -> Vec<PendingInputAction> {
    entries
        .iter()
        .filter_map(|e| {
            let id = trimmed(e.id.as_deref())?.to_string();
            Some(PendingInputAction {
                id,
                message: e.message.clone().unwrap_or_default(),
                proceed_text: e.proceed_text.clone().filter(|t| !t.trim().is_empty()),
                parameters: e.inputs.as_ref().map(|inputs| {
                    inputs
                        .iter()
                        .map(|v| {
                            let p: ApiPendingInputParameter =
                                serde_json::from_value(v.clone()).unwrap_or_default();
                            PendingInputParameter {
                                name: p
                                    .name
                                    .filter(|n| !n.trim().is_empty())
                                    .unwrap_or_else(|| "(unnamed)".to_string()),
                                kind: p.kind,
                                description: p.description,
                            }
                        })
                        .collect()
                }),
                proceed_url: resolve_build_scoped_url(e.proceed_url.as_deref(), build_url),
                abort_url: resolve_build_scoped_url(e.abort_url.as_deref(), build_url),
                approval_url: resolve_build_scoped_url(
                    e.redirect_approval_url.as_deref(),
                    build_url,
                ),
            })
        })
        .collect()
}

pub fn sanitize_input_text(value: &str) -> String {
    let printable: String = console::strip_ansi_codes(value)
        .chars()
        .filter_map(|c| match c {
            '\t' | '\n' | '\r' => Some(' '),
            c if (c as u32) < 32 || c == '\u{7f}' => None,
            c => Some(c),
        })
        .collect();
    let collapsed = printable.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_with_ellipsis(&collapsed, MAX_INPUT_TEXT_CHARS)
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
