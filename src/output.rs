//! The only place that writes to stdout and stderr (clippy's
//! `disallowed-methods` enforces it), so `--quiet` and the EPIPE rule hold
//! everywhere. Prefixes (`OK:`, `ERROR:`, `WARN:`, `HINT:`), the
//! stdout/stderr split, the JSON envelope and the log events match 1.x's,
//! which scripts parse.
#![allow(clippy::disallowed_methods)]

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

use crate::error::{CliError, ErrorCode, ErrorDetails};

// Process-wide: output helpers are called from deep
// inside commands, and threading a flag through every call adds nothing.
static QUIET: AtomicBool = AtomicBool::new(false);
static COLOR: AtomicBool = AtomicBool::new(false);

/// `--quiet` leaves only errors on stderr, for scripts that read the exit code.
pub fn set_quiet(quiet: bool) {
    QUIET.store(quiet, Ordering::Relaxed);
}

fn is_quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

/// Decided once at startup from `--no-color`, `FORCE_COLOR`, `NO_COLOR` and the TTY.
pub fn set_color(enabled: bool) {
    COLOR.store(enabled, Ordering::Relaxed);
    // Prompts style through `console`, which otherwise decides on its own.
    console::set_colors_enabled(enabled);
    console::set_colors_enabled_stderr(enabled);
}

pub fn color_enabled() -> bool {
    COLOR.load(Ordering::Relaxed)
}

pub fn stdout_is_terminal() -> bool {
    use std::io::IsTerminal;
    io::stdout().is_terminal()
}

pub fn stdin_is_terminal() -> bool {
    use std::io::IsTerminal;
    io::stdin().is_terminal()
}

/// Status text for people (the interactive intro) on stderr, so stdout
/// stays the command's output.
pub fn write_stderr(text: &str) {
    if !is_quiet() {
        write_or_exit(io::stderr().lock(), text);
    }
}

pub fn terminal_columns() -> Option<usize> {
    console::Term::stdout()
        .size_checked()
        .map(|(_rows, columns)| usize::from(columns))
}

/// A closed pipe (`jenkins-cli list | head`) is a normal way for a reader to
/// stop, so it ends the process with success. Any other failure (a full disk)
/// lost output the caller expected, so it exits 1 as an unexpected error.
fn write_or_exit(mut sink: impl Write, text: &str) {
    let Err(error) = sink.write_all(text.as_bytes()).and_then(|()| sink.flush()) else {
        return;
    };
    if error.kind() == io::ErrorKind::BrokenPipe {
        std::process::exit(0);
    }
    // Best effort: stderr may be the stream that failed.
    let _ = writeln!(io::stderr(), "ERROR: Could not write output: {error}");
    std::process::exit(i32::from(ErrorCode::UnexpectedError.exit_code()));
}

/// Writes raw command output to stdout unless `--quiet` is set.
pub fn write_stdout(text: &str) {
    if !is_quiet() {
        write_or_exit(io::stdout().lock(), text);
    }
}

/// Writes to stdout even under `--quiet`: help, version and JSON documents
/// were asked for explicitly.
pub fn write_stdout_always(text: &str) {
    write_or_exit(io::stdout().lock(), text);
}

/// Prints one line of command output to stdout unless `--quiet` is set.
pub fn print_line(text: &str) {
    write_stdout(&format!("{text}\n"));
}

pub fn print_ok(message: &str) {
    print_line(&format!("OK: {message}"));
}

pub fn print_error(message: &str) {
    write_or_exit(io::stderr().lock(), &format!("ERROR: {message}\n"));
}

pub fn print_warning(message: &str) {
    if !is_quiet() {
        write_or_exit(io::stderr().lock(), &format!("WARN: {message}\n"));
    }
}

pub fn print_hint(message: &str) {
    if !is_quiet() {
        print_error_hint(message);
    }
}

fn print_error_hint(message: &str) {
    write_or_exit(io::stderr().lock(), &format!("HINT: {message}\n"));
}

/// The human-readable error report: hints are part of the error, so `--quiet`
/// keeps them.
pub fn print_cli_error(error: &CliError) {
    print_error(&error.message);
    for hint in &error.hints {
        print_error_hint(hint);
    }
}

#[derive(Debug, Serialize)]
struct JsonSuccess<'a, T: Serialize> {
    ok: bool,
    command: &'a str,
    #[serde(flatten)]
    meta: JsonMeta<'a>,
    data: &'a T,
}

/// Envelope fields beside `data`, for what describes the whole result.
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonMeta<'a> {
    /// When cached job data was fetched from Jenkins: it can be hours old,
    /// and callers must be able to tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_at: Option<&'a str>,
    /// The oldest build Jenkins still keeps, so a short history reads as
    /// discarded builds rather than as nothing having run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_retained_build: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JsonErrorBody {
    pub code: ErrorCode,
    pub message: String,
    pub hints: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<ErrorDetails>,
}

