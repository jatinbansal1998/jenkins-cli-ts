//! Finds the Pipeline node logs `logs --stage`, `--stage-id` and `--failed`
//! read.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};

use futures_util::stream::{self, StreamExt};

use crate::error::{CliError, ErrorCode};
use crate::format::status::is_settled_stage_status;
use crate::jenkins::client::{JENKINS_READ_LIMIT, JenkinsClient};
use crate::jenkins::models::{ApiPipelineNode, PipelineStage};
use crate::jenkins::normalize::failure_rank;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineLogIdentity {
    pub stage_id: String,
    pub stage_name: String,
    pub node_id: String,
    pub node_name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineLogSource {
    pub identity: PipelineLogIdentity,
    pub status: Option<String>,
    pub console_url: Option<String>,
    pub complete_text: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PipelineLogSelection {
    pub stage: GraphNode,
    pub selected: GraphNode,
    pub sources: Vec<PipelineLogSource>,
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphNode {
    pub id: String,
    pub name: String,
    pub status: Option<String>,
    pub start_time_millis: Option<i64>,
    pub parent_ids: Vec<String>,
    pub stage_id: String,
    pub stage_name: String,
    pub is_stage: bool,
    pub self_url: Option<String>,
    pub log_url: Option<String>,
    pub error_message: Option<String>,
    pub path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PipelineLogSelector {
    pub stage: Option<String>,
    pub stage_id: Option<String>,
    pub failed: bool,
}

pub struct PipelineLogResolver {
    build_url: String,
    selector: PipelineLogSelector,
    settled_stage_details: HashMap<String, ApiPipelineNode>,
    console_urls: HashMap<String, String>,
}

impl PipelineLogResolver {
    pub fn new(build_url: &str, selector: PipelineLogSelector) -> PipelineLogResolver {
        PipelineLogResolver {
            build_url: build_url.to_string(),
            selector,
            settled_stage_details: HashMap::new(),
            console_urls: HashMap::new(),
        }
    }

    pub async fn resolve(
        &mut self,
        client: &JenkinsClient,
        stages: Option<&[PipelineStage]>,
    ) -> Result<PipelineLogSelection, CliError> {
        let stages = stages.unwrap_or_default();
        if stages.is_empty() {
            return Err(
                self.capability_error("Pipeline stage metadata is unavailable for this build.")
            );
        }
        let mut graph: Vec<GraphNode> = stages
            .iter()
            .map(|s| graph_node_from_api(s, None))
            .collect();
        let stage_indexes: Vec<usize> = (0..graph.len()).collect();
        let selected_stage = select_stage(&graph, &stage_indexes, &self.selector)?;
        let detail_indexes = selected_stage.map_or(stage_indexes, |i| vec![i]);
        let by_id = self
            .add_stage_details(client, &mut graph, &detail_indexes)
            .await?;

        let selected = match selected_stage {
            Some(i) if self.selector.failed => worst_failed_node(&graph, &graph[i].id).unwrap_or(i),
            Some(i) => i,
            None => find_node(
                &graph,
                self.selector.stage_id.as_deref().unwrap_or_default().trim(),
            )?,
        };
        let selected_node = graph[selected].clone();
        let stage_node = graph
            .iter()
            .find(|n| n.is_stage && n.id == selected_node.stage_id)
            .cloned()
            .unwrap_or_else(|| selected_node.clone());
        let mut source_nodes: Vec<GraphNode> =
            if selected_node.log_url.is_some() && !self.selector.failed {
                vec![selected_node.clone()]
            } else {
                graph
                    .iter()
                    .filter(|n| {
                        n.stage_id == stage_node.id
                            && n.log_url.is_some()
                            && (self.selector.failed
                                || selected_node.is_stage
                                || is_descendant_of_indexed(n, &selected_node, &graph, &by_id))
                    })
                    .cloned()
                    .collect()
            };
        if source_nodes.is_empty() {
            return Err(self.capability_error(format!(
                "Pipeline log metadata is unavailable for {}.",
                selected_node.path
            )));
        }
        source_nodes.sort_by(compare_nodes);

        let sources = self
            .read_sources(client, &source_nodes, &stage_node)
            .await?;
        if sources.is_empty() {
            return Err(self.capability_error(format!(
                "Jenkins does not expose a readable log for {}.",
                selected_node.path
            )));
        }

        let failure_reason =
            worst_failed_node(&graph, &stage_node.id).and_then(|i| graph[i].error_message.clone());
        Ok(PipelineLogSelection {
            stage: stage_node,
            selected: selected_node,
            sources,
            failure_reason,
        })
    }

    fn capability_error(&self, message: impl Into<String>) -> CliError {
        CliError::new(
            ErrorCode::PipelineStageLogUnavailable,
            message,
            format!(
                "Run logs --build-url {} without --stage or --failed.",
                self.build_url
            ),
        )
    }

    async fn add_stage_details(
        &mut self,
        client: &JenkinsClient,
        graph: &mut Vec<GraphNode>,
        stage_indexes: &[usize],
    ) -> Result<HashMap<String, usize>, CliError> {
        let requests: Vec<_> = stage_indexes
            .iter()
            .map(|&i| {
                (
                    graph[i].self_url.clone(),
                    self.settled_stage_details.get(&graph[i].id).cloned(),
                )
            })
            .collect();
        let details: Vec<Result<Option<ApiPipelineNode>, CliError>> = stream::iter(requests)
            .map(|(self_url, cached)| async move {
                if cached.is_some() {
                    return Ok(cached);
                }
                match self_url {
                    Some(url) => client.get_pipeline_node_description(&url).await,
                    None => Ok(None),
                }
            })
            .buffered(JENKINS_READ_LIMIT)
            .collect()
            .await;

        for (&i, detail) in stage_indexes.iter().zip(details) {
            let Some(detail) = detail? else {
                continue;
            };
            let stage_id = graph[i].id.clone();
            if is_settled_stage_status(graph[i].status.as_deref())
                && all_nodes_settled(detail.stage_flow_nodes.as_deref().unwrap_or_default())
            {
                self.settled_stage_details
                    .insert(stage_id.clone(), detail.clone());
            }
            if let Some(u) = link_href(&detail, true) {
                graph[i].log_url = Some(u);
            }
            if let Some(u) = link_href(&detail, false) {
                graph[i].self_url = Some(u);
            }
            graph[i].error_message = detail.error.as_ref().and_then(|e| e.message.clone());
            let parents = normalize_parent_ids(detail.parent_nodes.as_deref());
            if !parents.is_empty() {
                graph[i].parent_ids = parents;
            }
            let stage_name = graph[i].name.clone();
            for node in detail.stage_flow_nodes.as_deref().unwrap_or_default() {
                add_node_recursively(graph, node, &stage_id, &stage_name);
            }
        }

        let by_id = index_by_id(graph);
        let paths: Vec<String> = graph
            .iter()
            .map(|n| build_display_path(n, graph, &by_id))
            .collect();
        for (node, path) in graph.iter_mut().zip(paths) {
            node.path = path;
        }
        Ok(by_id)
    }

    async fn read_sources(
        &mut self,
        client: &JenkinsClient,
        nodes: &[GraphNode],
        stage: &GraphNode,
    ) -> Result<Vec<PipelineLogSource>, CliError> {
        let requests: Vec<_> = nodes
            .iter()
            .map(|n| (n.clone(), self.console_urls.get(&n.id).cloned()))
            .collect();
        let results: Vec<Result<Option<PipelineLogSource>, CliError>> = stream::iter(requests)
            .map(|(node, known)| async move { read_source(client, &node, stage, known).await })
            .buffered(JENKINS_READ_LIMIT)
            .collect()
            .await;
        let mut sources = Vec::new();
        for result in results {
            if let Some(source) = result? {
                if let Some(url) = &source.console_url {
                    self.console_urls
                        .insert(source.identity.node_id.clone(), url.clone());
                }
                sources.push(source);
            }
        }
        Ok(sources)
    }
}

async fn read_source(
    client: &JenkinsClient,
    node: &GraphNode,
    stage: &GraphNode,
    known_console_url: Option<String>,
) -> Result<Option<PipelineLogSource>, CliError> {
    let mut source = PipelineLogSource {
        identity: PipelineLogIdentity {
            stage_id: stage.id.clone(),
            stage_name: stage.name.clone(),
            node_id: node.id.clone(),
            node_name: node.name.clone(),
            path: node.path.clone(),
        },
        status: node.status.clone(),
        console_url: known_console_url,
        complete_text: None,
    };
    if source.console_url.is_some() {
        return Ok(Some(source));
    }
    let Some(log_url) = node.log_url.as_deref() else {
        return Ok(None);
    };
    let Some(log) = client.get_pipeline_node_log(log_url).await? else {
        return Ok(None);
    };
    if let Some(url) = log.console_url.filter(|u| !u.is_empty()) {
        source.console_url = Some(url);
        return Ok(Some(source));
    }
    if let Some(text) = log.text
        && log.has_more != Some(true)
    {
        source.complete_text = Some(text);
        return Ok(Some(source));
    }
    Ok(None)
}

pub fn is_settled_pipeline_status(status: Option<&str>) -> bool {
    is_settled_stage_status(status)
}

fn all_nodes_settled(nodes: &[ApiPipelineNode]) -> bool {
    nodes.iter().all(|n| {
        is_settled_stage_status(n.status.as_deref())
            && all_nodes_settled(n.stage_flow_nodes.as_deref().unwrap_or_default())
    })
}

fn link_href(node: &ApiPipelineNode, log: bool) -> Option<String> {
    let links = node.links.as_ref()?;
    if log { &links.log } else { &links.self_link }
        .as_ref()?
        .href
        .clone()
}

fn normalize_parent_ids(values: Option<&[String]>) -> Vec<String> {
    values
        .unwrap_or_default()
        .iter()
        .filter(|id| !id.is_empty())
        .cloned()
        .collect()
}

fn graph_node_from_api(node: &ApiPipelineNode, stage: Option<(&str, &str)>) -> GraphNode {
    let raw_id = node.id.as_deref().unwrap_or_default().trim();
    let is_stage = stage.is_none();
    let id = if raw_id.is_empty() && is_stage {
        "unknown"
    } else {
        raw_id
    }
    .to_string();
    let name = node
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || format!("{} {id}", if is_stage { "Stage" } else { "Node" }),
            str::to_string,
        );
    let (stage_id, stage_name, path) = match stage {
        Some((sid, sname)) => (sid.to_string(), sname.to_string(), sname.to_string()),
        None => (id.clone(), name.clone(), name.clone()),
    };
    GraphNode {
        id,
        name,
        status: node.status.clone(),
        start_time_millis: node.start_time_millis,
        parent_ids: normalize_parent_ids(node.parent_nodes.as_deref()),
        stage_id,
        stage_name,
        is_stage,
        self_url: link_href(node, false),
        log_url: link_href(node, true),
        error_message: (!is_stage)
            .then(|| node.error.as_ref().and_then(|e| e.message.clone()))
            .flatten(),
        path,
    }
}

fn add_node_recursively(
    graph: &mut Vec<GraphNode>,
    node: &ApiPipelineNode,
    stage_id: &str,
    stage_name: &str,
) {
    let id = node.id.as_deref().unwrap_or_default().trim();
    if id.is_empty() {
        return;
    }
    if !graph.iter().any(|entry| entry.id == id) {
        graph.push(graph_node_from_api(node, Some((stage_id, stage_name))));
    }
    for child in node.stage_flow_nodes.as_deref().unwrap_or_default() {
        add_node_recursively(graph, child, stage_id, stage_name);
    }
}

fn index_by_id(graph: &[GraphNode]) -> HashMap<String, usize> {
    graph
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.clone(), i))
        .collect()
}

fn select_stage(
    graph: &[GraphNode],
    stages: &[usize],
    selector: &PipelineLogSelector,
) -> Result<Option<usize>, CliError> {
    if selector.failed {
        return stages
            .iter()
            .copied()
            .filter_map(|i| Some((failure_rank(graph[i].status.as_deref())?, i)))
            .min_by(|(ra, a), (rb, b)| {
                ra.cmp(rb)
                    .then_with(|| compare_nodes(&graph[*a], &graph[*b]))
            })
            .map(|(_, i)| Some(i))
            .ok_or_else(|| {
                CliError::new(
                    ErrorCode::FailedStageUnavailable,
                    "Jenkins did not report a failed Pipeline stage for this build.",
                    "Run the whole-build log to inspect non-Pipeline failures.",
                )
            });
    }
    if let Some(id) = selector
        .stage_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(stages.iter().copied().find(|&i| graph[i].id == id));
    }
    let requested = selector.stage.as_deref().unwrap_or_default().trim();
    let mut matches: Vec<usize> = stages
        .iter()
        .copied()
        .filter(|&i| graph[i].name == requested)
        .collect();
    if matches.is_empty() {
        let lower = requested.to_lowercase();
        matches = stages
            .iter()
            .copied()
            .filter(|&i| graph[i].name.to_lowercase() == lower)
            .collect();
    }
    match matches.as_slice() {
        [only] => Ok(Some(*only)),
        [] => Err(CliError::new(
            ErrorCode::PipelineStageNotFound,
            format!("Pipeline stage \"{requested}\" was not found."),
            format_candidates(graph, stages),
        )),
        _ => Err(CliError::new(
            ErrorCode::AmbiguousStageSelector,
            format!("Pipeline stage name \"{requested}\" is ambiguous."),
            [
                format_candidates(graph, &matches),
                "Use --stage-id <id> to select one.".to_string(),
            ],
        )),
    }
}

