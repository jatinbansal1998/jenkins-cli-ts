//! The Jenkins endpoints the CLI calls. Transport rules live in `http.rs`;
//! this file
//! decides URLs, which reads may fail softly, and which POSTs are
//! idempotent.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use futures_util::{StreamExt, TryStreamExt, stream};
use indexmap::IndexMap;
use reqwest::{Method, StatusCode};

use super::changes::link_previous_revisions;
use super::http::{
    Http, PostRequest, PostSubmission, Redirects, SendRequest, WriteKind, error_chain, header_text,
    is_gateway_error, is_html_body, is_jenkins_unavailable, join_url, login_redirect_error,
    read_json, url_path,
};
use super::models::*;
use super::normalize::*;
use super::urls::{encode_uri_component, normalize_job_url};
use crate::error::{CliError, ErrorCode};
use crate::output;
use crate::util::normalize_optional_string;

/// Caps concurrent reads so a wide fan-out does not flood the controller.
pub const JENKINS_READ_LIMIT: usize = 6;
pub const DEFAULT_FOLDER_DEPTH: u64 = 3;
const MAX_FOLDER_DEPTH: u64 = 10;
const MULTIBRANCH_CLASS: &str =
    "org.jenkinsci.plugins.workflow.multibranch.WorkflowMultiBranchProject";
/// Container classes whose children are jobs, walked the same way.
const FOLDER_CLASSES: [&str; 3] = [
    "com.cloudbees.hudson.plugins.folder.Folder",
    MULTIBRANCH_CLASS,
    "jenkins.branch.OrganizationFolder",
];
const CAUSE_FIELDS: &str = "_class,shortDescription,userId,userName,upstreamProject,upstreamBuild";
const REPLAY_CAUSE_FIELDS: &str = "_class,shortDescription,userId";
/// Newest builds searched for a replay; it starts right after the POST.
const REPLAY_SEARCH_DEPTH: u64 = 20;
const BUILD_ACTION_FIELDS: &str = "parameters[_class,name,value],_class,lastBuiltRevision[SHA1,branch[name]],remoteUrls,causes[shortDescription,userId,userName]";
const BUILD_POLL_FIELDS: &str = "number,result,building,timestamp,duration,estimatedDuration,actions[_class,lastBuiltRevision[SHA1,branch[name]],remoteUrls]";
const FOLDER_LEAF_FIELDS: &str = "_class,name,fullName,url,disabled,lastBuild[number,url,result,building,timestamp,duration,estimatedDuration,actions[remoteUrls,lastBuiltRevision[branch[name]]]]";
/// Jenkins reads a config.xml POST as text; without a charset the servlet
/// container decodes it as ISO-8859-1 and corrupts non-ASCII characters.
const XML_CONTENT_TYPE: &str = "application/xml; charset=UTF-8";

fn build_history_fields() -> String {
    format!(
        "number,result,building,timestamp,duration,estimatedDuration,actions[{BUILD_ACTION_FIELDS}]"
    )
}

fn build_details_fields() -> String {
    format!("{},queueId", build_history_fields())
}

/// Build metadata that cannot change once a build has started, so polls
/// skip re-fetching it.
#[derive(Debug, Clone, Default)]
struct StartedBuildMetadata {
    parameters: Option<Vec<BuildParameter>>,
    branch: Option<String>,
    triggered_by: Option<String>,
    queue_id: Option<i64>,
    queue_time_ms: Option<i64>,
}

pub struct JenkinsClient {
    http: Http,
    user: String,
    folder_depth: u64,
    started_builds: Mutex<HashMap<String, StartedBuildMetadata>>,
    /// Builds whose wfapi returned 404: freestyle, or no Stage View plugin.
    builds_without_wfapi: Mutex<HashSet<String>>,
}

/// Which builds `list_build_history` returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryWindow {
    pub offset: u64,
    pub limit: u64,
}

/// What `list_build_history` fetches besides the builds themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryDetail {
    /// Stages and the failed step: one `wfapi` request per build, plus one
    /// per failed build.
    pub stages: bool,
    /// Commits per build, at most this many per change set (plus one, to
    /// tell a truncated set); added to the one history request.
    pub change_limit: Option<u64>,
}

/// `changeSet` (freestyle) and `changeSets` (Pipeline), as `tree=` fields.
fn change_set_tree(limit: u64, include_paths: bool) -> String {
    let mut item_fields = vec![
        "commitId".to_string(),
        "id".to_string(),
        "revision".to_string(),
        "author[fullName]".to_string(),
        "timestamp".to_string(),
        "msg".to_string(),
        "comment".to_string(),
    ];
    if include_paths {
        // Bounded with one lookahead so a huge commit cannot pull an
        // unbounded path graph; the extra entry drives the truncation flag.
        item_fields.push(format!("affectedPaths{{0,{}}}", MAX_CHANGE_PATHS + 1));
    }
    let set_fields = format!("kind,items[{}]{{0,{}}}", item_fields.join(","), limit + 1);
    format!("changeSet[{set_fields}],changeSets[{set_fields}]")
}

/// Every commit ID of each change set, uncapped: IDs alone stay small, and
/// they name the checkout of a set `change_set_tree` cut before its head.
const CHANGE_ID_TREE: &str = "changeSet[items[commitId]],changeSets[items[commitId]]";

