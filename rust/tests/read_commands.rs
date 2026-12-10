//! The built binary against a fake Jenkins, only for what a real controller
//! cannot produce: an artifact whose `relativePath` escapes `--dest`. The
//! listing is hand-built because Jenkins never returns such a path; the
//! normal download path is proven by the real-Jenkins suites.

use assert_cmd::Command;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The binary with only synthetic credentials in a clean environment.
fn cli(home: &TempDir, server: &MockServer) -> Command {
    let mut command = Command::cargo_bin("jenkins-cli").unwrap();
    command
        .env_clear()
        .env("HOME", home.path())
        .env("NO_COLOR", "1")
        .env("TS_KEYRING_BACKEND", "null")
        .env("JENKINS_CLI_CONFIG_DIR", home.path().join("config"))
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .env("JENKINS_URL", server.uri())
        .env("JENKINS_USER", "ci")
        .env("JENKINS_API_TOKEN", "synthetic-token");
    command
}

#[tokio::test]
async fn an_artifact_path_outside_dest_is_refused_before_any_download() {
    let server = MockServer::start().await;
    let home = TempDir::new().unwrap();
    let dest = home.path().join("out");
    let build_url = format!("{}/job/api/5/", server.uri());
    Mock::given(method("GET"))
        .and(path("/job/api/5/api/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "number": 5,
            "artifacts": [{"fileName": "evil", "relativePath": "../evil"}],
        })))
        .mount(&server)
        .await;
    // Any download request would be a bug; this answers it so the test fails
    // on the file check rather than on a transport error.
    Mock::given(method("GET"))
        .and(path("/job/api/5/artifact/../evil"))
        .respond_with(ResponseTemplate::new(200).set_body_string("pwned"))
        .expect(0)
        .mount(&server)
        .await;

    let output = cli(&home, &server)
        .args([
            "artifacts",
            "--non-interactive",
            "--download",
            "--build-url",
        ])
        .arg(&build_url)
        .arg("--dest")
        .arg(&dest)
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_ne!(output.status.code(), Some(0));
    assert!(
        stderr.contains("ERROR: Unsafe artifact path: ../evil."),
        "{stderr}"
    );
    assert!(!home.path().join("evil").exists());
}
