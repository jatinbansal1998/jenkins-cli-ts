//! Job name matching. Every query token must hit a token of the job's name
//! (exactly, as a prefix, or one typo away); then whole-name matches outrank
//! substring matches, which outrank token overlap.

use std::cmp::Ordering;

use crate::error::{CliError, ErrorCode, ErrorDetails, JobCandidate};
use crate::format::locale_compare;
use crate::jenkins::models::JenkinsJob;
use crate::jenkins::urls::canonical_job_url;

pub const MIN_SCORE: u32 = 30;
pub const AMBIGUITY_GAP: u32 = 8;
pub const MAX_OPTIONS: usize = 10;
const SCORE_EXACT: u32 = 100;
const SCORE_PREFIX: u32 = 80;
const SCORE_SUBSTRING: u32 = 60;
const SCORE_TOKEN_OVERLAP_BASE: f64 = 40.0;
const MAX_CLOSEST_JOBS: usize = 5;
const MIN_PARTIAL_TOKEN_LENGTH: usize = 3;
const MIN_FUZZY_TOKEN_LENGTH: usize = 4;
const EXACT_TOKEN_CREDIT: f64 = 1.0;
const PREFIX_TOKEN_CREDIT: f64 = 0.85;
const TYPO_TOKEN_CREDIT: f64 = 0.75;

pub fn job_display_name(job: &JenkinsJob) -> String {
    match &job.full_name {
        Some(full_name) if !full_name.is_empty() => full_name.clone(),
        _ => job.name.clone(),
    }
}

/// Terminal-only label. Never use it for matching, JSON, cache identity or
/// URLs.
pub fn job_display_label(job: &JenkinsJob) -> String {
    let name = job_display_name(job);
    if job.disabled == Some(true) {
        format!("{name} [disabled]")
    } else {
        name
    }
}

pub fn sort_jobs_by_display_name(jobs: &[JenkinsJob]) -> Vec<JenkinsJob> {
    let mut sorted = jobs.to_vec();
    sorted.sort_by(|a, b| locale_compare(&job_display_name(a), &job_display_name(b)));
    sorted
}

#[derive(Debug, Clone)]
pub struct RankedJob {
    pub job: JenkinsJob,
    pub score: u32,
}

/// Lowercase, non-alphanumerics collapsed to single spaces.
fn normalize_text(input: &str) -> String {
    let lower = input.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut pending_space = false;
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(c);
        } else {
            pending_space = true;
        }
    }
    out
}

fn tokenize(input: &str) -> Vec<String> {
    input
        .split(' ')
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect()
}

fn job_candidates(job: &JenkinsJob) -> Vec<String> {
    [Some(job.name.clone()), job.full_name.clone()]
        .into_iter()
        .flatten()
        .filter(|candidate| !candidate.is_empty())
        .collect()
}

/// Highest fuzzy score for `query` against a single job's name / full name.
pub fn best_job_score(query: &str, job: &JenkinsJob) -> u32 {
    let normalized_query = normalize_text(query);
    let query_tokens = tokenize(&normalized_query);
    job_candidates(job)
        .iter()
        .map(|candidate| {
            score_candidate(&normalized_query, &query_tokens, &normalize_text(candidate))
        })
        .max()
        .unwrap_or(0)
}

pub fn rank_jobs(query: &str, jobs: &[JenkinsJob]) -> Vec<RankedJob> {
    let normalized_query = normalize_text(query);
    let query_tokens = tokenize(&normalized_query);
    let mut ranked: Vec<RankedJob> = jobs
        .iter()
        .filter_map(|job| {
            let best = job_candidates(job)
                .iter()
                .map(|candidate| {
                    score_candidate(&normalized_query, &query_tokens, &normalize_text(candidate))
                })
                .max()
                .unwrap_or(0);
            (best > 0).then(|| RankedJob {
                job: job.clone(),
                score: best,
            })
        })
        .collect();
    ranked.sort_by(compare_ranked);
    ranked
}

fn compare_ranked(a: &RankedJob, b: &RankedJob) -> Ordering {
    let (a_name, b_name) = (job_display_name(&a.job), job_display_name(&b.job));
    b.score
        .cmp(&a.score)
        .then(js_length(&a_name).cmp(&js_length(&b_name)))
        .then_with(|| locale_compare(&a_name, &b_name))
}

/// JS `string.length`: UTF-16 code units.
fn js_length(text: &str) -> usize {
    text.encode_utf16().count()
}

