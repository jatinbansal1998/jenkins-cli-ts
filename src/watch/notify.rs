//! Desktop notification when a watched build finishes. macOS only, through
//! `osascript`; elsewhere it does nothing.

use crate::output::print_hint;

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
        Ok(s) if !s.success() && debug => {
            print_hint("macOS notification failed (osascript exited non-zero).")
        }
        Err(_) if debug => print_hint("macOS notification failed (unable to run osascript)."),
        _ => {}
    }
}

pub fn notification_script(title: Option<&str>, message: &str) -> Option<String> {
    let message = message.trim();
    if message.is_empty() {
        return None;
    }
    let title = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("jenkins-cli");
    let esc = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    Some(format!(
        "display notification {} with title {}",
        esc(message),
        esc(title)
    ))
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
