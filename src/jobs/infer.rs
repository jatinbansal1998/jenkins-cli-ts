//! Repo-aware job inference and ranking from local git facts + cached Jenkins
//! job remotes/branches.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use crate::error::{CliError, ErrorCode, ErrorDetails, JobCandidate};
use crate::format::locale_compare;
use crate::git::{
    GitContext, display_repo, is_ssh_alias_host, remote_owner_repo, remote_repo_name,
};
use crate::jenkins::models::JenkinsJob;
use crate::jenkins::urls::{
    canonical_job_url, decode_uri_component, job_url_key, normalize_job_url,
};
use crate::jobs::fuzzy::{MIN_SCORE, best_job_score, job_display_name};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchStrength {
    /// Exact normalized remote match (`host/owner/repo` or local path).
    Exact,
    /// SSH host alias fallback (`owner/repo` matches across hosts).
    HostAlias,
    /// Fork-only clone fallback (`*/repo`); interactive suggestions only.
    RepoNameOnly,
}

#[derive(Debug, Clone)]
pub struct RankedInference {
    pub matched_remote: String,
    pub matched_repo_normalized: String,
    pub strength: MatchStrength,
    pub branch: Option<String>,
    pub has_multibranch_parent: bool,
    pub has_branch_subjob_match: bool,
    pub tier1_2_candidates: Vec<JenkinsJob>,
    pub ordered_jobs: Vec<JenkinsJob>,
}

#[derive(Debug)]
pub enum AutoSelect {
    Selected { job: JenkinsJob, hint: String },
    Ambiguous(CliError),
    Missing(CliError),
    NeedsRefresh,
}

pub fn multibranch_parent_key(job: &JenkinsJob) -> Option<String> {
    if job.multibranch != Some(true) {
        return None;
    }
    let url = normalize_job_url(&job.url).to_lowercase();
    if let Some((parent, leaf)) = url.rsplit_once("/job/")
        && !parent.is_empty()
        && !leaf.is_empty()
        && !leaf.contains('/')
    {
        return Some(parent.to_string());
    }
    job.full_name
        .as_deref()
        .and_then(|full| full.rsplit_once('/'))
        .map(|(parent, _)| parent.to_lowercase())
        .filter(|p| !p.is_empty())
}

pub fn decoded_multibranch_leaf(job: &JenkinsJob) -> String {
    decode_uri_component(&job.name).unwrap_or_else(|| job.name.clone())
}

pub fn is_branch_subjob_match(job: &JenkinsJob, branch: Option<&str>) -> bool {
    job.multibranch == Some(true) && branch.is_some_and(|b| decoded_multibranch_leaf(job) == b)
}

pub fn pretty_job_name(job: &JenkinsJob) -> String {
    if job.multibranch == Some(true)
        && let Some((parent, leaf)) = job.full_name.as_deref().and_then(|f| f.rsplit_once('/'))
    {
        let decoded = decode_uri_component(leaf).unwrap_or_else(|| leaf.to_string());
        return format!("{parent} » {decoded}");
    }
    job_display_name(job)
}

pub fn inferred_pick_hint(job: &JenkinsJob, remote_name: &str, branch: &str) -> String {
    format!(
        "Job {} (from git: {remote_name}, branch {branch})",
        pretty_job_name(job)
    )
}

pub fn picker_context_label(inference: &RankedInference) -> String {
    let repo = display_repo(&inference.matched_repo_normalized);
    match inference.branch.as_deref() {
        Some(branch) => format!("from git: {repo} @ {branch}"),
        None => format!("from git: {repo}"),
    }
}

fn remote_matches(
    local: &str,
    job_remote: &str,
    strength: MatchStrength,
    require_alias: bool,
) -> bool {
    match strength {
        MatchStrength::Exact => local == job_remote,
        MatchStrength::HostAlias => {
            (!require_alias || is_ssh_alias_host(local) || is_ssh_alias_host(job_remote))
                && remote_owner_repo(local)
                    .is_some_and(|a| remote_owner_repo(job_remote) == Some(a))
        }
        MatchStrength::RepoNameOnly => {
            remote_repo_name(local).is_some_and(|a| remote_repo_name(job_remote) == Some(a))
        }
    }
}

