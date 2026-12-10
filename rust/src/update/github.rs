//! The GitHub calls behind `update` and the version policy, ported from
//! `src/github/api-wrapper.ts`.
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
use crate::error::{CliError, ErrorCode};
use crate::logger::{Logger, iso};

/// `gh api repos/jatinbansal1998/jenkins-cli -q .id` (unchanged by the rename
/// from jenkins-cli-ts), read on 2026-12-10.
pub const GITHUB_REPO_ID: u64 = 1146710815;
pub const GITHUB_API_BASE: &str = "https://api.github.com";
/// For people only (user agent, help): never used to find releases.
pub const GITHUB_REPO_URL: &str = "https://github.com/jatinbansal1998/jenkins-cli";
const MAX_RELEASES_TO_SCAN: u32 = 20;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReleaseAsset {
    /// Downloads go through the ID: `browser_download_url` and `url` both
    /// embed the repo name.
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

/// `version-policy.json` at the repo root. Each field counts only when it is
/// a string, as in TS: a non-string `minVersion` means "no policy", and a
/// non-string `message` drops only the message.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionPolicyFile {
    #[serde(default, deserialize_with = "string_or_none")]
    pub min_version: Option<String>,
    #[serde(default, deserialize_with = "string_or_none")]
    pub message: Option<String>,
}

fn string_or_none<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_str().map(str::to_string))
}

pub struct GitHub<'a> {
    http: reqwest::Client,
    api_base: String,
    /// Bounds each metadata call. `None` leaves only the caller's deadline;
    /// the background checks pass 800 ms so a slow network never delays a
    /// command noticeably.
    timeout: Option<Duration>,
    logger: &'a Logger,
}

impl<'a> GitHub<'a> {
    /// `api_base` is [`GITHUB_API_BASE`] in the CLI; tests pass a local mock
    /// server. The repo path is always added here, so tests see the real one.
    pub fn new(
        api_base: &str,
        version: &str,
        timeout: Option<Duration>,
        logger: &'a Logger,
    ) -> Result<GitHub<'a>, CliError> {
        let http = reqwest::Client::builder()
            .user_agent(user_agent(version))
            .build()
            .map_err(|error| {
                CliError::new(
                    ErrorCode::UpdateFailed,
                    format!("Unable to start the HTTP client: {error}"),
                    vec![],
                )
            })?;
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

    /// The URL the policy is read from, recorded in `update-state.json`.
    pub fn version_policy_url(&self) -> String {
        self.repo_url("contents/version-policy.json?ref=main")
    }

    /// The newest release on `channel`. Stable asks GitHub for its "latest"
    /// release; prerelease takes the newest non-draft of the last 20.
    pub async fn latest_release(&self, channel: Channel) -> Result<Release, CliError> {
        if channel == Channel::Stable {
            return self.fetch_release("releases/latest").await;
        }
        let releases: Vec<Release> = self
            .get_json(&format!("releases?per_page={MAX_RELEASES_TO_SCAN}"))
            .await
            .map_err(|error| match error {
                MetadataError::Cli(error) => error,
                MetadataError::Shape => CliError::new(
                    ErrorCode::UpdateFailed,
                    "Unexpected releases payload from GitHub.",
                    vec![],
                ),
            })?;
        releases
            .into_iter()
            .filter(|release| !release.tag_name.is_empty())
            .find(|release| !release.draft)
            .ok_or_else(|| {
                CliError::new(
                    ErrorCode::UpdateFailed,
                    "No eligible GitHub releases were found.",
                    vec!["Create a release or prerelease in GitHub before updating.".to_string()],
                )
            })
    }

    pub async fn release_by_tag(&self, tag: &str) -> Result<Release, CliError> {
        self.fetch_release(&format!("releases/tags/{tag}")).await
    }

