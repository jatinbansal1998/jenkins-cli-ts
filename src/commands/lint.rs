//! `lint`: check a Jenkinsfile with the controller's Declarative Pipeline
//! validator before pushing it. Validation commits nothing, so a read-only
//! profile may lint.
//!
//! An invalid file is a result, not an error: `--json` reports it with
//! `ok: true` and `valid: false`, and the exit code is 1. A file Jenkins
//! cannot validate (Scripted, or no Declarative plugin) is an error.

use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use super::{open_session, read_path_or_stdin};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::LintArgs;
use crate::context::Context;
use crate::error::{CliError, EXIT_FAILURE, EXIT_SUCCESS, ErrorCode};
use crate::output::{emit_json_success, print_error, print_ok};
use crate::session::OutputMode;

/// How Jenkins rejects a file without a top-level `pipeline` block, which
/// every Scripted Pipeline is.
const NOT_DECLARATIVE: &str = "did not contain the 'pipeline' step";

#[derive(Debug, Serialize)]
struct LintResult {
    file: String,
    valid: bool,
    errors: Vec<LintError>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct LintError {
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    column: Option<u64>,
}

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &LintArgs) -> Result<u8, CliError> {
    let path = args.file.as_str();
    // Read the file before contacting Jenkins so a typo fails fast.
    let jenkinsfile = read_jenkinsfile(path)?;
    let session = open_session(ctx, global, "lint")?;
    let messages = session.client.validate_jenkinsfile(&jenkinsfile).await?;
    if messages
        .iter()
        .any(|message| message.contains(NOT_DECLARATIVE))
    {
        return Err(not_declarative(path));
    }
    let mut errors: Vec<LintError> = messages
        .iter()
        .map(|message| parse_error(message))
        .collect();
    // Jenkins lists section errors before stage errors; a reader wants file order.
    errors.sort_by_key(|error| (error.line.is_none(), error.line, error.column));
    let valid = errors.is_empty();
    if session.mode == OutputMode::Json {
        emit_json_success(
            "lint",
            &LintResult {
                file: path.to_string(),
                valid,
                errors,
            },
        );
    } else if valid {
        print_ok(&format!("{} is a valid Declarative Pipeline.", label(path)));
    } else {
        // `file:line:column: message`, which editors and CI annotators link.
        let file = if path == "-" { "<stdin>" } else { path };
        for error in &errors {
            print_error(&match (error.line, error.column) {
                (Some(line), Some(column)) => format!("{file}:{line}:{column}: {}", error.message),
                _ => format!("{file}: {}", error.message),
            });
        }
    }
    Ok(if valid { EXIT_SUCCESS } else { EXIT_FAILURE })
}

fn label(path: &str) -> String {
    if path == "-" {
        "The Jenkinsfile from stdin".to_string()
    } else {
        path.to_string()
    }
}

fn read_jenkinsfile(path: &str) -> Result<String, CliError> {
    let text = read_path_or_stdin(path).map_err(|error| {
        CliError::usage(
            format!("Cannot read {path}."),
            vec![
                error.to_string(),
                "Pass the Jenkinsfile's path, or - for stdin; it defaults to ./Jenkinsfile."
                    .to_string(),
            ],
        )
    })?;
    // Jenkins answers an empty file with an error about its own form field.
    if text.trim().is_empty() {
        return Err(CliError::usage(
            format!("{} is empty.", label(path)),
            vec![],
        ));
    }
    Ok(text)
}

fn not_declarative(path: &str) -> CliError {
    CliError::new(
        ErrorCode::JenkinsfileNotDeclarative,
        format!(
            "{} is not a Declarative Pipeline, so Jenkins cannot validate it.",
            label(path)
        ),
        vec![
            "Jenkins validates only files whose top level is a `pipeline { }` block; check that block's spelling.".to_string(),
            "A Scripted Pipeline (`node { }`) is checked only when it runs: try an edit with `jenkins-cli replay --script <file>`.".to_string(),
        ],
    )
}

/// Jenkins ends a message with ` @ line L, column C.` when it knows where.
fn parse_error(message: &str) -> LintError {
    static POSITION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?s)(.*?)\s*@ line (\d+), column (\d+)\.?\s*$").unwrap());
    if let Some(captures) = POSITION.captures(message) {
        return LintError {
            message: captures[1].to_string(),
            line: captures[2].parse().ok(),
            column: captures[3].parse().ok(),
        };
    }
    LintError {
        message: message.trim().to_string(),
        line: None,
        column: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_with_a_position_is_split() {
        assert_eq!(
            parse_error("Undefined section \"postt\" @ line 7, column 3."),
            LintError {
                message: "Undefined section \"postt\"".to_string(),
                line: Some(7),
                column: Some(3),
            }
        );
    }

    #[test]
    fn a_message_without_a_position_is_kept_whole() {
        assert_eq!(
            parse_error("Something went wrong\n"),
            LintError {
                message: "Something went wrong".to_string(),
                line: None,
                column: None,
            }
        );
    }
}
