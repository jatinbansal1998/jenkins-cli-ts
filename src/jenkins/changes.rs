//! What a build shipped: its commits filtered and capped, each checkout
//! compared with the previous build's, and the branch it ran.

use super::models::{
    BranchSource, BuildChange, BuildChangeSet, BuildStatus, ChangesSincePrevious, ResolvedBranch,
    Revision,
};

/// Which commits to keep. Each value is a case-insensitive substring; a
/// repeated flag keeps a commit matching any of its values, and every given
/// flag must keep it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeFilter {
    pub repo: Vec<String>,
    pub exclude_repo: Vec<String>,
    pub author: Vec<String>,
    pub exclude_author: Vec<String>,
    pub message: Vec<String>,
    pub exclude_message: Vec<String>,
}

fn any_contains(needles: &[String], haystack: Option<&str>) -> bool {
    let haystack = haystack.unwrap_or_default().to_lowercase();
    needles.iter().any(|needle| {
        let needle = needle.trim().to_lowercase();
        !needle.is_empty() && haystack.contains(&needle)
    })
}

/// The repo name or any of its remote URLs contains one of `needles`.
fn names_repo(needles: &[String], revision: &Revision) -> bool {
    std::iter::once(revision.repo.as_deref())
        .chain(revision.remote_urls.iter().map(|url| Some(url.as_str())))
        .any(|value| any_contains(needles, value))
}

/// Commits per repo Jenkins is asked for when author or message filters may
/// discard most of them; bounded so one request stays small.
const FILTERED_FETCH_LIMIT: u64 = 200;

impl ChangeFilter {
    /// How many commits per repo to ask Jenkins for (it returns one more,
    /// to tell a cut list) so `limit` matching ones can survive the filters.
    pub fn fetch_limit(&self, limit: u64) -> u64 {
        let filters_commits = [
            &self.author,
            &self.exclude_author,
            &self.message,
            &self.exclude_message,
        ]
        .iter()
        .any(|values| !values.is_empty());
        if filters_commits {
            limit.max(FILTERED_FETCH_LIMIT)
        } else {
            limit
        }
    }

    fn keeps_revision(&self, revision: &Revision) -> bool {
        (self.repo.is_empty() || names_repo(&self.repo, revision))
            && !names_repo(&self.exclude_repo, revision)
    }

    /// A set Jenkins could not tie to a checkout has no repo to match, so
    /// `--repo` drops it and `--exclude-repo` keeps it.
    fn keeps_set(&self, set: &BuildChangeSet) -> bool {
        match &set.revision {
            Some(revision) => self.keeps_revision(revision),
            None => self.repo.is_empty(),
        }
    }

    fn keeps_change(&self, change: &BuildChange) -> bool {
        let author = change.author.as_deref();
        let message = change.message.as_deref();
        (self.author.is_empty() || any_contains(&self.author, author))
            && !any_contains(&self.exclude_author, author)
            && (self.message.is_empty() || any_contains(&self.message, message))
            && !any_contains(&self.exclude_message, message)
    }
}

pub struct SelectedChanges {
    pub change_sets: Vec<BuildChangeSet>,
    pub returned: u64,
    /// More commits exist than `change_sets` holds.
    pub truncated: bool,
}

