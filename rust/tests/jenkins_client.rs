//! `JenkinsClient` calls against a fake controller, only for what a real one
//! cannot produce on demand: a response lost after Jenkins committed a build,
//! and a login redirect from an SSO proxy in front of Jenkins. The responses
//! are hand-built: neither comes from Jenkins itself, so there is no traffic
//! to record. Everything else is proven by the real-Jenkins suites.
//!
//! The lost-response case moves to `jenkins-network.test.ts` once `build`
//! runs on the Rust binary (PR 2b); delete it then (noted 2026-12-10).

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

#[tokio::test]
async fn trigger_build_is_never_resent_after_a_lost_response() {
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
    let jenkins = client(&base, 3);
    let error = jenkins
        .trigger_build(&format!("{base}/job/app/"), &IndexMap::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::JenkinsUnreachable);
    // A second POST would start a second build.
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_login_redirect_on_a_config_write_is_reported_as_one() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/job/app/config.xml"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", "/securityRealm/commenceLogin"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let jenkins = client(&server.uri(), 0);
    let error = jenkins
        .update_job_config_xml(&format!("{}/job/app/", server.uri()), "<project/>")
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::JenkinsLoginRedirect);
}
