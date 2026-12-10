//! Desktop notification when a watched build finishes, ported from
//! `src/notify.ts`. macOS only, through `osascript`; elsewhere it does nothing.

use crate::output::print_hint;

/// Shows `message` in Notification Center. Never fails: a missing
/// notification must not fail the build command. `debug` reports why one
/// didn't show.
pub async fn notify_build_complete(title: Option<&str>, message: &str, debug: bool) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let Some(script) = notification_script(title, message) else {
        return;
    };
    let status = tokio::process::Command::new("osascript")
        .args(["-e", &script])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
    match status {
        Ok(status) if !status.success() && debug => {
            print_hint("macOS notification failed (osascript exited non-zero).");
        }
        Err(_) if debug => print_hint("macOS notification failed (unable to run osascript)."),
        _ => {}
    }
}

/// The AppleScript line, or `None` for a blank message. A blank title falls
/// back to `jenkins-cli`.
pub fn notification_script(title: Option<&str>, message: &str) -> Option<String> {
    let message = message.trim();
    if message.is_empty() {
        return None;
    }
    let title = title
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or("jenkins-cli");
    Some(format!(
        "display notification {} with title {}",
        apple_script_string(message),
        apple_script_string(title)
    ))
}

fn apple_script_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_escapes_quotes_and_backslashes() {
        assert_eq!(
            notification_script(Some(r#"a "t" \ x"#), r#"say "hi" \o/"#).unwrap(),
            r#"display notification "say \"hi\" \\o/" with title "a \"t\" \\ x""#
        );
    }

    #[test]
    fn blank_title_defaults_and_blank_message_is_skipped() {
        assert_eq!(
            notification_script(Some("  "), " done ").unwrap(),
            r#"display notification "done" with title "jenkins-cli""#
        );
        assert_eq!(notification_script(None, "   "), None);
    }
}
