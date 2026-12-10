//! Reads a token that jenkins-cli 1.1.1 stored in the OS keychain, through
//! the same config-and-keychain path a command uses. `keychain-handoff.sh`
//! sets up that state with the released binary and runs this test; it is
//! ignored otherwise because it needs that state.

use jenkins_cli::auth::keychain::{Keychain, account_for};
use jenkins_cli::config::env::{EnvSnapshot, Platform};
use jenkins_cli::config::file::{TokenStorage, read_config};
use jenkins_cli::config::paths::Paths;
use jenkins_cli::config::resolve::{LoadEnvOptions, load_env, resolve_api_token};

#[test]
#[ignore = "needs a token stored by jenkins-cli 1.1.1; run by tests/keychain-handoff.sh"]
fn reads_the_token_jenkins_cli_1_1_1_stored() {
    let expected = std::env::var("JENKINS_HANDOFF_TOKEN").expect("JENKINS_HANDOFF_TOKEN is set");
    let profile = std::env::var("JENKINS_HANDOFF_PROFILE").expect("JENKINS_HANDOFF_PROFILE is set");
    let env = EnvSnapshot::from_process();
    let paths = Paths::resolve(&env, Platform::current());
    let loaded = read_config(&paths.config_file())
        .unwrap()
        .expect("1.1.1 wrote a config file");
    let options = LoadEnvOptions {
        profile: Some(profile),
        ..LoadEnvOptions::default()
    };
    let resolved = load_env(Some(loaded), &options, &env, &paths).unwrap();
    assert_eq!(
        resolved.token_storage,
        Some(TokenStorage::Keychain),
        "1.1.1 kept the token in the config file, so the keychain was not exercised"
    );
    let token = resolve_api_token(&resolved, &Keychain::from_env(&env)).unwrap();
    // `assert!`, not `assert_eq!`: a failure must not print the token.
    assert!(
        token == expected,
        "the keychain returned a different token than 1.1.1 stored"
    );
}

#[test]
#[ignore = "writes to the real OS keychain; run by tests/keychain-handoff.sh"]
fn writes_a_token_it_reads_back() {
    let env = EnvSnapshot::from_process();
    let keychain = Keychain::from_env(&env);
    assert!(keychain.is_available(), "the OS keychain is not available");
    let account = account_for("handoff-roundtrip", "https://jenkins.handoff.invalid").unwrap();
    // A quote and a backslash exercise the `security -i` quoting on macOS.
    let token = format!(
        "{}-\"rust\\write",
        std::env::var("JENKINS_HANDOFF_TOKEN").expect("JENKINS_HANDOFF_TOKEN is set")
    );
    keychain.set_token(&account, &token).unwrap();
    let read = keychain.get_token(&account).unwrap();
    let removed = keychain.delete_token(&account);
    assert!(
        read.as_deref() == Some(token.as_str()),
        "the keychain returned a different token than was written"
    );
    assert!(removed, "the written entry could not be deleted");
    assert_eq!(keychain.get_token(&account).unwrap(), None);
}
