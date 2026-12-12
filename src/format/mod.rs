//! Text formatting shared by commands: tables, durations, build summaries,
//! and the string ordering 1.x got from `localeCompare`.

pub mod json;
pub mod status;

use std::cmp::Ordering;

const PUNCTUATION_ORDER: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

fn primary(c: char) -> (u8, u32) {
    if c.is_whitespace() {
        (0, c as u32)
    } else if let Some(i) = PUNCTUATION_ORDER.find(c) {
        (1, i as u32)
    } else if c.is_ascii_digit() {
        (3, c as u32)
    } else if c.is_alphabetic() {
        let low = c.to_lowercase().next().unwrap_or(c);
        let base = match low {
            'à'..='å' => 'a',
            'ç' => 'c',
            'è'..='ë' => 'e',
            'ì'..='ï' => 'i',
            'ñ' => 'n',
            'ò'..='ö' | 'ø' => 'o',
            'ù'..='ü' => 'u',
            'ý' | 'ÿ' => 'y',
            other => other,
        };
        (4, base as u32)
    } else if c.is_ascii() {
        (2, c as u32)
    } else {
        (5, c as u32)
    }
}

/// Root-locale approximation of JS `localeCompare`: punctuation < digits < letters,
/// case-insensitive first, lowercase wins case ties.
pub fn locale_compare(left: &str, right: &str) -> Ordering {
    left.chars()
        .map(primary)
        .cmp(right.chars().map(primary))
        .then_with(|| {
            left.chars()
                .flat_map(char::to_lowercase)
                .cmp(right.chars().flat_map(char::to_lowercase))
        })
        .then_with(|| {
            left.chars()
                .zip(right.chars())
                .find_map(
                    |(a, b)| match (a != b, a.is_lowercase(), b.is_lowercase()) {
                        (true, true, false) => Some(Ordering::Less),
                        (true, false, true) => Some(Ordering::Greater),
                        _ => None,
                    },
                )
                .unwrap_or(Ordering::Equal)
        })
        .then_with(|| left.cmp(right))
}

pub fn bold(text: &str) -> String {
    if crate::output::color_enabled() {
        format!("\u{1b}[1m{text}\u{1b}[22m")
    } else {
        text.to_string()
    }
}

pub fn table_header(cols: &[&str]) -> Vec<String> {
    cols.iter().map(|c| (*c).to_string()).collect()
}

pub fn plural_s(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

pub fn format_table(rows: &[Vec<String>]) -> String {
    format_table_inner(rows, true)
}

pub fn format_table_raw(rows: &[Vec<String>]) -> String {
    format_table_inner(rows, false)
}

fn format_table_inner(rows: &[Vec<String>], trim: bool) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..cols)
        .map(|i| {
            rows.iter()
                .map(|r| r.get(i).map_or(0, |c| c.chars().count()))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let sep = "-".repeat((widths.iter().sum::<usize>() + 2 * cols.saturating_sub(1)).max(1));
    let mut lines = Vec::with_capacity(rows.len() + 1);
    for (i, row) in rows.iter().enumerate() {
        if i == 1 {
            lines.push(sep.clone());
        }
        let line = row
            .iter()
            .enumerate()
            .map(|(c, cell)| pad_end(cell, widths[c]))
            .collect::<Vec<_>>()
            .join("  ");
        lines.push(if trim {
            line.trim_end().to_string()
        } else {
            line
        });
    }
    lines.join("\n")
}

pub fn pad_end(value: &str, width: usize) -> String {
    format!("{value:<width$}")
}

pub fn truncate_cell(value: &str, max_width: usize) -> String {
    if value.chars().count() <= max_width {
        value.to_string()
    } else if max_width <= 3 {
        value.chars().take(max_width).collect()
    } else {
        format!(
            "{}...",
            value.chars().take(max_width - 3).collect::<String>()
        )
    }
}

pub fn js_float(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

pub fn format_duration(duration_ms: i64) -> String {
    if duration_ms < 1000 {
        return format!("{}ms", duration_ms.max(0));
    }
    let secs = duration_ms / 1000;
    match (secs / 3600, (secs % 3600) / 60, secs % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m {s}s"),
        (h, m, s) => format!("{h}h {m}m {s}s"),
    }
}

pub fn format_local_time(timestamp_ms: i64) -> String {
    use chrono::{Local, TimeZone};
    Local
        .timestamp_millis_opt(timestamp_ms)
        .single()
        .map_or_else(
            || "Invalid Date".to_string(),
            |t| t.format("%-d %B %Y, %-I:%M:%S %p").to_string(),
        )
}

/// `YYYY-MM-DD HH:MM` in local time, or `fallback`.
pub fn format_local_timestamp_or(timestamp_ms: Option<i64>, fallback: &str) -> String {
    use chrono::{Local, TimeZone};
    timestamp_ms
        .filter(|&ms| ms > 0)
        .and_then(|ms| Local.timestamp_millis_opt(ms).single())
        .map_or_else(
            || fallback.to_string(),
            |t| t.format("%Y-%m-%d %H:%M").to_string(),
        )
}

/// `YYYY-MM-DD HH:MM` in local time, or `unknown`.
pub fn format_local_timestamp(timestamp_ms: Option<i64>) -> String {
    use chrono::{Local, TimeZone};
    timestamp_ms
        .and_then(|ms| Local.timestamp_millis_opt(ms).single())
        .map_or_else(
            || "unknown".to_string(),
            |t| t.format("%Y-%m-%d %H:%M").to_string(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_ignore_case_and_follow_digits_and_punctuation() {
        let mut names = vec![
            "beta", "Alpha", "alpha", "_tools", "2-deploy", "api-v2", "api_v2", "Zeta",
        ];
        names.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(
            names,
            [
                "_tools", "2-deploy", "alpha", "Alpha", "api_v2", "api-v2", "beta", "Zeta"
            ]
        );
    }
}
