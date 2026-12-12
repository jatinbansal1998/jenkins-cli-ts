//! The Jenkins endpoints the CLI calls. Transport rules live in `http.rs`;
//! this file
//! decides URLs, which reads may fail softly, and which POSTs are
//! idempotent.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use futures_util::{StreamExt, TryStreamExt, stream};
use indexmap::IndexMap;
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;

use super::changes::link_previous_revisions;
use super::http::{
    Http, PostRequest, PostSubmission, Redirects, WriteKind, error_chain, header_text,
    invalid_json_error, is_gateway_error, is_html_body, is_jenkins_unavailable, join_url,
    login_redirect_error, read_json, url_path,
};
use super::models::*;
use super::normalize::*;
use super::urls::{canonical_job_url, encode_uri_component, normalize_job_url};
use crate::error::{CliError, ErrorCode};
use crate::output;
use crate::util::{lock_mutex, normalize_optional_string};

pub const JENKINS_READ_LIMIT: usize = 6;
pub const DEFAULT_FOLDER_DEPTH: u64 = 3;
const MAX_FOLDER_DEPTH: u64 = 10;
const MULTIBRANCH_CLASS: &str =
    "org.jenkinsci.plugins.workflow.multibranch.WorkflowMultiBranchProject";
const FOLDER_CLASSES: [&str; 3] = [
    "com.cloudbees.hudson.plugins.folder.Folder",
    MULTIBRANCH_CLASS,
    "jenkins.branch.OrganizationFolder",
];
const CAUSE_FIELDS: &str = "_class,shortDescription,userId,userName,upstreamProject,upstreamBuild";
const REPLAY_CAUSE_FIELDS: &str = "_class,shortDescription,userId";
const REPLAY_SEARCH_DEPTH: u64 = 20;
const BUILD_HISTORY_FIELDS: &str = "number,result,building,timestamp,duration,estimatedDuration,actions[parameters[_class,name,value],_class,lastBuiltRevision[SHA1,branch[name]],remoteUrls,causes[shortDescription,userId,userName]]";
const BUILD_DETAILS_FIELDS: &str = "number,result,building,timestamp,duration,estimatedDuration,actions[parameters[_class,name,value],_class,lastBuiltRevision[SHA1,branch[name]],remoteUrls,causes[shortDescription,userId,userName]],queueId";
const BUILD_POLL_FIELDS: &str = "number,result,building,timestamp,duration,estimatedDuration,actions[_class,lastBuiltRevision[SHA1,branch[name]],remoteUrls]";
const FOLDER_LEAF_FIELDS: &str = "_class,name,fullName,url,disabled,lastBuild[number,url,result,building,timestamp,duration,estimatedDuration,actions[remoteUrls,lastBuiltRevision[branch[name]]]]";
const XML_CONTENT_TYPE: &str = "application/xml; charset=UTF-8";
const CHANGE_ITEM_FIELDS: &str = "commitId,id,revision,author[fullName],timestamp,msg,comment";
const CHANGE_ID_TREE: &str = "changeSet[items[commitId]],changeSets[items[commitId]]";

