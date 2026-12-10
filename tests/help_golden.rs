//! The help text must match the TypeScript CLI's, captured into
//! `fixtures/ts-golden/cli-cases.json` from version 1.1.1. The goldens are
//! frozen: the capture script was deleted with the TS CLI.

use jenkins_cli::cli::help::{
    FULL_HELP_COMMANDS, HelpContext, help_catalog, render_full_help, render_help,
};
use jenkins_cli::output::json_success_line;
use serde::Deserialize;

#[derive(Deserialize)]
struct GoldenCase {
    name: String,
    args: Vec<String>,
    stdout: String,
}

fn golden_cases() -> Vec<GoldenCase> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/ts-golden/cli-cases.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn golden(name: &str) -> String {
    golden_cases()
        .into_iter()
        .find(|case| case.name == name)
        .unwrap()
        .stdout
}

/// The directories the capture pointed the TS CLI at; the cache path is the
/// Linux layout, which is what the help text prints on every platform here.
fn context() -> HelpContext {
    HelpContext {
        script_name: "jenkins-cli".to_string(),
        version: "1.1.1".to_string(),
        config_dir: "/tmp/jcli-golden/config".to_string(),
        cache_dir: "/tmp/jcli-golden/cache/jenkins-cli".to_string(),
        width: 80,
    }
}

#[test]
fn every_command_help_matches_typescript() {
    let ctx = context();
    let mut mismatches = Vec::new();
    for case in golden_cases()
        .iter()
        .filter(|case| case.args.last().map(String::as_str) == Some("--help"))
    {
        let path: Vec<&str> = case.args[..case.args.len() - 1]
            .iter()
            .map(String::as_str)
            .collect();
        let rendered = format!("{}\n", render_help(&path, &ctx));
        if rendered != case.stdout {
            mismatches.push(format!(
                "--- {} (TS)\n{}\n--- {} (Rust)\n{}",
                case.name, case.stdout, case.name, rendered
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of the help texts differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[test]
fn help_json_matches_typescript_exactly() {
    let rendered = json_success_line("help", &help_catalog(&context()));
    assert_eq!(rendered, golden("help-json"));
}

#[test]
fn help_full_matches_typescript_exactly() {
    assert_eq!(
        format!("{}\n", render_full_help(&context())),
        golden("help-full")
    );
}

#[test]
fn catalog_covers_every_visible_command() {
    assert_eq!(
        FULL_HELP_COMMANDS.len(),
        help_catalog(&context()).commands.len()
    );
}

/// cliui gives some columns zero width on a terminal this narrow; TS still
/// prints, so Rust must not divide by that width.
#[test]
fn help_on_a_narrow_terminal_matches_typescript() {
    for columns in [8, 9] {
        let path = format!(
            "{}/tests/fixtures/ts-golden/help-status-{columns}-columns.txt",
            env!("CARGO_MANIFEST_DIR")
        );
        let ctx = HelpContext {
            width: columns,
            ..context()
        };
        assert_eq!(
            format!("{}\n", render_help(&["status"], &ctx)),
            std::fs::read_to_string(path).unwrap(),
            "{columns} columns"
        );
    }
}
