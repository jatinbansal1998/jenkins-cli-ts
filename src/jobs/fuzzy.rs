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
const MAX_CLOSEST_JOBS: usize = 5;
const MIN_PARTIAL_TOKEN_LENGTH: usize = 3;
const MIN_FUZZY_TOKEN_LENGTH: usize = 4;

pub fn job_display_name(job: &JenkinsJob) -> String {
    job.full_name
        .as_deref()
        .filter(|n| !n.is_empty())
        .unwrap_or(&job.name)
        .to_string()
}

/// Terminal-only label. Never use it for matching, JSON, cache identity or URLs.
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
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;
    for c in input.to_lowercase().chars() {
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

fn job_names(job: &JenkinsJob) -> impl Iterator<Item = &str> {
    [Some(job.name.as_str()), job.full_name.as_deref()]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
}

fn score_job(normalized_query: &str, query_tokens: &[&str], job: &JenkinsJob) -> u32 {
    job_names(job)
        .map(|name| score_candidate(normalized_query, query_tokens, &normalize_text(name)))
        .max()
        .unwrap_or(0)
}

/// Highest fuzzy score for `query` against a single job's name / full name.
pub fn best_job_score(query: &str, job: &JenkinsJob) -> u32 {
    let normalized = normalize_text(query);
    let tokens: Vec<&str> = normalized.split(' ').filter(|s| !s.is_empty()).collect();
    score_job(&normalized, &tokens, job)
}

pub fn rank_jobs(query: &str, jobs: &[JenkinsJob]) -> Vec<RankedJob> {
    let normalized = normalize_text(query);
    let tokens: Vec<&str> = normalized.split(' ').filter(|s| !s.is_empty()).collect();
    let mut ranked: Vec<RankedJob> = jobs
        .iter()
        .filter_map(|job| {
            let score = score_job(&normalized, &tokens, job);
            (score > 0).then(|| RankedJob {
                job: job.clone(),
                score,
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
        .then(
            a_name
                .encode_utf16()
                .count()
                .cmp(&b_name.encode_utf16().count()),
        )
        .then_with(|| locale_compare(&a_name, &b_name))
}

fn score_candidate(normalized_query: &str, query_tokens: &[&str], candidate: &str) -> u32 {
    if normalized_query.is_empty() || candidate.is_empty() {
        return 0;
    }
    if candidate == normalized_query {
        return SCORE_EXACT;
    }
    let candidate_tokens: Vec<&str> = candidate.split(' ').collect();
    let Some(credit_hundredths) = best_token_match_credit(query_tokens, &candidate_tokens) else {
        return 0;
    };
    if candidate.starts_with(normalized_query) {
        return SCORE_PREFIX;
    }
    if candidate.contains(normalized_query) {
        let q = query_tokens.len();
        if candidate_tokens.len() <= q {
            return SCORE_SUBSTRING;
        }
        let extra = (candidate_tokens.len() - q) as u32;
        return SCORE_SUBSTRING
            .saturating_sub(extra * if q == 1 { 4 } else { 8 })
            .max(MIN_SCORE);
    }
    (credit_hundredths as f64 / (100.0 * query_tokens.len() as f64) * 40.0).round() as u32
}

/// Best total credit (in hundredths: 100 exact, 85 prefix, 75 typo) pairing each
/// query token with a distinct candidate token, via O(n^2 * m) Hungarian matching.
fn best_token_match_credit(query_tokens: &[&str], candidate_tokens: &[&str]) -> Option<i64> {
    let (n, m) = (query_tokens.len(), candidate_tokens.len());
    if n == 0 || n > m {
        return None;
    }
    let forbidden: i64 = (n as i64) * 100 + 1;
    let mut costs = vec![vec![forbidden; m + 1]; n + 1];
    for (i, query) in query_tokens.iter().enumerate() {
        let mut any_hit = false;
        for (j, candidate) in candidate_tokens.iter().enumerate() {
            if let Some(weight) = token_match_credit(query, candidate) {
                costs[i + 1][j + 1] = 100 - weight;
                any_hit = true;
            }
        }
        if !any_hit {
            return None;
        }
    }

    let (mut u, mut v, mut p, mut way) = (
        vec![0i64; n + 1],
        vec![0i64; m + 1],
        vec![0usize; m + 1],
        vec![0usize; m + 1],
    );
    for i in 1..=n {
        p[0] = i;
        let (mut j0, mut minv, mut used) = (0usize, vec![i64::MAX; m + 1], vec![false; m + 1]);
        loop {
            used[j0] = true;
            let (i0, mut delta, mut j1) = (p[j0], i64::MAX, 0usize);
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
        while j0 != 0 {
            let j1 = way[j0];
            p[j0] = p[j1];
            j0 = j1;
        }
    }

    let mut total = 0i64;
    for (j, &row) in p.iter().enumerate().skip(1) {
        if row != 0 {
            let cost = costs[row][j];
            if cost >= forbidden {
                return None;
            }
            total += 100 - cost;
        }
    }
    Some(total)
}

fn token_match_credit(query: &str, candidate: &str) -> Option<i64> {
    if candidate == query {
        Some(100)
    } else if candidate.starts_with(query) {
        Some(85)
    } else if query.len() >= MIN_FUZZY_TOKEN_LENGTH && is_one_edit_apart(query, candidate) {
        Some(75)
    } else {
        None
    }
}

/// One substitution, insertion, deletion or adjacent swap (ASCII tokens).
fn is_one_edit_apart(left: &str, right: &str) -> bool {
    let (a, b) = (left.as_bytes(), right.as_bytes());
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    if a.len() == b.len() {
        let mut diff = [0usize; 2];
        let mut count = 0;
        for i in 0..a.len() {
            if a[i] != b[i] {
                if count == 2 {
                    return false;
                }
                diff[count] = i;
                count += 1;
            }
        }
        return count == 1
            || (count == 2
                && diff[1] == diff[0] + 1
                && a[diff[0]] == b[diff[1]]
                && a[diff[1]] == b[diff[0]]);
    }
    let (short, long) = if a.len() < b.len() { (a, b) } else { (b, a) };
    let (mut s, mut l, mut skipped) = (0, 0, false);
    while s < short.len() && l < long.len() {
        if short[s] == long[l] {
            s += 1;
            l += 1;
        } else if skipped {
            return false;
        } else {
            skipped = true;
            l += 1;
        }
    }
    true
}

fn ensure_non_empty_query(query: &str) -> Result<&str, CliError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(CliError::usage(
            "Job name is required.",
            "Pass --job <name> or use --job-url <url>.",
        ));
    }
    Ok(trimmed)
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
    let options = resolve_job_candidates(trimmed, jobs)?;
    if options.len() == 1 {
        return Ok(options.into_iter().next().unwrap());
    }
    let candidates: Vec<JobCandidate> = options.iter().map(to_candidate).collect();
    let names: Vec<&str> = candidates.iter().map(|c| c.name.as_str()).collect();
    Err(CliError::new(
        ErrorCode::JobAmbiguous,
        format!("Job name is ambiguous for \"{trimmed}\"."),
        [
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
    let ranked = rank_jobs(trimmed, jobs);
    let Some(top_score) = ranked.first().map(|m| m.score).filter(|&s| s >= MIN_SCORE) else {
        let candidates: Vec<JobCandidate> = find_closest_jobs(trimmed, jobs)
            .iter()
            .map(to_candidate)
            .collect();
        let mut hints = Vec::new();
        if !candidates.is_empty() {
            let names: Vec<&str> = candidates.iter().map(|c| c.name.as_str()).collect();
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

fn find_closest_jobs(query: &str, jobs: &[JenkinsJob]) -> Vec<JenkinsJob> {
    let normalized = normalize_text(query);
    let query_tokens: Vec<&str> = normalized.split(' ').filter(|s| !s.is_empty()).collect();
    let mut scored: Vec<RankedJob> = jobs
        .iter()
        .filter_map(|job| {
            let norms: Vec<String> = job_names(job).map(normalize_text).collect();
            let cand: Vec<&str> = norms
                .iter()
                .flat_map(|s| s.split(' '))
                .filter(|s| !s.is_empty())
                .collect();
            let matched = query_tokens
                .iter()
                .filter(|q| {
                    cand.iter().any(|c| {
                        token_match_credit(q, c).is_some()
                            || (q.len() >= MIN_PARTIAL_TOKEN_LENGTH && c.contains(**q))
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