impl JsonErrorBody {
    pub fn from_error(error: &CliError) -> JsonErrorBody {
        JsonErrorBody {
            code: error.code,
            message: error.message.clone(),
            hints: error.hints.clone(),
            details: error.details.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
struct JsonError<'a> {
    ok: bool,
    error: &'a JsonErrorBody,
}

/// Identifies the Pipeline stage a log event belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonLogIdentity {
    pub stage_id: String,
    pub stage_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    pub path: String,
}

/// One `logs --jsonl` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum JsonLogEvent {
    Start {
        build_url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        build_number: Option<u64>,
        offset: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        stage: Option<JsonLogIdentity>,
    },
    Chunk {
        offset: u64,
        next_offset: u64,
        text: String,
        more: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        stage: Option<JsonLogIdentity>,
    },
    Complete {
        build_url: String,
        offset: u64,
        /// Absent, `null` (Jenkins reported no result) or the result.
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Option<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stage: Option<JsonLogIdentity>,
    },
    Error {
        error: JsonErrorBody,
    },
}

fn to_json_line<T: Serialize>(value: &T) -> String {
    // Serializing these plain structs cannot fail: no maps with non-string keys.
    let mut text = serde_json::to_string(value).unwrap_or_default();
    text.push('\n');
    text
}

/// `{ "ok": true, "command": ..., "data": ... }` on one line.
pub fn json_success_line<T: Serialize>(command: &str, data: &T) -> String {
    to_json_line(&JsonSuccess {
        ok: true,
        command,
        meta: JsonMeta::default(),
        data,
    })
}

/// `{ "ok": false, "error": { code, message, hints, details? } }` on one line.
pub fn json_error_line(error: &CliError) -> String {
    to_json_line(&JsonError {
        ok: false,
        error: &JsonErrorBody::from_error(error),
    })
}

pub fn json_log_event_line(event: &JsonLogEvent) -> String {
    to_json_line(event)
}

pub fn emit_json_success<T: Serialize>(command: &str, data: &T) {
    write_stdout_always(&json_success_line(command, data));
}

/// The success line with envelope fields beside `data`.
pub fn emit_json_success_with<T: Serialize>(command: &str, meta: JsonMeta, data: &T) {
    write_stdout_always(&to_json_line(&JsonSuccess {
        ok: true,
        command,
        meta,
        data,
    }));
}

pub fn emit_json_error(error: &CliError) {
    write_stdout_always(&json_error_line(error));
}

pub fn emit_json_log_event(event: &JsonLogEvent) {
    write_stdout_always(&json_log_event_line(event));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{CliError, ErrorCode, ErrorDetails};

    #[test]
    fn error_envelope_omits_absent_details() {
        let error = CliError::usage(
            "Unknown argument: bogus",
            vec!["Run with --help to see usage.".to_string()],
        );
        assert_eq!(
            json_error_line(&error),
            "{\"ok\":false,\"error\":{\"code\":\"INVALID_USAGE\",\"message\":\"Unknown argument: bogus\",\"hints\":[\"Run with --help to see usage.\"]}}\n"
        );
    }

    #[test]
    fn error_envelope_carries_details() {
        let error = CliError::new(ErrorCode::JenkinsHttpError, "boom", vec![])
            .with_details(ErrorDetails::HttpStatus { http_status: 500 });
        assert_eq!(
            json_error_line(&error),
            "{\"ok\":false,\"error\":{\"code\":\"JENKINS_HTTP_ERROR\",\"message\":\"boom\",\"hints\":[],\"details\":{\"httpStatus\":500}}}\n"
        );
    }

    #[test]
    fn success_envelope_wraps_data() {
        #[derive(Serialize)]
        struct Data {
            n: u32,
        }
        assert_eq!(
            json_success_line("status", &Data { n: 1 }),
            "{\"ok\":true,\"command\":\"status\",\"data\":{\"n\":1}}\n"
        );
    }

    #[test]
    fn log_events_use_ts_field_names() {
        let stage = JsonLogIdentity {
            stage_id: "6".to_string(),
            stage_name: "Test".to_string(),
            node_id: None,
            node_name: None,
            path: "Test".to_string(),
        };
        let start = JsonLogEvent::Start {
            build_url: "https://ci/job/a/1/".to_string(),
            build_number: Some(1),
            offset: 0,
            stage: Some(stage),
        };
        assert_eq!(
            json_log_event_line(&start),
            "{\"type\":\"start\",\"buildUrl\":\"https://ci/job/a/1/\",\"buildNumber\":1,\"offset\":0,\"stage\":{\"stageId\":\"6\",\"stageName\":\"Test\",\"path\":\"Test\"}}\n"
        );
        let chunk = JsonLogEvent::Chunk {
            offset: 0,
            next_offset: 3,
            text: "hi\n".to_string(),
            more: true,
            stage: None,
        };
        assert_eq!(
            json_log_event_line(&chunk),
            "{\"type\":\"chunk\",\"offset\":0,\"nextOffset\":3,\"text\":\"hi\\n\",\"more\":true}\n"
        );
        let complete = JsonLogEvent::Complete {
            build_url: "u".to_string(),
            offset: 3,
            result: Some(None),
            stage: None,
        };
        assert_eq!(
            json_log_event_line(&complete),
            "{\"type\":\"complete\",\"buildUrl\":\"u\",\"offset\":3,\"result\":null}\n"
        );
        let error = JsonLogEvent::Error {
            error: JsonErrorBody::from_error(&CliError::usage("bad", vec![])),
        };
        assert_eq!(
            json_log_event_line(&error),
            "{\"type\":\"error\",\"error\":{\"code\":\"INVALID_USAGE\",\"message\":\"bad\",\"hints\":[]}}\n"
        );
    }
}
