//! The `auth status` identity probe against a controller that answers 200 and
//! then stalls the body: a real controller cannot be made to stall on demand,
//! so a raw socket plays it. Only a status line and headers are sent; there is
//! no body to record. Real time, because the 10 s deadline is what the test
//! asserts: a paused clock would also fire the header deadline and pass
//! without the fix.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jenkins_cli::auth::diagnostics::{ProbeKind, probe_jenkins_identity};
use jenkins_cli::logger::Logger;

#[tokio::test]
async fn a_body_that_never_arrives_ends_as_a_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let controller = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0u8; 4096];
        let _ = socket.read(&mut request);
        let _ = socket.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 64\r\n\r\n",
        );
        // Holds the connection open without sending the promised body.
        std::thread::sleep(Duration::from_secs(60));
    });
    let logs = tempfile::tempdir().unwrap();
    let logger = Arc::new(Logger::new(logs.path().to_path_buf(), "test"));

    let started = Instant::now();
    let probe = probe_jenkins_identity(&controller, None, None, logger, vec![]).await;

    assert_eq!(probe.kind, ProbeKind::Timeout);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
}
