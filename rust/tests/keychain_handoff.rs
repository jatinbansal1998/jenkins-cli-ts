//! Reads a token that jenkins-cli 1.1.1 stored in the OS keychain, through
//! the same config-and-keychain path a command uses. `keychain-handoff.sh`
//! sets up that state with the released binary and runs this test; it is
//! ignored otherwise because it needs that state.

use jenkins_cli::auth::keychain::Keychain;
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
