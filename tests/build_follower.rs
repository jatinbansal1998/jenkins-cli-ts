//! The build follower (`src/watch/follow.rs`), which `build --watch`,
//! `wait` and `logs` share, fed recorded Jenkins responses in a scripted
//! order: what a real controller cannot produce on demand, such as a queue
//! item Jenkins already forgot, a build that leaves the queue between two
//! reads, a trigger answered without a queue `Location`, an outage and a
//! timeout. The watch keys need a terminal; the PTY scenarios in
//! `tests/integration/jenkins-interactive-writes.test.ts` cover them.

use std::sync::Arc;
use std::time::Duration;

use jenkins_cli::config::resolve::EnvConfig;
use jenkins_cli::error::ErrorCode;
use jenkins_cli::jenkins::client::JenkinsClient;
use jenkins_cli::jenkins::http::{Http, HttpOptions};
use jenkins_cli::logger::Logger;
use jenkins_cli::session::{OutputMode, Session};
use jenkins_cli::watch::follow::{BuildFollower, FollowEvent, FollowTarget};
use serde_json::Value;
use tempfile::TempDir;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Polls this often, so a follow takes milliseconds.
const INTERVAL_MS: Option<u64> = Some(10);

fn session(server: &MockServer, cache: &TempDir) -> Session {
    let http = Http::new(HttpOptions {
        base_url: server.uri(),
        user: "ci".to_string(),
        token: Box::new(|| Ok("secret-token".to_string())),
        timeout_ms: Some(2_000),
        transport_retries: Some(0),
        use_crumb: false,
        extra_ca_files: vec![],
        logger: Arc::new(Logger::new(
            std::env::temp_dir().join("jenkins-cli-follower-tests"),
            "test",
        )),
    })
    .unwrap();
    Session {
        env: EnvConfig {
            jenkins_url: server.uri(),
            jenkins_user: "ci".to_string(),
            jenkins_api_token: "secret-token".to_string().into(),
            profile_name: None,
            branch_param_default: "BRANCH".to_string(),
            use_crumb: false,
            folder_depth: 0,
            timeout_ms: None,
            transport_retries: None,
            token_storage: None,
            protected_profile_name: None,
            confirm_protected: false,
        },
        client: JenkinsClient::new(http, "ci", None),
        cache_dir: cache.path().to_path_buf(),
        mode: OutputMode::Plain,
        git: std::sync::OnceLock::new(),
    }
}

/// A response recorded from the disposable controller by
/// `tests/integration/jenkins-recordings.test.ts`.
struct Recorded(Value);

impl Recorded {
    fn new(name: &str) -> Recorded {
        let file = format!(
            "{}/tests/fixtures/jenkins-recorded/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        Recorded(serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap())
    }

    /// The request's path and its `tree` query.
    fn request(&self) -> (String, String) {
        let request = self.0["source"]["request"]["path"].as_str().unwrap();
        let (path, tree) = request.split_once("?tree=").unwrap();
        (path.to_string(), tree.to_string())
    }

    fn status(&self) -> u16 {
        self.0["response"]["status"].as_u64().unwrap() as u16
    }

    fn text(&self) -> String {
        self.0["response"]["body"].as_str().unwrap().to_string()
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.text()).unwrap()
    }

    fn response(&self, status: u16, body: String) -> ResponseTemplate {
        ResponseTemplate::new(status)
            .insert_header(
                "content-type",
                self.0["response"]["headers"]["content-type"]
                    .as_str()
                    .unwrap(),
            )
            .set_body_string(body)
    }
}

/// Answers GETs of `request_path` (with `tree`, when given) with each of
/// `answers` once, in order, then with the last one for good.
async fn serve(
    server: &MockServer,
    request_path: &str,
    tree: Option<&str>,
    answers: Vec<ResponseTemplate>,
) {
    let count = answers.len();
    for (index, answer) in answers.into_iter().enumerate() {
        let mut mock = Mock::given(method("GET")).and(path(request_path));
        if let Some(tree) = tree {
            mock = mock.and(query_param("tree", tree));
        }
        let mock = mock.respond_with(answer);
        // The first answer ranks first; each is used up after one read,
        // except the last.
        let priority = u8::try_from(index + 1).unwrap();
        if index + 1 < count {
            mock.up_to_n_times(1).with_priority(priority)
        } else {
            mock.with_priority(priority)
        }
        .mount(server)
        .await;
    }
}

