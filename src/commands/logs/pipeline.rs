//! Finds the Pipeline node logs `logs --stage`, `--stage-id` and `--failed`
//! read. Ported from `src/pipeline-logs.ts`.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};

use futures_util::stream::{self, StreamExt};

use crate::error::{CliError, ErrorCode};
use crate::jenkins::client::{JENKINS_READ_LIMIT, JenkinsClient};
use crate::jenkins::models::{ApiPipelineNode, PipelineStage};
use crate::jenkins::normalize::{failure_rank, is_failure_status};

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
    pub start_time_millis: Option<i64>,
    /// Set for a log that can be read progressively.
    pub console_url: Option<String>,
    /// Set instead when Jenkins returned the finished node's whole log.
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

/// One resolver serves a whole `logs` run. A follow loop calls `resolve` on
/// every poll, so it remembers what cannot change: the detail of a stage that
/// has finished and each node's console URL.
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
            return Err(self.capability_error(
                "Pipeline stage metadata is unavailable for this build.".to_string(),
            ));
        }
        let mut graph: Vec<GraphNode> = stages.iter().map(to_stage_node).collect();
        let stage_indexes: Vec<usize> = (0..graph.len()).collect();
        let selected_stage = select_stage(&graph, &stage_indexes, &self.selector)?;
        // Only a --stage-id naming a step inside some stage needs every stage.
        let detail_indexes = match selected_stage {
            Some(index) => vec![index],
            None => stage_indexes,
        };
        self.add_stage_details(client, &mut graph, &detail_indexes)
            .await?;

        let selected = match selected_stage {
            Some(index) => select_in_stage(&graph, index, &self.selector),
            None => find_node(
                &graph,
                self.selector.stage_id.as_deref().unwrap_or_default().trim(),
            )?,
        };
        let selected_node = graph[selected].clone();
        let stage = graph
            .iter()
            .position(|node| node.is_stage && node.id == selected_node.stage_id)
            .unwrap_or(selected);
        let stage_node = graph[stage].clone();
        let mut source_nodes: Vec<GraphNode> =
            if selected_node.log_url.is_some() && !self.selector.failed {
                vec![selected_node.clone()]
            } else {
                graph
                    .iter()
                    .filter(|node| {
                        node.stage_id == stage_node.id
                            && node.log_url.is_some()
                            && (self.selector.failed
                                || selected_node.is_stage
                                || is_descendant_of(node, &selected_node, &graph))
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

        let failure_reason = worst_failed_node(&graph, &stage_node.id)
            .and_then(|index| graph[index].error_message.clone());

        Ok(PipelineLogSelection {
            stage: stage_node,
            selected: selected_node,
            sources,
            failure_reason,
        })
    }

    fn capability_error(&self, message: String) -> CliError {
        CliError::new(
            ErrorCode::PipelineStageLogUnavailable,
            message,
            vec![format!(
                "Run logs --build-url {} without --stage or --failed.",
                self.build_url
            )],
        )
    }

    async fn add_stage_details(
        &mut self,
        client: &JenkinsClient,
        graph: &mut Vec<GraphNode>,
        stage_indexes: &[usize],
    ) -> Result<(), CliError> {
        let requests: Vec<(GraphNode, Option<ApiPipelineNode>)> = stage_indexes
            .iter()
            .map(|index| {
                let stage = graph[*index].clone();
                let cached = self.settled_stage_details.get(&stage.id).cloned();
                (stage, cached)
            })
            .collect();
        let details: Vec<Result<Option<ApiPipelineNode>, CliError>> = stream::iter(requests)
            .map(|(stage, cached)| async move {
                if cached.is_some() {
                    return Ok(cached);
                }
                let Some(self_url) = stage.self_url.clone() else {
                    return Ok(None);
                };
                let detail = client.get_pipeline_node_description(&self_url).await?;
                Ok(detail)
            })
            .buffered(JENKINS_READ_LIMIT)
            .collect()
            .await;

        // Merged in stage order: a node reported under two stages keeps the first.
        for (index, detail) in stage_indexes.iter().zip(details) {
            let Some(detail) = detail? else {
                continue;
            };
            let stage_id = graph[*index].id.clone();
            // A running stage keeps gaining steps, so only a finished one is
            // kept. Its steps are checked too: a cached step still marked
            // running would be re-read on every later poll.
            if is_settled_pipeline_status(graph[*index].status.as_deref())
                && all_nodes_settled(detail.stage_flow_nodes.as_deref().unwrap_or_default())
            {
                self.settled_stage_details
                    .insert(stage_id.clone(), detail.clone());
            }
            merge_stage_detail(&mut graph[*index], &detail);
            let stage_name = graph[*index].name.clone();
            for node in detail.stage_flow_nodes.as_deref().unwrap_or_default() {
                add_node_recursively(graph, node, &stage_id, &stage_name);
            }
        }

        let by_id = index_by_id(graph);
        let paths: Vec<String> = graph
            .iter()
            .map(|node| build_display_path(node, graph, &by_id))
            .collect();
        for (node, path) in graph.iter_mut().zip(paths) {
            node.path = path;
        }
        Ok(())
    }

    async fn read_sources(
        &mut self,
        client: &JenkinsClient,
        nodes: &[GraphNode],
        stage: &GraphNode,
    ) -> Result<Vec<PipelineLogSource>, CliError> {
        let requests: Vec<(GraphNode, Option<String>)> = nodes
            .iter()
            .map(|node| (node.clone(), self.console_urls.get(&node.id).cloned()))
            .collect();
        let results: Vec<Result<Option<PipelineLogSource>, CliError>> = stream::iter(requests)
            .map(|(node, known_console_url)| async move {
                read_source(client, &node, stage, known_console_url).await
            })
            .buffered(JENKINS_READ_LIMIT)
            .collect()
            .await;
        let mut sources = Vec::new();
        for result in results {
            if let Some(source) = result? {
                if let Some(console_url) = &source.console_url {
                    self.console_urls
                        .insert(source.identity.node_id.clone(), console_url.clone());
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
        start_time_millis: node.start_time_millis,
        console_url: None,
        complete_text: None,
    };
    if known_console_url.is_some() {
        source.console_url = known_console_url;
        return Ok(Some(source));
    }
    let Some(log_url) = node.log_url.as_deref() else {
        return Ok(None);
    };
    let Some(log) = client.get_pipeline_node_log(log_url).await? else {
        return Ok(None);
    };
    if let Some(console_url) = log.console_url.filter(|url| !url.is_empty()) {
        source.console_url = Some(console_url);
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

/// True once a wfapi node can no longer change its steps or log.
pub fn is_settled_pipeline_status(status: Option<&str>) -> bool {
    let normalized = status.map(|status| status.trim().to_uppercase());
    matches!(
        normalized.as_deref(),
        Some("SUCCESS" | "UNSTABLE" | "ABORTED")
    ) || is_failure_status(normalized.as_deref())
}

fn all_nodes_settled(nodes: &[ApiPipelineNode]) -> bool {
    nodes.iter().all(|node| {
        is_settled_pipeline_status(node.status.as_deref())
            && all_nodes_settled(node.stage_flow_nodes.as_deref().unwrap_or_default())
    })
}

fn link_href(node: &ApiPipelineNode, log: bool) -> Option<String> {
    let links = node.links.as_ref()?;
    let link = if log { &links.log } else { &links.self_link };
    link.as_ref()?.href.clone()
}

fn normalize_id(value: Option<&str>) -> String {
    value.unwrap_or_default().trim().to_string()
}

fn normalize_parent_ids(values: Option<&[String]>) -> Vec<String> {
    values
        .unwrap_or_default()
        .iter()
        .filter(|id| !id.is_empty())
        .cloned()
        .collect()
}

fn to_stage_node(stage: &PipelineStage) -> GraphNode {
    let mut id = normalize_id(stage.id.as_deref());
    if id.is_empty() {
        id = "unknown".to_string();
    }
    let name = match stage.name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => format!("Stage {id}"),
    };
    GraphNode {
        id: id.clone(),
        name: name.clone(),
        status: stage.status.clone(),
        start_time_millis: stage.start_time_millis,
        parent_ids: normalize_parent_ids(stage.parent_nodes.as_deref()),
        stage_id: id,
        stage_name: name.clone(),
        is_stage: true,
        self_url: link_href(stage, false),
        log_url: link_href(stage, true),
        error_message: None,
        path: name,
    }
}

fn merge_stage_detail(stage: &mut GraphNode, detail: &ApiPipelineNode) {
    if let Some(log_url) = link_href(detail, true) {
        stage.log_url = Some(log_url);
    }
    if let Some(self_url) = link_href(detail, false) {
        stage.self_url = Some(self_url);
    }
    stage.error_message = detail
        .error
        .as_ref()
        .and_then(|error| error.message.clone());
    let parents = normalize_parent_ids(detail.parent_nodes.as_deref());
    if !parents.is_empty() {
        stage.parent_ids = parents;
    }
}

fn add_node_recursively(
    graph: &mut Vec<GraphNode>,
    node: &ApiPipelineNode,
    stage_id: &str,
    stage_name: &str,
) {
    let id = normalize_id(node.id.as_deref());
    if id.is_empty() {
        return;
    }
    if !graph.iter().any(|entry| entry.id == id) {
        let name = match node.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => format!("Node {id}"),
        };
        graph.push(GraphNode {
            id,
            name,
            status: node.status.clone(),
            start_time_millis: node.start_time_millis,
            parent_ids: normalize_parent_ids(node.parent_nodes.as_deref()),
            stage_id: stage_id.to_string(),
            stage_name: stage_name.to_string(),
            is_stage: false,
            self_url: link_href(node, false),
            log_url: link_href(node, true),
            error_message: node.error.as_ref().and_then(|error| error.message.clone()),
            path: stage_name.to_string(),
        });
    }
    for child in node.stage_flow_nodes.as_deref().unwrap_or_default() {
        add_node_recursively(graph, child, stage_id, stage_name);
    }
}

/// Node id to graph index; a later duplicate wins, as with a JS `Map`.
fn index_by_id(graph: &[GraphNode]) -> HashMap<String, usize> {
    graph
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id.clone(), index))
        .collect()
}

/// Picks the stage a selector names from the wfapi stage list alone. `None`
/// when --stage-id names no stage: it may name a step inside one.
fn select_stage(
    graph: &[GraphNode],
    stage_indexes: &[usize],
    selector: &PipelineLogSelector,
) -> Result<Option<usize>, CliError> {
    let stages: Vec<usize> = stage_indexes.to_vec();
    if selector.failed {
        let first_failed = stages
            .iter()
            .copied()
            .filter_map(|index| Some((failure_rank(graph[index].status.as_deref())?, index)))
            .min_by(|(rank_a, a), (rank_b, b)| {
                rank_a
                    .cmp(rank_b)
                    .then_with(|| compare_nodes(&graph[*a], &graph[*b]))
            })
            .map(|(_, index)| index);
        return match first_failed {
            Some(index) => Ok(Some(index)),
            None => Err(CliError::new(
                ErrorCode::FailedStageUnavailable,
                "Jenkins did not report a failed Pipeline stage for this build.",
                vec!["Run the whole-build log to inspect non-Pipeline failures.".to_string()],
            )),
        };
    }
    if let Some(requested_id) = selector
        .stage_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return Ok(stages
            .into_iter()
            .find(|index| graph[*index].id == requested_id));
    }
    let requested_name = selector.stage.as_deref().unwrap_or_default().trim();
    let named = |same: &dyn Fn(&str) -> bool| -> Vec<usize> {
        stages
            .iter()
            .copied()
            .filter(|index| same(&graph[*index].name))
            .collect()
    };
    // `--stage deploy` for a `Deploy` stage: an exact name wins, but a
    // different case alone should not cost a retry.
    let mut matches = named(&|name| name == requested_name);
    if matches.is_empty() {
        let requested = requested_name.to_lowercase();
        matches = named(&|name| name.to_lowercase() == requested);
    }
    match matches.len() {
        1 => Ok(Some(matches[0])),
        0 => Err(CliError::new(
            ErrorCode::PipelineStageNotFound,
            format!("Pipeline stage \"{requested_name}\" was not found."),
            vec![format_candidates(graph, &stages)],
        )),
        _ => Err(CliError::new(
            ErrorCode::AmbiguousStageSelector,
            format!("Pipeline stage name \"{requested_name}\" is ambiguous."),
            vec![
                format_candidates(graph, &matches),
                "Use --stage-id <id> to select one.".to_string(),
            ],
        )),
    }
}

fn select_in_stage(graph: &[GraphNode], stage: usize, selector: &PipelineLogSelector) -> usize {
    if !selector.failed {
        return stage;
    }
    worst_failed_node(graph, &graph[stage].id).unwrap_or(stage)
}

fn find_node(graph: &[GraphNode], id: &str) -> Result<usize, CliError> {
    graph.iter().position(|node| node.id == id).ok_or_else(|| {
        let stages: Vec<usize> = (0..graph.len())
            .filter(|index| graph[*index].is_stage)
            .collect();
        CliError::new(
            ErrorCode::PipelineStageNotFound,
            format!("No Pipeline stage or node has id {id}."),
            vec![format_candidates(graph, &stages)],
        )
    })
}

fn build_display_path(
    node: &GraphNode,
    graph: &[GraphNode],
    by_id: &HashMap<String, usize>,
) -> String {
    let mut parts = VecDeque::from([node.name.clone()]);
    let mut visited = HashSet::from([node.id.clone()]);
    let mut parent = find_nearest_parent(node, graph, by_id);
    while let Some(index) = parent {
        let current = &graph[index];
        if visited.contains(&current.id) {
            break;
        }
        visited.insert(current.id.clone());
        parts.push_front(current.name.clone());
        if current.is_stage {
            break;
        }
        parent = find_nearest_parent(current, graph, by_id);
    }
    if parts.front() != Some(&node.stage_name) {
        parts.push_front(node.stage_name.clone());
    }
    Vec::from(parts).join(" / ")
}

/// The graph index of the parent in the same stage, else of the stage.
fn find_nearest_parent(
    node: &GraphNode,
    graph: &[GraphNode],
    by_id: &HashMap<String, usize>,
) -> Option<usize> {
    for id in &node.parent_ids {
        if let Some(index) = by_id.get(id)
            && graph[*index].stage_id == node.stage_id
        {
            return Some(*index);
        }
    }
    by_id.get(&node.stage_id).copied()
}

fn is_descendant_of(node: &GraphNode, ancestor: &GraphNode, graph: &[GraphNode]) -> bool {
    let by_id = index_by_id(graph);
    let mut pending: VecDeque<String> = node.parent_ids.iter().cloned().collect();
    let mut visited = HashSet::new();
    while let Some(id) = pending.pop_front() {
        if id == ancestor.id {
            return true;
        }
        if !visited.insert(id.clone()) {
            continue;
        }
        if let Some(index) = by_id.get(&id) {
            pending.extend(graph[*index].parent_ids.iter().cloned());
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

/// The stage's worst failed node, the deepest (the step that raised it)
/// among equals.
fn worst_failed_node(graph: &[GraphNode], stage_id: &str) -> Option<usize> {
    (0..graph.len())
        .filter(|index| graph[*index].stage_id == stage_id)
        .filter_map(|index| Some((failure_rank(graph[index].status.as_deref())?, index)))
        .min_by(|(rank_a, a), (rank_b, b)| {
            let (a, b) = (&graph[*a], &graph[*b]);
            rank_a.cmp(rank_b).then_with(|| {
                b.parent_ids
                    .len()
                    .cmp(&a.parent_ids.len())
                    .then_with(|| compare_nodes(a, b))
            })
        })
        .map(|(_, index)| index)
}

/// `localeCompare` with `numeric: true` for wfapi ids: digit runs compare
/// as numbers, so node 9 sorts before node 10.
fn compare_numeric(a: &str, b: &str) -> Ordering {
    let chunks = |text: &str| -> Vec<String> {
        let mut parts: Vec<String> = Vec::new();
        for character in text.chars() {
            match parts.last_mut() {
                Some(last)
                    if last.chars().next().is_some_and(|c| c.is_ascii_digit())
                        == character.is_ascii_digit() =>
                {
                    last.push(character);
                }
                _ => parts.push(character.to_string()),
            }
        }
        parts
    };
    let (left, right) = (chunks(a), chunks(b));
    for (x, y) in left.iter().zip(right.iter()) {
        let ordering = match (x.parse::<u128>(), y.parse::<u128>()) {
            (Ok(x), Ok(y)) => x.cmp(&y),
            _ => x.to_lowercase().cmp(&y.to_lowercase()),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

fn format_candidates(graph: &[GraphNode], indexes: &[usize]) -> String {
    let mut nodes: Vec<&GraphNode> = indexes.iter().map(|index| &graph[*index]).collect();
    nodes.sort_by(|a, b| compare_nodes(a, b));
    let candidates = nodes
        .iter()
        .map(|node| format!("{} (id {})", node.path, node.id))
        .collect::<Vec<String>>()
        .join(", ");
    if candidates.is_empty() {
        "No Pipeline stages were reported.".to_string()
    } else {
        format!("Available Pipeline stages: {candidates}.")
    }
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