fn find_matching_repo_jobs<'a>(
    git: &GitContext,
    jobs: &'a [JenkinsJob],
    allow_repo_name_fallback: bool,
) -> Option<(String, String, MatchStrength, Vec<&'a JenkinsJob>)> {
    let require_alias = !allow_repo_name_fallback;
    let strengths: &[MatchStrength] = if allow_repo_name_fallback {
        &[
            MatchStrength::Exact,
            MatchStrength::HostAlias,
            MatchStrength::RepoNameOnly,
        ]
    } else {
        &[MatchStrength::Exact, MatchStrength::HostAlias]
    };

    for &strength in strengths {
        let mut winning_idx: Option<usize> = None;
        let mut matched_keys = HashSet::new();
        let mut mb_parents = HashSet::new();
        let mut matched = Vec::new();

        for job in jobs {
            let mut best_remote_for_job = None;
            for (idx, local) in git.remotes.iter().enumerate() {
                if job
                    .remotes
                    .iter()
                    .flatten()
                    .any(|jr| remote_matches(&local.normalized, jr, strength, require_alias))
                {
                    best_remote_for_job = Some(idx);
                    break;
                }
            }
            if let Some(idx) = best_remote_for_job {
                winning_idx = Some(winning_idx.map_or(idx, |w| w.min(idx)));
                if let Some(key) = job_url_key(Some(&job.url)) {
                    matched_keys.insert(key);
                }
                if let Some(parent) = multibranch_parent_key(job) {
                    mb_parents.insert(parent);
                }
                matched.push(job);
            }
        }
        let Some(winner) = winning_idx.map(|i| &git.remotes[i]) else {
            continue;
        };
        // Include never-built multibranch sub-jobs whose parent already matched.
        if !mb_parents.is_empty() {
            for job in jobs {
                if job.remotes.as_ref().is_none_or(Vec::is_empty)
                    && multibranch_parent_key(job).is_some_and(|p| mb_parents.contains(&p))
                {
                    let key = job_url_key(Some(&job.url));
                    if key.as_ref().is_none_or(|k| !matched_keys.contains(k)) {
                        if let Some(k) = key {
                            matched_keys.insert(k);
                        }
                        matched.push(job);
                    }
                }
            }
        }
        return Some((
            winner.name.clone(),
            winner.normalized.clone(),
            strength,
            matched,
        ));
    }
    None
}

fn module_match_score(segments: &[&str], job: &JenkinsJob) -> Option<(u32, usize)> {
    segments
        .iter()
        .enumerate()
        .filter_map(|(depth, seg)| {
            let score = best_job_score(seg, job);
            (score >= MIN_SCORE).then_some((score, depth))
        })
        .max()
}