fn score_candidate(normalized_query: &str, query_tokens: &[String], candidate: &str) -> u32 {
    if normalized_query.is_empty() || candidate.is_empty() {
        return 0;
    }
    if candidate == normalized_query {
        return SCORE_EXACT;
    }
    let candidate_tokens: Vec<&str> = candidate.split(' ').collect();
    let Some(credit) = best_token_match_credit(query_tokens, &candidate_tokens) else {
        return 0;
    };
    if candidate.starts_with(normalized_query) {
        return SCORE_PREFIX;
    }
    if candidate.contains(normalized_query) {
        let query_count = normalized_query.split(' ').count();
        if candidate_tokens.len() <= query_count {
            return SCORE_SUBSTRING;
        }
        let extra = (candidate_tokens.len() - query_count) as u32;
        let per_token = if query_count == 1 { 4 } else { 8 };
        // A genuine substring match never falls below MIN_SCORE, or a more
        // specific query could hide jobs a shorter one still shows.
        return SCORE_SUBSTRING
            .saturating_sub(extra * per_token)
            .max(MIN_SCORE);
    }
    if query_tokens.is_empty() {
        return 0;
    }
    (credit / query_tokens.len() as f64 * SCORE_TOKEN_OVERLAP_BASE).round() as u32
}

/// The best total credit with each query token matched to a different
/// candidate token, or `None` when some query token cannot be paired.
/// Solved in O(n^2 * m) with the Hungarian algorithm so long hyphenated
/// directory or job names never trigger exponential backtracking.
fn best_token_match_credit(query_tokens: &[String], candidate_tokens: &[&str]) -> Option<f64> {
    let n = query_tokens.len();
    let m = candidate_tokens.len();
    if n == 0 || n > m {
        return None;
    }
    // Discrete credits (1.0, 0.85, 0.75) become nonnegative costs (0, 15, 25).
    // Any valid complete assignment costs at most 25*n, so a forbidden edge
    // cost of 100*n + 1 ensures a valid assignment is always preferred.
    let forbidden: i64 = (n as i64) * 100 + 1;
    let mut costs = vec![vec![forbidden; m + 1]; n + 1];
    for (i, query) in query_tokens.iter().enumerate() {
        let mut any_hit = false;
        for (j, candidate) in candidate_tokens.iter().enumerate() {
            if let Some(credit) = token_match_credit(query, candidate) {
                let weight = (credit * 100.0).round() as i64;
                costs[i + 1][j + 1] = 100 - weight;
                any_hit = true;
            }
        }
        if !any_hit {
            return None;
        }
    }

    let mut u = vec![0i64; n + 1];
    let mut v = vec![0i64; m + 1];
    let mut p = vec![0usize; m + 1];
    let mut way = vec![0usize; m + 1];

    for i in 1..=n {
        p[0] = i;
        let mut j0 = 0usize;
        let mut minv = vec![i64::MAX; m + 1];
        let mut used = vec![false; m + 1];
        loop {
            used[j0] = true;
            let i0 = p[j0];
            let mut delta = i64::MAX;
            let mut j1 = 0usize;
            for j in 1..=m {
                if !used[j] {
                    let cur = costs[i0][j] - u[i0] - v[j];
                    if cur < minv[j] {
                        minv[j] = cur;
                        way[j] = j0;
                    }
                    if minv[j] < delta {
                        delta = minv[j];
                        j1 = j;
                    }
                }
            }
            for j in 0..=m {
                if used[j] {
                    u[p[j]] += delta;
                    v[j] -= delta;
                } else {
                    minv[j] -= delta;
                }
            }
            j0 = j1;
            if p[j0] == 0 {
                break;
            }
        }
        loop {
            let j1 = way[j0];
            p[j0] = p[j1];
            j0 = j1;
            if j0 == 0 {
                break;
            }
        }
    }

    let mut total_weight = 0i64;
    for (j, &row) in p.iter().enumerate().skip(1) {
        if row == 0 {
            continue;
        }
        let cost = costs[row][j];
        if cost >= forbidden {
            return None;
        }
        total_weight += 100 - cost;
    }
    Some(total_weight as f64 / 100.0)
}

fn token_match_credit(query: &str, candidate: &str) -> Option<f64> {
    if candidate == query {
        Some(EXACT_TOKEN_CREDIT)
    } else if candidate.starts_with(query) {
        Some(PREFIX_TOKEN_CREDIT)
    } else if query.len() >= MIN_FUZZY_TOKEN_LENGTH && is_one_edit_apart(query, candidate) {
        Some(TYPO_TOKEN_CREDIT)
    } else {
        None
    }
}

