//! Version tags and update channels, ported from `src/update.ts`.

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Stable,
    Prerelease,
}

impl Channel {
    /// `stable`, `prerelease` or `pre-release`, in any case.
    pub fn parse(input: &str) -> Option<Channel> {
        match input.trim().to_lowercase().as_str() {
            "stable" => Some(Channel::Stable),
            "prerelease" | "pre-release" => Some(Channel::Prerelease),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Prerelease => "prerelease",
        }
    }
}

/// `1.2.3` becomes `v1.2.3`, the form release tags use.
pub fn normalize_version_tag(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.starts_with('v') {
        trimmed.to_string()
    } else {
        format!("v{trimmed}")
    }
}

/// SemVer 2.0.0 precedence of two versions, each with an optional `v`.
/// `None` when either is not strict SemVer (`1.2`, `01.0.0`, `1.0.0-01`):
/// the callers then treat the release as "install it" or the policy as absent.
pub fn compare_versions(a: &str, b: &str) -> Option<Ordering> {
    let a = parse_strict(a)?;
    let b = parse_strict(b)?;
    // Not `cmp`: the semver crate's `Ord` also orders build metadata, which
    // SemVer says to ignore.
    Some(a.cmp_precedence(&b))
}

fn parse_strict(input: &str) -> Option<semver::Version> {
    let trimmed = input.trim();
    let bare = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    semver::Version::parse(bare).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_get_a_v_prefix_once() {
        assert_eq!(normalize_version_tag(" 1.2.3 "), "v1.2.3");
        assert_eq!(normalize_version_tag("v1.2.3"), "v1.2.3");
        assert_eq!(normalize_version_tag("  "), "");
    }

    /// The cases `compareVersions` in `tests/update.test.ts` pins.
    #[test]
    fn compares_like_the_ts_updater() {
        use Ordering::*;
        assert_eq!(compare_versions("v0.2.4", "0.2.3"), Some(Greater));
        assert_eq!(compare_versions("0.2.3", "v0.2.4"), Some(Less));
        assert_eq!(compare_versions("v1.0.0", "1.0.0"), Some(Equal));
        assert_eq!(compare_versions("v1.0.0", "latest"), None);
        assert_eq!(compare_versions("v1.0.0", "v1.0.0-beta.1"), Some(Greater));
        assert_eq!(
            compare_versions("v1.0.0-beta.2", "v1.0.0-beta.11"),
            Some(Less)
        );
        assert_eq!(compare_versions("1.0.0-A", "1.0.0-a"), Some(Less));
        assert_eq!(compare_versions("1.0.0-a", "1.0.0-A"), Some(Greater));
        assert_eq!(compare_versions("2.0.0-rc.1", "1.1.1"), Some(Greater));
        assert_eq!(
            compare_versions("1.0.0+build.1", "1.0.0+build.2"),
            Some(Equal)
        );
    }

    #[test]
    fn rejects_what_strict_semver_rejects() {
        for bad in [
            "1.2",
            "1.2.3.4",
            "01.0.0",
            "1.0.0-01",
            "1.0.0-alpha..1",
            "1.0.0+",
            "1.0.0-",
            "1.0.0-alpha_1",
            "vv1.0.0",
            "",
        ] {
            assert_eq!(compare_versions(bad, "1.0.0"), None, "{bad}");
            assert_eq!(compare_versions("1.0.0", bad), None, "{bad}");
        }
    }

    #[test]
    fn channels_accept_the_ts_spellings() {
        assert_eq!(Channel::parse("Stable"), Some(Channel::Stable));
        assert_eq!(Channel::parse("prerelease"), Some(Channel::Prerelease));
        assert_eq!(Channel::parse(" PRE-RELEASE "), Some(Channel::Prerelease));
        assert_eq!(Channel::parse("beta"), None);
    }
}
