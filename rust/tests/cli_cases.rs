//! Runs the built binary on the cases `fixtures/ts-golden/capture.sh`
//! recorded from the TS CLI and expects the same exit code, stdout and stderr.
//! Help text is compared in-process by `help_golden.rs`, where the version
//! can be pinned to the captured one; here it is checked to be wired up.

use assert_cmd::Command;
use jenkins_cli::cli::help::{HelpContext, render_help};
use jenkins_cli::cli::{VERSION, build_target};
use serde::Deserialize;
use tempfile::TempDir;

#[derive(Deserialize)]
struct GoldenCase {
    name: String,
    args: Vec<String>,
    exit: i32,
    stdout: String,
    stderr: String,
}

fn golden_cases() -> Vec<GoldenCase> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/ts-golden/cli-cases.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A clean environment: nothing from the developer's own config or keychain.
fn cli(home: &TempDir) -> Command {
    let mut command = Command::cargo_bin("jenkins-cli").unwrap();
    command
        .env_clear()
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("NO_COLOR", "1")
        .env("TS_KEYRING_BACKEND", "null")
        .env("JENKINS_CLI_CONFIG_DIR", home.path().join("config"))
        .env("XDG_CACHE_HOME", home.path().join("cache"));
    command
}

fn is_help_or_version(case: &GoldenCase) -> bool {
    let help = case.args.iter().any(|arg| arg == "--help")
        || case.args.first().is_some_and(|arg| arg == "help");
    help || case.name.starts_with("version")
}

#[test]
fn usage_errors_match_typescript() {
    let home = TempDir::new().unwrap();
    let mut mismatches = Vec::new();
    for case in golden_cases()
        .iter()
        // `help <word>` is a usage error, not help output, so it runs here too.
        .filter(|case| {
            !is_help_or_version(case)
                || case.name == "help-jsonl"
                || case.name.starts_with("help-extra-word")
        })
    {
        let output = cli(&home).args(&case.args).output().unwrap();
        let actual = (
            output.status.code().unwrap(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        );
        let expected = (case.exit, case.stdout.clone(), case.stderr.clone());
        if actual != expected {
            mismatches.push(format!(
                "{} {:?}\n  TS:   {expected:?}\n  Rust: {actual:?}",
                case.name, case.args
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn usage_errors_are_logged_to_the_error_log() {
    let home = TempDir::new().unwrap();
    cli(&home).args(["list", "--bogus"]).assert().code(2);
    let logs: Vec<String> = std::fs::read_dir(home.path().join("config"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    let error_log = logs
        .iter()
        .find(|name| name.starts_with("error-"))
        .expect("an error log");
    let contents = std::fs::read_to_string(home.path().join("config").join(error_log)).unwrap();
    assert!(
        contents.contains("CliError [INVALID_USAGE]: Unknown argument: bogus"),
        "{contents}"
    );
}

#[test]
fn version_names_the_release_target() {
    let home = TempDir::new().unwrap();
    let expected = format!("{VERSION} ({})\n", build_target());
    cli(&home)
        .arg("--version")
        .assert()
        .success()
        .stdout(expected.clone());
    cli(&home)
        .args(["status", "-v"])
        .assert()
        .success()
        .stdout(expected);
}

#[test]
fn help_flag_prints_the_rendered_help() {
    let home = TempDir::new().unwrap();
    let ctx = HelpContext {
        script_name: "jenkins-cli".to_string(),
        version: VERSION.to_string(),
        config_dir: home.path().join("config").display().to_string(),
        cache_dir: jenkins_cli::config::paths::Paths::resolve(
            &env_for(&home),
            jenkins_cli::config::env::Platform::current(),
        )
        .cache_dir
        .display()
        .to_string(),
        width: 80,
    };
    let expected = format!("{}\n", render_help(&["status"], &ctx));
    cli(&home)
        .args(["status", "--bogus", "--help"])
        .assert()
        .success()
        .stdout(expected);
    let root = format!("{}\n", render_help(&[], &ctx));
    cli(&home)
        .arg("help")
        .assert()
        .success()
        .stdout(root.clone());
    cli(&home)
        .args(["--quiet", "--help"])
        .assert()
        .success()
        .stdout(root);
}

fn env_for(home: &TempDir) -> jenkins_cli::config::env::EnvSnapshot {
    jenkins_cli::config::env::EnvSnapshot {
        home: Some(home.path().display().to_string()),
        xdg_cache_home: Some(home.path().join("cache").display().to_string()),
        ..Default::default()
    }
}

#[test]
fn unported_commands_say_so() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["status", "--job", "api"])
        .assert()
        .code(1)
        .stdout("")
        .stderr("ERROR: 'status' is not ported to Rust yet.\n");
    cli(&home)
        .args(["--json"])
        .assert()
        .code(1)
        .stdout("{\"ok\":false,\"error\":{\"code\":\"UNEXPECTED_ERROR\",\"message\":\"'list' is not ported to Rust yet.\",\"hints\":[]}}\n");
}

#[test]
fn quiet_still_prints_errors() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args(["--quiet", "list", "--bogus"])
        .assert()
        .code(2)
        .stdout("")
        .stderr("ERROR: Unknown argument: bogus\nHINT: Run with --help to see usage.\n");
}