fn find_node(graph: &[GraphNode], id: &str) -> Result<usize, CliError> {
    graph.iter().position(|n| n.id == id).ok_or_else(|| {
        let stages: Vec<usize> = (0..graph.len()).filter(|&i| graph[i].is_stage).collect();
        CliError::new(
            ErrorCode::PipelineStageNotFound,
            format!("No Pipeline stage or node has id {id}."),
            format_candidates(graph, &stages),
        )
    })
}

fn build_display_path(
    node: &GraphNode,
    graph: &[GraphNode],
    by_id: &HashMap<String, usize>,
) -> String {
    let mut parts = VecDeque::from([node.name.as_str()]);
    let mut visited = HashSet::from([node.id.as_str()]);
    let mut current = node;
    while let Some(i) = find_nearest_parent(current, graph, by_id) {
        let parent = &graph[i];
        if !visited.insert(&parent.id) {
            break;
        }
        parts.push_front(&parent.name);
        if parent.is_stage {
            break;
        }
        current = parent;
    }
    if parts.front() != Some(&node.stage_name.as_str()) {
        parts.push_front(&node.stage_name);
    }
    Vec::from(parts).join(" / ")
}

fn find_nearest_parent(
    node: &GraphNode,
    graph: &[GraphNode],
    by_id: &HashMap<String, usize>,
) -> Option<usize> {
    node.parent_ids
        .iter()
        .find_map(|id| {
            by_id
                .get(id)
                .copied()
                .filter(|&i| graph[i].stage_id == node.stage_id)
        })
        .or_else(|| by_id.get(&node.stage_id).copied())
}