pub enum CreateItemSource {
    ConfigXml(String),
    /// An item path Jenkins resolves against the parent; a leading "/"
    /// makes it a full name from the controller root.
    CopyFrom(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputOperation {
    Approve,
    Abort,
}

impl JenkinsClient {
    pub fn new(http: Http, user: &str, folder_depth: Option<u64>) -> JenkinsClient {
        JenkinsClient {
            http,
            user: user.to_string(),
            folder_depth: folder_depth
                .unwrap_or(DEFAULT_FOLDER_DEPTH)
                .min(MAX_FOLDER_DEPTH),
            started_builds: Mutex::new(HashMap::new()),
            builds_without_wfapi: Mutex::new(HashSet::new()),
        }
    }

    fn with_base(&self, path: &str) -> String {
        join_url(self.http.base_url(), path)
    }

    /// `value` resolved against the controller root; unparsable stays as-is.
    pub fn resolve_url(&self, value: &str) -> String {
        let base = format!("{}/", self.http.base_url().trim_end_matches('/'));
        url::Url::parse(&base)
            .and_then(|base| base.join(value))
            .map(|url| url.to_string())
            .unwrap_or_else(|_| value.to_string())
    }

    fn folder_tree(&self, fields: &str) -> String {
        let mut tree = fields.to_string();
        for _ in 0..self.folder_depth {
            tree = format!("{fields},jobs[{tree}]");
        }
        tree
    }

    pub async fn list_jobs(&self) -> Result<Vec<JenkinsJob>, CliError> {
        let url = self.with_base(&format!(
            "api/json?tree=jobs[{}]",
            self.folder_tree(FOLDER_LEAF_FIELDS)
        ));
        let data: ApiJobsResponse = self.http.get_json(&url, "list jobs").await?;
        let Some(items) = data.jobs else {
            return Err(CliError::new(
                ErrorCode::JenkinsInvalidResponse,
                "Unexpected Jenkins response when listing jobs.",
                vec!["Try `jenkins-cli --refresh` again.".to_string()],
            ));
        };
        let leaves = self
            .collect_folder_items(items, FOLDER_LEAF_FIELDS, "jobs")
            .await?;
        let mut jobs = Vec::new();
        let mut seen = HashSet::new();
        for (leaf, is_multibranch) in leaves {
            let Some(job) = normalize_job(&leaf, is_multibranch) else {
                output::print_warning(&format!(
                    "Skipping malformed job entry: {}",
                    describe_raw_job(&leaf)
                ));
                continue;
            };
            if seen.insert(normalize_job_url(&job.url)) {
                jobs.push(job);
            }
        }
        if jobs.is_empty() {
            return Err(CliError::new(
                ErrorCode::JenkinsInvalidResponse,
                "Unexpected Jenkins response: no valid jobs found.",
                vec!["Try `jenkins-cli --refresh` again.".to_string()],
            ));
        }
        Ok(jobs)
    }

    /// Every build an executor runs. A job's `lastBuild` would miss an older
    /// build running beside a newer one, as concurrent Pipeline builds often
    /// do; a Pipeline holds a one-off executor for its whole run, and its
    /// `node` blocks show the same build again.
    pub async fn list_running_builds(&self) -> Result<Vec<RunningBuild>, CliError> {
        let url = self.with_base(
            "computer/api/json?tree=computer[executors[currentExecutable[number,url]],oneOffExecutors[currentExecutable[number,url]]]",
        );
        let payload: ApiComputerResponse = self.http.get_json(&url, "list running builds").await?;
        let Some(computers) = payload.computer else {
            return Err(CliError::new(
                ErrorCode::JenkinsInvalidResponse,
                "Unexpected Jenkins response when listing running builds.",
                vec!["Try again after checking the Jenkins connection.".to_string()],
            ));
        };
        let mut builds = Vec::new();
        let mut seen = HashSet::new();
        let executables = computers.iter().flat_map(|computer| {
            computer
                .executors
                .iter()
                .chain(computer.one_off_executors.iter())
                .flatten()
                .filter_map(|executor| executor.current_executable.as_ref())
        });
        for build in executables.filter_map(normalize_running_build) {
            if seen.insert(normalize_job_url(&build.build_url)) {
                builds.push(build);
            }
        }
        let display = |build: &RunningBuild| {
            build
                .full_job_name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(&build.job_name)
                .to_string()
        };
        builds.sort_by(|left, right| {
            crate::format::locale_compare(&display(left), &display(right))
                .then(left.build_number.cmp(&right.build_number))
        });
        Ok(builds)
    }

    /// Walks folders depth-first, fetching ones Jenkins truncated at the
    /// folder depth, and returns each leaf paired with whether its direct
    /// parent is a multibranch project.
    async fn collect_folder_items(
        &self,
        items: Vec<ApiJob>,
        leaf_fields: &str,
        label: &str,
    ) -> Result<Vec<(ApiJob, bool)>, CliError> {
        let mut stack: Vec<(ApiJob, bool)> =
            items.into_iter().rev().map(|item| (item, false)).collect();
        let mut leaves = Vec::new();
        while let Some((item, parent_is_multibranch)) = stack.pop() {
            let is_folder = item
                .class
                .as_deref()
                .is_some_and(|class| FOLDER_CLASSES.contains(&class));
            if !is_folder {
                leaves.push((item, parent_is_multibranch));
                continue;
            }
            let is_multibranch = item.class.as_deref() == Some(MULTIBRANCH_CLASS);
            let children = if let Some(children) = item.jobs {
                children
            } else if let Some(folder_url) = &item.url {
                let url = join_url(
                    folder_url,
                    &format!("api/json?tree=jobs[{}]", self.folder_tree(leaf_fields)),
                );
                let name = item
                    .full_name
                    .clone()
                    .or_else(|| item.name.clone())
                    .unwrap_or_else(|| folder_url.clone());
                let data: ApiJobsResponse = self
                    .http
                    .get_json(&url, &format!("list {label} in folder {name}"))
                    .await?;
                data.jobs.unwrap_or_default()
            } else {
                continue;
            };
            stack.extend(
                children
                    .into_iter()
                    .rev()
                    .map(|child| (child, is_multibranch)),
            );
        }
        Ok(leaves)
    }

    pub async fn get_job_disabled(&self, job_url: &str) -> Result<Option<bool>, CliError> {
        let data: ApiJobStatusResponse = self
            .http
            .get_json(
                &join_url(job_url, "api/json?tree=disabled"),
                "fetch job state",
            )
            .await?;
        Ok(data.disabled)
    }

    /// The job's last build with its full metadata, plus `disabled`.
    pub async fn get_job_status(&self, job_url: &str) -> Result<BuildStatus, CliError> {
        let url = join_url(
            job_url,
            "api/json?tree=disabled,lastBuild[number,result,building,timestamp,duration,estimatedDuration]",
        );
        let data: ApiJobStatusResponse = self.http.get_json(&url, "fetch job status").await?;
        let Some(last) = data.last_build.ok_or_else(|| not_a_job(job_url))? else {
            return Ok(BuildStatus {
                disabled: data.disabled,
                ..BuildStatus::default()
            });
        };
        // Server URLs may name a different controller, so request targets
        // come from the validated job URL.
        let build_url = is_build_number(last.number)
            .then(|| join_url(job_url, &format!("{}/", last.number.unwrap_or_default())));
        let (details, pipeline) = match &build_url {
            Some(url) => {
                let (details, pipeline) = futures_util::future::join(
                    self.get_build_details(url),
                    self.get_pipeline_info(url, false),
                )
                .await;
                (details, pipeline?)
            }
            None => (None, None),
        };
        let queue_time_ms = self
            .resolve_queue_time_ms(
                pipeline.as_ref(),
                details.as_ref().and_then(|d| d.queue_id),
                last.timestamp,
            )
            .await;
        let metadata = extract_build_metadata(details.as_ref());
        Ok(BuildStatus {
            disabled: data.disabled,
            build_number: last.number,
            build_url,
            result: last.result.flatten(),
            building: last.building.unwrap_or(false),
            timestamp_ms: last.timestamp,
            duration_ms: last.duration,
            estimated_duration_ms: last.estimated_duration,
            queue_time_ms,
            parameters: metadata.parameters,
            branch: metadata.branch,
            revisions: metadata.revisions,
            stages: pipeline.and_then(|p| p.stages),
            triggered_by: metadata.triggered_by,
            failure: None,
            change_sets: None,
        })
    }

    pub async fn get_job_config_xml(&self, job_url: &str) -> Result<String, CliError> {
        let context = "fetch job config";
        let headers = vec![("Authorization".to_string(), self.http.authorization()?)];
        let response = self
            .http
            .send(&SendRequest {
                method: Method::GET,
                url: join_url(job_url, "config.xml").to_string(),
                headers,
                body: None,
                redirects: Redirects::Follow,
                retries: self.http.default_retries(),
                context: context.to_string(),
            })
            .await?;
        if !response.status().is_success() {
            return Err(self.http.http_error(response, context).await);
        }
        response
            .text()
            .await
            .map_err(|_| network_read_error(context))
    }

    /// Replacing the whole config is idempotent, so the transport retry stays.
    pub async fn update_job_config_xml(
        &self,
        job_url: &str,
        config_xml: &str,
    ) -> Result<(), CliError> {
        let context = "update job config";
        let request = PostRequest {
            url: join_url(job_url, "config.xml"),
            context: context.to_string(),
            body: Some(config_xml.to_string()),
            content_type: Some(XML_CONTENT_TYPE.to_string()),
            // A followed login redirect would end in a 200 page, not an update.
            redirects: Redirects::Manual,
        };
        let response = self.http.post(&request, WriteKind::Idempotent).await?;
        if response.status().is_redirection() {
            return Err(login_redirect_error(context));
        }
        if !response.status().is_success() {
            return Err(self.http.http_error(response, context).await);
        }
        // Jenkins accepts a config with an empty reply; a page came from a proxy.
        if !response.text().await.unwrap_or_default().trim().is_empty() {
            return Err(CliError::new(
                ErrorCode::JenkinsInvalidResponse,
                format!("Unexpected Jenkins response while trying to {context}: received a page instead of an empty reply."),
                vec!["A login page or proxy probably intercepted the request. Check the controller URL and credentials with `auth status`.".to_string()],
            ));
        }
        Ok(())
    }

    /// Creation is not idempotent: a transport retry after Jenkins committed
    /// the item would misreport success as a duplicate-name error.
    pub async fn create_item(
        &self,
        name: &str,
        parent_url: Option<&str>,
        source: CreateItemSource,
    ) -> Result<String, CliError> {
        let context = "create item";
        let parent = parent_url.unwrap_or(self.http.base_url()).to_string();
        let mut url = parse_url(&join_url(&parent, "createItem"))?;
        let (body, content_type) = {
            let mut query = url.query_pairs_mut();
            query.append_pair("name", name);
            match source {
                CreateItemSource::CopyFrom(from) => {
                    query.append_pair("mode", "copy");
                    query.append_pair("from", &from);
                    (None, None)
                }
                CreateItemSource::ConfigXml(xml) => (Some(xml), Some(XML_CONTENT_TYPE.to_string())),
            }
        };
        let request = PostRequest {
            url: url.to_string(),
            context: context.to_string(),
            body,
            content_type,
            redirects: Redirects::Follow,
        };
        let response = self.http.post(&request, WriteKind::NonIdempotent).await?;
        if !response.status().is_success() {
            return Err(self.http.http_error(response, context).await);
        }
        Ok(join_url(
            &parent,
            &format!("job/{}/", encode_uri_component(name)),
        ))
    }

    /// Jenkins will not build a copied job until it is saved once. Re-sending
    /// the job's own description is the smallest save the HTTP API offers. A
    /// copied folder copies its jobs, and each of those is held too. Returns
    /// the URLs of jobs Jenkins still holds afterwards.
    pub async fn release_copied_item(&self, item_url: &str) -> Result<Vec<String>, CliError> {
        let mut held = Vec::new();
        let mut pending = vec![item_url.to_string()];
        while let Some(url) = pending.pop() {
            let state = self.read_copied_state(&url).await?;
            if let Some(jobs) = state.jobs {
                pending.extend(jobs.into_iter().rev().filter_map(|job| job.url));
                continue;
            }
            // A disabled copy stays disabled.
            if state.buildable != Some(false) || state.disabled == Some(true) {
                continue;
            }
            let context = "save the copied job";
            // Without the parameter Jenkins sets the description to null, so
            // it is sent only when the copy has one. Saving the same
            // description again is idempotent, so the transport retry stays.
            let (body, content_type) = match state.description.flatten() {
                Some(description) => (
                    Some(form_body(&[("description", description.as_str())])),
                    Some("application/x-www-form-urlencoded; charset=UTF-8".to_string()),
                ),
                None => (None, None),
            };
            let request = PostRequest {
                url: join_url(&url, "submitDescription"),
                context: context.to_string(),
                body,
                content_type,
                // Jenkins answers with a redirect to the job; the re-read
                // below proves the save.
                redirects: Redirects::Manual,
            };
            let response = self.http.post(&request, WriteKind::Idempotent).await?;
            if !response.status().is_success() && !response.status().is_redirection() {
                return Err(self.http.http_error(response, context).await);
            }
            if self.read_copied_state(&url).await?.buildable != Some(true) {
                held.push(url);
            }
        }
        Ok(held)
    }

    async fn read_copied_state(&self, item_url: &str) -> Result<CopiedItemState, CliError> {
        self.http
            .get_json(
                &join_url(
                    item_url,
                    "api/json?tree=buildable,disabled,description,jobs[url]",
                ),
                "save the copied job",
            )
            .await
    }

    pub async fn get_job_parameter_definitions(
        &self,
        job_url: &str,
    ) -> Result<Vec<JobParameterDefinition>, CliError> {
        let url = join_url(
            job_url,
            "api/json?tree=property[_class,parameterDefinitions[_class,type,name,description,defaultValue,defaultParameterValue[value],choices]]",
        );
        let data: ApiJobParametersResponse =
            self.http.get_json(&url, "fetch job parameters").await?;
        Ok(normalize_job_parameter_definitions(&data))
    }

    /// One build's status. Polls re-send only fields that can still change;
    /// parameters, causes and queue wait are fixed once the build started.
    pub async fn get_build_status(&self, build_url: &str) -> Result<BuildStatus, CliError> {
        let known = self.started_build(build_url);
        let fields = if known.is_some() {
            BUILD_POLL_FIELDS.to_string()
        } else {
            build_details_fields()
        };
        let details_url = join_url(build_url, &format!("api/json?tree={fields}"));
        let (details, pipeline) = futures_util::future::join(
            self.http
                .get_json::<ApiBuild>(&details_url, "fetch build status"),
            self.get_pipeline_info(build_url, false),
        )
        .await;
        let details = details?;
        let pipeline = pipeline?;
        let metadata = match known {
            None => {
                let extracted = extract_build_metadata(Some(&details));
                let queue_time_ms = self
                    .resolve_queue_time_ms(pipeline.as_ref(), details.queue_id, details.timestamp)
                    .await;
                StartedBuildMetadata {
                    parameters: extracted.parameters,
                    branch: extracted.branch,
                    triggered_by: extracted.triggered_by,
                    queue_id: details.queue_id,
                    queue_time_ms,
                }
            }
            // A failed lookup must not stick: retry until the wait is known.
            Some(mut known) if known.queue_time_ms.is_none() => {
                known.queue_time_ms = self
                    .resolve_queue_time_ms(pipeline.as_ref(), known.queue_id, details.timestamp)
                    .await;
                known
            }
            Some(known) => known,
        };
        self.started_builds
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(build_url.to_string(), metadata.clone());
        Ok(BuildStatus {
            build_number: details.number,
            build_url: Some(build_url.to_string()),
            result: details.result.clone().flatten(),
            building: details.building.unwrap_or(false),
            timestamp_ms: details.timestamp,
            duration_ms: details.duration,
            estimated_duration_ms: details.estimated_duration,
            queue_time_ms: metadata.queue_time_ms,
            parameters: metadata.parameters,
            branch: metadata.branch,
            // Checkout evidence appears mid-build, so it is read every poll.
            revisions: Some(extract_git_revisions(details.actions.as_ref())),
            stages: pipeline.and_then(|p| p.stages),
            triggered_by: metadata.triggered_by,
            disabled: None,
            failure: None,
            change_sets: None,
        })
    }

    fn started_build(&self, build_url: &str) -> Option<StartedBuildMetadata> {
        self.started_builds
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(build_url)
            .cloned()
    }

    pub async fn list_build_history(
        &self,
        job_url: &str,
        window: HistoryWindow,
        detail: HistoryDetail,
    ) -> Result<BuildHistoryPage, CliError> {
        let limit = if window.limit > 0 { window.limit } else { 5 };
        let offset = window.offset;
        // Jenkins ranges use an exclusive end; one lookahead build drives
        // `has_next` and is what the last build on the page is compared
        // with. `lastBuild` is unaffected by the range and detects whether
        // the controller honoured it.
        let range_end = offset + limit + 1;
        let mut build_fields = build_history_fields();
        if let Some(change_limit) = detail.change_limit {
            build_fields = format!("{build_fields},{}", change_set_tree(change_limit, false));
        }
        let url = join_url(
            job_url,
            &format!(
                "api/json?tree=builds[{build_fields}]{{{offset},{range_end}}},lastBuild[number],firstBuild[number]"
            ),
        );
        let payload: ApiBuildsResponse = self.http.get_json(&url, "list build history").await?;
        let raw = payload.builds.ok_or_else(|| not_a_job(job_url))?;
        // A controller or proxy that ignores the range returns the whole
        // newest-first list, which must be windowed here or every offset
        // would show page one.
        let last_number = payload.last_build.and_then(|b| b.number);
        let range_ignored = (offset > 0
            && !raw.is_empty()
            && last_number.is_some()
            && raw[0].number == last_number)
            || raw.len() as u64 > limit + 1;
        let windowed: Vec<ApiBuild> = if range_ignored {
            raw.into_iter().skip(offset as usize).collect()
        } else {
            raw
        };
        // Window and lookahead are split before normalizing: a malformed
        // entry dropped by the filter must not hide the next page.
        let normalize = |build: &ApiBuild| normalize_history_entry(build, job_url);
        let mut page: Vec<BuildStatus> = windowed
            .iter()
            .take(limit as usize)
            .filter_map(normalize)
            .collect();
        let shown = page.len();
        page.extend(windowed.get(limit as usize).and_then(normalize));
        if let Some(change_limit) = detail.change_limit {
            // Only the shown builds: the lookahead's commits are never output.
            self.attribute_cut_change_sets(
                job_url,
                offset,
                range_end,
                &mut page[..shown],
                change_limit,
            )
            .await?;
        }
        link_previous_revisions(&mut page);
        page.truncate(shown);
        let builds: Vec<BuildStatus> = if detail.stages {
            stream::iter(page)
                .map(|mut entry| async move {
                    let url = entry.build_url.clone().unwrap_or_default();
                    if let Some(pipeline) = self.get_pipeline_info(&url, true).await? {
                        if pipeline.stages.is_some() {
                            entry.stages = pipeline.stages;
                        }
                        if pipeline.failure.is_some() {
                            entry.failure = pipeline.failure;
                        }
                    }
                    Ok::<BuildStatus, CliError>(entry)
                })
                .buffered(JENKINS_READ_LIMIT)
                .try_collect()
                .await?
        } else {
            page
        };
        Ok(BuildHistoryPage {
            builds,
            oldest_retained_build: payload.first_build.and_then(|b| b.number),
            offset,
            limit,
            has_next: windowed.len() as u64 > limit,
            has_previous: offset > 0,
        })
    }

    /// Resolves a permalink such as `lastSuccessfulBuild` to one build.
    pub async fn get_permalink_build(
        &self,
        job_url: &str,
        permalink: BuildPermalink,
    ) -> Result<Option<BuildReference>, CliError> {
        let name = permalink.as_str();
        let url = join_url(job_url, &format!("api/json?tree={name}[number]"));
        let payload: HashMap<String, Option<ApiBuildNumber>> = self
            .http
            .get_json::<serde_json::Map<String, serde_json::Value>>(&url, &format!("fetch {name}"))
            .await?
            .into_iter()
            .map(|(key, value)| (key, serde_json::from_value(value).ok()))
            .collect();
        let number = payload.get(name).cloned().flatten().and_then(|b| b.number);
        Ok(is_build_number(number).then(|| {
            let number = number.unwrap_or_default();
            BuildReference {
                build_url: join_url(job_url, &format!("{number}/")),
                build_number: number,
            }
        }))
    }

    pub async fn get_last_build(
        &self,
        job_url: &str,
    ) -> Result<Option<LastBuildSummary>, CliError> {
        let url = join_url(job_url, "api/json?tree=lastBuild[number,building,result]");
        let payload: ApiJobStatusResponse = self.http.get_json(&url, "fetch last build").await?;
        let last = payload.last_build.ok_or_else(|| not_a_job(job_url))?;
        let Some(last) = last.filter(|b| is_build_number(b.number)) else {
            return Ok(None);
        };
        let number = last.number.unwrap_or_default();
        Ok(Some(LastBuildSummary {
            build_url: join_url(job_url, &format!("{number}/")),
            build_number: number,
            building: last.building.unwrap_or(false),
            result: last.result.flatten(),
        }))
    }

    pub async fn get_build_changes(
        &self,
        build_url: &str,
        limit: u64,
        include_paths: bool,
    ) -> Result<BuildChangesReport, CliError> {
        let url = join_url(
            build_url,
            &format!(
                "api/json?tree=number,actions[_class,lastBuiltRevision[SHA1,branch[name]],remoteUrls,causes[{CAUSE_FIELDS}]],{}",
                change_set_tree(limit, include_paths)
            ),
        );
        let context = "fetch build changes";
        let response = self.http.get(&url, context).await?;
        if !response.status().is_success() {
            return Err(self.http.http_error(response, context).await);
        }
        let body = response.bytes().await.map_err(|error| {
            invalid_json(context)
                .caused_by_detail(format!("reqwest::Error: {}", error_chain(&error)))
        })?;
        // Not JSON at all is an invalid response; JSON of the wrong shape is
        // malformed change data.
        serde_json::from_slice::<serde::de::IgnoredAny>(&body).map_err(|error| {
            invalid_json(context).caused_by_detail(format!("serde_json::Error: {error}"))
        })?;
        let payload = parse_build_changes(&body)?;
        let mut report = normalize_build_changes(&payload, build_url, include_paths);
        let revisions = extract_git_revisions(payload.actions.as_ref());
        if cut_before_head(&report.change_sets, &revisions, limit) {
            let url = join_url(build_url, &format!("api/json?tree={CHANGE_ID_TREE}"));
            let full: ApiBuildChangesResponse =
                self.http.get_json(&url, "fetch build commit ids").await?;
            attribute_change_sets(
                &mut report.change_sets,
                &revisions,
                &change_set_ids(full.change_set.as_ref(), full.change_sets.as_ref()),
            );
        }
        Ok(report)
    }

    /// One request for the page's full commit IDs, only when a build's set
    /// was cut before its head.
    async fn attribute_cut_change_sets(
        &self,
        job_url: &str,
        offset: u64,
        range_end: u64,
        page: &mut [BuildStatus],
        change_limit: u64,
    ) -> Result<(), CliError> {
        let is_cut = |entry: &BuildStatus| match (&entry.change_sets, &entry.revisions) {
            (Some(sets), Some(revisions)) => cut_before_head(sets, revisions, change_limit),
            _ => false,
        };
        if !page.iter().any(is_cut) {
            return Ok(());
        }
        let url = join_url(
            job_url,
            &format!("api/json?tree=builds[number,{CHANGE_ID_TREE}]{{{offset},{range_end}}}"),
        );
        let full: ApiBuildsResponse = self.http.get_json(&url, "list build commit ids").await?;
        for build in full.builds.into_iter().flatten() {
            let Some(entry) = page
                .iter_mut()
                .find(|entry| entry.build_number.is_some() && entry.build_number == build.number)
            else {
                continue;
            };
            if let (Some(sets), Some(revisions)) = (entry.change_sets.as_mut(), &entry.revisions) {
                attribute_change_sets(
                    sets,
                    revisions,
                    &change_set_ids(build.change_set.as_ref(), build.change_sets.as_ref()),
                );
            }
        }
        Ok(())
    }

    pub async fn list_artifacts(&self, build_url: &str) -> Result<BuildArtifacts, CliError> {
        let url = join_url(
            build_url,
            "api/json?tree=artifacts[fileName,relativePath],number",
        );
        let data: ApiArtifactsResponse = self.http.get_json(&url, "list build artifacts").await?;
        Ok(BuildArtifacts {
            build_number: data.number,
            build_url: build_url.to_string(),
            artifacts: data
                .artifacts
                .unwrap_or_default()
                .iter()
                .filter_map(normalize_artifact)
                .collect(),
        })
    }

    pub async fn get_test_report(
        &self,
        build_url: &str,
        include_failures: bool,
        build_number: Option<i64>,
        build_result: Option<String>,
    ) -> Result<BuildTestReport, CliError> {
        let report_url = join_url(build_url, "testReport/");
        let suite_fields =
            "suites[name,cases[className,name,status,duration,errorDetails,errorStackTrace]]";
        let fields = if include_failures {
            format!(
                "failCount,passCount,skipCount,totalCount,duration,{suite_fields},childReports[result[{suite_fields}]]"
            )
        } else {
            "failCount,passCount,skipCount,totalCount,duration".to_string()
        };
        let mut url = parse_url(&join_url(&report_url, "api/json"))?;
        url.query_pairs_mut().append_pair("tree", &fields);
        let response = self
            .http
            .get(url.as_str(), "fetch test report")
            .await
            .map_err(|error| {
                CliError::new(
                    ErrorCode::TestReportTransportError,
                    error.message.clone(),
                    error.hints.clone(),
                )
                .caused_by(error)
            })?;
        let status = response.status().as_u16();
        match status {
            401 | 403 => {
                return Err(CliError::new(
                    ErrorCode::TestReportPermissionDenied,
                    "Jenkins denied access to this build's test report.",
                    vec!["Ask a Jenkins administrator for permission to read the build and its test results.".to_string()],
                ));
            }
            404 | 410 => {
                if self.is_test_report_capability_unavailable().await {
                    return Err(test_report_unavailable());
                }
                return Err(CliError::new(
                    ErrorCode::TestReportNotFound,
                    "No test report was published for this build.",
                    vec!["Confirm the build completed and a compatible Jenkins test publisher archived its results.".to_string()],
                ));
            }
            405 | 501 => return Err(test_report_unavailable()),
            _ => {}
        }
        if !response.status().is_success() {
            return Err(CliError::new(
                ErrorCode::TestReportTransportError,
                format!("Jenkins returned HTTP {status} while trying to fetch the test report."),
                vec!["Try again, or check the Jenkins server logs.".to_string()],
            ));
        }
        let body = response
            .bytes()
            .await
            .map_err(|_| malformed_test_report())?;
        let payload: ApiTestReport =
            serde_json::from_slice(&body).map_err(|_| malformed_test_report())?;
        normalize_test_report(
            &payload,
            TestReportContext {
                build_url: build_url.to_string(),
                build_number,
                build_result,
                report_url,
                include_failures,
            },
        )
    }

    async fn is_test_report_capability_unavailable(&self) -> bool {
        #[derive(serde::Deserialize)]
        struct Plugin {
            #[serde(rename = "shortName", default, deserialize_with = "lenient")]
            short_name: Option<String>,
            #[serde(default, deserialize_with = "lenient")]
            active: Option<bool>,
        }
        #[derive(serde::Deserialize)]
        struct Plugins {
            #[serde(default, deserialize_with = "lenient_list")]
            plugins: Option<Vec<Plugin>>,
        }
        let url = self.with_base("pluginManager/api/json?tree=plugins[shortName,active]");
        let Ok(response) = self
            .http
            .get_once(&url, "check test report capability")
            .await
        else {
            return false;
        };
        if !response.status().is_success() {
            return false;
        }
        match read_json::<Plugins>(response, "check test report capability").await {
            Ok(Plugins {
                plugins: Some(plugins),
            }) => !plugins
                .iter()
                .any(|p| p.short_name.as_deref() == Some("junit") && p.active == Some(true)),
            _ => false,
        }
    }

    /// Streams one artifact to `dest_path` and returns the bytes written.
    /// Retries stay off and the deadline covers only the response headers,
    /// so a large download is never aborted or restarted mid-stream.
    pub async fn download_artifact(
        &self,
        build_url: &str,
        relative_path: &str,
        dest_path: &Path,
    ) -> Result<u64, CliError> {
        let encoded: Vec<String> = relative_path.split('/').map(encode_uri_component).collect();
        let url = join_url(build_url, &format!("artifact/{}", encoded.join("/")));
        let context = format!("download artifact {relative_path}");
        let headers = vec![("Authorization".to_string(), self.http.authorization()?)];
        let mut response = self
            .http
            .send(&SendRequest {
                method: Method::GET,
                url: url.to_string(),
                headers,
                body: None,
                redirects: Redirects::Follow,
                retries: 0,
                context: context.to_string(),
            })
            .await?;
        if !response.status().is_success() {
            return Err(self.http.http_error(response, &context).await);
        }
        let write_error = |error: std::io::Error| {
            CliError::new(
                ErrorCode::UnexpectedError,
                format!("Unable to write {}: {error}", dest_path.display()),
                vec![],
            )
        };
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent).map_err(write_error)?;
        }
        // Truncating create replaces any earlier file completely.
        let mut file = std::fs::File::create(dest_path).map_err(write_error)?;
        let mut written = 0u64;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| network_read_error(&context))?
        {
            file.write_all(&chunk).map_err(write_error)?;
            written += chunk.len() as u64;
        }
        file.flush().map_err(write_error)?;
        Ok(written)
    }

    pub async fn get_queue_build(
        &self,
        queue_url: &str,
    ) -> Result<Option<QueueBuildReference>, CliError> {
        let Some(item) = self.get_queue_item(queue_url).await? else {
            return Ok(None);
        };
        let number = item.executable.and_then(|e| e.number);
        // Only the job path identifies the task; its origin and context path
        // may reflect a different configured root URL.
        let job_path = item
            .task
            .and_then(|task| task.url)
            .and_then(|url| url::Url::parse(&url).ok())
            .and_then(|url| queue_task_job_path(url.path()));
        Ok(Some(QueueBuildReference {
            build_url: match (&job_path, is_build_number(number)) {
                (Some(path), true) => {
                    Some(self.with_base(&format!("{path}/{}/", number.unwrap_or_default())))
                }
                _ => None,
            },
            build_number: number.filter(|n| *n > 0),
            cancelled: item.cancelled == Some(true),
        }))
    }

    pub async fn list_queue_items(&self) -> Result<Vec<QueueItemSummary>, CliError> {
        let url = self.with_base(
            "queue/api/json?tree=items[id,url,why,inQueueSince,blocked,buildable,stuck,cancelled,task[name,url]]",
        );
        let payload: ApiQueueItemsResponse = self.http.get_json(&url, "list queue items").await?;
        Ok(payload
            .items
            .unwrap_or_default()
            .into_iter()
            .filter(|item| item.id.is_some() && item.cancelled != Some(true))
            .map(|item| {
                let id = item.id.unwrap_or_default();
                QueueItemSummary {
                    id,
                    queue_url: match &item.url {
                        Some(url) if !url.is_empty() => self.resolve_url(url),
                        _ => self.with_base(&format!("queue/item/{id}/")),
                    },
                    job_name: item.task.as_ref().and_then(|t| t.name.clone()),
                    job_url: item.task.as_ref().and_then(|t| t.url.clone()),
                    reason: item.why,
                    in_queue_since: item.in_queue_since,
                    blocked: item.blocked,
                    buildable: item.buildable,
                    stuck: item.stuck,
                }
            })
            .collect())
    }

    pub async fn list_nodes(&self) -> Result<NodesSummary, CliError> {
        let url = self.with_base(
            "computer/api/json?tree=busyExecutors,totalExecutors,computer[displayName,offline,temporarilyOffline,offlineCauseReason,numExecutors,assignedLabels[name],executors[currentExecutable[url]],oneOffExecutors[currentExecutable[url]]]",
        );
        let payload: ApiComputerResponse = self.http.get_json(&url, "list nodes").await?;
        let nodes: Vec<NodeSummary> = payload
            .computer
            .unwrap_or_default()
            .iter()
            .map(normalize_node_summary)
            .collect();
        let offline_nodes = nodes
            .iter()
            .filter(|n| n.offline || n.temporarily_offline)
            .count();
        Ok(NodesSummary {
            total_nodes: nodes.len(),
            offline_nodes,
            busy_executors: payload
                .busy_executors
                .unwrap_or_else(|| nodes.iter().map(|n| n.busy_executors).sum()),
            total_executors: payload
                .total_executors
                .unwrap_or_else(|| nodes.iter().map(|n| n.total_executors).sum()),
            nodes,
        })
    }

    /// `false` when the queue item is already gone.
    pub async fn cancel_queue_item(&self, queue_url: &str) -> Result<bool, CliError> {
        match self.get_queue_item(queue_url).await? {
            Some(ApiQueueItem { id: Some(id), .. }) => {
                self.cancel_queue_item_by_id(id).await?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub async fn cancel_queue_item_by_id(&self, queue_id: i64) -> Result<(), CliError> {
        if queue_id <= 0 {
            return Err(CliError::usage(
                "Invalid queue id.",
                vec!["Provide a valid queue item id (e.g. 123).".to_string()],
            ));
        }
        let url = self.with_base(&format!("queue/cancelItem?id={queue_id}"));
        self.http
            .post_idempotent_ok(&PostRequest::new(url, "cancel queue item"))
            .await
    }

    pub async fn stop_build(&self, build_url: &str) -> Result<(), CliError> {
        self.http
            .post_idempotent_ok(&PostRequest::new(join_url(build_url, "stop"), "stop build"))
            .await
    }

    /// The Pipeline `input` steps waiting on a build. Every failure is
    /// explicit: a 404 means the build cannot expose inputs, and a login
    /// redirect or HTML page is never read as "no pending inputs".
    pub async fn list_pending_input_actions(
        &self,
        build_url: &str,
    ) -> Result<Vec<PendingInputAction>, CliError> {
        let context = "fetch pending input actions";
        let headers = self.http.json_headers()?;
        let response = self
            .http
            .send(&SendRequest {
                method: Method::GET,
                url: join_url(build_url, "wfapi/pendingInputActions").to_string(),
                headers,
                body: None,
                redirects: Redirects::Manual,
                retries: self.http.default_retries(),
                context: context.to_string(),
            })
            .await?;
        if response.status().is_redirection() {
            return Err(login_redirect_error(context));
        }
        if response.status() == StatusCode::NOT_FOUND {
            return Err(CliError::new(
                ErrorCode::PipelineInputUnsupported,
                format!("Jenkins returned HTTP 404 while trying to {context}; this build does not expose Pipeline input actions."),
                vec!["Pending inputs require a Pipeline build on a controller with the Pipeline REST API (pipeline-rest-api) and Pipeline Input Step plugins.".to_string()],
            ));
        }
        if !response.status().is_success() {
            return Err(self.http.http_error(response, context).await);
        }
        let content_type = header_text(response.headers(), "content-type")
            .unwrap_or_default()
            .to_lowercase();
        let body = response.text().await.unwrap_or_default();
        if is_html_body(&content_type, &body) {
            return Err(CliError::new(
                ErrorCode::PipelineInputInvalidResponse,
                format!("Unexpected Jenkins response while trying to {context}: received an HTML page instead of JSON."),
                vec!["A login page or proxy probably intercepted the request. Check the controller URL and credentials with `auth status`.".to_string()],
            ));
        }
        let data: serde_json::Value = serde_json::from_str(&body).map_err(|_| {
            CliError::new(
                ErrorCode::PipelineInputInvalidResponse,
                format!("Invalid JSON response while trying to {context}."),
                vec!["Try again, or verify your Jenkins server is healthy.".to_string()],
            )
        })?;
        let serde_json::Value::Array(entries) = data else {
            return Err(CliError::new(
                ErrorCode::PipelineInputInvalidResponse,
                format!(
                    "Unexpected Jenkins response while trying to {context}: expected a JSON array."
                ),
                vec![],
            ));
        };
        let entries: Vec<ApiPendingInputAction> = entries
            .into_iter()
            .filter_map(|entry| serde_json::from_value(entry).ok())
            .collect();
        Ok(normalize_pending_input_actions(&entries, build_url))
    }

    /// Approves or aborts one pending input through the URL Jenkins gave.
    /// Sent once: an approval must never be submitted twice.
    pub async fn submit_pending_input(
        &self,
        url: &str,
        operation: InputOperation,
    ) -> Result<PostSubmission, CliError> {
        match operation {
            // `wfapi/inputSubmit` parses a `json` form field; an empty object
            // is the parameterless approval.
            InputOperation::Approve => {
                self.http
                    .submit_once(
                        url,
                        "approve pending input",
                        Some(form_body(&[("json", "{}")])),
                        None,
                    )
                    .await
            }
            InputOperation::Abort => {
                self.http
                    .submit_once(url, "abort pending input", None, None)
                    .await
            }
        }
    }

    /// The scripts a Pipeline build ran, from its Replay page: the only
    /// place Jenkins exposes them over HTTP.
    pub async fn get_replay_scripts(&self, build_url: &str) -> Result<ReplayScripts, CliError> {
        let context = "open the replay page";
        let replay_url = join_url(build_url, "replay/");
        let headers = vec![
            ("Authorization".to_string(), self.http.authorization()?),
            ("Accept".to_string(), "text/html".to_string()),
        ];
        // A login redirect must surface as such, not as a page without scripts.
        let response = self
            .http
            .send(&SendRequest {
                method: Method::GET,
                url: replay_url.to_string(),
                headers,
                body: None,
                redirects: Redirects::Manual,
                retries: self.http.default_retries(),
                context: context.to_string(),
            })
            .await?;
        if response.status().is_redirection() {
            return Err(login_redirect_error(context));
        }
        if response.status() == StatusCode::NOT_FOUND {
            // A missing build and a build without a Replay page both 404.
            self.assert_build_exists(build_url).await?;
            return Err(CliError::new(
                ErrorCode::ReplayUnavailable,
                format!("Build {build_url} has no Replay page."),
                vec!["Replay works only for Pipeline builds, of a job that is enabled, with the Job/Build permission.".to_string()],
            ));
        }
        if !response.status().is_success() {
            return Err(self.http.http_error(response, context).await);
        }
        let page = response.text().await.unwrap_or_default();
        if let Some(scripts) = parse_replay_page(&page) {
            return Ok(scripts);
        }
        static REBUILD_FORM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r#"(?i)<form\b[^>]*\baction="rebuild""#).unwrap()
        });
        if REBUILD_FORM.is_match(&page) {
            // Jenkins offers only an unchanged rebuild when it will not replay.
            return Err(CliError::new(
                ErrorCode::ReplayPermissionDenied,
                format!("Jenkins does not allow replaying {build_url} with an edited script."),
                vec![
                    "Replay needs the Run/Replay permission, which Job/Configure implies. A Pipeline that runs outside the Groovy sandbox also needs Overall/Administer.".to_string(),
                    "A build whose script never compiled cannot be replayed either; replay a build that ran.".to_string(),
                ],
            ));
        }
        Err(CliError::new(
            ErrorCode::JenkinsInvalidResponse,
            format!("Jenkins did not return a Replay page while trying to {context}."),
            vec![format!("Open {replay_url} in a browser to check.")],
        ))
    }

    /// Starts a new build of `build_url` with the given scripts. A replay is
    /// not idempotent, so it is sent once. Jenkins answers success with a
    /// redirect to the job and does not say which build it queued.
    pub async fn replay_build(
        &self,
        build_url: &str,
        job_url: &str,
        scripts: &ReplayScripts,
    ) -> Result<PostSubmission, CliError> {
        // Stapler reads the whole form from the `json` field. A loaded script
        // left out keeps its original text.
        let mut form = serde_json::Map::new();
        for (name, script) in &scripts.loaded_scripts {
            form.insert(name.clone(), serde_json::Value::String(script.clone()));
        }
        form.insert(
            "mainScript".to_string(),
            serde_json::Value::String(scripts.main_script.clone()),
        );
        let json = serde_json::Value::Object(form).to_string();
        self.http
            .submit_once(
                &join_url(build_url, "replay/run"),
                "replay build",
                Some(form_body(&[("json", json.as_str())])),
                Some(job_url),
            )
            .await
    }

    /// The build a replay of `source_build_number` by this user started after
    /// `after_build_number`, or its queue item newer than `after_queue_id`.
    /// Simultaneous replays of the same build by the same user cannot be
    /// told apart.
    pub async fn find_replayed_build(
        &self,
        job_url: &str,
        source_build_number: i64,
        after_build_number: i64,
        after_queue_id: i64,
    ) -> Result<Option<TriggerBuildResult>, CliError> {
        let builds: ApiBuildsResponse = self
            .http
            .get_json(
                &join_url(
                    job_url,
                    &format!(
                        "api/json?tree=builds[number,actions[causes[{REPLAY_CAUSE_FIELDS}]]]{{0,{REPLAY_SEARCH_DEPTH}}}"
                    ),
                ),
                "list build history",
            )
            .await?;
        let started = builds
            .builds
            .unwrap_or_default()
            .into_iter()
            .filter(|build| {
                is_build_number(build.number)
                    && build.number.unwrap_or_default() > after_build_number
                    && is_replay_by(build.actions.as_ref(), source_build_number, &self.user)
            })
            .filter_map(|build| build.number)
            .min();
        if let Some(number) = started {
            return Ok(Some(TriggerBuildResult {
                job_url: Some(job_url.to_string()),
                build_url: Some(join_url(job_url, &format!("{number}/"))),
                build_number: Some(number),
                ..TriggerBuildResult::default()
            }));
        }
        let queue: ApiQueueItemsResponse = self
            .http
            .get_json(
                &self.with_base(&format!(
                    "queue/api/json?tree=items[id,task[url],actions[causes[{REPLAY_CAUSE_FIELDS}]]]"
                )),
                "list queue items",
            )
            .await?;
        let job_path = url_path(job_url, None);
        let queued = queue
            .items
            .unwrap_or_default()
            .into_iter()
            .filter(|item| {
                item.id.is_some_and(|id| id > after_queue_id)
                    && job_path.is_some()
                    && item
                        .task
                        .as_ref()
                        .and_then(|t| t.url.as_deref())
                        .and_then(|url| url_path(url, None))
                        == job_path
                    && is_replay_by(item.actions.as_ref(), source_build_number, &self.user)
            })
            .filter_map(|item| item.id)
            .max();
        Ok(queued.map(|id| TriggerBuildResult {
            job_url: Some(job_url.to_string()),
            queue_url: Some(self.with_base(&format!("queue/item/{id}/"))),
            queue_id: Some(id),
            ..TriggerBuildResult::default()
        }))
    }

    async fn assert_build_exists(&self, build_url: &str) -> Result<(), CliError> {
        let context = "fetch build status";
        let response = self
            .http
            .get(&join_url(build_url, "api/json?tree=number"), context)
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Err(CliError::new(
                ErrorCode::BuildNotFound,
                format!("Build {build_url} does not exist."),
                vec!["Check the build number with `history`.".to_string()],
            ));
        }
        if !response.status().is_success() {
            return Err(self.http.http_error(response, context).await);
        }
        Ok(())
    }

    pub async fn get_console_chunk(
        &self,
        build_url: &str,
        start: u64,
    ) -> Result<ConsoleChunk, CliError> {
        self.get_progressive_log_chunk(
            &join_url(build_url, "logText/progressiveText"),
            start,
            "fetch build logs",
        )
        .await
    }

    /// HEAD returns `X-Text-Size` without a body. A GET cannot probe the
    /// size: Jenkins answers a start past the end with the whole log.
    pub async fn get_console_text_size(&self, build_url: &str) -> Result<u64, CliError> {
        let context = "fetch build log size";
        let headers = self.http.json_headers()?;
        let response = self
            .http
            .send(&SendRequest {
                method: Method::HEAD,
                url: join_url(build_url, "logText/progressiveText").to_string(),
                headers,
                body: None,
                redirects: Redirects::Follow,
                retries: self.http.default_retries(),
                context: context.to_string(),
            })
            .await?;
        if !response.status().is_success() {
            return Err(self.http.http_error(response, context).await);
        }
        Ok(header_text(response.headers(), "x-text-size")
            .and_then(|size| size.trim().parse::<u64>().ok())
            .unwrap_or(0))
    }

    pub async fn get_pipeline_node_description(
        &self,
        node_url: &str,
    ) -> Result<Option<ApiPipelineNode>, CliError> {
        self.get_pipeline_node(&self.resolve_url(node_url)).await
    }

    /// `None` on 404: the stage has no log endpoint.
    pub async fn get_pipeline_node_log(
        &self,
        log_url: &str,
    ) -> Result<Option<ApiPipelineNodeLog>, CliError> {
        let context = "fetch pipeline node logs";
        let response = self
            .http
            .get_once(&self.resolve_url(log_url), context)
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(self.http.http_error(response, context).await);
        }
        read_json(response, context).await.map(Some).map_err(|_| {
            CliError::new(
                ErrorCode::PipelineStageLogUnavailable,
                format!("Invalid JSON response while trying to {context}."),
                vec!["Try the whole-build log instead.".to_string()],
            )
        })
    }

    pub async fn get_pipeline_node_console_chunk(
        &self,
        console_url: &str,
        start: u64,
    ) -> Result<ConsoleChunk, CliError> {
        let url = join_url(&self.resolve_url(console_url), "logText/progressiveText");
        self.get_progressive_log_chunk(&url, start, "fetch pipeline node logs")
            .await
    }

    /// The Timestamper plugin's per-line times; `None` without the plugin.
    pub async fn get_console_timestamps(
        &self,
        build_url: &str,
        end_line: Option<i64>,
        current_time: bool,
        append_log: bool,
    ) -> Result<Option<String>, CliError> {
        let context = "fetch build timestamps";
        let mut url = parse_url(&join_url(build_url, "timestamps/"))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("time", "yyyy-MM-dd'T'HH:mm:ss.SSSXXX");
            query.append_pair("timeZone", "UTC");
            if let Some(end_line) = end_line {
                query.append_pair("endLine", &end_line.max(0).to_string());
            }
            if current_time {
                query.append_pair("currentTime", "true");
            }
            if append_log {
                query.append_pair("appendLog", "true");
            }
        }
        let headers = vec![
            ("Authorization".to_string(), self.http.authorization()?),
            ("Accept".to_string(), "text/plain".to_string()),
        ];
        let response = self
            .http
            .send(&SendRequest {
                method: Method::GET,
                url: url.as_str().to_string(),
                headers,
                body: None,
                redirects: Redirects::Follow,
                retries: 0,
                context: context.to_string(),
            })
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(self.http.http_error(response, context).await);
        }
        response
            .text()
            .await
            .map(Some)
            .map_err(|_| network_read_error(context))
    }

    async fn get_progressive_log_chunk(
        &self,
        progressive_url: &str,
        start: u64,
        context: &str,
    ) -> Result<ConsoleChunk, CliError> {
        let mut url = parse_url(progressive_url)?;
        url.query_pairs_mut()
            .append_pair("start", &start.to_string());
        let response = self.http.get(url.as_str(), context).await?;
        if !response.status().is_success() {
            return Err(self.http.http_error(response, context).await);
        }
        let text_size = header_text(response.headers(), "x-text-size");
        let more = header_text(response.headers(), "x-more-data")
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let bytes = response
            .bytes()
            .await
            .map_err(|_| network_read_error(context))?;
        let next_start = text_size
            .and_then(|size| size.trim().parse::<u64>().ok())
            .unwrap_or(start + bytes.len() as u64);
        Ok(ConsoleChunk {
            text: String::from_utf8_lossy(&bytes).to_string(),
            next_start,
            has_more: more == "true",
        })
    }

    /// The Declarative Pipeline plugin's verdict on a Jenkinsfile: its error
    /// messages, none when the file is valid. Validation commits nothing, so
    /// the transport retry stays.
    pub async fn validate_jenkinsfile(&self, jenkinsfile: &str) -> Result<Vec<String>, CliError> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Messages {
            One(String),
            Many(Vec<String>),
        }
        #[derive(serde::Deserialize)]
        struct Error {
            error: Messages,
        }
        #[derive(serde::Deserialize)]
        struct Data {
            result: String,
            #[serde(default)]
            errors: Vec<Error>,
        }
        #[derive(serde::Deserialize)]
        struct Validation {
            status: String,
            data: Option<Data>,
        }
        let context = "validate the Jenkinsfile";
        let request = PostRequest {
            url: self.with_base("pipeline-model-converter/validateJenkinsfile"),
            context: context.to_string(),
            body: Some(form_body(&[("jenkinsfile", jenkinsfile)])),
            content_type: None,
            // A followed login redirect would end in a page, not a verdict.
            redirects: Redirects::Manual,
        };
        let response = self.http.post(&request, WriteKind::Idempotent).await?;
        if response.status().is_redirection() {
            return Err(login_redirect_error(context));
        }
        if response.status() == StatusCode::NOT_FOUND {
            return Err(CliError::new(
                ErrorCode::LintUnavailable,
                format!(
                    "Jenkins at {} cannot validate Jenkinsfiles.",
                    self.http.base_url()
                ),
                vec!["Validation needs the Pipeline: Declarative plugin (pipeline-model-definition); ask a Jenkins admin to install it.".to_string()],
            ));
        }
        if !response.status().is_success() {
            return Err(self.http.http_error(response, context).await);
        }
        let validation: Validation = read_json(response, context).await?;
        match validation.data {
            Some(data) if validation.status == "ok" && data.result == "success" => Ok(Vec::new()),
            Some(data)
                if validation.status == "ok"
                    && data.result == "failure"
                    && !data.errors.is_empty() =>
            {
                Ok(data
                    .errors
                    .into_iter()
                    .flat_map(|error| match error.error {
                        Messages::One(message) => vec![message],
                        Messages::Many(messages) => messages,
                    })
                    .collect())
            }
            _ => Err(CliError::new(
                ErrorCode::JenkinsInvalidResponse,
                format!("Jenkins returned no verdict while trying to {context}."),
                vec!["Try again, or verify your Jenkins server is healthy.".to_string()],
            )),
        }
    }

    /// Triggering is not idempotent: a transport retry after Jenkins queued
    /// the build would queue it twice. Without parameters to send, the job's
    /// definitions pick the endpoint: Jenkins answers a bare `build` POST for
    /// a parameterized job with 400 "This page expects a form submission",
    /// while `buildWithParameters` applies the defaults.
    pub async fn trigger_build(
        &self,
        job_url: &str,
        params: &IndexMap<String, String>,
    ) -> Result<TriggerBuildResult, CliError> {
        let mut filtered: IndexMap<String, String> = IndexMap::new();
        for (key, value) in params {
            let key = key.trim();
            if !key.is_empty() {
                filtered.insert(key.to_string(), value.clone());
            }
        }
        // A failed lookup falls back to `build`, whose response then says
        // what is wrong with the job.
        let parameterized = !filtered.is_empty()
            || self
                .get_job_parameter_definitions(job_url)
                .await
                .is_ok_and(|definitions| !definitions.is_empty());
        let path = if parameterized {
            "buildWithParameters"
        } else {
            "build"
        };
        let mut url = parse_url(&join_url(job_url, path))?;
        url.query_pairs_mut().append_pair("delay", "0sec");
        let body = (!filtered.is_empty()).then(|| {
            let pairs: Vec<(&str, &str)> = filtered
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            form_body(&pairs)
        });
        let request = PostRequest {
            url: url.to_string(),
            context: "trigger build".to_string(),
            body,
            content_type: None,
            redirects: Redirects::Follow,
        };
        let response = self.http.post(&request, WriteKind::NonIdempotent).await?;
        if !response.status().is_success() {
            return Err(self.http.http_error(response, "trigger build").await);
        }
        // The POST already committed: a malformed Location or failed lookup
        // must not fail the trigger.
        let queue_url = header_text(response.headers(), "location")
            .and_then(|location| {
                let base = format!("{}/", self.http.base_url().trim_end_matches('/'));
                url::Url::parse(&base).ok()?.join(&location).ok()
            })
            .and_then(|location| queue_item_path(location.path()))
            .map(|path| self.with_base(&format!("{path}/")));
        let item = match &queue_url {
            Some(url) => self.get_queue_item(url).await.ok().flatten(),
            None => None,
        };
        let number = item
            .as_ref()
            .and_then(|i| i.executable.as_ref())
            .and_then(|e| e.number);
        Ok(TriggerBuildResult {
            queue_url,
            queue_id: item.as_ref().and_then(|i| i.id),
            job_url: Some(job_url.to_string()),
            build_url: is_build_number(number)
                .then(|| join_url(job_url, &format!("{}/", number.unwrap_or_default()))),
            build_number: number,
        })
    }

    /// The token, resolved on first use.
    pub fn resolve_api_token(&self) -> Result<String, CliError> {
        self.http.api_token()
    }

    /// Best effort: `None` on any failure.
    async fn get_build_details(&self, build_url: &str) -> Option<ApiBuild> {
        let url = join_url(
            build_url,
            &format!("api/json?tree={}", build_details_fields()),
        );
        let response = self.http.get_once(&url, "fetch build details").await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        read_json(response, "fetch build details").await.ok()
    }

    async fn resolve_queue_time_ms(
        &self,
        pipeline: Option<&PipelineInfo>,
        queue_id: Option<i64>,
        start_timestamp: Option<i64>,
    ) -> Option<i64> {
        if let Some(wait) = pipeline
            .and_then(|p| p.queue_duration_millis)
            .filter(|w| *w >= 0)
        {
            return Some(wait);
        }
        match (queue_id, start_timestamp) {
            (Some(id), Some(start)) => self.get_queue_wait_time_ms(id, start).await,
            _ => None,
        }
    }

    async fn get_queue_wait_time_ms(&self, queue_id: i64, start_timestamp: i64) -> Option<i64> {
        #[derive(serde::Deserialize)]
        struct QueueWait {
            #[serde(rename = "inQueueSince", default, deserialize_with = "lenient")]
            in_queue_since: Option<i64>,
        }
        if queue_id <= 0 {
            return None;
        }
        let url = self.with_base(&format!("queue/item/{queue_id}/api/json"));
        let response = self.http.get_once(&url, "fetch queue item").await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let data: QueueWait = read_json(response, "fetch queue item").await.ok()?;
        let wait = start_timestamp - data.in_queue_since?;
        (wait >= 0).then_some(wait)
    }

    /// `None` only when Jenkins answers 404: it forgets an item a few
    /// minutes after it leaves the queue. Any other failure says nothing.
    async fn get_queue_item(&self, queue_url: &str) -> Result<Option<ApiQueueItem>, CliError> {
        let url = join_url(
            queue_url,
            "api/json?tree=id,cancelled,task[url],executable[number]",
        );
        match self
            .http
            .get_json::<ApiQueueItem>(&url, "fetch queue item")
            .await
        {
            Ok(item) => Ok(Some(item)),
            Err(error) if error.code == ErrorCode::JenkinsNotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// `wfapi/describe` for a build; `None` for freestyle builds or when the
    /// Stage View plugin is missing. An unavailable Jenkins still fails, so
    /// watch loops can wait for it.
    pub async fn get_pipeline_info(
        &self,
        build_url: &str,
        include_failure: bool,
    ) -> Result<Option<PipelineInfo>, CliError> {
        let base = if build_url.ends_with('/') {
            build_url.to_string()
        } else {
            format!("{build_url}/")
        };
        if self
            .builds_without_wfapi
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(&base)
        {
            return Ok(None);
        }
        let result = self.fetch_pipeline_info(&base, include_failure).await;
        match result {
            Ok(info) => Ok(info),
            Err(error) if is_jenkins_unavailable(&error) => Err(error),
            Err(_) => Ok(None),
        }
    }

    async fn fetch_pipeline_info(
        &self,
        base: &str,
        include_failure: bool,
    ) -> Result<Option<PipelineInfo>, CliError> {
        let context = "fetch pipeline stage";
        let response = self
            .http
            .get(&join_url(base, "wfapi/describe"), context)
            .await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            self.builds_without_wfapi
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(base.to_string());
        }
        if is_gateway_error(status.as_u16()) {
            return Err(self.http.http_error(response, context).await);
        }
        if !status.is_success() {
            return Ok(None);
        }
        let data: ApiPipelineDescribe = read_json(response, context).await?;
        let failure = if include_failure {
            self.get_pipeline_failure(&data).await?
        } else {
            None
        };
        Ok(Some(PipelineInfo {
            links: data.links,
            id: data.id,
            name: data.name,
            status: data.status,
            start_time_millis: data.start_time_millis,
            end_time_millis: data.end_time_millis,
            duration_millis: data.duration_millis,
            queue_duration_millis: data.queue_duration_millis,
            pause_duration_millis: data.pause_duration_millis,
            stages: data.stages.filter(|stages| !stages.is_empty()),
            failure,
        }))
    }

    async fn get_pipeline_failure(
        &self,
        pipeline: &ApiPipelineDescribe,
    ) -> Result<Option<BuildFailure>, CliError> {
        let Some(failed_stage) = pipeline
            .stages
            .iter()
            .flatten()
            .filter_map(|stage| Some((failure_rank(stage.status.as_deref())?, stage)))
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, stage)| stage)
        else {
            return Ok(None);
        };
        let stage_name = failed_stage.name.clone();
        let fallback = BuildFailure {
            stage_name: stage_name.clone(),
            ..BuildFailure::default()
        };
        let Some(link) = failed_stage
            .links
            .as_ref()
            .and_then(|links| links.self_link.as_ref())
            .and_then(|link| link.href.clone())
            .filter(|href| !href.is_empty())
        else {
            return Ok(Some(fallback));
        };
        let Some(stage_node) = self.get_pipeline_node(&self.resolve_url(&link)).await? else {
            return Ok(Some(fallback));
        };
        let failed_node = find_failed_pipeline_node(&stage_node);
        let reason = failed_node
            .and_then(|n| n.error.as_ref())
            .and_then(|e| normalize_optional_string(e.message.as_deref()))
            .or_else(|| {
                stage_node
                    .error
                    .as_ref()
                    .and_then(|e| normalize_optional_string(e.message.as_deref()))
            })
            .or_else(|| status_to_reason(failed_node.and_then(|n| n.status.as_deref())))
            .or_else(|| status_to_reason(stage_node.status.as_deref()));
        let step_name = failed_node
            .and_then(|n| n.name.clone())
            .filter(|n| !n.is_empty())
            .or_else(|| stage_node.name.clone().filter(|n| !n.is_empty()))
            .or(stage_name.clone());
        Ok(Some(BuildFailure {
            stage_name,
            step_name,
            reason,
        }))
    }

    /// Best effort like `wfapi/describe`, except an unavailable Jenkins.
    async fn get_pipeline_node(&self, url: &str) -> Result<Option<ApiPipelineNode>, CliError> {
        let context = "fetch pipeline node";
        let result: Result<Option<ApiPipelineNode>, CliError> = async {
            let response = self.http.get(url, context).await?;
            if is_gateway_error(response.status().as_u16()) {
                return Err(self.http.http_error(response, context).await);
            }
            if !response.status().is_success() {
                return Ok(None);
            }
            read_json(response, context).await.map(Some)
        }
        .await;
        match result {
            Ok(node) => Ok(node),
            Err(error) if is_jenkins_unavailable(&error) => Err(error),
            Err(_) => Ok(None),
        }
    }
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
struct CopiedItemJob {
    #[serde(default, deserialize_with = "lenient")]
    url: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
struct CopiedItemState {
    #[serde(default, deserialize_with = "lenient")]
    buildable: Option<bool>,
    #[serde(default, deserialize_with = "lenient")]
    disabled: Option<bool>,
    #[serde(default, deserialize_with = "lenient_nullable")]
    description: Option<Option<String>>,
    #[serde(default, deserialize_with = "lenient_list")]
    jobs: Option<Vec<CopiedItemJob>>,
}

/// `application/x-www-form-urlencoded`, as `URLSearchParams` writes it.
pub fn form_body(pairs: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        serializer.append_pair(key, value);
    }
    serializer.finish()
}

