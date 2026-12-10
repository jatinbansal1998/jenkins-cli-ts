//! `JenkinsClient` writes against a fake controller, only for what a real
//! one cannot produce on demand. Everything else is proven against real
//! Jenkins: crumb caching and the 403 crumb refresh by
//! `tests/integration/jenkins-crumbs.test.ts`, `X-Error` details by
//! `jenkins-build-errors.test.ts`.
//!
//! The lost-response cases move to `jenkins-network.test.ts` ("retries an
//! idempotent queue cancellation…", "does not repeat a build…") once `cancel`
//! and `build` run on the Rust binary (PR 2b); delete them then (noted
//! 2026-12-10).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use indexmap::IndexMap;
use jenkins_cli::error::ErrorCode;
use jenkins_cli::jenkins::client::JenkinsClient;
use jenkins_cli::jenkins::http::{Http, HttpOptions};
use jenkins_cli::logger::Logger;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client(base_url: &str, retries: u64) -> JenkinsClient {
    let http = Http::new(HttpOptions {
        base_url: base_url.to_string(),
        user: "alice".to_string(),
        token: Box::new(|| Ok("secret-token".to_string())),
        timeout_ms: Some(2_000),
        transport_retries: Some(retries),
        use_crumb: false,
        extra_ca_files: vec![],
        logger: Arc::new(Logger::new(
            std::env::temp_dir().join("jenkins-cli-client-tests"),
            "test",
        )),
    })
    .unwrap();
    JenkinsClient::new(http, "alice", None)
}

/// Reads each request, then closes without answering: Jenkins may have
/// committed, but the response is lost in transit. Counts the connections.
async fn losing_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer).await;
        }
    });
    (base, accepted)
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
async fn an_idempotent_write_is_resent_after_a_lost_response() {
    let (base, accepted) = losing_server().await;
    let error = client(&base, 1)
        .stop_build(&format!("{base}/job/app/1/"))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::JenkinsUnreachable);
    assert_eq!(accepted.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_build_trigger_is_never_resent_after_a_lost_response() {
    let (base, accepted) = losing_server().await;
    let error = client(&base, 3)
        .trigger_build(&format!("{base}/job/app/"), &IndexMap::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::JenkinsUnreachable);
    // A second POST would start a second build.
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_redirect_answering_a_config_write_is_reported_as_a_login_redirect() {
    // Jenkins itself answers an unauthorised config.xml POST with 401 or 403;
    // only an SSO realm or a proxy in front of it redirects one to a login
    // page. So the reply is Jenkins' own recorded 302 to a POST
    // (submitDescription), served unchanged at config.xml.
    let reply = &recorded("post-redirect")["response"];
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/job/app/config.xml"))
        .respond_with(
            ResponseTemplate::new(reply["status"].as_u64().unwrap() as u16)
                .insert_header("location", reply["headers"]["location"].as_str().unwrap()),
        )
        .expect(1)
        .mount(&server)
        .await;
    let error = client(&server.uri(), 0)
        .update_job_config_xml(&format!("{}/job/app/", server.uri()), "<project/>")
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::JenkinsLoginRedirect);
}

#[tokio::test]
async fn a_crumb_body_that_never_arrives_times_out_before_the_write_is_sent() {
    // A real controller cannot be made to stall mid-response, so a socket
    // sends the crumb status line and headers, then holds the body back.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let posts = Arc::new(AtomicUsize::new(0));
    let counter = posts.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buffer = [0u8; 4096];
            let read = socket.read(&mut buffer).await.unwrap_or(0);
            if buffer[..read].starts_with(b"POST") {
                counter.fetch_add(1, Ordering::SeqCst);
            }
            let _ = tokio::io::AsyncWriteExt::write_all(
                &mut socket,
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 64\r\n\r\n",
            )
            .await;
            held.push(socket);
        }
    });
    let http = Http::new(HttpOptions {
        base_url: base.clone(),
        user: "alice".to_string(),
        token: Box::new(|| Ok("secret-token".to_string())),
        timeout_ms: Some(300),
        transport_retries: Some(0),
        use_crumb: true,
        extra_ca_files: vec![],
        logger: Arc::new(Logger::new(
            std::env::temp_dir().join("jenkins-cli-client-tests"),
            "test",
        )),
    })
    .unwrap();
    let error = JenkinsClient::new(http, "alice", None)
        .stop_build(&format!("{base}/job/app/1/"))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::JenkinsTimeout);
    assert_eq!(posts.load(Ordering::SeqCst), 0);
}
