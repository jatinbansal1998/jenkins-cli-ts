//! Line-level log filters for `logs`: `--tail`, `--since`, `--plain`,
//! `--no-timestamps` and console-note stripping. Ported from `src/log-filters.ts`.
//!
//! Line breaks are `\r\n`, `\n` or a lone `\r`, as in the TS regexes. Byte
//! counts are UTF-8 bytes, matching Jenkins' log offsets.

use std::sync::LazyLock;

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone};
use regex::Regex;

use crate::error::{CliError, ErrorCode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilteredLog {
    pub text: String,
    pub skipped_bytes: u64,
}

static CONCEALED_JENKINS_METADATA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[8mha:/{4}.*?\x1b\[0m").unwrap());
// Bracketed ISO-8601 stamps and Timestamper's default [HH:mm:ss] form, with
// up to two separator spaces.
static LOG_TIMESTAMP_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\[(?:\d{4}-\d{2}-\d{2}T)?\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?\] {0,2}",
    )
    .unwrap()
});
// CSI sequences, OSC strings (BEL or ST terminated) and two-byte escapes.
static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]").unwrap()
});
static PIPELINE_FRAMING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[Pipeline\](?:\s|$)").unwrap());
static TIMESTAMPED_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}(?:Z|[+-]\d{2}:\d{2}))  (.*)$")
        .unwrap()
});
static SINCE_DURATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(\d+)(ms|s|m|h|d)$").unwrap());

/// Whether `--since` is a relative duration such as `30m`, which is measured
/// from the controller's clock rather than this machine's.
pub fn is_since_duration(value: &str) -> bool {
    SINCE_DURATION.is_match(value)
}

pub fn parse_since_cutoff(value: &str, now_ms: i64) -> Result<i64, CliError> {
    let input = value.trim();
    if let Some(captures) = SINCE_DURATION.captures(input) {
        let amount: i64 = captures[1].parse().unwrap_or(i64::MAX);
        let multiplier = match captures[2].to_ascii_lowercase().as_str() {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            _ => 86_400_000,
        };
        return Ok(now_ms.saturating_sub(amount.saturating_mul(multiplier)));
    }
    parse_js_date(input).ok_or_else(|| {
        CliError::usage(
            format!("Invalid --since value \"{input}\"."),
            vec![
                "Use a duration like 30m or an ISO-8601 timestamp like 2026-08-01T12:00:00Z."
                    .to_string(),
            ],
        )
    })
}

/// The ISO-8601 forms `Date.parse` accepts: with an offset, a local date
/// and time without one, or a date alone (UTC midnight, as in JS).
pub fn parse_js_date(input: &str) -> Option<i64> {
    if let Ok(time) = DateTime::parse_from_rfc3339(input) {
        return Some(time.timestamp_millis());
    }
    // RFC 3339 requires seconds; `Date.parse` also takes `12:00Z` and `12:00+05:30`.
    let zoned = match input.strip_suffix(['Z', 'z']) {
        Some(rest) => format!("{rest}+00:00"),
        None => input.to_string(),
    };
    if let Ok(time) = DateTime::parse_from_str(&zoned, "%Y-%m-%dT%H:%M%:z") {
        return Some(time.timestamp_millis());
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(input, format) {
            return Local
                .from_local_datetime(&naive)
                .earliest()
                .map(|time| time.timestamp_millis());
        }
    }
    NaiveDate::parse_from_str(input, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|time| time.and_utc().timestamp_millis())
}

/// Keeps the lines of a Timestamper `appendLog` response stamped at or after
/// `cutoff_ms`, without their stamps.
pub fn filter_timestamped_log(text: &str, cutoff_ms: i64) -> Result<FilteredLog, CliError> {
    let mut output = String::new();
    let mut timestamp_count = 0;
    for line in split_log_lines(text) {
        let body = strip_line_ending(&line);
        let ending = &line[body.len()..];
        let Some(captures) = TIMESTAMPED_LINE.captures(body) else {
            continue;
        };
        timestamp_count += 1;
        let Some(timestamp) = parse_js_date(&captures[1]) else {
            return Err(timestamp_capability_error(
                "Jenkins returned timestamp metadata in an unsupported format.",
            ));
        };
        if timestamp >= cutoff_ms {
            output.push_str(&captures[2]);
            output.push_str(if ending.is_empty() { "\n" } else { ending });
        }
    }
    if timestamp_count == 0 {
        return Err(timestamp_capability_error(
            "Jenkins did not expose timestamps for any log lines in this build.",
        ));
    }
    Ok(FilteredLog {
        text: output,
        skipped_bytes: 0,
    })
}

/// `--tail`: a positive whole number of lines.
pub fn parse_tail(value: f64) -> Result<usize, CliError> {
    if value.fract() != 0.0 || value <= 0.0 || value > 9_007_199_254_740_991.0 {
        return Err(CliError::usage(
            "Invalid --tail value.",
            vec!["Provide a positive integer number of lines, for example --tail 100.".to_string()],
        ));
    }
    Ok(value as usize)
}

pub fn tail_log_lines(text: &str, count: usize) -> FilteredLog {
    let start = last_lines_start(text, count).unwrap_or(0);
    FilteredLog {
        text: text[start..].to_string(),
        skipped_bytes: start as u64,
    }
}

/// Scans back from the end with the same line breaks as `split_log_lines`, so
/// only the kept lines are visited. `None` when fewer than `count` lines start
/// after a break.
fn last_lines_start(text: &str, count: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut found = 0;
    // A break in the last position ends the final line; it starts none.
    for index in (0..bytes.len().saturating_sub(1)).rev() {
        let is_break =
            bytes[index] == b'\n' || (bytes[index] == b'\r' && bytes[index + 1] != b'\n');
        if is_break {
            found += 1;
            if found == count {
                return Some(index + 1);
            }
        }
    }
    None
}

