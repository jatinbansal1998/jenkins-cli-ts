//! The `auth status` identity probe against responses a real controller cannot
//! be made to send: a body that stalls after 200, and a body behind a UTF-8
//! BOM (as a proxy may add). A raw socket plays the controller.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jenkins_cli::auth::diagnostics::{ProbeKind, probe_jenkins_identity};
use jenkins_cli::logger::Logger;

/// Answers one request with `response` and holds the connection open.
fn serve_once(response: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let controller = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0u8; 4096];
        let _ = socket.read(&mut request);
        let _ = socket.write_all(&response);
        std::thread::sleep(Duration::from_secs(60));
    });
    controller
}

fn api_log(dir: &Path) -> String {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("api-"))
        .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
        .collect()
}

/// Real time, because the 10 s deadline is what the test asserts: a paused
/// clock would also fire the header deadline and pass without the fix.
#[tokio::test]
async fn a_body_that_never_arrives_ends_as_a_timeout() {
    let controller = serve_once(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 64\r\n\r\n".to_vec(),
    );
    let logs = tempfile::tempdir().unwrap();
    let logger = Arc::new(Logger::new(logs.path().to_path_buf(), "test"));
    logger.set_debug(true);

    let started = Instant::now();
    let probe = probe_jenkins_identity(&controller, None, None, logger, vec![]).await;

    assert_eq!(probe.kind, ProbeKind::Timeout);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    // The headers arrived, so the timeout came from the body read.
    let log = api_log(logs.path());
    assert!(
        log.contains(&format!("RESPONSE GET {controller}/whoAmI/api/json -> 200")),
        "{log}"
    );
}

#[tokio::test]
async fn an_identity_behind_a_utf8_bom_is_read() {
    let body = "\u{feff}{\"authenticated\":true,\"anonymous\":false,\"name\":\"alice\"}";
    let controller = serve_once(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes(),
    );
    let logs = tempfile::tempdir().unwrap();
    let logger = Arc::new(Logger::new(logs.path().to_path_buf(), "test"));

    let probe = probe_jenkins_identity(&controller, None, None, logger, vec![]).await;

    assert_eq!(probe.kind, ProbeKind::Authenticated, "{probe:?}");
    assert_eq!(probe.jenkins_user.as_deref(), Some("alice"));
}
