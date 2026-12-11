//! Local git checkout inspection and remote URL normalisation.
//!
//! Calls the `git` binary directly so we never link libgit2; any missing
//! binary or non-checkout directory returns `None` and leaves commands with
//! their non-git behaviour.

use std::path::Path;
use std::process::Command;

use indexmap::IndexMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRemote {
    pub name: String,
    /// Lowercase `host/owner/repo`, or a normalized local path for `file:` /
    /// filesystem remotes.
    pub normalized: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitContext {
    /// Current branch name, or `None` on a detached or unborn HEAD.
    pub branch: Option<String>,
    /// Ordered: the branch's tracking remote, then `upstream`, then `origin`,
    /// then remaining remotes.
    pub remotes: Vec<GitRemote>,
    /// Directory relative to the repo root (`services/payments/` or `""`).
    pub prefix: String,
}

impl GitContext {
    /// Non-empty path segments of `prefix` from shallowest to deepest.
    pub fn module_segments(&self) -> Vec<&str> {
        self.prefix
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect()
    }

    /// Primary key for per-repo state, using the highest-priority remote.
    pub fn primary_repo_key(&self) -> Option<&str> {
        self.remotes
            .first()
            .map(|remote| remote.normalized.as_str())
    }
}

/// Inspects the current working directory.
pub fn detect() -> Option<GitContext> {
    detect_in(Path::new("."))
}

/// Inspects `dir` for git branch, ordered remotes and repo-relative prefix.
pub fn detect_in(dir: &Path) -> Option<GitContext> {
    let rev = run_git(
        dir,
        &["rev-parse", "--is-inside-work-tree", "--show-prefix"],
    )?;
    let mut lines = rev.lines();
    if lines.next()?.trim() != "true" {
        return None;
    }
    let prefix = lines.next().unwrap_or_default().trim().to_string();

    let branch = run_git(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|out| out.trim().to_string())
        .filter(|name| !name.is_empty() && name != "HEAD");

    let remote_output = run_git(dir, &["remote", "-v"]).unwrap_or_default();
    let tracking_remote = branch.as_deref().and_then(|branch_name| {
        let key = format!("branch.{branch_name}.remote");
        run_git(dir, &["config", "--get", &key])
            .map(|out| out.trim().to_string())
            .filter(|name| !name.is_empty())
    });
    let remotes = parse_and_order_remotes(&remote_output, tracking_remote.as_deref());

    Some(GitContext {
        branch,
        remotes,
        prefix,
    })
}

fn run_git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Parses `git remote -v` output and orders remotes by tracking remote,
/// `upstream`, `origin`, then the rest.
pub fn parse_and_order_remotes(output: &str, tracking_remote: Option<&str>) -> Vec<GitRemote> {
    // Prefer `(fetch)` over `(push)` for each remote name while keeping
    // insertion order for ties.
    let mut by_name: IndexMap<String, (String, bool)> = IndexMap::new();
    for line in output.lines() {
        let Some((name, rest)) = line.split_once('\t') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let rest = rest.trim();
        let (url, is_fetch) = if let Some(url) = rest.strip_suffix(" (fetch)") {
            (url.trim(), true)
        } else if let Some(url) = rest.strip_suffix(" (push)") {
            (url.trim(), false)
        } else {
            (rest, true)
        };
        let Some(normalized) = normalize_remote_url(url) else {
            continue;
        };
        match by_name.get_mut(name) {
            Some(entry) if !entry.1 && is_fetch => {
                *entry = (normalized, true);
            }
            Some(_) => {}
            None => {
                by_name.insert(name.to_string(), (normalized, is_fetch));
            }
        }
    }
    let mut remotes: Vec<GitRemote> = by_name
        .into_iter()
        .map(|(name, (normalized, _))| GitRemote { name, normalized })
        .collect();
    remotes.sort_by_key(|remote| remote_priority(&remote.name, tracking_remote));
    remotes
}

fn remote_priority(name: &str, tracking_remote: Option<&str>) -> u8 {
    if tracking_remote == Some(name) {
        0
    } else if name == "upstream" {
        1
    } else if name == "origin" {
        2
    } else {
        3
    }
}

/// Normalises a git remote URL to lowercase `host/owner/repo`, or a lowercase
/// path without trailing `/` or `.git` for `file:` and filesystem paths.
pub fn normalize_remote_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // `file:` scheme (both `file:///path`, `file:/path` as Java's File.toURI()
    // produces, and `file://localhost/path`).
    if let Some(rest) = strip_ascii_prefix(trimmed, b"file:") {
        let path = if let Some(after) = strip_ascii_prefix(rest, b"//localhost") {
            if after.starts_with('/') { after } else { rest }
        } else if let Some(after) = rest.strip_prefix("//") {
            after
        } else {
            rest
        };
        let decoded = crate::jenkins::urls::decode_uri_component(path);
        return normalize_local_path(decoded.as_deref().unwrap_or(path));
    }

    // Standard URLs with scheme (`https://`, `http://`, `ssh://`, `git://`, `git+ssh://`).
    if trimmed.contains("://") {
        let parsed = url::Url::parse(trimmed).ok()?;
        let host = parsed.host_str()?.trim().to_lowercase();
        let path = clean_host_path(parsed.path());
        if host.is_empty() || path.is_empty() {
            return None;
        }
        return Some(format!("{host}/{path}"));
    }

    // Plain local paths and Windows drive paths (`C:\...` or `C:/...`).
    if is_raw_local_path(trimmed) {
        return normalize_local_path(trimmed);
    }

    // SCP-like syntax: `[user@]host:owner/repo[.git]`.
    if let Some((left, right)) = trimmed.split_once(':')
        && !left.contains('/')
        && !left.contains('\\')
    {
        let host = left
            .rsplit_once('@')
            .map_or(left, |(_, host)| host)
            .trim()
            .to_lowercase();
        let path = clean_host_path(right);
        if host.is_empty() || path.is_empty() {
            return None;
        }
        return Some(format!("{host}/{path}"));
    }

    // Relative filesystem remote (e.g. `mirrors/acme/app.git`): give it an
    // explicit `./` prefix so it stays classified as a local path rather than
    // a `host/owner/repo` remote.
    let local = normalize_local_path(trimmed)?;
    if is_local_normalized_remote(&local) {
        Some(local)
    } else {
        Some(format!("./{local}"))
    }
}

