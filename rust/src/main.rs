use std::process::ExitCode;

use chrono::Utc;
use jenkins_cli::cli;
use jenkins_cli::context::Context;

/// Ctrl-C exits like a shell-killed process (128 + SIGINT), as the TS CLI did.
const EXIT_INTERRUPTED: u8 = 130;

// One thread: the CLI does one thing at a time, and a single-threaded runtime
// starts faster and keeps the binary smaller.
#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    // Lossy, not `args()`: a non-UTF-8 argument should fail as an unknown
    // value, not panic.
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let ctx = Context::from_process();
    let code = tokio::select! {
        code = cli::run(&args, &ctx) => code,
        _ = tokio::signal::ctrl_c() => EXIT_INTERRUPTED,
    };
    ctx.logger.prune_old_logs(Utc::now());
    ExitCode::from(code)
}