pub fn rank_for_git(
    git: &GitContext,
    jobs: &[JenkinsJob],
    repo_recents: &[String],
    global_preferred: &[JenkinsJob],
    allow_repo_name_fallback: bool,
) -> Option<RankedInference> {
    let (matched_remote, matched_repo_normalized, strength, repo_jobs) =
        find_matching_repo_jobs(git, jobs, allow_repo_name_fallback)?;
    let branch = git.branch.as_deref();
    let segments = git.module_segments();
    let recent_positions: HashMap<String, usize> = repo_recents
        .iter()
        .enumerate()
        .filter_map(|(i, url)| Some((job_url_key(Some(url))?, i)))
        .collect();

    let mut scored: Vec<_> = repo_jobs
        .into_iter()
        .map(|job| {
            let branch_subjob = is_branch_subjob_match(job, branch);
            let tier1 = branch_subjob
                || branch.is_some_and(|b| job.last_built_branch.as_deref() == Some(b));
            let module = module_match_score(&segments, job);
            let recent_pos =
                job_url_key(Some(&job.url)).and_then(|k| recent_positions.get(&k).copied());
            let tier: u8 = if tier1 {
                0
            } else if module.is_some() {
                1
            } else if recent_pos.is_some() {
                2
            } else {
                3
            };
            (job, tier, branch_subjob, module, recent_pos)
        })
        .collect();

    scored.sort_by(|a, b| {
        (a.1, Reverse(a.3), !a.2, a.4.unwrap_or(usize::MAX))
            .cmp(&(b.1, Reverse(b.3), !b.2, b.4.unwrap_or(usize::MAX)))
            .then_with(|| locale_compare(&job_display_name(a.0), &job_display_name(b.0)))
    });

    let has_multibranch_parent = scored.iter().any(|s| s.0.multibranch == Some(true));
    let has_branch_subjob_match = scored.iter().any(|s| s.2);
    let tier1_2_candidates = scored
        .iter()
        .filter(|s| s.1 <= 1)
        .map(|s| s.0.clone())
        .collect();
    let mut ordered_jobs: Vec<JenkinsJob> = scored.iter().map(|s| s.0.clone()).collect();
    let seen: HashSet<String> = ordered_jobs
        .iter()
        .filter_map(|j| job_url_key(Some(&j.url)))
        .collect();
    ordered_jobs.extend(
        global_preferred
            .iter()
            .filter(|j| job_url_key(Some(&j.url)).is_none_or(|k| !seen.contains(&k)))
            .cloned(),
    );

    Some(RankedInference {
        matched_remote,
        matched_repo_normalized,
        strength,
        branch: git.branch.clone(),
        has_multibranch_parent,
        has_branch_subjob_match,
        tier1_2_candidates,
        ordered_jobs,
    })
}

pub fn auto_select_non_interactive(
    git: &GitContext,
    jobs: &[JenkinsJob],
    repo_recents: &[String],
    already_refreshed: bool,
) -> AutoSelect {
    if git.remotes.is_empty() {
        return AutoSelect::Missing(missing_job(None));
    }
    let Some(branch) = git.branch.as_deref() else {
        let repo = display_repo(&git.remotes[0].normalized);
        return AutoSelect::Missing(missing_job(Some(format!(
            "Checked git repo {repo} (detached HEAD; no branch to infer a job from)."
        ))));
    };
    let Some(ranked) = rank_for_git(git, jobs, repo_recents, &[], false) else {
        return if !already_refreshed {
            AutoSelect::NeedsRefresh
        } else {
            let repo = display_repo(&git.remotes[0].normalized);
            AutoSelect::Missing(missing_job(Some(format!(
                "No matching Jenkins job inferred for git repo {repo} (branch {branch})."
            ))))
        };
    };

    if let [only] = ranked.tier1_2_candidates.as_slice()
        && is_branch_subjob_match(only, Some(branch))
    {
        return AutoSelect::Selected {
            hint: inferred_pick_hint(only, &ranked.matched_remote, branch),
            job: only.clone(),
        };
    }
    if !ranked.has_branch_subjob_match && !already_refreshed {
        return AutoSelect::NeedsRefresh;
    }
    let repo = display_repo(&ranked.matched_repo_normalized);
    if let [only] = ranked.tier1_2_candidates.as_slice()
        && only.multibranch == Some(true)
    {
        return AutoSelect::Missing(missing_job(Some(format!(
            "No multibranch job matched branch {branch} for git repo {repo} (found {} for another branch).",
            job_display_name(only)
        ))));
    }
    if !ranked.tier1_2_candidates.is_empty() {
        return AutoSelect::Ambiguous(ambiguous_inferred_error(&ranked, branch));
    }
    AutoSelect::Missing(missing_job(Some(format!(
        "No matching Jenkins job inferred for git repo {repo} (branch {branch})."
    ))))
}

fn missing_job(detail: Option<String>) -> CliError {
    let mut hints: Vec<String> = detail.into_iter().collect();
    hints.push("Pass --job <name> or use --job-url <url>.".to_string());
    CliError::usage("Missing required --job.", hints)
}