#[cfg(test)]
fn is_descendant_of(node: &GraphNode, ancestor: &GraphNode, graph: &[GraphNode]) -> bool {
    is_descendant_of_indexed(node, ancestor, graph, &index_by_id(graph))
}

fn is_descendant_of_indexed(
    node: &GraphNode,
    ancestor: &GraphNode,
    graph: &[GraphNode],
    by_id: &HashMap<String, usize>,
) -> bool {
    let mut pending: VecDeque<&str> = node.parent_ids.iter().map(String::as_str).collect();
    let mut visited = HashSet::new();
    while let Some(id) = pending.pop_front() {
        if id == ancestor.id {
            return true;
        }
        if visited.insert(id)
            && let Some(&i) = by_id.get(id)
        {
            pending.extend(graph[i].parent_ids.iter().map(String::as_str));
        }
    }
    ancestor.is_stage && node.stage_id == ancestor.id
}

fn compare_nodes(a: &GraphNode, b: &GraphNode) -> Ordering {
    a.start_time_millis
        .unwrap_or(0)
        .cmp(&b.start_time_millis.unwrap_or(0))
        .then_with(|| compare_numeric(&a.id, &b.id))
}

fn worst_failed_node(graph: &[GraphNode], stage_id: &str) -> Option<usize> {
    (0..graph.len())
        .filter(|&i| graph[i].stage_id == stage_id)
        .filter_map(|i| Some((failure_rank(graph[i].status.as_deref())?, i)))
        .min_by(|(ra, a), (rb, b)| {
            let (a, b) = (&graph[*a], &graph[*b]);
            ra.cmp(rb)
                .then_with(|| b.parent_ids.len().cmp(&a.parent_ids.len()))
                .then_with(|| compare_nodes(a, b))
        })
        .map(|(_, i)| i)
}

