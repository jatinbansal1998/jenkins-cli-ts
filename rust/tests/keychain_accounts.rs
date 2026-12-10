//! Keychain account names must equal the TS CLI's byte for byte, or tokens
//! saved by 1.x become unreadable after the upgrade.

use jenkins_cli::auth::keychain::account_for;
use serde::Deserialize;

#[derive(Deserialize)]
struct Vector {
    profile: String,
    url: String,
    account: String,
}

#[test]
fn account_names_match_typescript() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/ts-golden/keychain-accounts.json"
    );
    let vectors: Vec<Vector> =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert!(vectors.len() >= 8);
    for vector in vectors {
        assert_eq!(
            account_for(&vector.profile, &vector.url).unwrap(),
            vector.account,
            "profile {:?}, url {:?}",
            vector.profile,
            vector.url
        );
    }
}