/// The commits `filter` keeps, oldest first and at most `limit` across all
/// sets, from sets fetched with `filter.fetch_limit(limit)`. Sets left
/// empty are dropped.
pub fn select_changes(
    sets: &[BuildChangeSet],
    filter: &ChangeFilter,
    limit: u64,
) -> SelectedChanges {
    // Jenkins is asked for fetch_limit + 1 commits per set, so a full set
    // means it holds more than were returned, whatever the filter keeps.
    let fetched = filter.fetch_limit(limit);
    let capped = sets
        .iter()
        .any(|set| filter.keeps_set(set) && set.changes.len() as u64 > fetched);
    let mut indexed: Vec<(usize, &BuildChange)> = sets
        .iter()
        .enumerate()
        .filter(|(_, set)| filter.keeps_set(set))
        .flat_map(|(index, set)| set.changes.iter().map(move |change| (index, change)))
        .filter(|(_, change)| filter.keeps_change(change))
        .collect();
    // Multi-SCM builds interleave timestamps across sets; sort (stable,
    // undated last) before the limit so an older commit from a later set is
    // not the one dropped.
    indexed.sort_by_key(|(_, change)| change.timestamp_ms.unwrap_or(i64::MAX));
    let truncated = capped || indexed.len() as u64 > limit;
    indexed.truncate(limit as usize);
    let returned = indexed.len() as u64;
    let mut by_set: Vec<Vec<BuildChange>> = vec![Vec::new(); sets.len()];
    for (index, change) in indexed {
        by_set[index].push(change.clone());
    }
    let change_sets = sets
        .iter()
        .zip(by_set)
        .filter(|(_, changes)| !changes.is_empty())
        .map(|(set, changes)| BuildChangeSet {
            changes,
            ..set.clone()
        })
        .collect();
    SelectedChanges {
        change_sets,
        returned,
        truncated,
    }
}

fn shares_remote(a: &Revision, b: &Revision) -> bool {
    a.remote_urls.iter().any(|url| b.remote_urls.contains(url))
}

/// The checkout of the same repo in an older build: the one sharing a
/// remote URL, or among several, the one on the same branch.
fn same_repo<'a>(revision: &Revision, older: &'a [Revision]) -> Option<&'a Revision> {
    let candidates: Vec<&Revision> = older
        .iter()
        .filter(|candidate| shares_remote(revision, candidate))
        .collect();
    match candidates.as_slice() {
        [only] => Some(only),
        _ => {
            let mut same_branch = candidates.into_iter().filter(|candidate| {
                candidate.branch.is_some() && candidate.branch == revision.branch
            });
            match (same_branch.next(), same_branch.next()) {
                (Some(only), None) => Some(only),
                _ => None,
            }
        }
    }
}

/// Fills each checkout's `previous_sha` and `changes_since_previous` from
/// the next older build in `builds` (newest first). The oldest has nothing
/// to compare with. Without change sets only `unchanged` can be told.
pub fn link_previous_revisions(builds: &mut [BuildStatus]) {
    for index in 0..builds.len().saturating_sub(1) {
        let (newer, older) = builds.split_at_mut(index + 1);
        let build = &mut newer[index];
        let Some(older_revisions) = older[0].revisions.as_deref() else {
            continue;
        };
        let change_sets = build.change_sets.as_deref();
        for revision in build.revisions.iter_mut().flatten() {
            let Some(previous) = same_repo(revision, older_revisions) else {
                continue;
            };
            revision.previous_sha = Some(previous.sha.clone());
            revision.changes_since_previous = if previous.sha == revision.sha {
                Some(ChangesSincePrevious::Unchanged)
            } else {
                change_sets.map(|sets| {
                    if lists_since(sets, revision, previous) {
                        ChangesSincePrevious::Listed
                    } else {
                        ChangesSincePrevious::Unlisted
                    }
                })
            };
        }
    }
}

/// The git plugin lists commits since the last build of the same branch,
/// which is the previous build only when that one ran the same branch. The
/// list must also reach the head: a set matched to its checkout only by
/// elimination may stop short of it.
fn lists_since(sets: &[BuildChangeSet], revision: &Revision, previous: &Revision) -> bool {
    revision.branch.is_some()
        && revision.branch == previous.branch
        && sets.iter().any(|set| {
            set.revision
                .as_ref()
                .is_some_and(|r| r.sha == revision.sha && shares_remote(r, revision))
                && set.head_listed
        })
}

/// `refs/remotes/origin/main`, `origin/main` and `refs/heads/main` are all
/// `main`. Only the default remote name is stripped from the short form,
/// since a branch name may itself contain a slash.
pub fn short_branch_name(name: &str) -> &str {
    if let Some(rest) = name.strip_prefix("refs/remotes/") {
        return rest.split_once('/').map_or(rest, |(_, branch)| branch);
    }
    name.strip_prefix("refs/heads/")
        .or_else(|| name.strip_prefix("origin/"))
        .unwrap_or(name)
}

