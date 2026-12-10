//! The updater against a mock GitHub (wiremock: a real HTTP server in this
//! process). Every test ends by checking that only repo-ID URLs were used.

use std::fs;
use std::path::{Path, PathBuf};

use jenkins_cli::error::ErrorCode;
use jenkins_cli::logger::Logger;
use jenkins_cli::update::command::{UpdateOptions, run_update_check_json};
use jenkins_cli::update::github::{GITHUB_REPO_ID, GitHub, Release, ReleaseAsset, user_agent};
use jenkins_cli::update::install::{current_asset_name, download_and_install};
use jenkins_cli::update::state::read_update_state;
use jenkins_cli::update::version::Channel;
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const VERSION: &str = "2.0.0";
const OLD_BINARY: &[u8] = b"old binary, must survive a failed update";
const NEW_BINARY: &[u8] = b"new binary from the release";
const BINARY_ASSET_ID: u64 = 11;
const CHECKSUMS_ASSET_ID: u64 = 12;

fn repo_path(endpoint: &str) -> String {
    format!("/repositories/{GITHUB_REPO_ID}/{endpoint}")
}

/// Fails the test if any request left the repo-ID namespace, e.g. a
/// name-based `/repos/<owner>/<name>/...` URL.
async fn assert_only_repo_id_paths(api: &MockServer) {
    let requests = api.received_requests().await.unwrap();
    assert!(!requests.is_empty(), "the test made no API calls");
    for request in requests {
        let path = request.url.path();
        assert!(
            path.starts_with(&format!("/repositories/{GITHUB_REPO_ID}/"))
                && !path.contains("/repos/"),
            "unexpected API path {path}"
        );
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn release_json(tag: &str, prerelease: bool, draft: bool) -> serde_json::Value {
    json!({
        "tag_name": tag,
        "prerelease": prerelease,
        "draft": draft,
        // The name-based URLs GitHub also returns; the updater must ignore them.
        "assets": [{
            "id": BINARY_ASSET_ID,
            "name": current_asset_name().unwrap(),
            "url": "https://api.github.com/repos/jatinbansal1998/jenkins-cli-ts/releases/assets/11",
            "browser_download_url": "https://github.com/jatinbansal1998/jenkins-cli-ts/releases/download/x/y",
        }],
    })
}

#[tokio::test]
async fn stable_channel_reads_the_latest_release_by_repo_id() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(repo_path("releases/latest")))
        .and(header("accept", "application/vnd.github+json"))
        .and(header("user-agent", user_agent(VERSION).as_str()))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(release_json("v1.1.1", false, false)),
        )
        .expect(1)
        .mount(&api)
        .await;
    let logs = TempDir::new().unwrap();
    let logger = Logger::new(logs.path().to_path_buf(), VERSION);
    let github = GitHub::new(&api.uri(), VERSION, None, &logger).unwrap();

    let release = github.latest_release(Channel::Stable).await.unwrap();
    assert_eq!(release.tag_name, "v1.1.1");
    assert_eq!(release.assets[0].id, BINARY_ASSET_ID);
    assert_only_repo_id_paths(&api).await;
}

#[tokio::test]
async fn prerelease_channel_takes_the_newest_non_draft() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(repo_path("releases")))
        .and(query_param("per_page", "20"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            release_json("v2.0.0-rc.2", true, true),
            release_json("v2.0.0-rc.1", true, false),
            release_json("v1.1.1", false, false),
        ])))
        .expect(1)
        .mount(&api)
        .await;
    let logs = TempDir::new().unwrap();
    let logger = Logger::new(logs.path().to_path_buf(), VERSION);
    let github = GitHub::new(&api.uri(), VERSION, None, &logger).unwrap();

    let release = github.latest_release(Channel::Prerelease).await.unwrap();
    assert_eq!(release.tag_name, "v2.0.0-rc.1");
    assert_only_repo_id_paths(&api).await;
}

#[tokio::test]
async fn a_tag_and_the_version_policy_are_read_by_repo_id() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(repo_path("releases/tags/v1.0.0")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(release_json("v1.0.0", false, false)),
        )
        .expect(1)
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path(repo_path("contents/version-policy.json")))
        .and(query_param("ref", "main"))
        .and(header("accept", "application/vnd.github.raw+json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"minVersion":"1.1.0","message":"Please update."}"#),
        )
        .expect(1)
        .mount(&api)
        .await;
    let logs = TempDir::new().unwrap();
    let logger = Logger::new(logs.path().to_path_buf(), VERSION);
    let github = GitHub::new(&api.uri(), VERSION, None, &logger).unwrap();

    assert_eq!(
        github.release_by_tag("v1.0.0").await.unwrap().tag_name,
        "v1.0.0"
    );
    let policy = github.version_policy().await.unwrap();
    assert_eq!(policy.min_version.as_deref(), Some("1.1.0"));
    assert_eq!(policy.message.as_deref(), Some("Please update."));
    assert_only_repo_id_paths(&api).await;
}

#[tokio::test]
async fn http_errors_fail_with_update_failed() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&api)
        .await;
    let logs = TempDir::new().unwrap();
    let logger = Logger::new(logs.path().to_path_buf(), VERSION);
    let github = GitHub::new(&api.uri(), VERSION, None, &logger).unwrap();

    let error = github.latest_release(Channel::Stable).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::UpdateFailed);
    assert_eq!(error.message, "Failed to fetch release info (HTTP 403).");
    assert_eq!(github.version_policy().await, None);
    assert_only_repo_id_paths(&api).await;
}