/// The queue item at `queue_path`, answered by these recordings in turn.
async fn serve_queue_item(server: &MockServer, queue_path: &str, recordings: &[&str]) {
    let tree = Recorded::new("queue-item-waiting").request().1;
    let answers = recordings
        .iter()
        .map(|name| {
            let recorded = Recorded::new(name);
            recorded.response(recorded.status(), recorded.text())
        })
        .collect();
    serve(
        server,
        &format!("{queue_path}api/json"),
        Some(&tree),
        answers,
    )
    .await;
}

/// The queue item path of a recording, such as `/queue/item/7/`.
fn queue_path(name: &str) -> String {
    let (path, _) = Recorded::new(name).request();
    path.strip_suffix("api/json").unwrap().to_string()
}

/// `build-status`, as build `number` of `job_path`, running or ended with
/// `result`.
fn build_status(number: i64, result: Option<&str>) -> ResponseTemplate {
    let recorded = Recorded::new("build-status");
    let mut body = recorded.json();
    body["number"] = number.into();
    body["building"] = result.is_none().into();
    body["result"] = result.map_or(Value::Null, Value::from);
    recorded.response(200, body.to_string())
}

async fn serve_build(
    server: &MockServer,
    job_path: &str,
    number: i64,
    answers: Vec<ResponseTemplate>,
) {
    serve(
        server,
        &format!("{job_path}{number}/api/json"),
        None,
        answers,
    )
    .await;
}

/// `wait-last-build`, with the job's last build `number`, running or ended
/// with `result`.
fn last_build(number: i64, result: Option<&str>) -> ResponseTemplate {
    let recorded = Recorded::new("wait-last-build");
    let mut body = recorded.json();
    body["lastBuild"]["number"] = number.into();
    body["lastBuild"]["building"] = result.is_none().into();
    body["lastBuild"]["result"] = result.map_or(Value::Null, Value::from);
    recorded.response(200, body.to_string())
}

/// The job `wait-last-build` was recorded for, answering its last-build
/// reads with `answers` in turn. Returns its path.
async fn serve_last_build(server: &MockServer, answers: Vec<ResponseTemplate>) -> String {
    let (path, tree) = Recorded::new("wait-last-build").request();
    serve(server, &path, Some(&tree), answers).await;
    path.strip_suffix("api/json").unwrap().to_string()
}

fn is_final(event: &FollowEvent) -> bool {
    matches!(
        event,
        FollowEvent::Finished { .. }
            | FollowEvent::QueueCancelled
            | FollowEvent::QueueItemCancelled { .. }
            | FollowEvent::Stopped
            | FollowEvent::TimedOut { .. }
    )
}

/// The events up to a final one, each written short, with the server's
/// address left out of URLs. A follow that has not ended within 10s fails
/// with the events so far: a bug that keeps it polling must not hang.
async fn follow(server: &MockServer, follower: &mut BuildFollower<'_>) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut events = Vec::new();
    loop {
        let event = tokio::time::timeout_at(deadline, follower.next())
            .await
            .unwrap_or_else(|_| {
                let last = &events[events.len().saturating_sub(3)..];
                panic!(
                    "no final event within 10s; {} events, last {last:?}",
                    events.len()
                )
            })
            .unwrap_or_else(|error| panic!("{} after {events:?}", error.message));
        let done = is_final(&event);
        let local = |url: &str| url.replace(&server.uri(), "");
        events.push(match event {
            FollowEvent::Outage(message) => format!("Outage: {message}"),
            FollowEvent::Queued { .. } => "Queued".to_string(),
            FollowEvent::Waiting { .. } => "Waiting".to_string(),
            FollowEvent::Started { build_url } => format!("Started {}", local(&build_url)),
            FollowEvent::Running(status) => format!("Running #{:?}", status.build_number),
            FollowEvent::Finished { status, build_url } => format!(
                "Finished #{:?} {} {}",
                status.build_number,
                status.result_label(),
                local(&build_url)
            ),
            FollowEvent::QueueCancelled => "QueueCancelled".to_string(),
            FollowEvent::TimedOut { .. } => "TimedOut".to_string(),
            other => format!("{other:?}"),
        });
        if done {
            return events;
        }
    }
}

