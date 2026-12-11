//! Repo-aware job inference and ranking from local git facts + cached Jenkins
//! job remotes/branches.

use std::cmp::Ordering;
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
    /// Name of the highest-priority local remote that matched (e.g. `origin`).
    pub matched_remote: String,
    /// Normalized form of `matched_remote`.
    pub matched_repo_normalized: String,
    pub strength: MatchStrength,
    pub branch: Option<String>,
    /// True when at least one matched job is a multibranch leaf.
    pub has_multibranch_parent: bool,
    /// True when a multibranch leaf for `branch` was found.
    pub has_branch_subjob_match: bool,
    /// Ranked jobs in Tiers 1–2 (branch matches and module matches).
    pub tier1_2_candidates: Vec<JenkinsJob>,
    /// All cached jobs ordered: Tiers 1–4 of this repo, then `global_preferred`.
    pub ordered_jobs: Vec<JenkinsJob>,
}

/// Non-interactive inference outcome.
#[derive(Debug)]
pub enum AutoSelect {
    Selected {
        job: JenkinsJob,
        hint: String,
    },
    Ambiguous(CliError),
    Missing(CliError),
    /// Cache may be stale (no match or missing branch leaf); refetch once.
    NeedsRefresh,
}

/// Parent identifier shared by all branch sub-jobs of one multibranch project.
pub fn multibranch_parent_key(job: &JenkinsJob) -> Option<String> {
    if job.multibranch != Some(true) {
        return None;
    }
    // The URL path before the final `/job/<leaf>` is unambiguous even when a
    // branch name contains slashes.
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
        .filter(|parent| !parent.is_empty())
}

/// URL-decoded leaf name of a multibranch sub-job (`feature%2Fx` -> `feature/x`).
pub fn decoded_multibranch_leaf(job: &JenkinsJob) -> String {
    decode_uri_component(&job.name).unwrap_or_else(|| job.name.clone())
}

pub fn is_branch_subjob_match(job: &JenkinsJob, branch: Option<&str>) -> bool {
    job.multibranch == Some(true) && branch.is_some_and(|b| decoded_multibranch_leaf(job) == b)
}

fn is_last_built_branch_match(job: &JenkinsJob, branch: Option<&str>) -> bool {
    branch.is_some_and(|b| job.last_built_branch.as_deref() == Some(b))
}

/// Display name used in the stderr hint: `parent » branch` for multibranch
/// sub-jobs, `job_display_name` otherwise.
pub fn pretty_job_name(job: &JenkinsJob) -> String {
    if job.multibranch == Some(true)
        && let Some(full) = job.full_name.as_deref()
        && let Some((parent, leaf)) = full.rsplit_once('/')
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
    require_ssh_alias_host: bool,
) -> bool {
    match strength {
        MatchStrength::Exact => local == job_remote,
        MatchStrength::HostAlias => {
            if require_ssh_alias_host && !is_ssh_alias_host(local) && !is_ssh_alias_host(job_remote)
            {
                return false;
            }
            match (remote_owner_repo(local), remote_owner_repo(job_remote)) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            }
        }
        MatchStrength::RepoNameOnly => {
            match (remote_repo_name(local), remote_repo_name(job_remote)) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            }
        }
    }
}

