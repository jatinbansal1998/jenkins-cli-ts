//! Text formatting shared by commands: tables, durations, build summaries,
//! and the string ordering the TS CLI got from `localeCompare`.

pub mod json;
pub mod status;

use std::cmp::Ordering;

/// ICU root collation order for ASCII punctuation and symbols, which all sort
/// before digits, which sort before letters.
const PUNCTUATION_ORDER: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

/// Primary weight of one character: (group, key). Case and accents only
/// break ties, as in `localeCompare` with the default (root) locale.
fn primary(c: char) -> (u8, u32) {
    if c.is_whitespace() {
        return (0, c as u32);
    }
    if let Some(index) = PUNCTUATION_ORDER.find(c) {
        return (1, index as u32);
    }
    if c.is_ascii_digit() {
        return (3, c as u32);
    }
    if c.is_alphabetic() {
        let base = fold_accent(c.to_lowercase().next().unwrap_or(c));
        return (4, base as u32);
    }
    if c.is_ascii() {
        return (2, c as u32);
    }
    (5, c as u32)
}

fn fold_accent(c: char) -> char {
    match c {
        'à'..='å' => 'a',
        'ç' => 'c',
        'è'..='ë' => 'e',
        'ì'..='ï' => 'i',
        'ñ' => 'n',
        'ò'..='ö' | 'ø' => 'o',
        'ù'..='ü' => 'u',
        'ý' | 'ÿ' => 'y',
        other => other,
    }
}

/// An approximation of JS `a.localeCompare(b)` in the root locale: letters
/// compare case-insensitively first, punctuation sorts before digits and
/// digits before letters, and lowercase wins a tie on case.
pub fn locale_compare(left: &str, right: &str) -> Ordering {
    let left_keys: Vec<(u8, u32)> = left.chars().map(primary).collect();
    let right_keys: Vec<(u8, u32)> = right.chars().map(primary).collect();
    left_keys
        .cmp(&right_keys)
        .then_with(|| {
            let accents = |s: &str| s.chars().flat_map(char::to_lowercase).collect::<String>();
            accents(left).cmp(&accents(right))
        })
        .then_with(|| {
            // Tertiary: at the first case difference, lowercase sorts first.
            for (a, b) in left.chars().zip(right.chars()) {
                if a != b {
                    match (a.is_lowercase(), b.is_lowercase()) {
                        (true, false) => return Ordering::Less,
                        (false, true) => return Ordering::Greater,
                        _ => {}
                    }
                }
            }
            Ordering::Equal
        })
        .then_with(|| left.cmp(right))
}

/// `localeCompare(..., { numeric: true })`: digit runs compare by value.
pub fn locale_compare_numeric(left: &str, right: &str) -> Ordering {
    let split = |text: &str| -> Vec<(bool, String)> {
        let mut parts: Vec<(bool, String)> = Vec::new();
        for c in text.chars() {
            let digit = c.is_ascii_digit();
            match parts.last_mut() {
                Some((was_digit, part)) if *was_digit == digit => part.push(c),
                _ => parts.push((digit, c.to_string())),
            }
        }
        parts
    };
    let (left_parts, right_parts) = (split(left), split(right));
    for (a, b) in left_parts.iter().zip(right_parts.iter()) {
        let order = match (a.0, b.0) {
            (true, true) => {
                let trim = |s: &str| s.trim_start_matches('0').to_string();
                let (x, y) = (trim(&a.1), trim(&b.1));
                x.len().cmp(&y.len()).then_with(|| x.cmp(&y))
            }
            _ => locale_compare(&a.1, &b.1),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    left_parts
        .len()
        .cmp(&right_parts.len())
        .then_with(|| locale_compare(left, right))
}

/// Bold when color is on, as `util.styleText("bold", ...)` did.
pub fn bold(text: &str) -> String {
    if crate::output::color_enabled() {
        format!("\u{1b}[1m{text}\u{1b}[22m")
    } else {
        text.to_string()
    }
}

/// Header row, a dashed separator, then the rows, columns aligned to their
/// widest cell (`src/table.ts`). Widths count characters, where JS counted
/// UTF-16 units; the two differ only outside the Basic Multilingual Plane.
pub fn format_table(rows: &[Vec<String>]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns)
        .map(|index| {
            rows.iter()
                .map(|row| row.get(index).map_or(0, |cell| cell.chars().count()))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let separator_width = (widths.iter().sum::<usize>() + 2 * columns.saturating_sub(1)).max(1);
    let mut lines: Vec<String> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if index == 1 {
            lines.push("-".repeat(separator_width));
        }
        let line = row
            .iter()
            .enumerate()
            .map(|(column, cell)| pad_end(cell, widths[column]))
            .collect::<Vec<_>>()
            .join("  ");
        lines.push(line.trim_end().to_string());
    }
    lines.join("\n")
}

pub fn pad_end(value: &str, width: usize) -> String {
    let length = value.chars().count();
    if length >= width {
        value.to_string()
    } else {
        format!("{value}{}", " ".repeat(width - length))
    }
}

/// At most `max_width` characters, ending in `...` when cut.
pub fn truncate_cell(value: &str, max_width: usize) -> String {
    if value.chars().count() <= max_width {
        return value.to_string();
    }
    if max_width <= 3 {
        return value.chars().take(max_width).collect();
    }
    let kept: String = value.chars().take(max_width - 3).collect();
    format!("{kept}...")
}

/// A number as JS prints it: no `.0` on whole values.
pub fn js_float(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// `850ms`, `42s`, `3m 7s`, `1h 2m 3s`.
pub fn format_duration(duration_ms: i64) -> String {
    if duration_ms < 1000 {
        return format!("{}ms", duration_ms.max(0));
    }
    let total_seconds = duration_ms / 1000;
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

/// "7 August 2026, 4:23:22 PM" in local time: a day-month-year date that
/// cannot be misread as month-first.
pub fn format_local_time(timestamp_ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(timestamp_ms).single() {
        Some(time) => time.format("%-d %B %Y, %-I:%M:%S %p").to_string(),
        None => "Invalid Date".to_string(),
    }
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

    #[test]
    fn numeric_compare_orders_digit_runs_by_value() {
        let mut ids = vec!["10", "9", "2", "100"];
        ids.sort_by(|a, b| locale_compare_numeric(a, b));
        assert_eq!(ids, ["2", "9", "10", "100"]);
    }
}