#[tokio::test]
async fn a_queue_item_is_followed_to_its_build_and_the_build_to_its_end() {
    let server = MockServer::start().await;
    let cache = TempDir::new().unwrap();
    let queue = queue_path("queue-item-waiting");
    serve_queue_item(
        &server,
        &queue,
        &["queue-item-waiting", "queue-item-started"],
    )
    .await;
    let started = Recorded::new("queue-item-started").json();
    let number = started["executable"]["number"].as_i64().unwrap();
    let task = started["task"]["url"].as_str().unwrap();
    let job_path = url::Url::parse(task).unwrap().path().to_string();
    serve_build(
        &server,
        &job_path,
        number,
        vec![
            build_status(number, None),
            build_status(number, Some("SUCCESS")),
        ],
    )
    .await;

    let session = session(&server, &cache);
    let target = FollowTarget::Queue {
        queue_url: format!("{}{queue}", server.uri()),
        job_url: None,
    };
    let mut follower = BuildFollower::new(&session, target, INTERVAL_MS, None, None);
    let build = format!("{job_path}{number}/");
    assert_eq!(
        follow(&server, &mut follower).await,
        [
            "Queued".to_string(),
            format!("Started {build}"),
            format!("Running #Some({number})"),
            format!("Finished #Some({number}) SUCCESS {build}"),
        ]
    );
}

#[tokio::test]
async fn a_queue_item_cancelled_before_its_build_starts_ends_the_follow() {
    let server = MockServer::start().await;
    let cache = TempDir::new().unwrap();
    let queue = queue_path("queue-item-waiting");
    serve_queue_item(
        &server,
        &queue,
        &["queue-item-waiting", "queue-item-cancelled"],
    )
    .await;

    let session = session(&server, &cache);
    let target = FollowTarget::Queue {
        queue_url: format!("{}{queue}", server.uri()),
        job_url: None,
    };
    let mut follower = BuildFollower::new(&session, target, INTERVAL_MS, None, None);
    assert_eq!(
        follow(&server, &mut follower).await,
        ["Queued", "QueueCancelled"]
    );
}

/// Jenkins names the queue item a trigger created and keeps it for minutes
/// after the build starts, so only a fake can make it gone before the
/// build is found. Before the trigger someone else's build #5 is running:
/// the follower must ignore it and take #6, the newest build above the
/// baseline read before the POST.
#[tokio::test]
async fn a_triggered_build_whose_queue_item_is_gone_is_the_newest_above_the_baseline() {
    let server = MockServer::start().await;
    let cache = TempDir::new().unwrap();
    let job_path = serve_last_build(
        &server,
        vec![
            last_build(5, None),
            last_build(5, None),
            last_build(6, Some("SUCCESS")),
        ],
    )
    .await;
    serve_build(&server, &job_path, 5, vec![build_status(5, None)]).await;
    serve_build(
        &server,
        &job_path,
        6,
        vec![build_status(6, Some("SUCCESS"))],
    )
    .await;
    let gone = queue_path("queue-item-missing");
    serve_queue_item(&server, &gone, &["queue-item-missing"]).await;

    let session = session(&server, &cache);
    let target = FollowTarget::Triggered {
        job_url: format!("{}{job_path}", server.uri()),
        build_url: None,
        build_number: None,
        queue_url: Some(format!("{}{gone}", server.uri())),
        baseline: 5,
    };
    let mut follower = BuildFollower::new(&session, target, INTERVAL_MS, None, None);
    let build = format!("{job_path}6/");
    assert_eq!(
        follow(&server, &mut follower).await,
        [
            "Queued".to_string(),
            "Queued".to_string(),
            format!("Started {build}"),
            format!("Finished #Some(6) SUCCESS {build}"),
        ]
    );
}