/// The branch parameter when the build has one; otherwise the branch every
/// checkout the repo filters keep agrees on. `None` when they disagree or
/// none is kept.
pub fn resolve_branch(build: &BuildStatus, filter: &ChangeFilter) -> Option<ResolvedBranch> {
    if let Some(name) = build.branch.as_deref().filter(|name| !name.is_empty()) {
        return Some(ResolvedBranch {
            name: name.to_string(),
            source: BranchSource::Parameter,
        });
    }
    let mut names: Vec<&str> = build
        .revisions
        .as_deref()?
        .iter()
        .filter(|revision| filter.keeps_revision(revision))
        .filter_map(|revision| revision.branch.as_deref().map(short_branch_name))
        .collect();
    names.sort_unstable();
    names.dedup();
    match names.as_slice() {
        [name] => Some(ResolvedBranch {
            name: (*name).to_string(),
            source: BranchSource::Revision,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn revision(repo: &str, branch: &str, sha: &str) -> Revision {
        let url = format!("/repos/{repo}.git");
        Revision {
            repo: Some(repo.to_string()),
            remote_url: Some(url.clone()),
            remote_urls: vec![url],
            branch: Some(branch.to_string()),
            sha: sha.to_string(),
            previous_sha: None,
            changes_since_previous: None,
        }
    }

    fn change(id: &str, author: &str, message: &str, timestamp: i64) -> BuildChange {
        BuildChange {
            id: Some(id.to_string()),
            author: Some(author.to_string()),
            timestamp_ms: Some(timestamp),
            message: Some(message.to_string()),
            paths: None,
            paths_truncated: None,
        }
    }

    /// Matched as `normalize_change_sets` would: by its head when listed.
    fn set(revision: Option<Revision>, changes: Vec<BuildChange>) -> BuildChangeSet {
        let head_listed = revision
            .as_ref()
            .is_some_and(|r| changes.iter().any(|c| c.id.as_ref() == Some(&r.sha)));
        BuildChangeSet {
            source_type: "git".to_string(),
            revision,
            head_listed,
            changes,
        }
    }

    fn build(revisions: Vec<Revision>, change_sets: Option<Vec<BuildChangeSet>>) -> BuildStatus {
        BuildStatus {
            revisions: Some(revisions),
            change_sets,
            ..BuildStatus::default()
        }
    }

    fn filter(repo: &[&str], exclude_author: &[&str]) -> ChangeFilter {
        let owned = |values: &[&str]| values.iter().map(|s| s.to_string()).collect();
        ChangeFilter {
            repo: owned(repo),
            exclude_author: owned(exclude_author),
            ..ChangeFilter::default()
        }
    }

    fn ids(selected: &SelectedChanges) -> Vec<String> {
        selected
            .change_sets
            .iter()
            .flat_map(|set| set.changes.iter().map(|c| c.id.clone().unwrap()))
            .collect()
    }

    #[test]
    fn filters_drop_bot_commits_and_other_repos_before_the_limit() {
        let sets = vec![
            set(
                Some(revision("infra", "main", "i2")),
                vec![change("i1", "Release-Bot", "Updated image to 2", 10)],
            ),
            set(
                Some(revision("service", "main", "s2")),
                vec![
                    change("s1", "dev", "Fix login", 20),
                    change("s2", "release-bot", "Bump version", 30),
                ],
            ),
            set(None, vec![change("x1", "dev", "untied", 5)]),
        ];
        let no_bots = select_changes(&sets, &filter(&[], &["release-bot"]), 1);
        assert_eq!(ids(&no_bots), ["x1"]);
        assert!(no_bots.truncated, "s1 was cut by the limit");

        let service_only = select_changes(&sets, &filter(&["SERVICE"], &["release-bot"]), 20);
        assert_eq!(ids(&service_only), ["s1"]);
        assert!(!service_only.truncated);
    }

    #[test]
    fn the_limit_keeps_the_oldest_commits_across_sets() {
        let sets = vec![
            set(
                None,
                vec![
                    change("b", "dev", "second", 20),
                    change("c", "dev", "third", 30),
                ],
            ),
            BuildChangeSet {
                source_type: "svn".to_string(),
                ..set(None, vec![change("12", "dev", "first", 10)])
            },
        ];
        let selected = select_changes(&sets, &ChangeFilter::default(), 2);
        assert_eq!(ids(&selected), ["b", "12"]);
        assert_eq!(selected.returned, 2);
        assert!(selected.truncated);
    }

    #[test]
    fn a_set_jenkins_capped_stays_truncated_after_filtering() {
        // Limit 1, no commit filter: Jenkins returned limit + 1, so it holds more.
        let infra = set(
            Some(revision("infra", "main", "i2")),
            vec![change("i1", "bot", "a", 1), change("i2", "bot", "b", 2)],
        );
        let selected = select_changes(std::slice::from_ref(&infra), &filter(&["infra"], &[]), 1);
        assert_eq!(selected.returned, 1);
        assert!(selected.truncated);
        // A capped set the repo filter drops says nothing about the rest.
        let service = vec![
            infra,
            set(
                Some(revision("service", "main", "s1")),
                vec![change("s1", "dev", "fix", 3)],
            ),
        ];
        let selected = select_changes(&service, &filter(&["service"], &[]), 1);
        assert_eq!(ids(&selected), ["s1"]);
        assert!(!selected.truncated);
    }

    #[test]
    fn commit_filters_fetch_more_candidates_than_they_return() {
        assert_eq!(ChangeFilter::default().fetch_limit(20), 20);
        assert_eq!(filter(&["service"], &[]).fetch_limit(20), 20);
        let no_bots = filter(&[], &["bot"]);
        assert_eq!(no_bots.fetch_limit(20), 200);
        assert_eq!(no_bots.fetch_limit(500), 500);
        // 21 bot commits then one human one, all fetched: the human commit
        // survives and nothing is cut.
        let mut changes: Vec<BuildChange> = (0..21)
            .map(|i| change(&format!("b{i}"), "bot", "image", i))
            .collect();
        changes.push(change("h1", "dev", "fix", 99));
        let sets = vec![set(Some(revision("infra", "main", "h1")), changes)];
        let selected = select_changes(&sets, &no_bots, 20);
        assert_eq!(ids(&selected), ["h1"]);
        assert!(!selected.truncated);
    }

    #[test]
    fn previous_checkout_tells_listed_unchanged_and_branch_switches() {
        let listed_set = |sha: &str, id: &str| {
            set(
                Some(revision("service", "refs/remotes/origin/a", sha)),
                vec![change(id, "dev", "work", 1)],
            )
        };
        let mut builds = vec![
            // #4: back on branch a. Jenkins listed s4 against #2, not #3.
            build(
                vec![
                    revision("infra", "main", "i1"),
                    revision("service", "refs/remotes/origin/a", "s4"),
                ],
                Some(vec![listed_set("s4", "s4")]),
            ),
            // #3: switched to branch b; Jenkins listed nothing.
            build(
                vec![
                    revision("infra", "main", "i1"),
                    revision("service", "refs/remotes/origin/b", "s3"),
                ],
                Some(vec![]),
            ),
            // #2: same branch as #1, with Jenkins' list.
            build(
                vec![
                    revision("infra", "main", "i1"),
                    revision("service", "refs/remotes/origin/a", "s2"),
                ],
                Some(vec![listed_set("s2", "s2")]),
            ),
            build(
                vec![
                    revision("infra", "main", "i1"),
                    revision("service", "refs/remotes/origin/a", "s1"),
                ],
                Some(vec![]),
            ),
        ];
        link_previous_revisions(&mut builds);
        let since = |build: usize, repo: usize| {
            let revision = &builds[build].revisions.as_ref().unwrap()[repo];
            (
                revision.previous_sha.clone(),
                revision.changes_since_previous,
            )
        };
        use ChangesSincePrevious::*;
        assert_eq!(since(0, 1), (Some("s3".to_string()), Some(Unlisted)));
        assert_eq!(since(1, 1), (Some("s2".to_string()), Some(Unlisted)));
        assert_eq!(since(2, 1), (Some("s1".to_string()), Some(Listed)));
        assert_eq!(since(2, 0), (Some("i1".to_string()), Some(Unchanged)));
        assert_eq!(since(3, 1), (None, None), "nothing older on the page");
    }

    #[test]
    fn a_cut_list_is_what_is_new_only_when_jenkins_listed_the_head() {
        let verdict = |head_listed: bool| {
            let head = revision("service", "main", "s30");
            // Oldest 21 of 30 commits: the head s30 is not among them.
            let cut = BuildChangeSet {
                head_listed,
                ..set(Some(head.clone()), vec![change("s10", "dev", "x", 1)])
            };
            let mut builds = vec![
                build(vec![head], Some(vec![cut])),
                build(vec![revision("service", "main", "s9")], Some(vec![])),
            ];
            link_previous_revisions(&mut builds);
            builds[0].revisions.as_ref().unwrap()[0].changes_since_previous
        };
        // Matched by elimination: the list may stop short of the head.
        assert_eq!(verdict(false), Some(ChangesSincePrevious::Unlisted));
        // Matched by the head in Jenkins' full list: only the request cut it.
        assert_eq!(verdict(true), Some(ChangesSincePrevious::Listed));
    }

    #[test]
    fn without_change_sets_only_an_unchanged_checkout_is_classified() {
        let mut builds = vec![
            build(
                vec![
                    revision("infra", "main", "i1"),
                    revision("service", "main", "s2"),
                ],
                None,
            ),
            build(
                vec![
                    revision("infra", "main", "i1"),
                    revision("service", "main", "s1"),
                ],
                None,
            ),
        ];
        link_previous_revisions(&mut builds);
        let revisions = builds[0].revisions.as_ref().unwrap();
        assert_eq!(
            revisions[0].changes_since_previous,
            Some(ChangesSincePrevious::Unchanged)
        );
        assert_eq!(revisions[1].previous_sha.as_deref(), Some("s1"));
        assert_eq!(revisions[1].changes_since_previous, None);
    }

    #[test]
    fn branch_comes_from_the_parameter_then_agreeing_checkouts_then_repo() {
        let mixed = build(
            vec![
                revision("shared-library", "refs/remotes/origin/main", "l1"),
                revision("service", "refs/remotes/origin/feature/login", "s1"),
            ],
            None,
        );
        assert_eq!(resolve_branch(&mixed, &ChangeFilter::default()), None);
        assert_eq!(
            resolve_branch(&mixed, &filter(&["not-checked-out"], &[])),
            None,
            "--repo naming no checkout must not fall back to the others"
        );
        assert_eq!(
            resolve_branch(
                &mixed,
                &ChangeFilter {
                    exclude_repo: vec!["library".to_string()],
                    ..ChangeFilter::default()
                }
            )
            .map(|branch| branch.name),
            Some("feature/login".to_string())
        );
        assert_eq!(
            resolve_branch(&mixed, &filter(&["service"], &[])),
            Some(ResolvedBranch {
                name: "feature/login".to_string(),
                source: BranchSource::Revision
            })
        );

        let agreeing = build(
            vec![
                revision("infra", "origin/main", "i1"),
                revision("service", "refs/remotes/upstream/main", "s1"),
            ],
            None,
        );
        assert_eq!(
            resolve_branch(&agreeing, &ChangeFilter::default()).map(|b| b.name),
            Some("main".to_string())
        );

        let with_parameter = BuildStatus {
            branch: Some("release/1.2".to_string()),
            ..mixed
        };
        assert_eq!(
            resolve_branch(&with_parameter, &ChangeFilter::default()),
            Some(ResolvedBranch {
                name: "release/1.2".to_string(),
                source: BranchSource::Parameter
            })
        );
    }
}