/// Each line keeps its ending; a final line without one is kept as is.
pub fn split_log_lines(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\n' => {
                lines.push(text[start..=index].to_string());
                start = index + 1;
            }
            b'\r' => {
                let end = if bytes.get(index + 1) == Some(&b'\n') {
                    index + 1
                } else {
                    index
                };
                lines.push(text[start..=end].to_string());
                index = end;
                start = end + 1;
            }
            _ => {}
        }
        index += 1;
    }
    if start < bytes.len() {
        lines.push(text[start..].to_string());
    }
    lines
}

pub fn strip_line_ending(line: &str) -> &str {
    line.strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .or_else(|| line.strip_suffix('\r'))
        .unwrap_or(line)
}

/// `None` drops the line (`--plain` hides Pipeline framing). `strip_notes`
/// removes only Jenkins' console notes, which `--plain` removes too.
pub fn transform_log_line(
    line: &str,
    plain: bool,
    strip_notes: bool,
    no_timestamps: bool,
) -> Option<String> {
    let body = strip_line_ending(line);
    let ending = &line[body.len()..];
    let mut transformed = body.to_string();
    // The concealed-metadata replace must run before the ANSI strip: it
    // needs the ESC[8m…ESC[0m framing intact to find the ha:// payload.
    if plain || strip_notes {
        transformed = CONCEALED_JENKINS_METADATA
            .replace_all(&transformed, "")
            .into_owned();
    }
    if plain {
        transformed = ANSI.replace_all(&transformed, "").into_owned();
        if PIPELINE_FRAMING.is_match(&strip_log_timestamp(&transformed)) {
            return None;
        }
    }
    if no_timestamps {
        transformed = strip_log_timestamp(&transformed);
    }
    Some(format!("{transformed}{ending}"))
}

/// The first non-blank line of a Timestamper response, as epoch ms.
pub fn parse_timestamp_response(value: Option<&str>) -> Option<i64> {
    let first = value?
        .split('\n')
        .map(|line| line.trim())
        .find(|line| !line.is_empty())?;
    parse_js_date(first)
}

pub fn timestamp_capability_error(message: &str) -> CliError {
    CliError::new(
        ErrorCode::TimestampMetadataUnavailable,
        message,
        vec!["Enable Jenkins Timestamper metadata for this build, or omit --since.".to_string()],
    )
}

pub fn count_complete_lines(lines: &[String]) -> usize {
    lines
        .iter()
        .filter(|line| line.ends_with('\n') || line.ends_with('\r'))
        .count()
}

fn strip_log_timestamp(line: &str) -> String {
    LOG_TIMESTAMP_PREFIX.replace(line, "").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_split_on_every_break_kind() {
        assert_eq!(
            split_log_lines("a\r\nb\nc\rd"),
            vec!["a\r\n", "b\n", "c\r", "d"]
        );
        assert_eq!(split_log_lines(""), Vec::<String>::new());
    }

    #[test]
    fn tail_keeps_whole_lines_and_counts_skipped_bytes() {
        let tailed = tail_log_lines("é1\nl2\nl3\n", 2);
        assert_eq!(tailed.text, "l2\nl3\n");
        assert_eq!(tailed.skipped_bytes, 4);
        assert_eq!(tail_log_lines("one\n", 5).text, "one\n");
        assert!(parse_tail(0.0).is_err());
        assert!(parse_tail(1.5).is_err());
    }

    #[test]
    fn plain_drops_metadata_ansi_and_pipeline_framing() {
        let line = "\u{1b}[8mha:////abc\u{1b}[0m\u{1b}[32mok\u{1b}[0m\n";
        assert_eq!(
            transform_log_line(line, true, false, false).unwrap(),
            "ok\n"
        );
        assert_eq!(
            transform_log_line(line, false, true, false).unwrap(),
            "\u{1b}[32mok\u{1b}[0m\n"
        );
        assert_eq!(
            transform_log_line("[12:00:01] [Pipeline] sh\n", true, false, false),
            None
        );
        assert_eq!(
            transform_log_line("[2026-01-01T00:00:00.000Z]  hi\r\n", false, false, true).unwrap(),
            "hi\r\n"
        );
    }

    #[test]
    fn since_keeps_lines_at_or_after_the_cutoff() {
        let text = "2026-01-01T00:00:00.000Z  old\n2026-01-01T00:00:10.000Z  new";
        let cutoff = parse_since_cutoff("2026-01-01T00:00:05Z", 0).unwrap();
        assert_eq!(filter_timestamped_log(text, cutoff).unwrap().text, "new\n");
        assert_eq!(parse_since_cutoff("2s", 10_000).unwrap(), 8_000);
        assert!(parse_since_cutoff("soon", 0).is_err());
        assert_eq!(
            filter_timestamped_log("no stamps\n", 0).unwrap_err().code,
            ErrorCode::TimestampMetadataUnavailable
        );
    }

    #[test]
    fn dates_parse_as_javascript_date_parse_does() {
        // Expected values from `Date.parse` in Bun 1.4.5.
        for (input, expected) in [
            ("2026-08-01T12:00:00Z", 1_785_585_600_000),
            ("2026-08-01T12:00Z", 1_785_585_600_000),
            ("2026-08-01T12:00z", 1_785_585_600_000),
            ("2026-08-01T12:00+05:30", 1_785_565_800_000),
            ("2026-08-01", 1_785_542_400_000),
        ] {
            assert_eq!(parse_js_date(input), Some(expected), "{input}");
        }
    }
}