/// A trigger answered without a queue `Location` leaves only the job's
/// builds to find the triggered one by, above the baseline.
#[tokio::test]
async fn a_triggered_build_without_a_queue_item_is_the_newest_above_the_baseline() {
    let server = MockServer::start().await;
    let cache = TempDir::new().unwrap();
    let job_path = serve_last_build(
        &server,
        vec![last_build(5, None), last_build(6, Some("SUCCESS"))],
    )
    .await;
    serve_build(&server, &job_path, 5, vec![build_status(5, None)]).await;
    serve_build(
        &server,
        &job_path,
        6,
        vec![build_status(6, Some("SUCCESS"))],
    )
    .await;

    let session = session(&server, &cache);
    let target = FollowTarget::Triggered {
        job_url: format!("{}{job_path}", server.uri()),
        build_url: None,
        build_number: None,
        queue_url: None,
        baseline: 5,
    };
    let mut follower = BuildFollower::new(&session, target, INTERVAL_MS, None, None);
    let build = format!("{job_path}6/");
    assert_eq!(
        follow(&server, &mut follower).await,
        [
            "Waiting".to_string(),
            format!("Started {build}"),
            format!("Finished #Some(6) SUCCESS {build}"),
        ]
    );
}

/// `wait --queue-url --job-url`: the job's last build is read before the
/// item, so once the item is gone a build running before it (#5) is not
/// taken for its build.
#[tokio::test]
async fn a_named_queue_item_that_goes_reads_its_baseline_before_the_item() {
    let server = MockServer::start().await;
    let cache = TempDir::new().unwrap();
    let job_path = serve_last_build(
        &server,
        vec![
            last_build(5, None),
            last_build(5, None),
            last_build(6, Some("SUCCESS")),
        ],
    )
    .await;
    serve_build(&server, &job_path, 5, vec![build_status(5, None)]).await;
    serve_build(
        &server,
        &job_path,
        6,
        vec![build_status(6, Some("SUCCESS"))],
    )
    .await;
    let queue = queue_path("queue-item-waiting");
    serve_queue_item(
        &server,
        &queue,
        &["queue-item-waiting", "queue-item-missing"],
    )
    .await;

    let session = session(&server, &cache);
    let target = FollowTarget::Queue {
        queue_url: format!("{}{queue}", server.uri()),
        job_url: Some(format!("{}{job_path}", server.uri())),
    };
    let mut follower = BuildFollower::new(&session, target, INTERVAL_MS, None, None);
    let build = format!("{job_path}6/");
    assert_eq!(
        follow(&server, &mut follower).await,
        [
            "Queued".to_string(),
            "Queued".to_string(),
            format!("Started {build}"),
            format!("Finished #Some(6) SUCCESS {build}"),
        ]
    );
}

/// `wait --job-url` reads the last build as a baseline, then the queue. A
/// build that leaves the queue between those reads is in neither, so the
/// last build is read again: waiting on the baseline would report the
/// previous build. A real controller cannot hold a build at that point.
#[tokio::test]
async fn a_job_follow_takes_a_build_that_left_the_queue_after_the_baseline() {
    let server = MockServer::start().await;
    let cache = TempDir::new().unwrap();
    let job_path = serve_last_build(
        &server,
        vec![
            last_build(1, Some("SUCCESS")),
            last_build(2, Some("SUCCESS")),
        ],
    )
    .await;
    let queue = Recorded::new("queue-empty");
    let (queue_path, queue_tree) = queue.request();
    serve(
        &server,
        &queue_path,
        Some(&queue_tree),
        vec![queue.response(200, queue.text())],
    )
    .await;
    for number in [1, 2] {
        serve_build(
            &server,
            &job_path,
            number,
            vec![build_status(number, Some("SUCCESS"))],
        )
        .await;
    }

    let session = session(&server, &cache);
    let target = FollowTarget::Job {
        job_url: format!("{}{job_path}", server.uri()),
    };
    let mut follower = BuildFollower::new(&session, target, INTERVAL_MS, None, None);
    let build = format!("{job_path}2/");
    assert_eq!(
        follow(&server, &mut follower).await,
        [
            format!("Started {build}"),
            format!("Finished #Some(2) SUCCESS {build}"),
        ]
    );
}