#[derive(Clone, Default)]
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
    builds_without_wfapi: Mutex<HashSet<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryWindow {
    pub offset: u64,
    pub limit: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryDetail {
    pub stages: bool,
    pub change_limit: Option<u64>,
}

fn change_set_tree(limit: u64, include_paths: bool) -> String {
    let paths = if include_paths {
        format!(",affectedPaths{{0,{}}}", MAX_CHANGE_PATHS + 1)
    } else {
        String::new()
    };
    let set = format!("kind,items[{CHANGE_ITEM_FIELDS}{paths}]{{0,{}}}", limit + 1);
    format!("changeSet[{set}],changeSets[{set}]")
}

pub enum CreateItemSource {
    ConfigXml(String),
    CopyFrom(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputOperation {
    Approve,
    Abort,
}

fn build_url_for(job_url: &str, number: i64) -> String {
    join_url(job_url, &format!("{number}/"))
}

fn tree_url(base: &str, tree: &str) -> String {
    join_url(base, &format!("api/json?tree={tree}"))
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

    fn resolve_url(&self, value: &str) -> String {
        url::Url::parse(&canonical_job_url(self.http.base_url()))
            .and_then(|b| b.join(value))
            .map_or_else(|_| value.to_string(), Into::into)
    }

    fn folder_tree(&self) -> String {
        (0..self.folder_depth).fold(FOLDER_LEAF_FIELDS.to_string(), |acc, _| {
            format!("{FOLDER_LEAF_FIELDS},jobs[{acc}]")
        })
    }

    pub async fn list_jobs(&self) -> Result<Vec<JenkinsJob>, CliError> {
        let url = tree_url(
            self.http.base_url(),
            &format!("jobs[{}]", self.folder_tree()),
        );
        let data: ApiJob = self.http.get_json(&url, "list jobs").await?;
        let items = data.jobs.ok_or_else(|| {
            CliError::new(
                ErrorCode::JenkinsInvalidResponse,
                "Unexpected Jenkins response when listing jobs.",
                "Try `jenkins-cli --refresh` again.",
            )
        })?;
        let mut jobs = Vec::new();
        let mut seen = HashSet::new();
        for (leaf, is_multibranch) in self.collect_folder_items(items).await? {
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
                "Try `jenkins-cli --refresh` again.",
            ));
        }
        Ok(jobs)
    }

    pub async fn list_running_builds(&self) -> Result<Vec<RunningBuild>, CliError> {
        let url = self.with_base(
            "computer/api/json?tree=computer[executors[currentExecutable[number,url]],oneOffExecutors[currentExecutable[number,url]]]",
        );
        let payload: ApiComputerResponse = self.http.get_json(&url, "list running builds").await?;
        let computers = payload.computer.ok_or_else(|| {
            CliError::new(
                ErrorCode::JenkinsInvalidResponse,
                "Unexpected Jenkins response when listing running builds.",
                "Try again after checking the Jenkins connection.",
            )
        })?;
        let mut seen = HashSet::new();
        let mut builds: Vec<RunningBuild> = computers
            .iter()
            .flat_map(|c| {
                c.executors
                    .iter()
                    .chain(c.one_off_executors.iter())
                    .flatten()
                    .filter_map(|e| e.current_executable.as_ref())
            })
            .filter_map(normalize_running_build)
            .filter(|b| seen.insert(normalize_job_url(&b.build_url)))
            .collect();
        fn display(b: &RunningBuild) -> &str {
            b.full_job_name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .unwrap_or(&b.job_name)
        }
        builds.sort_by(|l, r| {
            crate::format::locale_compare(display(l), display(r))
                .then(l.build_number.cmp(&r.build_number))
        });
        Ok(builds)
    }

    async fn collect_folder_items(
        &self,
        items: Vec<ApiJob>,
    ) -> Result<Vec<(ApiJob, bool)>, CliError> {
        let mut stack: Vec<(ApiJob, bool)> = items.into_iter().rev().map(|i| (i, false)).collect();
        let mut leaves = Vec::new();
        while let Some((item, parent_mb)) = stack.pop() {
            if !item
                .class
                .as_deref()
                .is_some_and(|c| FOLDER_CLASSES.contains(&c))
            {
                leaves.push((item, parent_mb));
                continue;
            }
            let is_mb = item.class.as_deref() == Some(MULTIBRANCH_CLASS);
            let children = if let Some(c) = item.jobs {
                c
            } else if let Some(folder_url) = &item.url {
                let url = tree_url(folder_url, &format!("jobs[{}]", self.folder_tree()));
                let name = item
                    .full_name
                    .as_deref()
                    .or(item.name.as_deref())
                    .unwrap_or(folder_url);
                let data: ApiJob = self
                    .http
                    .get_json(&url, &format!("list jobs in folder {name}"))
                    .await?;
                data.jobs.unwrap_or_default()
            } else {
                continue;
            };
            stack.extend(children.into_iter().rev().map(|c| (c, is_mb)));
        }
        Ok(leaves)
    }

    pub async fn get_job_disabled(&self, job_url: &str) -> Result<Option<bool>, CliError> {
        let data: ApiJob = self
            .http
            .get_json(&tree_url(job_url, "disabled"), "fetch job state")
            .await?;
        Ok(data.disabled)
    }

    pub async fn get_job_status(&self, job_url: &str) -> Result<BuildStatus, CliError> {
        let url = tree_url(
            job_url,
            "disabled,lastBuild[number,result,building,timestamp,duration,estimatedDuration]",
        );
        let data: ApiJob = self.http.get_json(&url, "fetch job status").await?;
        let Some(last) = data.last_build.ok_or_else(|| not_a_job(job_url))? else {
            return Ok(BuildStatus {
                disabled: data.disabled,
                ..BuildStatus::default()
            });
        };
        let build_url = last
            .number
            .filter(|&n| n > 0)
            .map(|n| build_url_for(job_url, n));
        let (details, pipeline) = match &build_url {
            Some(url) => {
                let (d, p) = futures_util::future::join(
                    self.http.try_get_json_once::<ApiBuild>(
                        &tree_url(url, BUILD_DETAILS_FIELDS),
                        "fetch build details",
                    ),
                    self.get_pipeline_info(url, false),
                )
                .await;
                (d, p?)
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
        Ok(build_status_from_api(
            &last,
            build_url,
            details.as_ref(),
            pipeline,
            queue_time_ms,
            data.disabled,
        ))
    }

    pub async fn get_job_config_xml(&self, job_url: &str) -> Result<String, CliError> {
        let ctx = "fetch job config";
        let resp = self
            .http
            .request_raw(
                Method::GET,
                &join_url(job_url, "config.xml"),
                None,
                Redirects::Follow,
                self.http.default_retries(),
                ctx,
            )
            .await?;
        self.http
            .expect_ok(resp, ctx)
            .await?
            .text()
            .await
            .map_err(|_| network_read_error(ctx))
    }

    pub async fn update_job_config_xml(
        &self,
        job_url: &str,
        config_xml: &str,
    ) -> Result<(), CliError> {
        let ctx = "update job config";
        let req = PostRequest::new(join_url(job_url, "config.xml"), ctx)
            .body(config_xml)
            .content_type(XML_CONTENT_TYPE)
            .manual_redirects();
        let resp = self.http.post(&req, WriteKind::Idempotent).await?;
        if resp.status().is_redirection() {
            return Err(login_redirect_error(ctx));
        }
        let resp = self.http.expect_ok(resp, ctx).await?;
        if !resp.text().await.unwrap_or_default().trim().is_empty() {
            return Err(CliError::new(
                ErrorCode::JenkinsInvalidResponse,
                format!(
                    "Unexpected Jenkins response while trying to {ctx}: received a page instead of an empty reply."
                ),
                "A login page or proxy probably intercepted the request. Check the controller URL and credentials with `auth status`.",
            ));
        }
        Ok(())
    }

    pub async fn create_item(
        &self,
        name: &str,
        parent_url: Option<&str>,
        source: CreateItemSource,
    ) -> Result<String, CliError> {
        let ctx = "create item";
        let parent = parent_url.unwrap_or(self.http.base_url());
        let mut url = parse_url(&join_url(parent, "createItem"))?;
        let mut req = PostRequest::new("", ctx);
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("name", name);
            match source {
                CreateItemSource::CopyFrom(from) => {
                    q.append_pair("mode", "copy").append_pair("from", &from);
                }
                CreateItemSource::ConfigXml(xml) => {
                    req = req.body(xml).content_type(XML_CONTENT_TYPE);
                }
            }
        }
        req.url = url.into();
        let resp = self.http.post(&req, WriteKind::NonIdempotent).await?;
        self.http.expect_ok(resp, ctx).await?;
        Ok(join_url(
            parent,
            &format!("job/{}/", encode_uri_component(name)),
        ))
    }

    pub async fn release_copied_item(&self, item_url: &str) -> Result<Vec<String>, CliError> {
        let mut held = Vec::new();
        let mut pending = vec![item_url.to_string()];
        while let Some(url) = pending.pop() {
            let state = self.read_copied_state(&url).await?;
            if let Some(jobs) = state.jobs {
                pending.extend(jobs.into_iter().rev().filter_map(|j| j.url));
                continue;
            }
            if state.buildable != Some(false) || state.disabled == Some(true) {
                continue;
            }
            let ctx = "save the copied job";
            let mut req =
                PostRequest::new(join_url(&url, "submitDescription"), ctx).manual_redirects();
            if let Some(desc) = state.description.flatten() {
                req = req
                    .body(form_body(&[("description", desc.as_str())]))
                    .content_type("application/x-www-form-urlencoded; charset=UTF-8");
            }
            let resp = self.http.post(&req, WriteKind::Idempotent).await?;
            if !resp.status().is_success() && !resp.status().is_redirection() {
                return Err(self.http.http_error(resp, ctx).await);
            }
            if self.read_copied_state(&url).await?.buildable != Some(true) {
                held.push(url);
            }
        }
        Ok(held)
    }

    async fn read_copied_state(&self, item_url: &str) -> Result<ApiJob, CliError> {
        self.http
            .get_json(
                &tree_url(item_url, "buildable,disabled,description,jobs[url]"),
                "save the copied job",
            )
            .await
    }

    pub async fn get_job_parameter_definitions(
        &self,
        job_url: &str,
    ) -> Result<Vec<JobParameterDefinition>, CliError> {
        let url = tree_url(
            job_url,
            "property[_class,parameterDefinitions[_class,type,name,description,defaultValue,defaultParameterValue[value],choices]]",
        );
        let data: ApiJobParametersResponse =
            self.http.get_json(&url, "fetch job parameters").await?;
        Ok(normalize_job_parameter_definitions(&data))
    }

    pub async fn get_build_status(&self, build_url: &str) -> Result<BuildStatus, CliError> {
        let known = lock_mutex(&self.started_builds).get(build_url).cloned();
        let fields = if known.is_some() {
            BUILD_POLL_FIELDS
        } else {
            BUILD_DETAILS_FIELDS
        };
        let (details, pipeline) = futures_util::future::join(
            self.http
                .get_json::<ApiBuild>(&tree_url(build_url, fields), "fetch build status"),
            self.get_pipeline_info(build_url, false),
        )
        .await;
        let (details, pipeline) = (details?, pipeline?);
        let meta = match known {
            None => {
                let actions = details.actions.as_deref();
                let parameters = extract_build_parameters(actions);
                StartedBuildMetadata {
                    branch: extract_branch_param(parameters.as_deref()),
                    parameters,
                    triggered_by: extract_triggered_by(actions),
                    queue_id: details.queue_id,
                    queue_time_ms: self
                        .resolve_queue_time_ms(
                            pipeline.as_ref(),
                            details.queue_id,
                            details.timestamp,
                        )
                        .await,
                }
            }
            Some(mut known) if known.queue_time_ms.is_none() => {
                known.queue_time_ms = self
                    .resolve_queue_time_ms(pipeline.as_ref(), known.queue_id, details.timestamp)
                    .await;
                known
            }
            Some(known) => known,
        };
        lock_mutex(&self.started_builds).insert(build_url.to_string(), meta.clone());
        let mut status = build_status_from_api(
            &details,
            Some(build_url.to_string()),
            Some(&details),
            pipeline,
            meta.queue_time_ms,
            None,
        );
        status.parameters = meta.parameters;
        status.branch = meta.branch;
        status.triggered_by = meta.triggered_by;
        Ok(status)
    }

    pub async fn list_build_history(
        &self,
        job_url: &str,
        window: HistoryWindow,
        detail: HistoryDetail,
    ) -> Result<BuildHistoryPage, CliError> {
        let limit = if window.limit > 0 { window.limit } else { 5 };
        let offset = window.offset;
        let range_end = offset + limit + 1;
        let fields = match detail.change_limit {
            Some(cl) => format!("{BUILD_HISTORY_FIELDS},{}", change_set_tree(cl, false)),
            None => BUILD_HISTORY_FIELDS.to_string(),
        };
        let url = tree_url(
            job_url,
            &format!(
                "builds[{fields}]{{{offset},{range_end}}},lastBuild[number],firstBuild[number]"
            ),
        );
        let payload: ApiBuildsResponse = self.http.get_json(&url, "list build history").await?;
        let raw = payload.builds.ok_or_else(|| not_a_job(job_url))?;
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
        let mut page: Vec<BuildStatus> = windowed
            .iter()
            .take(limit as usize)
            .filter_map(|b| normalize_history_entry(b, job_url))
            .collect();
        let shown = page.len();
        page.extend(
            windowed
                .get(limit as usize)
                .and_then(|b| normalize_history_entry(b, job_url)),
        );
        if let Some(cl) = detail.change_limit {
            self.attribute_cut_change_sets(job_url, offset, range_end, &mut page[..shown], cl)
                .await?;
        }
        link_previous_revisions(&mut page);
        page.truncate(shown);
        let builds = if detail.stages {
            stream::iter(page)
                .map(|mut entry| async move {
                    let url = entry.build_url.clone().unwrap_or_default();
                    if let Some(p) = self.get_pipeline_info(&url, true).await? {
                        entry.stages = p.stages.or(entry.stages);
                        entry.failure = p.failure.or(entry.failure);
                    }
                    Ok::<_, CliError>(entry)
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

    pub async fn get_permalink_build(
        &self,
        job_url: &str,
        permalink: BuildPermalink,
    ) -> Result<Option<BuildReference>, CliError> {
        let name = permalink.as_str();
        let payload: serde_json::Map<String, serde_json::Value> = self
            .http
            .get_json(
                &tree_url(job_url, &format!("{name}[number]")),
                &format!("fetch {name}"),
            )
            .await?;
        let number = payload
            .get(name)
            .and_then(|b| b.get("number"))
            .and_then(|n| n.as_i64());
        Ok(number
            .filter(|&n| n > 0)
            .map(|build_number| BuildReference {
                build_url: build_url_for(job_url, build_number),
                build_number,
            }))
    }

    pub async fn get_last_build(
        &self,
        job_url: &str,
    ) -> Result<Option<LastBuildSummary>, CliError> {
        let payload: ApiJob = self
            .http
            .get_json(
                &tree_url(job_url, "lastBuild[number,building,result]"),
                "fetch last build",
            )
            .await?;
        let last = payload.last_build.ok_or_else(|| not_a_job(job_url))?;
        let Some(last) = last.filter(|b| is_build_number(b.number)) else {
            return Ok(None);
        };
        let build_number = last.number.unwrap_or_default();
        Ok(Some(LastBuildSummary {
            build_url: build_url_for(job_url, build_number),
            build_number,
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
        let ctx = "fetch build changes";
        let url = tree_url(
            build_url,
            &format!(
                "number,actions[_class,lastBuiltRevision[SHA1,branch[name]],remoteUrls,causes[{CAUSE_FIELDS}]],{}",
                change_set_tree(limit, include_paths)
            ),
        );
        let resp = self
            .http
            .expect_ok(self.http.get(&url, ctx).await?, ctx)
            .await?;
        let body = resp.bytes().await.map_err(|e| {
            invalid_json_error(ctx).caused_by_detail(format!("reqwest::Error: {}", error_chain(&e)))
        })?;
        serde_json::from_slice::<serde::de::IgnoredAny>(&body).map_err(|e| {
            invalid_json_error(ctx).caused_by_detail(format!("serde_json::Error: {e}"))
        })?;
        let payload = parse_build_changes(&body)?;
        let mut report = normalize_build_changes(&payload, build_url, include_paths);
        let revisions = extract_git_revisions(payload.actions.as_ref());
        if cut_before_head(&report.change_sets, &revisions, limit) {
            let full: ApiBuildChangesResponse = self
                .http
                .get_json(
                    &tree_url(build_url, CHANGE_ID_TREE),
                    "fetch build commit ids",
                )
                .await?;
            attribute_change_sets(
                &mut report.change_sets,
                &revisions,
                &change_set_ids(full.change_set.as_ref(), full.change_sets.as_ref()),
            );
        }
        Ok(report)
    }

    async fn attribute_cut_change_sets(
        &self,
        job_url: &str,
        offset: u64,
        range_end: u64,
        page: &mut [BuildStatus],
        change_limit: u64,
    ) -> Result<(), CliError> {
        if !page.iter().any(|e| {
            matches!((&e.change_sets, &e.revisions), (Some(s), Some(r)) if cut_before_head(s, r, change_limit))
        }) {
            return Ok(());
        }
        let url = tree_url(
            job_url,
            &format!("builds[number,{CHANGE_ID_TREE}]{{{offset},{range_end}}}"),
        );
        let full: ApiBuildsResponse = self.http.get_json(&url, "list build commit ids").await?;
        for b in full.builds.into_iter().flatten() {
            if let Some(entry) = page
                .iter_mut()
                .find(|e| e.build_number.is_some() && e.build_number == b.number)
                && let (Some(sets), Some(revs)) = (entry.change_sets.as_mut(), &entry.revisions)
            {
                attribute_change_sets(
                    sets,
                    revs,
                    &change_set_ids(b.change_set.as_ref(), b.change_sets.as_ref()),
                );
            }
        }
        Ok(())
    }

    pub async fn list_artifacts(&self, build_url: &str) -> Result<BuildArtifacts, CliError> {
        let data: ApiBuild = self
            .http
            .get_json(
                &tree_url(build_url, "artifacts[fileName,relativePath],number"),
                "list build artifacts",
            )
            .await?;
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
        let suite =
            "suites[name,cases[className,name,status,duration,errorDetails,errorStackTrace]]";
        let fields = if include_failures {
            format!(
                "failCount,passCount,skipCount,totalCount,duration,{suite},childReports[result[{suite}]]"
            )
        } else {
            "failCount,passCount,skipCount,totalCount,duration".into()
        };
        let mut url = parse_url(&join_url(&report_url, "api/json"))?;
        url.query_pairs_mut().append_pair("tree", &fields);
        let resp = self
            .http
            .get(url.as_str(), "fetch test report")
            .await
            .map_err(|e| {
                CliError::new(
                    ErrorCode::TestReportTransportError,
                    e.message.clone(),
                    e.hints.clone(),
                )
                .caused_by(e)
            })?;
        let status = resp.status().as_u16();
        match status {
            401 | 403 => {
                return Err(CliError::new(
                    ErrorCode::TestReportPermissionDenied,
                    "Jenkins denied access to this build's test report.",
                    "Ask a Jenkins administrator for permission to read the build and its test results.",
                ));
            }
            404 | 410 => {
                return Err(if self.is_test_report_capability_unavailable().await {
                    test_report_unavailable()
                } else {
                    CliError::new(
                        ErrorCode::TestReportNotFound,
                        "No test report was published for this build.",
                        "Confirm the build completed and a compatible Jenkins test publisher archived its results.",
                    )
                });
            }
            405 | 501 => return Err(test_report_unavailable()),
            _ if !resp.status().is_success() => {
                return Err(CliError::new(
                    ErrorCode::TestReportTransportError,
                    format!(
                        "Jenkins returned HTTP {status} while trying to fetch the test report."
                    ),
                    "Try again, or check the Jenkins server logs.",
                ));
            }
            _ => {}
        }
        let body = resp.bytes().await.map_err(|_| malformed_test_report())?;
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
        let url = self.with_base("pluginManager/api/json?tree=plugins[shortName,active]");
        let Some(v) = self
            .http
            .try_get_json_once::<serde_json::Value>(&url, "check test report capability")
            .await
        else {
            return false;
        };
        v.get("plugins")
            .and_then(|p| p.as_array())
            .is_some_and(|plugins| {
                !plugins.iter().any(|p| {
                    p.get("shortName").and_then(|s| s.as_str()) == Some("junit")
                        && p.get("active").and_then(|a| a.as_bool()) == Some(true)
                })
            })
    }

    pub async fn download_artifact(
        &self,
        build_url: &str,
        relative_path: &str,
        dest_path: &Path,
    ) -> Result<u64, CliError> {
        let encoded = relative_path
            .split('/')
            .map(encode_uri_component)
            .collect::<Vec<_>>()
            .join("/");
        let ctx = format!("download artifact {relative_path}");
        let resp = self
            .http
            .request_raw(
                Method::GET,
                &join_url(build_url, &format!("artifact/{encoded}")),
                None,
                Redirects::Follow,
                0,
                &ctx,
            )
            .await?;
        let mut resp = self.http.expect_ok(resp, &ctx).await?;
        let io_err = |e: std::io::Error| {
            CliError::new(
                ErrorCode::UnexpectedError,
                format!("Unable to write {}: {e}", dest_path.display()),
                (),
            )
        };
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent).map_err(io_err)?;
        }
        let mut file = std::fs::File::create(dest_path).map_err(io_err)?;
        let mut written = 0u64;
        while let Some(chunk) = resp.chunk().await.map_err(|_| network_read_error(&ctx))? {
            file.write_all(&chunk).map_err(io_err)?;
            written += chunk.len() as u64;
        }
        file.flush().map_err(io_err)?;
        Ok(written)
    }

    pub async fn get_queue_build(
        &self,
        queue_url: &str,
    ) -> Result<Option<QueueBuildReference>, CliError> {
        let Some(item) = self.get_queue_item(queue_url).await? else {
            return Ok(None);
        };
        let number = item.executable.and_then(|e| e.number).filter(|&n| n > 0);
        let job_path = item
            .task
            .and_then(|t| t.url)
            .and_then(|u| url::Url::parse(&u).ok())
            .and_then(|u| queue_task_job_path(u.path()));
        Ok(Some(QueueBuildReference {
            build_url: job_path
                .zip(number)
                .map(|(p, n)| self.with_base(&format!("{p}/{n}/"))),
            build_number: number,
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
            .filter_map(|item| {
                let id = item.id.filter(|_| item.cancelled != Some(true))?;
                Some(QueueItemSummary {
                    id,
                    queue_url: item.url.as_deref().filter(|u| !u.is_empty()).map_or_else(
                        || self.with_base(&format!("queue/item/{id}/")),
                        |u| self.resolve_url(u),
                    ),
                    job_name: item.task.as_ref().and_then(|t| t.name.clone()),
                    job_url: item.task.as_ref().and_then(|t| t.url.clone()),
                    reason: item.why,
                    in_queue_since: item.in_queue_since,
                    blocked: item.blocked,
                    buildable: item.buildable,
                    stuck: item.stuck,
                })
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
        Ok(NodesSummary {
            total_nodes: nodes.len(),
            offline_nodes: nodes
                .iter()
                .filter(|n| n.offline || n.temporarily_offline)
                .count(),
            busy_executors: payload
                .busy_executors
                .unwrap_or_else(|| nodes.iter().map(|n| n.busy_executors).sum()),
            total_executors: payload
                .total_executors
                .unwrap_or_else(|| nodes.iter().map(|n| n.total_executors).sum()),
            nodes,
        })
    }

    pub async fn cancel_queue_item(&self, queue_url: &str) -> Result<bool, CliError> {
        let Some(ApiQueueItem { id: Some(id), .. }) = self.get_queue_item(queue_url).await? else {
            return Ok(false);
        };
        if id <= 0 {
            return Err(CliError::usage(
                "Invalid queue id.",
                "Provide a valid queue item id (e.g. 123).",
            ));
        }
        self.http
            .post_idempotent_ok(&PostRequest::new(
                self.with_base(&format!("queue/cancelItem?id={id}")),
                "cancel queue item",
            ))
            .await?;
        Ok(true)
    }

    pub async fn stop_build(&self, build_url: &str) -> Result<(), CliError> {
        self.http
            .post_idempotent_ok(&PostRequest::new(join_url(build_url, "stop"), "stop build"))
            .await
    }

    pub async fn list_pending_input_actions(
        &self,
        build_url: &str,
    ) -> Result<Vec<PendingInputAction>, CliError> {
        let ctx = "fetch pending input actions";
        let resp = self
            .http
            .request_raw(
                Method::GET,
                &join_url(build_url, "wfapi/pendingInputActions"),
                Some("application/json"),
                Redirects::Manual,
                self.http.default_retries(),
                ctx,
            )
            .await?;
        if resp.status().is_redirection() {
            return Err(login_redirect_error(ctx));
        }
        if resp.status() == StatusCode::NOT_FOUND {
            return Err(CliError::new(
                ErrorCode::PipelineInputUnsupported,
                format!(
                    "Jenkins returned HTTP 404 while trying to {ctx}; this build does not expose Pipeline input actions."
                ),
                "Pending inputs require a Pipeline build on a controller with the Pipeline REST API (pipeline-rest-api) and Pipeline Input Step plugins.",
            ));
        }
        let resp = self.http.expect_ok(resp, ctx).await?;
        let ct = header_text(resp.headers(), "content-type")
            .unwrap_or_default()
            .to_lowercase();
        let body = resp.text().await.unwrap_or_default();
        if is_html_body(&ct, &body) {
            return Err(CliError::new(
                ErrorCode::PipelineInputInvalidResponse,
                format!(
                    "Unexpected Jenkins response while trying to {ctx}: received an HTML page instead of JSON."
                ),
                "A login page or proxy probably intercepted the request. Check the controller URL and credentials with `auth status`.",
            ));
        }
        let data: serde_json::Value = serde_json::from_str(&body).map_err(|_| {
            CliError::new(
                ErrorCode::PipelineInputInvalidResponse,
                format!("Invalid JSON response while trying to {ctx}."),
                "Try again, or verify your Jenkins server is healthy.",
            )
        })?;
        let serde_json::Value::Array(entries) = data else {
            return Err(CliError::new(
                ErrorCode::PipelineInputInvalidResponse,
                format!(
                    "Unexpected Jenkins response while trying to {ctx}: expected a JSON array."
                ),
                (),
            ));
        };
        let entries: Vec<ApiPendingInputAction> = entries
            .into_iter()
            .filter_map(|e| serde_json::from_value(e).ok())
            .collect();
        Ok(normalize_pending_input_actions(&entries, build_url))
    }

    pub async fn submit_pending_input(
        &self,
        url: &str,
        operation: InputOperation,
    ) -> Result<PostSubmission, CliError> {
        let (ctx, body) = match operation {
            InputOperation::Approve => {
                ("approve pending input", Some(form_body(&[("json", "{}")])))
            }
            InputOperation::Abort => ("abort pending input", None),
        };
        self.http.submit_once(url, ctx, body, None).await
    }

    pub async fn get_replay_scripts(&self, build_url: &str) -> Result<ReplayScripts, CliError> {
        let ctx = "open the replay page";
        let replay_url = join_url(build_url, "replay/");
        let resp = self
            .http
            .request_raw(
                Method::GET,
                &replay_url,
                Some("text/html"),
                Redirects::Manual,
                self.http.default_retries(),
                ctx,
            )
            .await?;
        if resp.status().is_redirection() {
            return Err(login_redirect_error(ctx));
        }
        if resp.status() == StatusCode::NOT_FOUND {
            self.assert_build_exists(build_url).await?;
            return Err(CliError::new(
                ErrorCode::ReplayUnavailable,
                format!("Build {build_url} has no Replay page."),
                "Replay works only for Pipeline builds, of a job that is enabled, with the Job/Build permission.",
            ));
        }
        let page = self
            .http
            .expect_ok(resp, ctx)
            .await?
            .text()
            .await
            .unwrap_or_default();
        if let Some(scripts) = parse_replay_page(&page) {
            return Ok(scripts);
        }
        static REBUILD_FORM: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r#"(?i)<form\b[^>]*\baction="rebuild""#).unwrap());
        if REBUILD_FORM.is_match(&page) {
            return Err(CliError::new(
                ErrorCode::ReplayPermissionDenied,
                format!("Jenkins does not allow replaying {build_url} with an edited script."),
                [
                    "Replay needs the Run/Replay permission, which Job/Configure implies. A Pipeline that runs outside the Groovy sandbox also needs Overall/Administer.",
                    "A build whose script never compiled cannot be replayed either; replay a build that ran.",
                ],
            ));
        }
        Err(CliError::new(
            ErrorCode::JenkinsInvalidResponse,
            format!("Jenkins did not return a Replay page while trying to {ctx}."),
            format!("Open {replay_url} in a browser to check."),
        ))
    }

    pub async fn replay_build(
        &self,
        build_url: &str,
        job_url: &str,
        scripts: &ReplayScripts,
    ) -> Result<PostSubmission, CliError> {
        let mut form: serde_json::Map<String, serde_json::Value> = scripts
            .loaded_scripts
            .iter()
            .map(|(k, v)| (k.clone(), v.clone().into()))
            .collect();
        form.insert("mainScript".into(), scripts.main_script.clone().into());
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
                &tree_url(
                    job_url,
                    &format!("builds[number,actions[causes[{REPLAY_CAUSE_FIELDS}]]]{{0,{REPLAY_SEARCH_DEPTH}}}"),
                ),
                "list build history",
            )
            .await?;
        let started = builds
            .builds
            .unwrap_or_default()
            .into_iter()
            .filter_map(|b| {
                let n = b.number.filter(|&n| n > 0 && n > after_build_number)?;
                is_replay_by(b.actions.as_deref(), source_build_number, &self.user).then_some(n)
            })
            .min();
        if let Some(number) = started {
            return Ok(Some(TriggerBuildResult {
                job_url: Some(job_url.to_string()),
                build_url: Some(build_url_for(job_url, number)),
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
            .filter_map(|item| {
                let id = item.id.filter(|&id| id > after_queue_id)?;
                let same_job = job_path.is_some()
                    && item
                        .task
                        .as_ref()
                        .and_then(|t| t.url.as_deref())
                        .and_then(|u| url_path(u, None))
                        == job_path;
                (same_job && is_replay_by(item.actions.as_deref(), source_build_number, &self.user))
                    .then_some(id)
            })
            .max();
        Ok(queued.map(|id| TriggerBuildResult {
            job_url: Some(job_url.to_string()),
            queue_url: Some(self.with_base(&format!("queue/item/{id}/"))),
            queue_id: Some(id),
            ..TriggerBuildResult::default()
        }))
    }

    async fn assert_build_exists(&self, build_url: &str) -> Result<(), CliError> {
        let ctx = "fetch build status";
        let resp = self.http.get(&tree_url(build_url, "number"), ctx).await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Err(CliError::new(
                ErrorCode::BuildNotFound,
                format!("Build {build_url} does not exist."),
                "Check the build number with `history`.",
            ));
        }
        self.http.expect_ok(resp, ctx).await.map(drop)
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

    pub async fn get_console_text_size(&self, build_url: &str) -> Result<u64, CliError> {
        let ctx = "fetch build log size";
        let resp = self
            .http
            .request_raw(
                Method::HEAD,
                &join_url(build_url, "logText/progressiveText"),
                Some("application/json"),
                Redirects::Follow,
                self.http.default_retries(),
                ctx,
            )
            .await?;
        let resp = self.http.expect_ok(resp, ctx).await?;
        Ok(header_text(resp.headers(), "x-text-size")
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0))
    }

    pub async fn get_pipeline_node_description(
        &self,
        node_url: &str,
    ) -> Result<Option<ApiPipelineNode>, CliError> {
        self.try_get_wfapi_json(&self.resolve_url(node_url), "fetch pipeline node", None)
            .await
    }

    pub async fn get_pipeline_node_log(
        &self,
        log_url: &str,
    ) -> Result<Option<ApiPipelineNodeLog>, CliError> {
        let ctx = "fetch pipeline node logs";
        let resp = self.http.get_once(&self.resolve_url(log_url), ctx).await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let resp = self.http.expect_ok(resp, ctx).await?;
        read_json(resp, ctx).await.map(Some).map_err(|_| {
            CliError::new(
                ErrorCode::PipelineStageLogUnavailable,
                format!("Invalid JSON response while trying to {ctx}."),
                "Try the whole-build log instead.",
            )
        })
    }

    pub async fn get_pipeline_node_console_chunk(
        &self,
        console_url: &str,
        start: u64,
    ) -> Result<ConsoleChunk, CliError> {
        self.get_progressive_log_chunk(
            &join_url(&self.resolve_url(console_url), "logText/progressiveText"),
            start,
            "fetch pipeline node logs",
        )
        .await
    }

    pub async fn get_console_timestamps(
        &self,
        build_url: &str,
        end_line: Option<i64>,
        current_time: bool,
        append_log: bool,
    ) -> Result<Option<String>, CliError> {
        let ctx = "fetch build timestamps";
        let mut url = parse_url(&join_url(build_url, "timestamps/"))?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("time", "yyyy-MM-dd'T'HH:mm:ss.SSSXXX")
                .append_pair("timeZone", "UTC");
            if let Some(end) = end_line {
                q.append_pair("endLine", &end.max(0).to_string());
            }
            if current_time {
                q.append_pair("currentTime", "true");
            }
            if append_log {
                q.append_pair("appendLog", "true");
            }
        }
        let resp = self
            .http
            .request_raw(
                Method::GET,
                url.as_str(),
                Some("text/plain"),
                Redirects::Follow,
                0,
                ctx,
            )
            .await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        self.http
            .expect_ok(resp, ctx)
            .await?
            .text()
            .await
            .map(Some)
            .map_err(|_| network_read_error(ctx))
    }

    async fn get_progressive_log_chunk(
        &self,
        progressive_url: &str,
        start: u64,
        ctx: &str,
    ) -> Result<ConsoleChunk, CliError> {
        let mut url = parse_url(progressive_url)?;
        url.query_pairs_mut()
            .append_pair("start", &start.to_string());
        let resp = self
            .http
            .expect_ok(self.http.get(url.as_str(), ctx).await?, ctx)
            .await?;
        let text_size = header_text(resp.headers(), "x-text-size");
        let has_more = header_text(resp.headers(), "x-more-data")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
        let bytes = resp.bytes().await.map_err(|_| network_read_error(ctx))?;
        let next_start = text_size
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(start + bytes.len() as u64);
        Ok(ConsoleChunk {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            next_start,
            has_more,
        })
    }

    pub async fn validate_jenkinsfile(&self, jenkinsfile: &str) -> Result<Vec<String>, CliError> {
        let ctx = "validate the Jenkinsfile";
        let req = PostRequest::new(
            self.with_base("pipeline-model-converter/validateJenkinsfile"),
            ctx,
        )
        .body(form_body(&[("jenkinsfile", jenkinsfile)]))
        .manual_redirects();
        let resp = self.http.post(&req, WriteKind::Idempotent).await?;
        if resp.status().is_redirection() {
            return Err(login_redirect_error(ctx));
        }
        if resp.status() == StatusCode::NOT_FOUND {
            return Err(CliError::new(
                ErrorCode::LintUnavailable,
                format!(
                    "Jenkins at {} cannot validate Jenkinsfiles.",
                    self.http.base_url()
                ),
                "Validation needs the Pipeline: Declarative plugin (pipeline-model-definition); ask a Jenkins admin to install it.",
            ));
        }
        let v: serde_json::Value = read_json(self.http.expect_ok(resp, ctx).await?, ctx).await?;
        if v.get("status").and_then(|s| s.as_str()) == Some("ok")
            && let Some(data) = v.get("data")
        {
            match data.get("result").and_then(|r| r.as_str()) {
                Some("success") => return Ok(Vec::new()),
                Some("failure") => {
                    let raw_errors = match data.get("errors") {
                        None => Some(&[][..]),
                        Some(serde_json::Value::Array(a)) => Some(a.as_slice()),
                        Some(_) => None,
                    };
                    if let Some(raw_errors) = raw_errors {
                        let mut errors = Vec::new();
                        let mut valid = true;
                        for entry in raw_errors {
                            match entry.get("error") {
                                Some(serde_json::Value::String(s)) => errors.push(s.clone()),
                                Some(serde_json::Value::Array(a))
                                    if a.iter().all(serde_json::Value::is_string) =>
                                {
                                    errors.extend(
                                        a.iter().filter_map(|x| x.as_str().map(str::to_string)),
                                    );
                                }
                                _ => {
                                    valid = false;
                                    break;
                                }
                            }
                        }
                        if valid && !errors.is_empty() {
                            return Ok(errors);
                        }
                    }
                }
                _ => {}
            }
        }
        Err(CliError::new(
            ErrorCode::JenkinsInvalidResponse,
            format!("Jenkins returned no verdict while trying to {ctx}."),
            "Try again, or verify your Jenkins server is healthy.",
        ))
    }

    pub async fn trigger_build(
        &self,
        job_url: &str,
        params: &IndexMap<String, String>,
    ) -> Result<TriggerBuildResult, CliError> {
        let filtered: IndexMap<&str, &str> = params
            .iter()
            .filter_map(|(k, v)| Some((crate::util::trimmed(Some(k))?, v.as_str())))
            .collect();
        let parameterized = !filtered.is_empty()
            || self
                .get_job_parameter_definitions(job_url)
                .await
                .is_ok_and(|defs| !defs.is_empty());
        let mut url = parse_url(&join_url(
            job_url,
            if parameterized {
                "buildWithParameters"
            } else {
                "build"
            },
        ))?;
        url.query_pairs_mut().append_pair("delay", "0sec");
        let mut req = PostRequest::new(url.as_str(), "trigger build");
        if !filtered.is_empty() {
            let pairs: Vec<(&str, &str)> = filtered.into_iter().collect();
            req = req.body(form_body(&pairs));
        }
        let resp = self
            .http
            .expect_ok(
                self.http.post(&req, WriteKind::NonIdempotent).await?,
                "trigger build",
            )
            .await?;
        let queue_url = header_text(resp.headers(), "location")
            .and_then(|loc| url::Url::parse(&self.resolve_url(&loc)).ok())
            .and_then(|u| queue_item_path(u.path()))
            .map(|p| self.with_base(&format!("{p}/")));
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
            build_url: number.filter(|&n| n > 0).map(|n| build_url_for(job_url, n)),
            build_number: number,
        })
    }

    pub fn resolve_api_token(&self) -> Result<String, CliError> {
        self.http.api_token()
    }

    async fn resolve_queue_time_ms(
        &self,
        pipeline: Option<&PipelineInfo>,
        queue_id: Option<i64>,
        start_timestamp: Option<i64>,
    ) -> Option<i64> {
        if let Some(wait) = pipeline
            .and_then(|p| p.queue_duration_millis)
            .filter(|&w| w >= 0)
        {
            return Some(wait);
        }
        let (Some(id), Some(start)) = (queue_id.filter(|&id| id > 0), start_timestamp) else {
            return None;
        };
        let data: ApiQueueItem = self
            .http
            .try_get_json_once(
                &self.with_base(&format!("queue/item/{id}/api/json")),
                "fetch queue item",
            )
            .await?;
        Some(start - data.in_queue_since?).filter(|&w| w >= 0)
    }

    async fn get_queue_item(&self, queue_url: &str) -> Result<Option<ApiQueueItem>, CliError> {
        let url = tree_url(queue_url, "id,cancelled,task[url],executable[number]");
        match self
            .http
            .get_json::<ApiQueueItem>(&url, "fetch queue item")
            .await
        {
            Ok(item) => Ok(Some(item)),
            Err(e) if e.code == ErrorCode::JenkinsNotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub async fn get_pipeline_info(
        &self,
        build_url: &str,
        include_failure: bool,
    ) -> Result<Option<PipelineInfo>, CliError> {
        let base = canonical_job_url(build_url);
        if lock_mutex(&self.builds_without_wfapi).contains(&base) {
            return Ok(None);
        }
        let Some(mut info) = self
            .try_get_wfapi_json::<PipelineInfo>(
                &join_url(&base, "wfapi/describe"),
                "fetch pipeline stage",
                Some(&base),
            )
            .await?
        else {
            return Ok(None);
        };
        if include_failure {
            info.failure = self.get_pipeline_failure(&info).await?;
        }
        info.stages = info.stages.filter(|s| !s.is_empty());
        Ok(Some(info))
    }

    async fn get_pipeline_failure(
        &self,
        pipeline: &PipelineInfo,
    ) -> Result<Option<BuildFailure>, CliError> {
        let Some(failed_stage) = pipeline
            .stages
            .iter()
            .flatten()
            .filter_map(|s| Some((failure_rank(s.status.as_deref())?, s)))
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, s)| s)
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
            .and_then(|l| l.self_link.as_ref())
            .and_then(|l| l.href.as_deref())
            .filter(|h| !h.is_empty())
        else {
            return Ok(Some(fallback));
        };
        let Some(stage_node) = self.get_pipeline_node_description(link).await? else {
            return Ok(Some(fallback));
        };
        let failed_node = find_failed_pipeline_node(&stage_node);
        let msg = |n: &ApiPipelineNode| {
            n.error
                .as_ref()
                .and_then(|e| normalize_optional_string(e.message.as_deref()))
        };
        Ok(Some(BuildFailure {
            reason: failed_node
                .and_then(msg)
                .or_else(|| msg(&stage_node))
                .or_else(|| status_to_reason(failed_node.and_then(|n| n.status.as_deref())))
                .or_else(|| status_to_reason(stage_node.status.as_deref())),
            step_name: failed_node
                .and_then(|n| n.name.clone())
                .filter(|n| !n.is_empty())
                .or_else(|| stage_node.name.clone().filter(|n| !n.is_empty()))
                .or_else(|| stage_name.clone()),
            stage_name,
        }))
    }

    async fn try_get_wfapi_json<T: DeserializeOwned>(
        &self,
        url: &str,
        ctx: &str,
        record_404_base: Option<&str>,
    ) -> Result<Option<T>, CliError> {
        let res: Result<Option<T>, CliError> = async {
            let resp = self.http.get(url, ctx).await?;
            let status = resp.status();
            if status == StatusCode::NOT_FOUND
                && let Some(base) = record_404_base
            {
                lock_mutex(&self.builds_without_wfapi).insert(base.to_string());
            }
            if is_gateway_error(status.as_u16()) {
                return Err(self.http.http_error(resp, ctx).await);
            }
            if !status.is_success() {
                return Ok(None);
            }
            read_json(resp, ctx).await.map(Some)
        }
        .await;
        match res {
            Ok(v) => Ok(v),
            Err(e) if is_jenkins_unavailable(&e) => Err(e),
            Err(_) => Ok(None),
        }
    }
}

pub(crate) fn form_body(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs.iter().copied())
        .finish()
}

fn parse_url(value: &str) -> Result<url::Url, CliError> {
    url::Url::parse(value).map_err(|_| {
        CliError::new(
            ErrorCode::UnexpectedError,
            format!("Invalid URL: {value}"),
            (),
        )
    })
}

fn network_read_error(ctx: &str) -> CliError {
    CliError::new(
        ErrorCode::JenkinsUnreachable,
        format!("Network error while trying to {ctx}."),
        "Check your network and try again.",
    )
}

fn test_report_unavailable() -> CliError {
    CliError::new(
        ErrorCode::TestReportUnavailable,
        "Test-result reporting is unavailable on this Jenkins controller.",
        "Install or enable a compatible test-report publisher, then try again.",
    )
}

fn queue_item_path(path: &str) -> Option<String> {
    static QUEUE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"/(queue/item/\d+)/?$").unwrap());
    QUEUE.captures(path).map(|c| c[1].to_string())
}

fn queue_task_job_path(path: &str) -> Option<String> {
    static JOB: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"/(job/[^/]+(?:/job/[^/]+)*)/?$").unwrap());
    JOB.captures(path).map(|c| c[1].to_string())
}

fn not_a_job(job_url: &str) -> CliError {
    CliError::new(
        ErrorCode::JobNotFound,
        format!(
            "{} is not a job; it may be a folder or a multibranch project.",
            normalize_job_url(job_url)
        ),
        "Use the URL of a job inside it, such as a branch: <url>/job/<branch>/.",
    )
}

fn describe_raw_job(job: &ApiJob) -> String {
    let fields: serde_json::Map<String, serde_json::Value> = [
        ("_class", &job.class),
        ("name", &job.name),
        ("fullName", &job.full_name),
        ("url", &job.url),
    ]
    .into_iter()
    .filter_map(|(k, v)| Some((k.to_string(), v.clone()?.into())))
    .collect();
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