    async fn fetch_release(&self, endpoint: &str) -> Result<Release, CliError> {
        let unexpected = || {
            CliError::new(
                ErrorCode::UpdateFailed,
                "Unexpected release payload from GitHub.",
                vec![],
            )
        };
        let release: Release = self.get_json(endpoint).await.map_err(|error| match error {
            MetadataError::Cli(error) => error,
            MetadataError::Shape => unexpected(),
        })?;
        if release.tag_name.is_empty() {
            return Err(unexpected());
        }
        Ok(release)
    }

    async fn get_json<T: DeserializeOwned>(&self, endpoint: &str) -> Result<T, MetadataError> {
        let url = self.repo_url(endpoint);
        let request = self
            .http
            .get(&url)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json");
        let fetch_failed = |detail: String| {
            MetadataError::Cli(CliError::new(
                ErrorCode::UpdateFailed,
                format!("Failed to fetch release info ({detail})."),
                vec![
                    "Check your network connection.".to_string(),
                    "GitHub API rate limits can also cause failures.".to_string(),
                ],
            ))
        };
        let response = self
            .send(request, &url)
            .await
            .map_err(|error| fetch_failed(error.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(fetch_failed(format!("HTTP {}", status.as_u16())));
        }
        let body = response
            .bytes()
            .await
            .map_err(|error| fetch_failed(error.to_string()))?;
        serde_json::from_slice(&body).map_err(|_| MetadataError::Shape)
    }

    /// Starts downloading a release asset by ID. GitHub answers with a
    /// redirect to its file storage, which reqwest follows. The caller reads
    /// the body; no timeout applies beyond the caller's own deadline.
    pub async fn download_asset(
        &self,
        asset: &ReleaseAsset,
    ) -> Result<reqwest::Response, CliError> {
        let url = self.repo_url(&format!("releases/assets/{}", asset.id));
        let request = self
            .http
            .get(&url)
            .header(reqwest::header::ACCEPT, "application/octet-stream");
        let failed = |detail: String| {
            CliError::new(
                ErrorCode::UpdateFailed,
                format!("Failed to download {} ({detail}).", asset.name),
                vec!["Check the release assets or try again later.".to_string()],
            )
        };
        // `send` would apply the metadata timeout, which a 100 MB binary
        // cannot meet, so this request goes out directly.
        self.log_request(&url);
        let response = request
            .send()
            .await
            .map_err(|error| failed(error.to_string()))?;
        self.log_response(&url, response.status().as_u16());
        if !response.status().is_success() {
            return Err(failed(format!("HTTP {}", response.status().as_u16())));
        }
        Ok(response)
    }

    /// The policy file from `main`, or `None` on any failure: the policy is
    /// best effort and must never break a command.
    pub async fn version_policy(&self) -> Option<VersionPolicyFile> {
        let url = self.version_policy_url();
        let request = self
            .http
            .get(&url)
            .header(reqwest::header::ACCEPT, "application/vnd.github.raw+json");
        let response = self.send(request, &url).await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let body = response.bytes().await.ok()?;
        serde_json::from_slice(&body).ok()
    }

    async fn send(
        &self,
        mut request: reqwest::RequestBuilder,
        url: &str,
    ) -> Result<reqwest::Response, reqwest::Error> {
        if let Some(timeout) = self.timeout {
            request = request.timeout(timeout);
        }
        self.log_request(url);
        let response = request.send().await?;
        self.log_response(url, response.status().as_u16());
        Ok(response)
    }

    fn log_request(&self, url: &str) {
        let now = Utc::now();
        self.logger
            .log_api(&[format!("[{}] REQUEST GET {url}", iso(now))], now);
    }

    fn log_response(&self, url: &str, status: u16) {
        let now = Utc::now();
        self.logger.log_api(
            &[format!("[{}] RESPONSE GET {url} -> {status}", iso(now))],
            now,
        );
    }
}

/// A metadata call failed outright, or answered with JSON of the wrong shape
/// (each caller words that one differently).
enum MetadataError {
    Cli(CliError),
    Shape,
}

/// `jenkins-cli/<ver> (+<repo>; platform=<os>; arch=<arch>)`, as TS sends it.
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