/// Numeric-aware comparison (`"9" < "10"`), splitting digit and non-digit runs.
fn compare_numeric(mut a: &str, mut b: &str) -> Ordering {
    fn next_run<'a>(s: &mut &'a str) -> Option<(&'a str, bool)> {
        let first = s.chars().next()?;
        let digits = first.is_ascii_digit();
        let end = s
            .char_indices()
            .find(|&(_, c)| c.is_ascii_digit() != digits)
            .map_or(s.len(), |(i, _)| i);
        let (head, rest) = s.split_at(end);
        *s = rest;
        Some((head, digits))
    }
    loop {
        match (next_run(&mut a), next_run(&mut b)) {
            (Some((x, true)), Some((y, true))) => {
                let ord = x.parse::<u128>().ok().cmp(&y.parse::<u128>().ok());
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some((x, _)), Some((y, _))) => {
                let ord = x.to_lowercase().cmp(&y.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
}

fn format_candidates(graph: &[GraphNode], indexes: &[usize]) -> String {
    let mut nodes: Vec<&GraphNode> = indexes.iter().map(|&i| &graph[i]).collect();
    nodes.sort_by(|a, b| compare_nodes(a, b));
    if nodes.is_empty() {
        return "No Pipeline stages were reported.".to_string();
    }
    let list: Vec<String> = nodes
        .iter()
        .map(|n| format!("{} (id {})", n.path, n.id))
        .collect();
    format!("Available Pipeline stages: {}.", list.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, start: i64, parents: &[&str]) -> GraphNode {
        GraphNode {
            id: id.to_string(),
            name: format!("N{id}"),
            status: None,
            start_time_millis: Some(start),
            parent_ids: parents.iter().map(|p| p.to_string()).collect(),
            stage_id: "1".to_string(),
            stage_name: "Build".to_string(),
            is_stage: false,
            self_url: None,
            log_url: None,
            error_message: None,
            path: String::new(),
        }
    }

    #[test]
    fn node_ids_sort_numerically_after_start_time() {
        let mut nodes = [node("10", 0, &[]), node("9", 0, &[]), node("2", -1, &[])];
        nodes.sort_by(compare_nodes);
        let ids: Vec<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["2", "9", "10"]);
    }

    #[test]
    fn display_path_walks_parents_up_to_the_stage() {
        let mut stage = node("1", 0, &[]);
        stage.is_stage = true;
        stage.name = "Build".to_string();
        let graph = vec![stage, node("5", 0, &["1"]), node("6", 0, &["5"])];
        let by_id = index_by_id(&graph);
        assert_eq!(
            build_display_path(&graph[2], &graph, &by_id),
            "Build / N5 / N6"
        );
        assert!(is_descendant_of(&graph[2], &graph[1], &graph));
        assert!(!is_descendant_of(&graph[1], &graph[2], &graph));
    }
}