/// One substitution, insertion, deletion or adjacent swap. Tokens are ASCII
/// after normalization, so bytes are characters.
fn is_one_edit_apart(left: &str, right: &str) -> bool {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    if left.len().abs_diff(right.len()) > 1 {
        return false;
    }
    if left.len() == right.len() {
        let mismatches: Vec<usize> = (0..left.len()).filter(|&i| left[i] != right[i]).collect();
        return match mismatches.as_slice() {
            [_] => true,
            [first, second] => {
                *second == first + 1
                    && left[*first] == right[*second]
                    && left[*second] == right[*first]
            }
            _ => false,
        };
    }
    let (shorter, longer) = if left.len() < right.len() {
        (left, right)
    } else {
        (right, left)
    };
    let (mut s, mut l, mut skipped) = (0, 0, false);
    while s < shorter.len() && l < longer.len() {
        if shorter[s] == longer[l] {
            s += 1;
            l += 1;
            continue;
        }
        if skipped {
            return false;
        }
        skipped = true;
        l += 1;
    }
    true
}

fn ensure_non_empty_query(query: &str) -> Result<String, CliError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(CliError::usage(
            "Job name is required.",
            vec!["Pass --job <name> or use --job-url <url>.".to_string()],
        ));
    }
    Ok(trimmed.to_string())
}

fn to_candidate(job: &JenkinsJob) -> JobCandidate {
    JobCandidate {
        name: job_display_name(job),
        url: canonical_job_url(&job.url),
    }
}

/// The one job a query names, or `JOB_AMBIGUOUS` listing the close ones.
pub fn resolve_job_match(query: &str, jobs: &[JenkinsJob]) -> Result<JenkinsJob, CliError> {
    let trimmed = ensure_non_empty_query(query)?;
    let options = resolve_job_candidates(&trimmed, jobs)?;
    if options.len() == 1 {
        return Ok(options[0].clone());
    }
    let candidates: Vec<JobCandidate> = options.iter().map(to_candidate).collect();
    let names: Vec<String> = candidates.iter().map(|c| c.name.clone()).collect();
    Err(CliError::new(
        ErrorCode::JobAmbiguous,
        format!("Job name is ambiguous for \"{trimmed}\"."),
        vec![
            format!("Options: {}", names.join(", ")),
            "Pass `--job <exact name>` or `--job-url <url>`.".to_string(),
        ],
    )
    .with_details(ErrorDetails::Candidates { candidates }))
}

/// Jobs scoring within the ambiguity gap of the best match.
pub fn resolve_job_candidates(
    query: &str,
    jobs: &[JenkinsJob],
) -> Result<Vec<JenkinsJob>, CliError> {
    let trimmed = ensure_non_empty_query(query)?;
    let ranked = rank_jobs(&trimmed, jobs);
    let top = ranked
        .first()
        .map(|m| m.score)
        .filter(|score| *score >= MIN_SCORE);
    let Some(top_score) = top else {
        let candidates: Vec<JobCandidate> = find_closest_jobs(&trimmed, jobs)
            .iter()
            .map(to_candidate)
            .collect();
        let mut hints = Vec::new();
        if !candidates.is_empty() {
            let names: Vec<String> = candidates.iter().map(|c| c.name.clone()).collect();
            hints.push(format!("Closest: {}.", names.join(", ")));
        }
        hints.push("Try a different description or run `jenkins-cli list --refresh`.".to_string());
        hints.push("Or pass `--job-url` to skip cache matching.".to_string());
        return Err(CliError::new(
            ErrorCode::JobNotFound,
            format!("No jobs match \"{trimmed}\"."),
            hints,
        )
        .with_details(ErrorDetails::Candidates { candidates }));
    };
    Ok(ranked
        .into_iter()
        .filter(|m| m.score >= MIN_SCORE && top_score - m.score <= AMBIGUITY_GAP)
        .take(MAX_OPTIONS)
        .map(|m| m.job)
        .collect())
}

