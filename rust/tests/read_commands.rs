//! The built binary against a fake Jenkins, only for what a real controller
//! cannot produce: an artifact whose `relativePath` escapes `--dest`. The
//! normal download path is proven by the real-Jenkins suites.

use assert_cmd::Command;
use tempfile::TempDir;
use wiremock::matchers::{method, path, path_regex, query_param};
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
    // Winsock cannot load its provider without SystemRoot, so on Windows a
    // cleared environment turns every connect into a network error.
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command
}

/// A response recorded from the disposable controller by
/// `tests/integration/jenkins-recordings.test.ts`.
fn recorded(name: &str) -> serde_json::Value {
    let file = format!(
        "{}/tests/fixtures/jenkins-recorded/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
}

#[tokio::test]
async fn an_artifact_path_outside_dest_is_refused_before_it_is_downloaded() {
    let recording = recorded("build-artifacts");
    let request_path = recording["source"]["request"]["path"].as_str().unwrap();
    let (listing_path, query) = request_path.split_once("?tree=").unwrap();
    let build_path = listing_path.strip_suffix("api/json").unwrap();
    // Jenkins never lists a path outside the workspace, so the recorded
    // listing gets the smallest change that makes one: `../` before the
    // first artifact's path.
    let mut listing: serde_json::Value =
        serde_json::from_str(recording["response"]["body"].as_str().unwrap()).unwrap();
    let first = &mut listing["artifacts"][0]["relativePath"];
    *first = format!("../{}", first.as_str().unwrap()).into();
    let escaping = first.as_str().unwrap().to_string();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(listing_path))
        .and(query_param("tree", query))
        .respond_with(
            ResponseTemplate::new(recording["response"]["status"].as_u64().unwrap() as u16)
                .set_body_string(listing.to_string())
                .insert_header(
                    "content-type",
                    recording["response"]["headers"]["content-type"]
                        .as_str()
                        .unwrap(),
                ),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("/artifact/"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let home = TempDir::new().unwrap();
    let dest = home.path().join("out");
    let output = cli(&home, &server)
        .args([
            "artifacts",
            "--non-interactive",
            "--download",
            "--build-url",
        ])
        .arg(format!("{}{build_path}", server.uri()))
        .arg("--dest")
        .arg(&dest)
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_ne!(output.status.code(), Some(0));
    assert!(
        stderr.contains(&format!("ERROR: Unsafe artifact path: {escaping}.")),
        "{stderr}"
    );
}