/// While Jenkins restarts its gateway answers 503; the follower says so,
/// keeps polling, says when Jenkins is back and follows the build to its
/// end.
#[tokio::test]
async fn an_outage_is_reported_and_ridden_out() {
    let server = MockServer::start().await;
    let cache = TempDir::new().unwrap();
    let job_path = "/job/cli-recording-wait/";
    serve_build(
        &server,
        job_path,
        3,
        vec![
            ResponseTemplate::new(503).set_body_string("Please wait while Jenkins is restarting"),
            build_status(3, Some("UNSTABLE")),
        ],
    )
    .await;

    let session = session(&server, &cache);
    let build = format!("{job_path}3/");
    let target = FollowTarget::Build {
        job_url: None,
        build_url: format!("{}{build}", server.uri()),
        build_number: Some(3),
    };
    let mut follower = BuildFollower::new(&session, target, INTERVAL_MS, None, None);
    let events = follow(&server, &mut follower).await;
    assert_eq!(events.len(), 3, "{events:?}");
    assert!(
        events[0].starts_with(
            "Outage: Jenkins is unavailable, retrying for up to 10m 0s. Jenkins returned HTTP 503"
        ),
        "{events:?}"
    );
    assert!(
        events[1].starts_with("Outage: Jenkins is reachable again after "),
        "{events:?}"
    );
    assert_eq!(events[2], format!("Finished #Some(3) UNSTABLE {build}"));
}

#[tokio::test]
async fn a_timeout_ends_the_follow() {
    let server = MockServer::start().await;
    let cache = TempDir::new().unwrap();
    let queue = queue_path("queue-item-waiting");
    serve_queue_item(&server, &queue, &["queue-item-waiting"]).await;

    let session = session(&server, &cache);
    let target = FollowTarget::Queue {
        queue_url: format!("{}{queue}", server.uri()),
        job_url: None,
    };
    let mut follower = BuildFollower::new(&session, target, INTERVAL_MS, Some(200), None);
    let events = follow(&server, &mut follower).await;
    let (last, waiting) = events.split_last().unwrap();
    assert_eq!(last, "TimedOut");
    assert!(
        !waiting.is_empty() && waiting.iter().all(|event| event == "Queued"),
        "{events:?}"
    );
}

/// `logs --queue-url` and `wait --queue-url` name no job, so once Jenkins
/// forgets the item (5 minutes after it leaves the queue) nothing names its
/// build: the follower fails instead of reporting it queued forever.
#[tokio::test]
async fn a_queue_item_gone_without_its_job_fails_instead_of_waiting_forever() {
    let server = MockServer::start().await;
    let cache = TempDir::new().unwrap();
    let gone = queue_path("queue-item-missing");
    serve_queue_item(&server, &gone, &["queue-item-missing"]).await;

    let session = session(&server, &cache);
    let queue_url = format!("{}{gone}", server.uri());
    let target = FollowTarget::Queue {
        queue_url: queue_url.clone(),
        job_url: None,
    };
    let mut follower = BuildFollower::new(&session, target, INTERVAL_MS, None, None);
    let error = tokio::time::timeout(Duration::from_secs(10), follower.next())
        .await
        .expect("an answer within 10s")
        .expect_err("a gone queue item without its job is an error");
    assert_eq!(error.code, ErrorCode::QueueItemNotFound);
    assert_eq!(
        error.message,
        format!(
            "Queue item {queue_url} is not in the queue: its build already started, or it never existed."
        )
    );
}

/// `wait --timeout 1s --interval 1m` ends after a second, not a minute.
#[tokio::test]
async fn a_timeout_shorter_than_the_poll_interval_ends_the_follow_on_time() {
    let server = MockServer::start().await;
    let cache = TempDir::new().unwrap();
    let queue = queue_path("queue-item-waiting");
    serve_queue_item(&server, &queue, &["queue-item-waiting"]).await;

    let session = session(&server, &cache);
    let target = FollowTarget::Queue {
        queue_url: format!("{}{queue}", server.uri()),
        job_url: None,
    };
    let mut follower = BuildFollower::new(&session, target, Some(60_000), Some(200), None);
    assert_eq!(follow(&server, &mut follower).await, ["Queued", "TimedOut"]);
}