/// The loose pass behind "No jobs match": ranking needs every token to hit,
/// so one wrong token hides a whole namespace. Jobs sharing any token let
/// the caller correct the name without a `list` round trip.
fn find_closest_jobs(query: &str, jobs: &[JenkinsJob]) -> Vec<JenkinsJob> {
    let query_tokens = tokenize(&normalize_text(query));
    let mut scored: Vec<RankedJob> = jobs
        .iter()
        .filter_map(|job| {
            let candidate_tokens: Vec<String> = job_candidates(job)
                .iter()
                .flat_map(|candidate| tokenize(&normalize_text(candidate)))
                .collect();
            let matched = query_tokens
                .iter()
                .filter(|query| {
                    candidate_tokens.iter().any(|candidate| {
                        token_match_credit(query, candidate).is_some()
                            || (query.len() >= MIN_PARTIAL_TOKEN_LENGTH
                                && candidate.contains(query.as_str()))
                    })
                })
                .count() as u32;
            (matched > 0).then(|| RankedJob {
                job: job.clone(),
                score: matched,
            })
        })
        .collect();
    scored.sort_by(compare_ranked);
    scored
        .into_iter()
        .take(MAX_CLOSEST_JOBS)
        .map(|m| m.job)
        .collect()
}

/// Up to `MAX_OPTIONS` jobs worth offering for `query`.
pub fn suggested_jobs(query: &str, jobs: &[JenkinsJob]) -> Vec<JenkinsJob> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return sort_jobs_by_display_name(jobs)
            .into_iter()
            .take(MAX_OPTIONS)
            .collect();
    }
    rank_jobs(trimmed, jobs)
        .into_iter()
        .filter(|m| m.score >= MIN_SCORE)
        .take(MAX_OPTIONS)
        .map(|m| m.job)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(name: &str, full_name: Option<&str>) -> JenkinsJob {
        JenkinsJob {
            name: name.to_string(),
            full_name: full_name.map(str::to_string),
            url: format!("https://ci/job/{name}/"),
            disabled: None,
            last_build: None,
            remotes: None,
            last_built_branch: None,
            multibranch: None,
        }
    }

    #[test]
    fn scores_follow_ts_tiers() {
        let jobs = vec![
            job("api", None),
            job("api-deploy", None),
            job("payments-api-deploy-prod", None),
            job("web", None),
        ];
        let ranked = rank_jobs("api", &jobs);
        let scores: Vec<(String, u32)> = ranked
            .iter()
            .map(|m| (m.job.name.clone(), m.score))
            .collect();
        assert_eq!(
            scores,
            [
                ("api".to_string(), 100),
                ("api-deploy".to_string(), 80),
                ("payments-api-deploy-prod".to_string(), 48)
            ]
        );
        assert_eq!(rank_jobs("dpeloy api", &jobs)[0].score, 35);
    }

    #[test]
    fn typos_and_swaps_are_one_edit() {
        assert!(is_one_edit_apart("deploy", "dpeloy"));
        assert!(is_one_edit_apart("deploy", "deplo"));
        assert!(is_one_edit_apart("deploy", "deplay"));
        assert!(!is_one_edit_apart("deploy", "dplay"));
    }

    #[test]
    fn ambiguity_and_misses_report_candidates() {
        let jobs = vec![job("api-a", None), job("api-b", None)];
        let ambiguous = resolve_job_match("api", &jobs).unwrap_err();
        assert_eq!(ambiguous.code, ErrorCode::JobAmbiguous);
        assert_eq!(ambiguous.hints[0], "Options: api-a, api-b");
        let missing = resolve_job_match("apix zzz", &jobs).unwrap_err();
        assert_eq!(missing.code, ErrorCode::JobNotFound);
        assert_eq!(missing.message, "No jobs match \"apix zzz\".");
        assert_eq!(missing.hints[0], "Closest: api-a, api-b.");
        assert_eq!(resolve_job_match("api-b", &jobs).unwrap().name, "api-b");
        assert_eq!(
            resolve_job_match("  ", &jobs).unwrap_err().code,
            ErrorCode::InvalidUsage
        );
    }

    #[test]
    fn many_repeated_tokens_score_in_polynomial_time() {
        let repeated = vec!["a"; 30].join("-");
        let exact = job(&repeated, None);
        let suffix = job(&format!("prefix-{repeated}-deploy"), None);
        let short = job(&vec!["a"; 29].join("-"), None);
        assert_eq!(best_job_score(&repeated, &exact), SCORE_EXACT);
        assert!(best_job_score(&repeated, &suffix) >= MIN_SCORE);
        assert_eq!(best_job_score(&repeated, &short), 0);
    }
}
