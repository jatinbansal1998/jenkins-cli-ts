//! Runs the built binary against the CLI cases in
//! `fixtures/cli-golden/cli-cases.json` and checks exit codes, stdout and stderr.
//! Help text is compared in-process by `help_golden.rs`, where the version
//! is pinned for deterministic goldens; here it is checked to be wired up.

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
        "/tests/fixtures/cli-golden/cli-cases.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A clean environment: nothing from the developer's own config or keychain.
/// The update check and policy refresh are marked as just done, so no run
/// calls GitHub or leaves a detached worker writing into a deleted HOME.
fn cli(home: &TempDir) -> Command {
    let config = home.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    std::fs::write(
        config.join("update-state.json"),
        format!(r#"{{"lastCheckedAt":"{now}","minAllowedFetchedAt":"{now}"}}"#),
    )
    .unwrap();
    let mut command = Command::cargo_bin("jenkins-cli").unwrap();
    command
        .env_clear()
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("NO_COLOR", "1")
        .env("JENKINS_CLI_KEYRING_BACKEND", "null")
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
fn usage_errors_match_golden() {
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
        // Checked by their own tests below.
        .filter(|case| {
            !case.name.starts_with("accepted-") && !case.name.starts_with("trailing-help")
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
                "{} {:?}\n  golden: {expected:?}\n  actual: {actual:?}",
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
        contents.contains("CliError: Unknown argument: bogus"),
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
    let ctx = help_context(&home);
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

/// 1.x parsed these and failed only for lack of credentials (exit 3), so the
/// Rust parser must accept them too and reach the command, which fails the
/// same way.
#[test]
fn accepted_flag_spellings_reach_the_command() {
    let home = TempDir::new().unwrap();
    let mut mismatches = Vec::new();
    for case in golden_cases()
        .iter()
        .filter(|case| case.name.starts_with("accepted-"))
    {
        assert_eq!(
            case.exit, 3,
            "{}: golden did not get past parsing",
            case.name
        );
        let output = cli(&home).args(&case.args).output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if output.status.code() != Some(case.exit) || !text.contains("Missing JENKINS_URL.") {
            mismatches.push(format!("{} {:?}: {text}", case.name, case.args));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// 1.x printed the same help for `status help` as for `status --help`.
#[test]
fn a_trailing_help_word_shows_that_commands_help() {
    let home = TempDir::new().unwrap();
    let cases = golden_cases();
    let golden_stdout = |name: &str| {
        cases
            .iter()
            .find(|case| case.name == name)
            .unwrap()
            .stdout
            .clone()
    };
    for (name, command) in [
        ("trailing-help", "status"),
        ("trailing-help-after-surplus", "status"),
        ("trailing-help-before-flag", "list"),
    ] {
        assert_eq!(
            golden_stdout(name),
            golden_stdout(&format!("help-{command}"))
        );
        let case = cases.iter().find(|case| case.name == name).unwrap();
        let expected = format!("{}\n", render_help(&[command], &help_context(&home)));
        cli(&home)
            .args(&case.args)
            .assert()
            .success()
            .stdout(expected);
    }
}

fn help_context(home: &TempDir) -> HelpContext {
    HelpContext {
        script_name: "jenkins-cli".to_string(),
        version: VERSION.to_string(),
        config_dir: home.path().join("config").display().to_string(),
        cache_dir: jenkins_cli::config::paths::Paths::resolve(
            &env_for(home),
            jenkins_cli::config::env::Platform::current(),
        )
        .cache_dir
        .display()
        .to_string(),
        width: 80,
    }
}

fn env_for(home: &TempDir) -> jenkins_cli::config::env::EnvSnapshot {
    jenkins_cli::config::env::EnvSnapshot {
        home: Some(home.path().display().to_string()),
        xdg_cache_home: Some(home.path().join("cache").display().to_string()),
        ..Default::default()
    }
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

/// `/dev/full` fails every write with ENOSPC: lost output must not look like success.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_write_exits_nonzero() {
    let home = TempDir::new().unwrap();
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let output = std::process::Command::new(assert_cmd::cargo::cargo_bin("jenkins-cli"))
        .env_clear()
        .env("HOME", home.path())
        .env("JENKINS_CLI_KEYRING_BACKEND", "null")
        .env("JENKINS_CLI_CONFIG_DIR", home.path().join("config"))
        .args(["help", "--json"])
        .stdout(full)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.starts_with("ERROR: Could not write output:"),
        "{stderr}"
    );
}

fn write_config(home: &TempDir, json: &str) {
    let dir = home.path().join("config");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("jenkins-cli-config.json"), json).unwrap();
}

fn auth_current(home: &TempDir, extra: &[&str]) -> serde_json::Value {
    let output = cli(home)
        .args(["auth", "current", "--json"])
        .args(extra)
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

/// JS `trim` keeps U+0085, which Rust's `trim` strips.
#[test]
fn login_saves_credentials_trimmed_as_typescript_trims_them() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args([
            "auth",
            "login",
            "--non-interactive",
            "--no-keychain",
            "--url",
            "https://jenkins.example",
            "--user",
            " alice\u{85}",
            "--token",
            "token\u{85}",
        ])
        .assert()
        .success();
    let saved: serde_json::Value = serde_json::from_slice(
        &std::fs::read(home.path().join("config").join("jenkins-cli-config.json")).unwrap(),
    )
    .unwrap();
    let profile = &saved["profiles"]["default"];
    assert_eq!(profile["jenkinsUser"], "alice\u{85}");
    assert_eq!(profile["jenkinsApiToken"], "token\u{85}");
}

/// With no complete profile and no default, 1.x's fallback default is the
/// first key of a JS object, where integer-like keys come first.
#[test]
fn auth_current_falls_back_to_the_profile_typescript_lists_first() {
    let home = TempDir::new().unwrap();
    write_config(
        &home,
        r#"{"profiles":{"b":{"jenkinsUrl":"https://b.example","jenkinsUser":"u"},
                        "2":{"jenkinsUrl":"https://two.example","jenkinsUser":"u"}}}"#,
    );
    let current = auth_current(&home, &[]);
    assert_eq!(current["data"]["profile"], "2", "{current}");
}

/// A profile without a token is still found by its JS-trimmed name, so the
/// report says the token is missing rather than that the profile is unknown.
#[test]
fn auth_current_finds_a_tokenless_profile_by_its_trimmed_name() {
    let home = TempDir::new().unwrap();
    write_config(
        &home,
        "{\"profiles\":{\"\u{feff}prod\":{\"jenkinsUrl\":\"https://p.example\",\"jenkinsUser\":\"u\"}}}",
    );
    let current = auth_current(&home, &["--profile", "prod"]);
    assert_eq!(current["data"]["profile"], "prod", "{current}");
    assert_eq!(current["data"]["tokenPresent"], false, "{current}");
}

/// JS `decodeURIComponent` throws on `%+A`; Rust's hex parser accepts a
/// leading `+`. The copy source must be refused before anything is sent.
#[test]
fn create_refuses_a_copy_source_with_a_malformed_escape() {
    let home = TempDir::new().unwrap();
    let output = cli(&home)
        .env("JENKINS_URL", "http://127.0.0.1:9")
        .env("JENKINS_USER", "u")
        .env("JENKINS_API_TOKEN", "t")
        .args([
            "create",
            "copy",
            "--copy-from",
            "http://127.0.0.1:9/job/a%+A/",
            "--json",
        ])
        .output()
        .unwrap();
    let error: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(error["error"]["code"], "JOB_NOT_FOUND", "{error}");
}

#[test]
fn auth_login_reads_token_from_stdin_and_updates_existing_protected_profile() {
    let home = TempDir::new().unwrap();
    cli(&home)
        .args([
            "auth",
            "login",
            "--profile",
            "work",
            "--no-keychain",
            "--url",
            "https://jenkins.example",
            "--user",
            "alice",
            "--token-stdin",
        ])
        .write_stdin("first-token\r\n")
        .assert()
        .success();

    let read_profile = || -> serde_json::Value {
        let saved: serde_json::Value = serde_json::from_slice(
            &std::fs::read(home.path().join("config").join("jenkins-cli-config.json")).unwrap(),
        )
        .unwrap();
        saved["profiles"]["work"].clone()
    };
    let initial = read_profile();
    assert_eq!(initial["jenkinsUrl"], "https://jenkins.example");
    assert_eq!(initial["jenkinsUser"], "alice");
    assert_eq!(initial["jenkinsApiToken"], "first-token");
    assert!(initial.get("protected").is_none());

    // Combining --protected with other fields updates both the fields and protection.
    cli(&home)
        .args([
            "auth",
            "login",
            "--profile",
            "work",
            "--no-keychain",
            "--branch-param",
            "GIT_REF",
            "--token-stdin",
            "--protected",
        ])
        .write_stdin("rotated-token\n")
        .assert()
        .success();

    let updated = read_profile();
    assert_eq!(updated["jenkinsApiToken"], "rotated-token");
    assert_eq!(updated["branchParam"], "GIT_REF");
    assert_eq!(updated["protected"], true);
}

#[test]
fn auth_login_token_stdin_rejects_conflict_and_invalid_input() {
    let home = TempDir::new().unwrap();
    let base = [
        "auth",
        "login",
        "--no-keychain",
        "--url",
        "https://jenkins.example",
        "--user",
        "alice",
        "--token-stdin",
    ];
    let cases: &[(&[&str], &str, &str)] = &[
        (
            &["--token", "inline"],
            "from-stdin\n",
            "--token and --token-stdin are mutually exclusive.",
        ),
        (&[], "  \n", "Standard input for --token-stdin was empty."),
        (
            &[],
            "line-one\nline-two\n",
            "Invalid Jenkins API token from standard input.",
        ),
    ];
    for (extra, stdin, expected) in cases {
        let output = cli(&home)
            .args(base)
            .args(*extra)
            .write_stdin(*stdin)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{expected}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(expected), "{stderr}");
    }
}

#[test]
fn help_rejects_unknown_positionals_with_json_and_full() {
    let home = TempDir::new().unwrap();
    for args in [
        &["help", "bogus", "--json"][..],
        &["--json", "help", "bogus"][..],
    ] {
        let output = cli(&home).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(payload["ok"], false, "{args:?}: {payload}");
        assert_eq!(payload["error"]["code"], "INVALID_USAGE", "{payload}");
        assert_eq!(
            payload["error"]["message"], "Unknown argument: bogus",
            "{payload}"
        );
    }

    cli(&home)
        .args(["help", "bogus", "--full"])
        .assert()
        .code(2)
        .stdout("")
        .stderr("ERROR: Unknown argument: bogus\nHINT: Run with --help to see usage.\n");
}
