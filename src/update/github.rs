//! The GitHub calls behind `update` and the version policy.
//!
//! Every call addresses the repo by its numeric ID, not its name. 1.x used
//! `repos/<owner>/<name>`: if that name were ever claimed by someone else
//! (a re-created repo, or a renamed or deleted account), every install would
//! download their binary. The ID survives renames and cannot be claimed.

use std::time::Duration;

use chrono::Utc;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::version::Channel;
use crate::error::{CliError, ErrorCode, IntoHints};
use crate::jenkins::models::lenient;
use crate::logger::{Logger, iso};

/// `gh api repos/jatinbansal1998/jenkins-cli -q .id` (unchanged by repo rename).
pub const GITHUB_REPO_ID: u64 = 1146710815;
pub const GITHUB_API_BASE: &str = "https://api.github.com";
/// For people only (user agent, help): never used to find releases.
pub const GITHUB_REPO_URL: &str = "https://github.com/jatinbansal1998/jenkins-cli";
const MAX_RELEASES_TO_SCAN: u32 = 20;

pub(super) fn update_failed(message: impl Into<String>, hints: impl IntoHints) -> CliError {
    CliError::new(ErrorCode::UpdateFailed, message, hints)
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReleaseAsset {
    pub id: u64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Release {
    pub tag_name: String,
    pub assets: Vec<ReleaseAsset>,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub draft: bool,
}

impl Release {
    pub fn asset(&self, name: &str) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|asset| asset.name == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionPolicyFile {
    #[serde(default, deserialize_with = "lenient")]
    pub min_version: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub message: Option<String>,
}

pub struct GitHub<'a> {
    http: reqwest::Client,
    api_base: String,
    timeout: Option<Duration>,
    logger: &'a Logger,
}

impl<'a> GitHub<'a> {
    pub fn new(
        api_base: &str,
        version: &str,
        timeout: Option<Duration>,
        logger: &'a Logger,
    ) -> Result<GitHub<'a>, CliError> {
        let http = reqwest::Client::builder()
            .user_agent(user_agent(version))
            .build()
            .map_err(|e| update_failed(format!("Unable to start the HTTP client: {e}"), ()))?;
        Ok(GitHub {
            http,
            api_base: api_base.trim_end_matches('/').to_string(),
            timeout,
            logger,
        })
    }

    fn repo_url(&self, endpoint: &str) -> String {
        format!("{}/repositories/{GITHUB_REPO_ID}/{endpoint}", self.api_base)
    }

    pub fn version_policy_url(&self) -> String {
        self.repo_url("contents/version-policy.json?ref=main")
    }

    pub async fn latest_release(&self, channel: Channel) -> Result<Release, CliError> {
        if channel == Channel::Stable {
            return self.fetch_release("releases/latest").await;
        }
        let releases: Vec<Release> = self
            .get_json(
                &format!("releases?per_page={MAX_RELEASES_TO_SCAN}"),
                "Unexpected releases payload from GitHub.",
            )
            .await?;
        releases
            .into_iter()
            .find(|r| !r.tag_name.is_empty() && !r.draft)
            .ok_or_else(|| {
                update_failed(
                    "No eligible GitHub releases were found.",
                    "Create a release or prerelease in GitHub before updating.",
                )
            })
    }

    pub async fn release_by_tag(&self, tag: &str) -> Result<Release, CliError> {
        self.fetch_release(&format!("releases/tags/{tag}")).await
    }

    async fn fetch_release(&self, endpoint: &str) -> Result<Release, CliError> {
        let msg = "Unexpected release payload from GitHub.";
        let release: Release = self.get_json(endpoint, msg).await?;
        if release.tag_name.is_empty() {
            return Err(update_failed(msg, ()));
        }
        Ok(release)
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        shape_msg: &str,
    ) -> Result<T, CliError> {
        let url = self.repo_url(endpoint);
        let failed = |detail: String| {
            update_failed(
                format!("Failed to fetch release info ({detail})."),
                [
                    "Check your network connection.",
                    "GitHub API rate limits can also cause failures.",
                ],
            )
        };
        let response = self
            .send(&url, "application/vnd.github+json", true)
            .await
            .map_err(|e| failed(e.to_string()))?;
        if !response.status().is_success() {
            return Err(failed(format!("HTTP {}", response.status().as_u16())));
        }
        let body = response.bytes().await.map_err(|e| failed(e.to_string()))?;
        serde_json::from_slice(&body).map_err(|_| update_failed(shape_msg, ()))
    }

    /// Downloads a release asset by ID (no metadata timeout for large binaries).
    pub async fn download_asset(
        &self,
        asset: &ReleaseAsset,
    ) -> Result<reqwest::Response, CliError> {
        let url = self.repo_url(&format!("releases/assets/{}", asset.id));
        let failed = |detail: String| {
            update_failed(
                format!("Failed to download {} ({detail}).", asset.name),
                "Check the release assets or try again later.",
            )
        };
        let response = self
            .send(&url, "application/octet-stream", false)
            .await
            .map_err(|e| failed(e.to_string()))?;
        if !response.status().is_success() {
            return Err(failed(format!("HTTP {}", response.status().as_u16())));
        }
        Ok(response)
    }

    pub async fn version_policy(&self) -> Option<VersionPolicyFile> {
        let response = self
            .send(
                &self.version_policy_url(),
                "application/vnd.github.raw+json",
                true,
            )
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        serde_json::from_slice(&response.bytes().await.ok()?).ok()
    }

    async fn send(
        &self,
        url: &str,
        accept: &str,
        apply_timeout: bool,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let mut req = self.http.get(url).header(reqwest::header::ACCEPT, accept);
        if apply_timeout && let Some(timeout) = self.timeout {
            req = req.timeout(timeout);
        }
        let now = Utc::now();
        self.logger
            .log_api(&[format!("[{}] REQUEST GET {url}", iso(now))], now);
        let response = req.send().await?;
        let now = Utc::now();
        self.logger.log_api(
            &[format!(
                "[{}] RESPONSE GET {url} -> {}",
                iso(now),
                response.status().as_u16()
            )],
            now,
        );
        Ok(response)
    }
}

pub fn user_agent(version: &str) -> String {
    let version = match version.trim() {
        "" => "unknown",
        trimmed => trimmed,
    };
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("jenkins-cli/{version} (+{GITHUB_REPO_URL}; platform={platform}; arch={arch})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_agent_names_version_and_repo() {
        let agent = user_agent(" 2.0.0 ");
        assert!(
            agent.starts_with(
                "jenkins-cli/2.0.0 (+https://github.com/jatinbansal1998/jenkins-cli; platform="
            ),
            "{agent}"
        );
        assert!(agent.contains("; arch="), "{agent}");
        assert!(user_agent("").starts_with("jenkins-cli/unknown "));
    }
}
