//! The transport's write rules against real sockets: what is retried, what
//! never is, and how a stale crumb is refreshed (AGENTS.md "Jenkins API
//! writes", plan §3).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use jenkins_cli::error::ErrorCode;
use jenkins_cli::jenkins::http::{
    Http, HttpOptions, PostRequest, Redirects, SendRequest, WriteKind,
};
use jenkins_cli::logger::Logger;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn http(base_url: &str, retries: u64, use_crumb: bool, timeout_ms: u64) -> Http {
    let dir = std::env::temp_dir().join("jenkins-cli-http-tests");
    Http::new(HttpOptions {
        base_url: base_url.to_string(),
        user: "alice".to_string(),
        token: Box::new(|| Ok("secret-token".to_string())),
        timeout_ms: Some(timeout_ms),
        transport_retries: Some(retries),
        use_crumb,
        extra_ca_files: vec![],
        logger: Arc::new(Logger::new(dir, "test")),
    })
    .unwrap()
}

/// Accepts connections, reads the request, then closes without answering:
/// the response is lost in transit after the server may have committed.
async fn resetting_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer).await;
            drop(socket);
        }
    });
    (format!("http://{address}"), accepted)
}

#[tokio::test]
async fn non_idempotent_post_is_never_resent_after_a_lost_response() {
    let (base, accepted) = resetting_server().await;
    let client = http(&base, 3, false, 2_000);
    let request = PostRequest::new(format!("{base}/job/a/build"), "trigger build");
    let error = client
        .post(&request, WriteKind::NonIdempotent)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::JenkinsUnreachable);
    assert_eq!(
        error.message,
        "Network error while trying to trigger build."
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "a retry would queue a second build"
    );
}

#[tokio::test]
async fn idempotent_post_is_retried_after_a_lost_response() {
    let (base, accepted) = resetting_server().await;
    let client = http(&base, 2, false, 2_000);
    let request = PostRequest::new(format!("{base}/job/a/1/stop"), "stop build");
    let error = client
        .post(&request, WriteKind::Idempotent)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::JenkinsUnreachable);
    assert_eq!(accepted.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn stale_crumb_is_refreshed_once_on_403() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/crumbIssuer/api/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "crumbRequestField": "Jenkins-Crumb",
            "crumb": "c1"
        })))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/job/a/1/stop"))
        .and(header("Jenkins-Crumb", "c1"))
        .respond_with(ResponseTemplate::new(403))
        .expect(2)
        .mount(&server)
        .await;
    let client = http(&server.uri(), 1, true, 2_000);
    let request = PostRequest::new(format!("{}/job/a/1/stop", server.uri()), "stop build");
    let response = client.post(&request, WriteKind::Idempotent).await.unwrap();
    assert_eq!(response.status().as_u16(), 403, "the second 403 is final");
}

#[tokio::test]
async fn crumb_is_cached_between_posts() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/crumbIssuer/api/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "crumbRequestField": "Jenkins-Crumb",
            "crumb": "c1"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(header("Jenkins-Crumb", "c1"))
        .and(header("authorization", "Basic YWxpY2U6c2VjcmV0LXRva2Vu"))
        .respond_with(ResponseTemplate::new(200))
        .expect(2)
        .mount(&server)
        .await;
    let client = http(&server.uri(), 1, true, 2_000);
    for _ in 0..2 {
        let request = PostRequest::new(format!("{}/job/a/1/stop", server.uri()), "stop build");
        client.post_ok(&request).await.unwrap();
    }
}

#[tokio::test]
async fn a_slow_controller_times_out_without_retry() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_millis(1_500)))
        .expect(1)
        .mount(&server)
        .await;
    let client = http(&server.uri(), 3, false, 200);
    let error = client
        .get(&format!("{}/api/json", server.uri()), "list jobs")
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::JenkinsTimeout);
    assert_eq!(
        error.message,
        "Request timed out while trying to list jobs: Jenkins did not respond within 200ms."
    );
}

#[tokio::test]
async fn manual_redirects_come_back_as_responses() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/login"))
        .mount(&server)
        .await;
    let client = http(&server.uri(), 0, false, 2_000);
    let response = client
        .send(&SendRequest {
            method: reqwest::Method::GET,
            url: format!("{}/job/a/1/wfapi/pendingInputActions", server.uri()),
            headers: client.json_headers().unwrap(),
            body: None,
            redirects: Redirects::Manual,
            retries: 0,
            context: "list pending input actions".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 302);
}

#[tokio::test]
async fn http_errors_carry_jenkins_detail() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500).insert_header("x-error", "  disk full "))
        .mount(&server)
        .await;
    let client = http(&server.uri(), 0, false, 2_000);
    let response = client
        .get(&format!("{}/api/json", server.uri()), "list jobs")
        .await
        .unwrap();
    let error = client.http_error(response, "list jobs").await;
    assert_eq!(error.code, ErrorCode::JenkinsHttpError);
    assert_eq!(
        error.message,
        "Jenkins returned HTTP 500 while trying to list jobs: disk full"
    );
}
