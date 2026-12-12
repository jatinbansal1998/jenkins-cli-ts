//! The live status line a watch shows on a terminal.

use console::measure_text_width;

use crate::output::{print_ok, print_warning, terminal_columns, write_stdout};

const ACTIVE_PREFIX: &str = "◒  ";
/// A live update stays one column short of the terminal width so writing it
/// never triggers an automatic line wrap.
const LIVE_LINE_MARGIN_WIDTH: usize = 1;

/// One line rewritten in place with `\r`; a finished line stays in
/// scrollback.
pub struct WatchSpinner {
    active: bool,
    previous_width: usize,
    previous_columns: usize,
}

impl WatchSpinner {
    /// Sized to the terminal as it is now.
    pub fn on_terminal() -> WatchSpinner {
        WatchSpinner {
            active: false,
            previous_width: 0,
            previous_columns: columns(),
        }
    }

    pub fn start(&mut self, message: &str) {
        self.active = true;
        self.render(message);
    }

    pub fn stop(&mut self, message: &str) {
        self.finish("◇", message);
    }

    pub fn message(&mut self, message: &str) {
        if self.active {
            self.render(message);
        }
    }

    pub fn error(&mut self, message: &str) {
        self.finish("▲", message);
    }

    fn render(&mut self, message: &str) {
        let fitted = fit_watch_spinner_message(message, columns());
        self.write_line(&format!("{ACTIVE_PREFIX}{fitted}"), false);
    }

    fn finish(&mut self, symbol: &str, message: &str) {
        if !self.active {
            return;
        }
        self.active = false;
        self.write_line(&format!("{symbol}  {message}"), true);
    }

    fn write_line(&mut self, line: &str, newline: bool) {
        let columns = columns();
        let width = measure_text_width(line);
        let resized = columns != self.previous_columns;
        let padding = if resized {
            String::new()
        } else {
            " ".repeat(self.previous_width.saturating_sub(width))
        };
        let prefix = if resized {
            clear_reflowed_rows(self.previous_width, columns)
        } else {
            "\r".to_string()
        };
        let end = if newline { "\n" } else { "" };
        write_stdout(&format!("{prefix}{line}{padding}{end}"));
        self.previous_width = if newline { 0 } else { width };
        self.previous_columns = columns;
    }
}

fn columns() -> usize {
    terminal_columns().unwrap_or(80)
}

/// After a resize the terminal rewraps the old line, so every row it now
/// covers is cleared.
fn clear_reflowed_rows(previous_width: usize, columns: usize) -> String {
    let rows = previous_width.div_ceil(columns.max(1)).max(1);
    format!("\r\u{1b}[2K{}", "\u{1b}[1A\r\u{1b}[2K".repeat(rows - 1))
}

/// Keeps both ends of a long message, which carry the job and the result.
pub fn fit_watch_spinner_message(message: &str, columns: usize) -> String {
    let available =
        columns.saturating_sub(measure_text_width(ACTIVE_PREFIX) + LIVE_LINE_MARGIN_WIDTH);
    if measure_text_width(message) <= available {
        return message.to_string();
    }
    if available == 0 {
        return String::new();
    }
    let ellipsis = "…";
    if available == 1 {
        return ellipsis.to_string();
    }
    let content = available - measure_text_width(ellipsis);
    let leading = content.div_ceil(2);
    let trailing = content - leading;
    format!(
        "{}{ellipsis}{}",
        slice_to_width(message, leading, false),
        slice_to_width(message, trailing, true)
    )
}

/// The longest run of whole characters from one end that fits `max_width`;
/// a wide character straddling the edge is left out.
fn slice_to_width(message: &str, max_width: usize, from_end: bool) -> String {
    let mut width = 0;
    let mut taken = Vec::new();
    let mut buf = [0u8; 4];
    let mut take = |c: char| -> bool {
        let w = measure_text_width(c.encode_utf8(&mut buf));
        if width + w > max_width {
            return false;
        }
        width += w;
        taken.push(c);
        true
    };
    if from_end {
        for c in message.chars().rev() {
            if !take(c) {
                break;
            }
        }
        taken.reverse();
    } else {
        for c in message.chars() {
            if !take(c) {
                break;
            }
        }
    }
    taken.into_iter().collect()
}

/// Shows a live update on the spinner, or prints it when there is none.
pub fn emit_watch_message(spinner: Option<&mut WatchSpinner>, message: &str, emit_output: bool) {
    match spinner {
        Some(spinner) => spinner.message(message),
        None if emit_output => print_ok(message),
        None => {}
    }
}

/// Leaves the message in scrollback and restarts the spinner below it.
pub fn persist_watch_message(spinner: Option<&mut WatchSpinner>, prompt: &str, message: &str) {
    match spinner {
        Some(spinner) => {
            spinner.stop(message);
            spinner.start(prompt);
        }
        None => print_ok(message),
    }
}

/// Outage news stays in scrollback above a live spinner.
pub fn report_outage(spinner: Option<&mut WatchSpinner>, prompt: &str, message: &str) {
    match spinner {
        Some(spinner) => persist_watch_message(Some(spinner), prompt, message),
        None => print_warning(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_messages_keep_both_ends() {
        let cases = [
            ("short", 80, "short"),
            ("abcdefghij", 10, "abc…ij"),
            ("abcdefghij", 5, "…"),
            ("abcdefghij", 4, ""),
            ("日本語のジョブ: SUCCESS", 14, "日本…CESS"),
        ];
        for (message, columns, expected) in cases {
            assert_eq!(
                fit_watch_spinner_message(message, columns),
                expected,
                "{message} at {columns}"
            );
        }
    }
}
