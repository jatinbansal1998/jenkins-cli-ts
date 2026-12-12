//! Line-level log filters for `logs`: `--tail`, `--since`, `--plain`,
//! `--no-timestamps` and console-note stripping.
//!
//! Line breaks are `\r\n`, `\n` or a lone `\r`, as 1.x split them. Byte
//! counts are UTF-8 bytes, matching Jenkins' log offsets.

use std::borrow::Cow;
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
static LOG_TIMESTAMP_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\[(?:\d{4}-\d{2}-\d{2}T)?\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?\] {0,2}",
    )
    .unwrap()
});
static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]").unwrap()
});
static TIMESTAMPED_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}(?:Z|[+-]\d{2}:\d{2}))  (.*)$")
        .unwrap()
});

fn parse_since_duration_ms(input: &str) -> Option<i64> {
    let split = input.bytes().position(|b| !b.is_ascii_digit())?;
    if split == 0 {
        return None;
    }
    let mult: i64 = match input[split..].to_ascii_lowercase().as_str() {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    let amount: i64 = input[..split].parse().unwrap_or(i64::MAX);
    Some(amount.saturating_mul(mult))
}

pub fn is_since_duration(value: &str) -> bool {
    parse_since_duration_ms(value).is_some()
}

pub fn parse_since_cutoff(value: &str, now_ms: i64) -> Result<i64, CliError> {
    let input = value.trim();
    if let Some(delta) = parse_since_duration_ms(input) {
        return Ok(now_ms.saturating_sub(delta));
    }
    parse_js_date(input).ok_or_else(|| {
        CliError::usage(
            format!("Invalid --since value \"{input}\"."),
            "Use a duration like 30m or an ISO-8601 timestamp like 2026-08-01T12:00:00Z.",
        )
    })
}

pub fn parse_js_date(input: &str) -> Option<i64> {
    if let Ok(time) = DateTime::parse_from_rfc3339(input) {
        return Some(time.timestamp_millis());
    }
    let zoned = match input.strip_suffix(['Z', 'z']) {
        Some(rest) => Cow::Owned(format!("{rest}+00:00")),
        None => Cow::Borrowed(input),
    };
    if let Ok(time) = DateTime::parse_from_str(&zoned, "%Y-%m-%dT%H:%M%:z") {
        return Some(time.timestamp_millis());
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(input, format) {
            return Local
                .from_local_datetime(&naive)
                .earliest()
                .map(|t| t.timestamp_millis());
        }
    }
    NaiveDate::parse_from_str(input, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc().timestamp_millis())
}

pub fn filter_timestamped_log(text: &str, cutoff_ms: i64) -> Result<FilteredLog, CliError> {
    let mut output = String::new();
    let mut timestamp_count = 0;
    for line in split_log_slices(text) {
        let body = strip_line_ending(line);
        let ending = &line[body.len()..];
        let Some(captures) = TIMESTAMPED_LINE.captures(body) else {
            continue;
        };
        timestamp_count += 1;
        let timestamp = parse_js_date(&captures[1]).ok_or_else(|| {
            timestamp_capability_error(
                "Jenkins returned timestamp metadata in an unsupported format.",
            )
        })?;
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

pub fn parse_tail(value: f64) -> Result<usize, CliError> {
    if value.fract() != 0.0 || value <= 0.0 || value > 9_007_199_254_740_991.0 {
        return Err(CliError::usage(
            "Invalid --tail value.",
            "Provide a positive integer number of lines, for example --tail 100.",
        ));
    }
    Ok(value as usize)
}

pub fn tail_log_lines(text: &str, count: usize) -> FilteredLog {
    let bytes = text.as_bytes();
    let mut found = 0;
    let mut start = 0;
    for i in (0..bytes.len().saturating_sub(1)).rev() {
        if bytes[i] == b'\n' || (bytes[i] == b'\r' && bytes[i + 1] != b'\n') {
            found += 1;
            if found == count {
                start = i + 1;
                break;
            }
        }
    }
    FilteredLog {
        text: text[start..].to_string(),
        skipped_bytes: start as u64,
    }
}

/// Zero-allocation line splitting keeping each line's ending (`\r\n`, `\n`, `\r`).
pub fn split_log_slices(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let (mut start, mut i) = (0, 0);
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(&text[start..=i]);
                start = i + 1;
            }
            b'\r' => {
                let end = if bytes.get(i + 1) == Some(&b'\n') {
                    i + 1
                } else {
                    i
                };
                lines.push(&text[start..=end]);
                i = end;
                start = end + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < bytes.len() {
        lines.push(&text[start..]);
    }
    lines
}

#[cfg(test)]
pub fn split_log_lines(text: &str) -> Vec<String> {
    split_log_slices(text)
        .into_iter()
        .map(str::to_string)
        .collect()
}

pub fn strip_line_ending(line: &str) -> &str {
    line.strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .or_else(|| line.strip_suffix('\r'))
        .unwrap_or(line)
}

pub fn transform_log_line(
    line: &str,
    plain: bool,
    strip_notes: bool,
    no_timestamps: bool,
) -> Option<String> {
    let body = strip_line_ending(line);
    let ending = &line[body.len()..];
    let mut out: Cow<'_, str> = Cow::Borrowed(body);
    // Concealed metadata must be stripped before ANSI, while ESC[8m...ESC[0m is intact.
    if (plain || strip_notes)
        && let Cow::Owned(s) = CONCEALED_JENKINS_METADATA.replace_all(&out, "")
    {
        out = Cow::Owned(s);
    }
    if plain {
        if let Cow::Owned(s) = ANSI.replace_all(&out, "") {
            out = Cow::Owned(s);
        }
        let no_ts = LOG_TIMESTAMP_PREFIX.replace(&out, "");
        if no_ts
            .strip_prefix("[Pipeline]")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return None;
        }
        if no_timestamps {
            out = Cow::Owned(no_ts.into_owned());
        }
    } else if no_timestamps && let Cow::Owned(s) = LOG_TIMESTAMP_PREFIX.replace(&out, "") {
        out = Cow::Owned(s);
    }
    Some(format!("{out}{ending}"))
}

pub fn parse_timestamp_response(value: Option<&str>) -> Option<i64> {
    parse_js_date(value?.split('\n').map(str::trim).find(|l| !l.is_empty())?)
}

pub fn timestamp_capability_error(message: &str) -> CliError {
    CliError::new(
        ErrorCode::TimestampMetadataUnavailable,
        message,
        "Enable Jenkins Timestamper metadata for this build, or omit --since.",
    )
}

pub fn count_complete_lines(lines: &[&str]) -> usize {
    lines.iter().filter(|l| l.ends_with(['\n', '\r'])).count()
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