fn find_matching_repo_jobs<'a>(
    git: &GitContext,
    jobs: &'a [JenkinsJob],
    allow_repo_name_fallback: bool,
) -> Option<(String, String, MatchStrength, Vec<&'a JenkinsJob>)> {
    if git.remotes.is_empty() {
        return None;
    }
    let require_ssh_alias_host = !allow_repo_name_fallback;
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
        // Find the highest-priority local remote that matches any job at this
        // strength, then keep every job matching any local remote at this
        // strength (forks match via upstream as well as origin).
        let winning_remote = git.remotes.iter().find(|local| {
            jobs.iter().any(|job| {
                job.remotes.iter().flatten().any(|job_remote| {
                    remote_matches(
                        &local.normalized,
                        job_remote,
                        strength,
                        require_ssh_alias_host,
                    )
                })
            })
        });
        let Some(winning_remote) = winning_remote else {
            continue;
        };

        let mut matched_keys: HashSet<String> = HashSet::new();
        let mut matched: Vec<&JenkinsJob> = Vec::new();
        let mut multibranch_parents: HashSet<String> = HashSet::new();

        for job in jobs {
            let hits = job.remotes.iter().flatten().any(|job_remote| {
                git.remotes.iter().any(|local| {
                    remote_matches(
                        &local.normalized,
                        job_remote,
                        strength,
                        require_ssh_alias_host,
                    )
                })
            });
            if hits {
                if let Some(key) = job_url_key(Some(&job.url)) {
                    matched_keys.insert(key);
                }
                if let Some(parent) = multibranch_parent_key(job) {
                    multibranch_parents.insert(parent);
                }
                matched.push(job);
            }
        }

        // Include never-built (or failed-before-checkout) multibranch sub-jobs
        // whose parent already has a sibling matching this repo.
        if !multibranch_parents.is_empty() {
            for job in jobs {
                if !job.remotes.as_ref().is_none_or(Vec::is_empty) {
                    continue;
                }
                let Some(parent) = multibranch_parent_key(job) else {
                    continue;
                };
                if !multibranch_parents.contains(&parent) {
                    continue;
                }
                let key = job_url_key(Some(&job.url));
                if key.as_ref().is_none_or(|k| !matched_keys.contains(k)) {
                    if let Some(key) = key {
                        matched_keys.insert(key);
                    }
                    matched.push(job);
                }
            }
        }

        return Some((
            winning_remote.name.clone(),
            winning_remote.normalized.clone(),
            strength,
            matched,
        ));
    }

    None
}

/// Best `(fuzzy_score, segment_depth)` for any module path segment that meets
/// `MIN_SCORE`. Higher scores win; deeper segments break equal-score ties.
fn module_match_score(segments: &[&str], job: &JenkinsJob) -> Option<(u32, usize)> {
    segments
        .iter()
        .enumerate()
        .filter_map(|(depth, segment)| {
            let score = best_job_score(segment, job);
            (score >= MIN_SCORE).then_some((score, depth))
        })
        .max()
}

/// Ranks `jobs` for `git` across Tiers 1–4, followed by `global_preferred` for
/// jobs outside this repo. Returns `None` when no cached job belongs to `git`.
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
        .filter_map(|(index, url)| Some((job_url_key(Some(url))?, index)))
        .collect();

    struct Scored<'a> {
        job: &'a JenkinsJob,
        tier: u8,
        branch_subjob: bool,
        module: Option<(u32, usize)>,
        recent_pos: Option<usize>,
    }

    let mut scored: Vec<Scored<'_>> = repo_jobs
        .into_iter()
        .map(|job| {
            let branch_subjob = is_branch_subjob_match(job, branch);
            let in_tier_1 = branch_subjob || is_last_built_branch_match(job, branch);
            let module = module_match_score(&segments, job);
            let recent_pos =
                job_url_key(Some(&job.url)).and_then(|key| recent_positions.get(&key).copied());
            let tier = if in_tier_1 {
                0
            } else if module.is_some() {
                1
            } else if recent_pos.is_some() {
                2
            } else {
                3
            };
            Scored {
                job,
                tier,
                branch_subjob,
                module,
                recent_pos,
            }
        })
        .collect();

    scored.sort_by(|a, b| {
        a.tier
            .cmp(&b.tier)
            .then_with(|| match (a.module, b.module) {
                (Some(am), Some(bm)) => bm.cmp(&am),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            })
            .then_with(|| b.branch_subjob.cmp(&a.branch_subjob))
            .then_with(|| {
                a.recent_pos
                    .unwrap_or(usize::MAX)
                    .cmp(&b.recent_pos.unwrap_or(usize::MAX))
            })
            .then_with(|| locale_compare(&job_display_name(a.job), &job_display_name(b.job)))
    });

    let has_multibranch_parent = scored.iter().any(|s| s.job.multibranch == Some(true));
    let has_branch_subjob_match = scored.iter().any(|s| s.branch_subjob);
    let tier1_2_candidates: Vec<JenkinsJob> = scored
        .iter()
        .filter(|s| s.tier <= 1)
        .map(|s| s.job.clone())
        .collect();

    let mut ordered_jobs: Vec<JenkinsJob> = scored.iter().map(|s| s.job.clone()).collect();
    let seen: HashSet<String> = ordered_jobs
        .iter()
        .filter_map(|job| job_url_key(Some(&job.url)))
        .collect();
    for job in global_preferred {
        if job_url_key(Some(&job.url)).is_none_or(|key| !seen.contains(&key)) {
            ordered_jobs.push(job.clone());
        }
    }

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