fn ambiguous_inferred_error(ranked: &RankedInference, branch: &str) -> CliError {
    let repo = display_repo(&ranked.matched_repo_normalized);
    let candidates: Vec<JobCandidate> = ranked
        .tier1_2_candidates
        .iter()
        .map(|job| JobCandidate {
            name: job_display_name(job),
            url: canonical_job_url(&job.url),
        })
        .collect();
    let described: Vec<String> = ranked
        .tier1_2_candidates
        .iter()
        .map(|job| match job.last_built_branch.as_deref() {
            Some(last) => format!("{} (last: {last})", job_display_name(job)),
            None => job_display_name(job),
        })
        .collect();
    let message = if ranked.tier1_2_candidates.len() == 1 {
        format!("Cannot auto-select non-multibranch job for git repo {repo} (branch {branch}).")
    } else {
        format!("Job selection is ambiguous for git repo {repo} (branch {branch}).")
    };
    CliError::new(
        ErrorCode::JobAmbiguous,
        message,
        [
            format!("Options: {}", described.join(", ")),
            "Pass `--job <exact name>` or `--job-url <url>`.".to_string(),
        ],
    )
    .with_details(ErrorDetails::Candidates { candidates })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::GitRemote;

    fn git_ctx(branch: Option<&str>, remotes: &[(&str, &str)], prefix: &str) -> GitContext {
        GitContext {
            branch: branch.map(str::to_string),
            remotes: remotes
                .iter()
                .map(|(name, normalized)| GitRemote {
                    name: (*name).to_string(),
                    normalized: (*normalized).to_string(),
                })
                .collect(),
            prefix: prefix.to_string(),
        }
    }

    fn plain_job(name: &str, remotes: &[&str], last_branch: Option<&str>) -> JenkinsJob {
        JenkinsJob {
            name: name.to_string(),
            full_name: None,
            url: format!("https://ci/job/{name}/"),
            disabled: Some(false),
            last_build: None,
            remotes: (!remotes.is_empty())
                .then(|| remotes.iter().map(|r| (*r).to_string()).collect()),
            last_built_branch: last_branch.map(str::to_string),
            multibranch: None,
        }
    }

    fn mb_job(parent: &str, leaf: &str, remotes: &[&str], last_branch: Option<&str>) -> JenkinsJob {
        JenkinsJob {
            name: leaf.to_string(),
            full_name: Some(format!("{parent}/{leaf}")),
            url: format!("https://ci/job/{parent}/job/{leaf}/"),
            disabled: Some(false),
            last_build: None,
            remotes: (!remotes.is_empty())
                .then(|| remotes.iter().map(|r| (*r).to_string()).collect()),
            last_built_branch: last_branch.map(str::to_string),
            multibranch: Some(true),
        }
    }

    #[test]
    fn decodes_percent_encoded_branch_leaf_and_ignores_decoy_from_other_repo() {
        let jobs = vec![
            // Pre-existing decoy on another repo with the same branch name.
            mb_job(
                "decoy-multibranch",
                "feature%2Finfer",
                &["github.com/other/decoy"],
                Some("feature/infer"),
            ),
            mb_job(
                "demo-app-multibranch",
                "main",
                &["github.com/acme/demo-app"],
                Some("main"),
            ),
            // Never built yet, inherits repo via multibranch sibling `main`.
            mb_job("demo-app-multibranch", "feature%2Finfer", &[], None),
        ];
        let git = git_ctx(
            Some("feature/infer"),
            &[("origin", "github.com/acme/demo-app")],
            "",
        );
        let AutoSelect::Selected { job, hint } =
            auto_select_non_interactive(&git, &jobs, &[], true)
        else {
            panic!("expected unique multibranch selection");
        };
        assert_eq!(
            job.full_name.as_deref(),
            Some("demo-app-multibranch/feature%2Finfer")
        );
        assert_eq!(
            hint,
            "Job demo-app-multibranch » feature/infer (from git: origin, branch feature/infer)"
        );
    }

    #[test]
    fn ranks_all_four_tiers_and_module_path_before_unrelated_jobs() {
        let repo = "github.com/acme/monorepo";
        let jobs = vec![
            plain_job("unrelated-job", &["github.com/acme/other"], Some("main")),
            plain_job("monorepo-other", &[repo], Some("develop")),
            plain_job("monorepo-recent", &[repo], Some("develop")),
            plain_job("monorepo-payments-deploy", &[repo], Some("develop")),
            plain_job("monorepo-branch-match", &[repo], Some("feature/x")),
            mb_job("monorepo-mb", "feature%2Fx", &[repo], Some("feature/x")),
        ];
        let git = git_ctx(Some("feature/x"), &[("origin", repo)], "services/payments/");
        let recents = vec!["https://ci/job/monorepo-recent".to_string()];
        let ranked = rank_for_git(&git, &jobs, &recents, &jobs, true).unwrap();
        let names: Vec<String> = ranked.ordered_jobs.iter().map(job_display_name).collect();
        assert_eq!(
            names,
            [
                "monorepo-mb/feature%2Fx", // Tier 1: multibranch sub-job for current branch
                "monorepo-branch-match",   // Tier 1: last build built current branch
                "monorepo-payments-deploy", // Tier 2: module `payments` fuzzy match
                "monorepo-recent",         // Tier 3: per-repo recent
                "monorepo-other",          // Tier 4: other job of this repo
                "unrelated-job",           // Tier 5: outside this repo
            ]
        );
    }

    #[test]
    fn module_match_breaks_ties_within_tier_one() {
        let repo = "/run/jenkins-cli-integration/demo-app";
        let jobs = vec![
            mb_job("demo-app-multibranch", "main", &[repo], Some("main")),
            plain_job("demo-app-deploy", &[repo], Some("main")),
            plain_job("demo-app-worker-deploy", &[repo], Some("main")),
        ];
        let git = git_ctx(Some("main"), &[("origin", repo)], "worker/");
        let ranked = rank_for_git(&git, &jobs, &[], &jobs, true).unwrap();
        let names: Vec<String> = ranked.ordered_jobs.iter().map(job_display_name).collect();
        assert_eq!(names[0], "demo-app-worker-deploy");
    }

    #[test]
    fn non_interactive_refuses_plain_jobs_and_ties() {
        let repo = "github.com/acme/demo-app";
        let plain_only = vec![plain_job("demo-app-deploy", &[repo], Some("main"))];
        let git = git_ctx(Some("main"), &[("origin", repo)], "");
        let AutoSelect::Ambiguous(err) = auto_select_non_interactive(&git, &plain_only, &[], true)
        else {
            panic!("plain job must never be auto-selected");
        };
        assert_eq!(err.code, ErrorCode::JobAmbiguous);
        assert!(err.hints[0].contains("demo-app-deploy (last: main)"));

        let tied_mb = vec![
            mb_job("mb-one", "main", &[repo], Some("main")),
            mb_job("mb-two", "main", &[repo], Some("main")),
        ];
        let AutoSelect::Ambiguous(err) = auto_select_non_interactive(&git, &tied_mb, &[], true)
        else {
            panic!("tied multibranch jobs must be ambiguous");
        };
        assert_eq!(err.code, ErrorCode::JobAmbiguous);
        assert_eq!(
            err.details,
            Some(ErrorDetails::Candidates {
                candidates: vec![
                    JobCandidate {
                        name: "mb-one/main".to_string(),
                        url: "https://ci/job/mb-one/job/main/".to_string(),
                    },
                    JobCandidate {
                        name: "mb-two/main".to_string(),
                        url: "https://ci/job/mb-two/job/main/".to_string(),
                    },
                ]
            })
        );
    }

    #[test]
    fn ssh_host_alias_matches_non_interactively_while_fork_basename_is_interactive_only() {
        let jobs = vec![mb_job(
            "demo-mb",
            "main",
            &["github.com/acme/demo-app"],
            Some("main"),
        )];

        // SSH host alias (`github-work:acme/demo-app`) matches on `acme/demo-app`.
        let alias = git_ctx(Some("main"), &[("origin", "github-work/acme/demo-app")], "");
        assert!(matches!(
            auto_select_non_interactive(&alias, &jobs, &[], true),
            AutoSelect::Selected { .. }
        ));

        // Two different dotted FQDNs are not an SSH host alias: interactive
        // may suggest them, but non-interactive refuses to guess.
        let other_host = git_ctx(
            Some("main"),
            &[("origin", "git-b.example/acme/demo-app")],
            "",
        );
        assert!(matches!(
            auto_select_non_interactive(&other_host, &jobs, &[], true),
            AutoSelect::Missing(_)
        ));
        let interactive_cross_host = rank_for_git(&other_host, &jobs, &[], &jobs, true).unwrap();
        assert_eq!(interactive_cross_host.strength, MatchStrength::HostAlias);

        // Fork-only clone (`github.com/alice/demo-app`): interactive suggests it,
        // non-interactive refuses.
        let fork = git_ctx(Some("main"), &[("origin", "github.com/alice/demo-app")], "");
        assert!(matches!(
            auto_select_non_interactive(&fork, &jobs, &[], true),
            AutoSelect::Missing(_)
        ));
        let interactive = rank_for_git(&fork, &jobs, &[], &jobs, true).unwrap();
        assert_eq!(interactive.strength, MatchStrength::RepoNameOnly);
        assert_eq!(
            interactive.ordered_jobs[0].full_name.as_deref(),
            Some("demo-mb/main")
        );
    }

    #[test]
    fn detached_head_returns_missing_required_job_naming_the_repo() {
        let jobs = vec![mb_job(
            "demo-mb",
            "main",
            &["github.com/acme/demo-app"],
            Some("main"),
        )];
        let detached = git_ctx(None, &[("origin", "github.com/acme/demo-app")], "");
        let AutoSelect::Missing(err) = auto_select_non_interactive(&detached, &jobs, &[], true)
        else {
            panic!("detached HEAD must fail with Missing required --job");
        };
        assert_eq!(err.code, ErrorCode::InvalidUsage);
        assert_eq!(err.message, "Missing required --job.");
        assert!(err.hints[0].contains("acme/demo-app"), "{:?}", err.hints);
    }

    #[test]
    fn miss_requests_one_refresh_before_failing() {
        let jobs = vec![mb_job(
            "demo-mb",
            "main",
            &["github.com/acme/demo-app"],
            Some("main"),
        )];
        let git = git_ctx(
            Some("feature/new"),
            &[("origin", "github.com/acme/demo-app")],
            "",
        );
        assert!(matches!(
            auto_select_non_interactive(&git, &jobs, &[], false),
            AutoSelect::NeedsRefresh
        ));
        let AutoSelect::Missing(err) = auto_select_non_interactive(&git, &jobs, &[], true) else {
            panic!("after refresh, a missing branch should fail cleanly");
        };
        assert_eq!(err.message, "Missing required --job.");
        assert!(err.hints[0].contains("acme/demo-app"));
    }

    #[test]
    fn module_ranking_prefers_higher_fuzzy_score_over_deeper_weak_match() {
        let repo = "github.com/acme/mono";
        let jobs = vec![
            plain_job("payments", &[repo], Some("main")),
            plain_job("paymnts-deploy", &[repo], Some("main")),
        ];
        // `payments` is an exact 100 match on depth 0; `paymnts-deploy` is an
        // 80 prefix match on depth 1. Score must win over depth.
        let git = git_ctx(Some("other"), &[("origin", repo)], "payments/paymnts/");
        let ranked = rank_for_git(&git, &jobs, &[], &jobs, true).unwrap();
        assert_eq!(ranked.ordered_jobs[0].name, "payments");
    }

    #[test]
    fn lone_wrong_branch_multibranch_leaf_reports_missing_not_non_multibranch() {
        let repo = "github.com/acme/mono";
        let jobs = vec![mb_job("payments", "main", &[repo], Some("main"))];
        let git = git_ctx(Some("topic"), &[("origin", repo)], "payments/");
        let AutoSelect::Missing(err) = auto_select_non_interactive(&git, &jobs, &[], true) else {
            panic!("wrong-branch multibranch leaf must return Missing");
        };
        assert_eq!(err.code, ErrorCode::InvalidUsage);
        assert_eq!(err.message, "Missing required --job.");
        assert!(err.hints[0].contains("payments/main"), "{:?}", err.hints);
        assert!(err.hints[0].contains("topic"), "{:?}", err.hints);
    }
}