fn strip_ascii_prefix<'a>(value: &'a str, prefix: &[u8]) -> Option<&'a str> {
    value
        .as_bytes()
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &value[prefix.len()..])
}

fn is_raw_local_path(value: &str) -> bool {
    value.starts_with('/')
        || value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with("~/")
        || value.starts_with('\\')
        || is_windows_drive_path(value)
}

fn is_windows_drive_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

/// True when a normalized remote represents a local filesystem path rather
/// than a `host/path` remote.
pub fn is_local_normalized_remote(normalized: &str) -> bool {
    normalized.starts_with('/')
        || normalized.starts_with("./")
        || normalized.starts_with("../")
        || normalized.starts_with("~/")
        || is_windows_drive_path(normalized)
}

fn normalize_local_path(raw: &str) -> Option<String> {
    let mut path = raw.replace('\\', "/").to_lowercase();
    // `file:///C:/repo` leaves a leading `/` before the Windows drive letter.
    if let Some(after) = path.strip_prefix('/')
        && is_windows_drive_path(after)
    {
        path = after.to_string();
    }
    let cleaned = strip_trailing_slash_and_git(&path);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

fn clean_host_path(raw: &str) -> String {
    let lower = raw.replace('\\', "/").to_lowercase();
    let trimmed = lower.trim_start_matches('/');
    strip_trailing_slash_and_git(trimmed).to_string()
}

fn strip_trailing_slash_and_git(value: &str) -> &str {
    let trimmed = value.trim_end_matches('/');
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    without_git.trim_end_matches('/')
}

/// The `owner/repo` (or nested `group/sub/repo`) path of a host-based remote,
/// for SSH host-alias fallback (`github-work:org/repo` vs `github.com/org/repo`).
/// Returns `None` for local filesystem paths or single-segment paths.
pub fn remote_owner_repo(normalized: &str) -> Option<&str> {
    if is_local_normalized_remote(normalized) {
        return None;
    }
    let (host, path) = normalized.split_once('/')?;
    if host.is_empty() || !path.contains('/') {
        return None;
    }
    Some(path)
}

/// True when a host-based remote uses a single-label host (e.g. `github-work`
/// from `~/.ssh/config`) rather than a dotted hostname.
pub fn is_ssh_alias_host(normalized: &str) -> bool {
    if is_local_normalized_remote(normalized) {
        return false;
    }
    normalized
        .split_once('/')
        .is_some_and(|(host, _)| !host.is_empty() && !host.contains('.'))
}

/// The final repository basename (`repo` in `host/owner/repo` or `/path/repo`),
/// used for fork-only interactive fallback.
pub fn remote_repo_name(normalized: &str) -> Option<&str> {
    normalized
        .rsplit('/')
        .next()
        .filter(|segment| !segment.is_empty())
}

/// Human-friendly repo label (`owner/repo` when host-based, else basename).
pub fn display_repo(normalized: &str) -> &str {
    remote_owner_repo(normalized)
        .or_else(|| remote_repo_name(normalized))
        .unwrap_or(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_remotes_across_schemes_ports_case_and_paths() {
        let cases = [
            (
                "https://github.com/Acme/Payments.git",
                Some("github.com/acme/payments"),
            ),
            (
                "https://user:secret@GitHub.com:8443/Acme/Payments.git/",
                Some("github.com/acme/payments"),
            ),
            (
                "http://gitlab.internal:8080/Team/Sub/Service.git///",
                Some("gitlab.internal/team/sub/service"),
            ),
            (
                "ssh://git@github.com:22/Acme/Payments.git",
                Some("github.com/acme/payments"),
            ),
            (
                "git://github.com/Acme/Payments",
                Some("github.com/acme/payments"),
            ),
            (
                "git@github.com:Acme/Payments.git",
                Some("github.com/acme/payments"),
            ),
            (
                "github-work:Acme/Payments.git",
                Some("github-work/acme/payments"),
            ),
            (
                "git@github-work:Acme/Payments/",
                Some("github-work/acme/payments"),
            ),
            (
                "file:/run/jenkins-cli-integration/demo-app.git/",
                Some("/run/jenkins-cli-integration/demo-app"),
            ),
            (
                "file:///run/jenkins-cli-integration/demo-app.git/",
                Some("/run/jenkins-cli-integration/demo-app"),
            ),
            (
                "file://localhost/run/jenkins-cli-integration/demo-app.git",
                Some("/run/jenkins-cli-integration/demo-app"),
            ),
            (
                "/run/jenkins-cli-integration/demo-app.git",
                Some("/run/jenkins-cli-integration/demo-app"),
            ),
            ("file:///C:/Repos/Demo.git/", Some("c:/repos/demo")),
            (r"C:\Repos\Demo.git", Some("c:/repos/demo")),
            // Non-ASCII characters across prefix boundaries must not panic.
            ("/tmpé/repo.git", Some("/tmpé/repo")),
            ("file:/aaaaaaaaaé/repo.git", Some("/aaaaaaaaaé/repo")),
            // File-URI percent escapes match their literal filesystem remote.
            ("file:///srv/my%20app.git", Some("/srv/my app")),
            ("/srv/my app.git", Some("/srv/my app")),
            // Relative filesystem remotes stay local instead of looking like host/owner/repo.
            ("mirrors/acme/app.git", Some("./mirrors/acme/app")),
            ("./mirrors/acme/app.git", Some("./mirrors/acme/app")),
            ("   ", None),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                normalize_remote_url(raw).as_deref(),
                expected,
                "raw={raw:?}"
            );
        }
    }

    #[test]
    fn host_alias_and_repo_name_helpers_distinguish_hosted_from_local_paths() {
        assert_eq!(
            remote_owner_repo("github-work/acme/payments"),
            Some("acme/payments")
        );
        assert_eq!(
            remote_owner_repo("github.com/acme/payments"),
            Some("acme/payments")
        );
        assert_eq!(
            remote_owner_repo("/run/jenkins-cli-integration/demo-app"),
            None
        );
        assert_eq!(remote_owner_repo("c:/repos/demo"), None);
        assert_eq!(remote_owner_repo("./mirrors/acme/app"), None);
        assert_eq!(remote_owner_repo("github.com/solo"), None);
        assert!(is_ssh_alias_host("github-work/acme/payments"));
        assert!(!is_ssh_alias_host("github.com/acme/payments"));
        assert!(!is_ssh_alias_host("./mirrors/acme/app"));

        assert_eq!(
            remote_repo_name("github.com/acme/payments"),
            Some("payments")
        );
        assert_eq!(
            remote_repo_name("/run/jenkins-cli-integration/demo-app"),
            Some("demo-app")
        );
        assert_eq!(display_repo("github.com/acme/payments"), "acme/payments");
        assert_eq!(
            display_repo("/run/jenkins-cli-integration/demo-app"),
            "demo-app"
        );
    }

    #[test]
    fn remote_ordering_prefers_tracking_then_upstream_then_origin_then_rest() {
        let output = "\
mirror\thttps://mirror.example/acme/app.git (fetch)
mirror\thttps://mirror.example/acme/app.git (push)
origin\tgit@github.com:fork/app.git (fetch)
origin\tgit@github.com:fork/app.git (push)
upstream\thttps://github.com/acme/app.git (fetch)
fork2\thttps://github.com/other/app.git (push)
";
        let ordered = parse_and_order_remotes(output, Some("fork2"));
        let names: Vec<&str> = ordered.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["fork2", "upstream", "origin", "mirror"]);

        let without_tracking = parse_and_order_remotes(output, None);
        let names: Vec<&str> = without_tracking.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["upstream", "origin", "mirror", "fork2"]);
    }

    #[test]
    fn detects_branch_remotes_prefix_and_detached_head_in_a_real_repo() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(
                status.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&status.stderr)
            );
        };
        run(&["init", "--initial-branch=main"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.invalid"]);
        std::fs::create_dir_all(dir.path().join("services/payments")).unwrap();
        std::fs::write(dir.path().join("services/payments/README.md"), "hi\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "init"]);
        run(&["remote", "add", "origin", "git@github.com:fork/app.git"]);
        run(&[
            "remote",
            "add",
            "upstream",
            "https://github.com/acme/app.git",
        ]);
        run(&["config", "branch.main.remote", "origin"]);

        let ctx = detect_in(&dir.path().join("services/payments")).unwrap();
        assert_eq!(ctx.branch.as_deref(), Some("main"));
        assert_eq!(ctx.prefix, "services/payments/");
        assert_eq!(ctx.module_segments(), ["services", "payments"]);
        assert_eq!(ctx.remotes[0].name, "origin");
        assert_eq!(ctx.remotes[1].name, "upstream");

        run(&["checkout", "--detach", "HEAD"]);
        let detached = detect_in(dir.path()).unwrap();
        assert_eq!(detached.branch, None);
        assert_eq!(detached.prefix, "");
        // Without a branch, tracking remote does not apply so upstream beats origin.
        assert_eq!(detached.remotes[0].name, "upstream");

        let non_git = tempfile::tempdir().unwrap();
        assert_eq!(detect_in(non_git.path()), None);
    }
}