/// Non-interactive auto-selection: picks only a multibranch branch sub-job and
/// only when Tiers 1–2 leave exactly one candidate.
pub fn auto_select_non_interactive(
    git: &GitContext,
    jobs: &[JenkinsJob],
    repo_recents: &[String],
    already_refreshed: bool,
) -> AutoSelect {
    if git.remotes.is_empty() {
        return AutoSelect::Missing(missing_job_plain());
    }
    let Some(branch) = git.branch.as_deref() else {
        let repo = display_repo(&git.remotes[0].normalized);
        return AutoSelect::Missing(CliError::usage(
            "Missing required --job.",
            vec![
                format!("Checked git repo {repo} (detached HEAD; no branch to infer a job from)."),
                "Pass --job <name> or use --job-url <url>.".to_string(),
            ],
        ));
    };

    let Some(ranked) = rank_for_git(git, jobs, repo_recents, &[], false) else {
        if !already_refreshed {
            return AutoSelect::NeedsRefresh;
        }
        let repo = display_repo(&git.remotes[0].normalized);
        return AutoSelect::Missing(missing_for_repo(repo, branch));
    };

    if let [only] = ranked.tier1_2_candidates.as_slice()
        && is_branch_subjob_match(only, Some(branch))
    {
        let hint = inferred_pick_hint(only, &ranked.matched_remote, branch);
        return AutoSelect::Selected {
            job: only.clone(),
            hint,
        };
    }

    // A newly indexed branch or first build may not be in the cached job list.
    if !ranked.has_branch_subjob_match && !already_refreshed {
        return AutoSelect::NeedsRefresh;
    }

    // A lone multibranch leaf matched only by module name is for a different
    // branch, not a non-multibranch job or a tie.
    if let [only] = ranked.tier1_2_candidates.as_slice()
        && only.multibranch == Some(true)
    {
        let repo = display_repo(&ranked.matched_repo_normalized);
        return AutoSelect::Missing(CliError::usage(
            "Missing required --job.",
            vec![
                format!(
                    "No multibranch job matched branch {branch} for git repo {repo} (found {} for another branch).",
                    job_display_name(only)
                ),
                "Pass --job <name> or use --job-url <url>.".to_string(),
            ],
        ));
    }

    if !ranked.tier1_2_candidates.is_empty() {
        return AutoSelect::Ambiguous(ambiguous_inferred_error(&ranked, branch));
    }

    let repo = display_repo(&ranked.matched_repo_normalized);
    AutoSelect::Missing(missing_for_repo(repo, branch))
}

fn missing_job_plain() -> CliError {
    CliError::usage(
        "Missing required --job.",
        vec!["Pass --job <name> or use --job-url <url>.".to_string()],
    )
}

fn missing_for_repo(repo: &str, branch: &str) -> CliError {
    CliError::usage(
        "Missing required --job.",
        vec![
            format!("No matching Jenkins job inferred for git repo {repo} (branch {branch})."),
            "Pass --job <name> or use --job-url <url>.".to_string(),
        ],
    )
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
        .map(|job| {
            let name = job_display_name(job);
            match job.last_built_branch.as_deref() {
                Some(last) => format!("{name} (last: {last})"),
                None => name,
            }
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
        vec![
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
