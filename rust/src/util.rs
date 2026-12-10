//! Small parsers shared by config, env and commands. Ported from
//! `src/strings.ts`, `src/duration.ts` and `src/jenkins-url.ts`.

use crate::error::{CliError, ErrorCode};

/// `String.prototype.trim`. Rust's `trim` differs on two characters: it
/// strips U+0085, which JS keeps, and keeps U+FEFF, which JS strips. Profile
/// names go into keychain account names, so the difference would lose 1.x tokens.
pub fn js_trim(value: &str) -> &str {
    value.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// Trimmed value, or `None` when missing or blank.
pub fn normalize_optional_string(value: Option<&str>) -> Option<String> {
    let trimmed = js_trim(value?);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Tri-state flag: "true"/"1" is true, "false"/"0" is false, anything else unset.
pub fn parse_boolean_flag(value: Option<&str>) -> Option<bool> {
    match normalize_optional_string(value)?.to_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// Parses `500ms`, `30s`, `5m`, `1h`; a bare number is milliseconds. `label`
/// names the source in errors, e.g. `--timeout` or `JENKINS_TIMEOUT_MS`.
pub fn parse_duration_ms(input: &str, label: &str) -> Result<u64, CliError> {
    let value = js_trim(input);
    if value.is_empty() {
        return Err(CliError::usage(
            format!("Missing {label}."),
            vec![format!(
                "Provide {label} with a duration like 30s, 5m, or 1h."
            )],
        ));
    }
    let invalid = || {
        CliError::usage(
            format!("Invalid {label} value \"{value}\"."),
            vec!["Use duration values like 500ms, 30s, 5m, or 1h.".to_string()],
        )
    };
    let digits_end = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let (digits, unit) = value.split_at(digits_end);
    if digits.is_empty() {
        return Err(invalid());
    }
    let multiplier: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        _ => return Err(invalid()),
    };
    // JS parses the digits as a double; anything past u64 is far beyond any
    // usable duration, so it is rejected rather than rounded.
    let amount: u64 = digits.parse().map_err(|_| invalid())?;
    amount.checked_mul(multiplier).ok_or_else(invalid)
}

/// Normalizes and validates a Jenkins controller URL: WHATWG serialization
/// (the `url` crate follows the same standard as JS `URL`), then trailing
/// slashes removed.
pub fn normalize_url(raw_url: &str) -> Result<String, CliError> {
    let parsed = url::Url::parse(js_trim(raw_url)).map_err(|_| {
        CliError::new(
            ErrorCode::ConfigInvalid,
            "Invalid JENKINS_URL.",
            vec!["Use a full URL like https://jenkins.example.com.".to_string()],
        )
    })?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(CliError::new(
            ErrorCode::ConfigInvalid,
            "Invalid JENKINS_URL protocol.",
            vec!["Use http:// or https:// for JENKINS_URL.".to_string()],
        ));
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boolean_flags_are_tri_state() {
        assert_eq!(parse_boolean_flag(Some(" TRUE ")), Some(true));
        assert_eq!(parse_boolean_flag(Some("1")), Some(true));
        assert_eq!(parse_boolean_flag(Some("false")), Some(false));
        assert_eq!(parse_boolean_flag(Some("0")), Some(false));
        assert_eq!(parse_boolean_flag(Some("yes")), None);
        assert_eq!(parse_boolean_flag(Some("")), None);
        assert_eq!(parse_boolean_flag(None), None);
    }

    #[test]
    fn durations_parse_like_ts() {
        assert_eq!(parse_duration_ms("500", "--timeout"), Ok(500));
        assert_eq!(parse_duration_ms("500ms", "--timeout"), Ok(500));
        assert_eq!(parse_duration_ms(" 30S ", "--timeout"), Ok(30_000));
        assert_eq!(parse_duration_ms("2m", "--timeout"), Ok(120_000));
        assert_eq!(parse_duration_ms("1h", "--timeout"), Ok(3_600_000));
        let invalid = parse_duration_ms("1.5s", "--timeout").unwrap_err();
        assert_eq!(invalid.message, "Invalid --timeout value \"1.5s\".");
        assert_eq!(invalid.code, ErrorCode::InvalidUsage);
        assert_eq!(
            parse_duration_ms("  ", "JENKINS_TIMEOUT_MS")
                .unwrap_err()
                .message,
            "Missing JENKINS_TIMEOUT_MS."
        );
    }

    #[test]
    fn urls_normalize_like_whatwg() {
        assert_eq!(
            normalize_url(" https://JENKINS.Example.COM:443/path// ").unwrap(),
            "https://jenkins.example.com/path"
        );
        assert_eq!(
            normalize_url("http://localhost:8080").unwrap(),
            "http://localhost:8080"
        );
        assert_eq!(
            normalize_url("ftp://x").unwrap_err().message,
            "Invalid JENKINS_URL protocol."
        );
        assert_eq!(
            normalize_url("not a url").unwrap_err().message,
            "Invalid JENKINS_URL."
        );
    }
}
