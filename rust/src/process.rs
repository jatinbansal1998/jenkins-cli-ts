//! Child processes: background workers (this binary re-run with other
//! arguments, detached so it outlives the command that started it and never
//! holds its terminal) and the browser launcher.

use std::process::{Command, Stdio};

/// Starts `<this binary> <args>` in the background and returns at once.
/// Errors only if the process could not be started.
pub fn spawn_detached(args: &[&str]) -> std::io::Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group, so Ctrl-C in the terminal doesn't kill it.
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    // Dropping the handle neither waits for nor kills the child.
    command.spawn().map(drop)
}

/// Opens `url` in the default browser; false when the launcher could not
/// start or exited non-zero.
pub fn open_in_browser(url: &str) -> bool {
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(windows) {
        ("cmd", vec!["/c", "start", "", url])
    } else {
        ("xdg-open", vec![url])
    };
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}