fn parse_url(value: &str) -> Result<url::Url, CliError> {
    url::Url::parse(value).map_err(|_| {
        CliError::new(
            ErrorCode::UnexpectedError,
            format!("Invalid URL: {value}"),
            vec![],
        )
    })
}

fn invalid_json(context: &str) -> CliError {
    CliError::new(
        ErrorCode::JenkinsInvalidResponse,
        format!("Invalid JSON response while trying to {context}."),
        vec!["Try again, or verify your Jenkins server is healthy.".to_string()],
    )
}

/// The body stream broke after the headers arrived.
fn network_read_error(context: &str) -> CliError {
    CliError::new(
        ErrorCode::JenkinsUnreachable,
        format!("Network error while trying to {context}."),
        vec!["Check your network and try again.".to_string()],
    )
}

fn test_report_unavailable() -> CliError {
    CliError::new(
        ErrorCode::TestReportUnavailable,
        "Test-result reporting is unavailable on this Jenkins controller.",
        vec!["Install or enable a compatible test-report publisher, then try again.".to_string()],
    )
}

/// `/queue/item/<id>` from a Location path.
fn queue_item_path(path: &str) -> Option<String> {
    static QUEUE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"/(queue/item/\d+)/?$").unwrap());
    QUEUE.captures(path).map(|caps| caps[1].to_string())
}

