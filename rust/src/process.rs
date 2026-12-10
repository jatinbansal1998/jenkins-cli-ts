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
    let (program, args) = browser_command(url, std::env::consts::OS);
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The launcher for `os` (`std::env::consts::OS`), as TS's `browserCommand`.
fn browser_command<'a>(url: &'a str, os: &str) -> (&'static str, Vec<&'a str>) {
    match os {
        "macos" => ("open", vec![url]),
        // Not `cmd /c start`: cmd would run whatever follows an `&` in the URL.
        "windows" => ("rundll32", vec!["url.dll,FileProtocolHandler", url]),
        _ => ("xdg-open", vec![url]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_browser_launcher_never_goes_through_a_shell() {
        let url = "https://example.com/?a=1&calc.exe";
        assert_eq!(browser_command(url, "macos"), ("open", vec![url]));
        assert_eq!(browser_command(url, "linux"), ("xdg-open", vec![url]));
        // The URL, `&` included, stays one argument to a non-shell launcher.
        assert_eq!(
            browser_command(url, "windows"),
            ("rundll32", vec!["url.dll,FileProtocolHandler", url])
        );
    }
}
