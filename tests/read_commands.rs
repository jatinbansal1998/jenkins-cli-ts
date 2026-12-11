//! The built binary against a fake Jenkins, only for what a real controller
//! cannot produce: an artifact whose `relativePath` escapes `--dest`, an
//! error page where a queue item should be, a history request whose range
//! Jenkins ignored, a build that leaves the queue between two reads, and a
//! trigger answered without a queue `Location`. The normal paths are proven
//! by the real-Jenkins suites.

use std::time::Duration;

use assert_cmd::Command;
use tempfile::TempDir;
use wiremock::matchers::{method, path, path_regex, query_param, query_param_contains};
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

/// Answers every GET of `path` with `body` and the recorded content type.
async fn serve(
    server: &MockServer,
    path_only: &str,
    status: u16,
    recording: &serde_json::Value,
    body: String,
) {
    Mock::given(method("GET"))
        .and(path(path_only))
        .respond_with(
            ResponseTemplate::new(status)
                .set_body_string(body)
                .insert_header(
                    "content-type",
                    recording["response"]["headers"]["content-type"]
                        .as_str()
                        .unwrap(),
                ),
        )
        .mount(server)
        .await;
}

/// TS #205: only a 404 means a queue item is gone. Any other failure is an
/// error, or `wait` and `logs` would fall back to a build that is not the
/// queued one and `cancel` would report the item as already gone.
#[tokio::test]
async fn a_queue_item_answered_with_an_error_page_is_an_error_not_gone() {
    // Jenkins' own page for a queue item it does not know, served with the
    // smallest change that makes the failure: its status, 500 for a broken
    // controller and 200 for a proxy that answers with an HTML page.
    let recording = recorded("queue-item-missing");
    let request_path = recording["source"]["request"]["path"].as_str().unwrap();
    let (item_path, _) = request_path.split_once("api/json").unwrap();
    let page = recording["response"]["body"].as_str().unwrap();
    let mut failures = Vec::new();
    for status in [500, 200] {
        let server = MockServer::start().await;
        serve(
            &server,
            &format!("{item_path}api/json"),
            status,
            &recording,
            page.to_string(),
        )
        .await;
        let queue_url = format!("{}{item_path}", server.uri());
        let home = TempDir::new().unwrap();
        for command in [
            vec!["wait", "--timeout", "10s"],
            vec!["logs"],
            vec!["cancel"],
        ] {
            let output = cli(&home, &server)
                .args(&command)
                .args(["--non-interactive", "--queue-url", &queue_url])
                // Bounds the run should the item read as gone: `logs` then
                // polls for the build forever.
                .timeout(Duration::from_secs(30))
                .output()
                .unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            if output.status.code() != Some(6)
                || !stderr.contains("while trying to fetch queue item")
            {
                failures.push(format!(
                    "HTTP {status}, {}: exit {:?}, {stderr}",
                    command[0],
                    output.status.code()
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The recorded builds of a job with four, newest first: what a controller
/// or proxy that ignores the `{start,end}` range of a history request
/// answers with, whatever range the request asks for.
fn recorded_history() -> (serde_json::Value, Vec<serde_json::Value>) {
    let recording = recorded("history-whole");
    let body: serde_json::Value =
        serde_json::from_str(recording["response"]["body"].as_str().unwrap()).unwrap();
    let builds = body["builds"].as_array().unwrap().clone();
    assert_eq!(builds.len(), 4, "the cases assume four builds");
    (recording, builds)
}

fn build_numbers(builds: &[serde_json::Value]) -> Vec<i64> {
    builds
        .iter()
        .map(|build| build["number"].as_i64().unwrap())
        .collect()
}

/// Runs `history` against a server that answers with `builds` in place of
/// the recorded ones; returns its header line and the table's build numbers.
async fn history_page(
    recording: &serde_json::Value,
    builds: Vec<serde_json::Value>,
    offset: u64,
    limit: u64,
) -> (String, Vec<i64>) {
    let request_path = recording["source"]["request"]["path"].as_str().unwrap();
    let (api_path, _) = request_path.split_once('?').unwrap();
    let mut body: serde_json::Value =
        serde_json::from_str(recording["response"]["body"].as_str().unwrap()).unwrap();
    body["builds"] = builds.into();
    let server = MockServer::start().await;
    serve(&server, api_path, 200, recording, body.to_string()).await;
    let job_url = format!(
        "{}{}",
        server.uri(),
        api_path.strip_suffix("api/json").unwrap()
    );
    let home = TempDir::new().unwrap();
    let output = cli(&home, &server)
        .args(["history", "--non-interactive", "--job-url", &job_url])
        .args([
            "--offset",
            &offset.to_string(),
            "--limit",
            &limit.to_string(),
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let header = stdout.lines().next().unwrap_or_default().to_string();
    let numbers = stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next()?.parse().ok())
        .collect();
    (header, numbers)
}

/// TS #146/#147: when Jenkins ignores the requested range, `history`
/// windows the whole list itself. With exactly one page plus the lookahead
/// build, only `lastBuild` shows the range was ignored.
#[tokio::test]
async fn history_pages_correctly_when_jenkins_ignores_the_requested_range() {
    let (recording, builds) = recorded_history();
    let numbers = build_numbers(&builds);
    for (offset, limit, more) in [(1, 1, " (more available)"), (1, 3, "")] {
        let (header, shown) = history_page(&recording, builds.clone(), offset, limit).await;
        assert_eq!(
            shown,
            numbers[offset as usize..(offset + limit) as usize],
            "offset {offset} limit {limit}"
        );
        assert!(
            header.starts_with(&format!(
                "OK: Showing builds {}-{} for ",
                offset + 1,
                offset + limit
            )) && header.ends_with(&format!("{more}.")),
            "offset {offset} limit {limit}: {header}"
        );
    }
}

/// TS #147: a malformed build entry is dropped only after the page is
/// windowed, so it neither hides the next page nor pulls the lookahead build
/// into this one.
#[tokio::test]
async fn a_malformed_build_neither_hides_the_next_page_nor_joins_this_one() {
    let (recording, mut builds) = recorded_history();
    let numbers = build_numbers(&builds);
    // The smallest change that makes an entry malformed: no build number.
    builds[1]["number"] = serde_json::Value::Null;
    // Four builds are a page of three plus the lookahead build, so at offset
    // 0 they read as a range Jenkins honoured.
    let (header, shown) = history_page(&recording, builds, 0, 3).await;
    assert_eq!(shown, [numbers[0], numbers[2]]);
    assert!(header.ends_with(" (more available)."), "{header}");
}

/// A recorded GET, mounted for its path and `tree` query with `body`.
async fn serve_recorded(
    server: &MockServer,
    recording: &serde_json::Value,
    request_path: &str,
    body: &serde_json::Value,
    times: Option<u64>,
) {
    let (path_only, tree) = request_path.split_once("?tree=").unwrap();
    let mock = Mock::given(method("GET"))
        .and(path(path_only))
        .and(query_param("tree", tree))
        .respond_with(
            ResponseTemplate::new(recording["response"]["status"].as_u64().unwrap() as u16)
                .insert_header(
                    "content-type",
                    recording["response"]["headers"]["content-type"]
                        .as_str()
                        .unwrap(),
                )
                .set_body_string(body.to_string()),
        );
    match times {
        // Mounted first and ranked first, so later reads fall through.
        Some(times) => mock.up_to_n_times(times).with_priority(1),
        None => mock,
    }
    .mount(server)
    .await;
}

/// `wait --job-url` reads the last build as a baseline, then the queue. A
/// build that leaves the queue between those reads is in neither, so the
/// last build is read again: waiting on the baseline would report the
/// previous build. A real controller cannot hold a build at that point, so
/// the recorded last build answers the first read as #1 and later ones as #2.
#[tokio::test]
async fn wait_for_a_job_takes_a_build_that_left_the_queue_after_the_baseline() {
    let server = MockServer::start().await;
    let body = |recording: &serde_json::Value| -> serde_json::Value {
        serde_json::from_str(recording["response"]["body"].as_str().unwrap()).unwrap()
    };
    let request = |recording: &serde_json::Value| {
        recording["source"]["request"]["path"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let last_build = recorded("wait-last-build");
    let last_path = request(&last_build);
    let job_path = last_path.split_once("api/json").unwrap().0.to_string();
    for (number, times) in [(1, Some(1)), (2, None)] {
        let mut answer = body(&last_build);
        answer["lastBuild"]["number"] = number.into();
        serve_recorded(&server, &last_build, &last_path, &answer, times).await;
    }

    let queue = recorded("queue-empty");
    serve_recorded(&server, &queue, &request(&queue), &body(&queue), None).await;

    let status = recorded("build-status");
    let status_path = request(&status);
    let (status_build, status_query) = status_path.split_once("api/json").unwrap();
    assert_eq!(status_build, format!("{job_path}1/"));
    for number in [1, 2] {
        let mut answer = body(&status);
        answer["number"] = number.into();
        let path = format!("{job_path}{number}/api/json{status_query}");
        serve_recorded(&server, &status, &path, &answer, None).await;
    }

    let home = TempDir::new().unwrap();
    let job_url = format!("{}{job_path}", server.uri());
    let output = cli(&home, &server)
        .args(["wait", "--non-interactive", "--json", "--timeout", "10s"])
        .args(["--job-url", &job_url])
        .timeout(Duration::from_secs(30))
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let result: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|_| {
        panic!(
            "stdout {stdout}, stderr {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(result["data"]["build"]["number"], 2, "{stdout}");
}

/// Jenkins names the queue item a trigger created and keeps it for minutes
/// after the build starts, so only a fake can leave the watch to find the
/// build by the job's builds: with no `Location`, or with `gone_queue_item`
/// named and already gone. Before the trigger someone else's build #5 is
/// running; the watch must ignore it and follow #6, the first build newer
/// than the baseline read before the POST.
async fn trigger_without_queue_location(server: &MockServer, gone_queue_item: bool) -> String {
    let last_build = recorded("wait-last-build");
    let last_path = last_build["source"]["request"]["path"]
        .as_str()
        .unwrap()
        .to_string();
    let job_path = last_path.split_once("api/json").unwrap().0.to_string();
    let recorded_body: serde_json::Value =
        serde_json::from_str(last_build["response"]["body"].as_str().unwrap()).unwrap();
    // The baseline read and the first poll see #5 running; later polls #6.
    for (number, building, times) in [(5, true, Some(2)), (6, false, None)] {
        let mut answer = recorded_body.clone();
        answer["lastBuild"]["number"] = number.into();
        answer["lastBuild"]["building"] = building.into();
        answer["lastBuild"]["result"] = if building {
            serde_json::Value::Null
        } else {
            "SUCCESS".into()
        };
        serve_recorded(server, &last_build, &last_path, &answer, times).await;
    }
    // No parameter definitions: the trigger posts to `build`.
    Mock::given(method("GET"))
        .and(path(format!("{job_path}api/json")))
        .and(query_param_contains("tree", "parameterDefinitions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "_class": "hudson.model.FreeStyleProject",
            "property": []
        })))
        .mount(server)
        .await;
    let mut created = ResponseTemplate::new(201);
    if gone_queue_item {
        let missing = recorded("queue-item-missing");
        let request_path = missing["source"]["request"]["path"].as_str().unwrap();
        let (item_path, _) = request_path.split_once("api/json").unwrap();
        let page = missing["response"]["body"].as_str().unwrap();
        serve(
            server,
            &format!("{item_path}api/json"),
            404,
            &missing,
            page.to_string(),
        )
        .await;
        created = created.insert_header("location", item_path);
    }
    Mock::given(method("POST"))
        .and(path(format!("{job_path}build")))
        .respond_with(created)
        .expect(1)
        .mount(server)
        .await;

    let status = recorded("build-status");
    let status_body: serde_json::Value =
        serde_json::from_str(status["response"]["body"].as_str().unwrap()).unwrap();
    for (number, building) in [(5, true), (6, false)] {
        let mut answer = status_body.clone();
        answer["number"] = number.into();
        answer["building"] = building.into();
        answer["result"] = if building {
            serde_json::Value::Null
        } else {
            "SUCCESS".into()
        };
        Mock::given(method("GET"))
            .and(path(format!("{job_path}{number}/api/json")))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(server)
            .await;
    }
    format!("{}{job_path}", server.uri())
}

#[tokio::test]
async fn a_build_watch_without_a_queue_location_ignores_a_build_running_before_the_trigger() {
    let server = MockServer::start().await;
    let job_url = trigger_without_queue_location(&server, false).await;
    let home = TempDir::new().unwrap();
    let output = cli(&home, &server)
        .env("JENKINS_USE_CRUMB", "false")
        .args([
            "build",
            "--non-interactive",
            "--watch",
            "--interval",
            "50ms",
        ])
        .args(["--job-url", &job_url])
        .timeout(Duration::from_secs(30))
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout {stdout}, stderr {stderr}");
    assert!(stdout.contains("#6 SUCCESS"), "{stdout}");
    assert!(!stdout.contains("#5"), "{stdout}");
}

#[tokio::test]
async fn a_json_build_watch_without_a_queue_location_ignores_a_build_running_before_the_trigger() {
    let server = MockServer::start().await;
    let job_url = trigger_without_queue_location(&server, false).await;
    let home = TempDir::new().unwrap();
    let output = cli(&home, &server)
        .env("JENKINS_USE_CRUMB", "false")
        .args(["build", "--json", "--watch", "--interval", "50ms"])
        .args(["--job-url", &job_url])
        .timeout(Duration::from_secs(30))
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let result: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|_| {
        panic!(
            "stdout {stdout}, stderr {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(result["data"]["buildNumber"], 6, "{stdout}");
    assert_eq!(result["data"]["result"], "SUCCESS", "{stdout}");
}

#[tokio::test]
async fn a_build_watch_whose_queue_item_is_gone_ignores_a_build_running_before_the_trigger() {
    let server = MockServer::start().await;
    let job_url = trigger_without_queue_location(&server, true).await;
    let home = TempDir::new().unwrap();
    let output = cli(&home, &server)
        .env("JENKINS_USE_CRUMB", "false")
        .args([
            "build",
            "--non-interactive",
            "--watch",
            "--interval",
            "50ms",
        ])
        .args(["--job-url", &job_url])
        .timeout(Duration::from_secs(30))
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout {stdout}, stderr {stderr}");
    assert!(stdout.contains("#6 SUCCESS"), "{stdout}");
    assert!(!stdout.contains("#5"), "{stdout}");
}