/// `job/a/job/b` from a queue task URL path.
fn queue_task_job_path(path: &str) -> Option<String> {
    static JOB: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"/(job/[^/]+(?:/job/[^/]+)*)/?$").unwrap());
    JOB.captures(path).map(|caps| caps[1].to_string())
}

/// A job always reports `lastBuild` and `builds`, if only as `null` and `[]`;
/// a folder or multibranch project reports neither, and would otherwise read
/// as a job that was never built.
fn not_a_job(job_url: &str) -> CliError {
    CliError::new(
        ErrorCode::JobNotFound,
        format!(
            "{} is not a job; it may be a folder or a multibranch project.",
            normalize_job_url(job_url)
        ),
        vec!["Use the URL of a job inside it, such as a branch: <url>/job/<branch>/.".to_string()],
    )
}

/// The warning prints the raw entry as JSON; the fields it can show are
/// the ones read here.
fn describe_raw_job(job: &ApiJob) -> String {
    let mut fields = serde_json::Map::new();
    if let Some(class) = &job.class {
        fields.insert("_class".to_string(), class.clone().into());
    }
    if let Some(name) = &job.name {
        fields.insert("name".to_string(), name.clone().into());
    }
    if let Some(full_name) = &job.full_name {
        fields.insert("fullName".to_string(), full_name.clone().into());
    }
    if let Some(url) = &job.url {
        fields.insert("url".to_string(), url.clone().into());
    }
    serde_json::Value::Object(fields).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_paths_identify_queue_items_and_jobs() {
        assert_eq!(
            queue_item_path("/jenkins/queue/item/42/").as_deref(),
            Some("queue/item/42")
        );
        assert_eq!(queue_item_path("/job/a/"), None);
        assert_eq!(
            queue_task_job_path("/ctx/job/team/job/api/").as_deref(),
            Some("job/team/job/api")
        );
    }

    #[test]
    fn form_bodies_encode_like_url_search_params() {
        assert_eq!(
            form_body(&[("json", "{\"a\":\"b c\"}")]),
            "json=%7B%22a%22%3A%22b+c%22%7D"
        );
    }
}