#[tokio::test]
async fn check_json_reports_and_saves_the_channel() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(repo_path("releases")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([release_json(
                "v2.1.0-rc.1",
                true,
                false
            )])),
        )
        .mount(&api)
        .await;
    let config = TempDir::new().unwrap();
    let logger = Logger::new(config.path().to_path_buf(), VERSION);
    let github = GitHub::new(&api.uri(), VERSION, None, &logger).unwrap();
    let options = UpdateOptions {
        tag: None,
        check: true,
        channel: Some("pre-release".to_string()),
    };

    let check = run_update_check_json(&github, config.path(), VERSION, &options)
        .await
        .unwrap();
    assert_eq!(check.latest_version, "v2.1.0-rc.1");
    assert!(check.update_available);
    assert_eq!(check.channel, Channel::Prerelease);
    let state = read_update_state(config.path());
    assert_eq!(state.update_channel, Some(Channel::Prerelease));
    assert_eq!(
        state.last_checked_at.as_deref(),
        Some(check.checked_at.as_str())
    );
    assert_only_repo_id_paths(&api).await;
}

/// A mock API plus a separate "file storage" server: the asset endpoint
/// redirects there, as GitHub does, so the redirect is followed for real.
struct Fixture {
    api: MockServer,
    _storage: MockServer,
    dir: TempDir,
    target: PathBuf,
    release: Release,
}

async fn install_fixture(checksums: String) -> Fixture {
    let api = MockServer::start().await;
    let storage = MockServer::start().await;
    for (id, file) in [
        (BINARY_ASSET_ID, "binary"),
        (CHECKSUMS_ASSET_ID, "checksums"),
    ] {
        Mock::given(method("GET"))
            .and(path(repo_path(&format!("releases/assets/{id}"))))
            .and(header("accept", "application/octet-stream"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/storage/{file}", storage.uri())),
            )
            .mount(&api)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/storage/binary"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(NEW_BINARY))
        .mount(&storage)
        .await;
    Mock::given(method("GET"))
        .and(path("/storage/checksums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(checksums))
        .mount(&storage)
        .await;

    let dir = TempDir::new().unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let target = bin.join("jenkins-cli");
    fs::write(&target, OLD_BINARY).unwrap();
    let release = Release {
        tag_name: "v2.1.0".to_string(),
        assets: vec![
            ReleaseAsset {
                id: BINARY_ASSET_ID,
                name: current_asset_name().unwrap().to_string(),
            },
            ReleaseAsset {
                id: CHECKSUMS_ASSET_ID,
                name: "checksums.txt".to_string(),
            },
        ],
        prerelease: false,
        draft: false,
    };
    Fixture {
        api,
        _storage: storage,
        dir,
        target,
        release,
    }
}

impl Fixture {
    async fn install(&self) -> Result<(), jenkins_cli::error::CliError> {
        let logger = Logger::new(self.dir.path().join("logs"), VERSION);
        let github = GitHub::new(&self.api.uri(), VERSION, None, &logger).unwrap();
        download_and_install(
            &github,
            &self.release,
            current_asset_name().unwrap(),
            &self.target,
        )
        .await
    }

    /// The old binary is byte-identical and no staging dir is left behind.
    fn assert_untouched(&self) {
        assert_eq!(fs::read(&self.target).unwrap(), OLD_BINARY);
        assert_eq!(
            leftovers(self.target.parent().unwrap()),
            Vec::<String>::new()
        );
    }
}

fn leftovers(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name != "jenkins-cli")
        .collect()
}

fn checksum_lines(hash: &str) -> String {
    format!(
        "{}  jenkins-cli-other-target\n{hash}  {}\n",
        "0".repeat(64),
        current_asset_name().unwrap()
    )
}

#[cfg(unix)]
#[tokio::test]
async fn a_verified_download_replaces_the_binary() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = install_fixture(checksum_lines(&sha256_hex(NEW_BINARY))).await;

    fixture.install().await.unwrap();
    assert_eq!(fs::read(&fixture.target).unwrap(), NEW_BINARY);
    let mode = fs::metadata(&fixture.target).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    assert_eq!(
        leftovers(fixture.target.parent().unwrap()),
        Vec::<String>::new()
    );
    assert_only_repo_id_paths(&fixture.api).await;
}

#[tokio::test]
async fn a_checksum_mismatch_leaves_the_binary_untouched() {
    let fixture = install_fixture(checksum_lines(&sha256_hex(b"something else"))).await;

    let error = fixture.install().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::UpdateFailed);
    assert!(
        error.message.starts_with("Checksum mismatch"),
        "{}",
        error.message
    );
    fixture.assert_untouched();
    assert_only_repo_id_paths(&fixture.api).await;
}

#[tokio::test]
async fn a_missing_checksum_line_leaves_the_binary_untouched() {
    let fixture = install_fixture(format!("{}  jenkins-cli-other-target\n", "0".repeat(64))).await;

    let error = fixture.install().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::UpdateFailed);
    assert!(
        error.message.contains("has no checksum"),
        "{}",
        error.message
    );
    fixture.assert_untouched();
    assert_only_repo_id_paths(&fixture.api).await;
}

#[tokio::test]
async fn a_duplicate_checksum_line_leaves_the_binary_untouched() {
    let good = checksum_lines(&sha256_hex(NEW_BINARY));
    let fixture = install_fixture(format!("{good}{good}")).await;

    let error = fixture.install().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::UpdateFailed);
    assert!(
        error.message.contains("more than once"),
        "{}",
        error.message
    );
    fixture.assert_untouched();
    assert_only_repo_id_paths(&fixture.api).await;
}
