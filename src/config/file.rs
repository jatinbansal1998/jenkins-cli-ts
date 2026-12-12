//! `jenkins-cli-config.json`: the v2 profile schema, every legacy key 1.x
//! still read, and the flat-file migration.

use std::fs;
use std::ops::Not;
use std::path::Path;

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::error::{CliError, ErrorCode};
use crate::secret::Secret;
use crate::util::{js_trim, normalize_optional_string, parse_boolean_flag, write_atomic};

pub const DEFAULT_PROFILE_NAME: &str = "default";
const CONFIG_VERSION: u8 = 2;

/// Written to `jenkinsApiToken` when the real token lives in the OS keychain.
/// A non-empty string keeps older parsers, which require a token, working.
pub const KEYCHAIN_TOKEN_SENTINEL: &str = "@keychain";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TokenStorage {
    /// The token is in the OS secure store; the config holds the sentinel.
    Keychain,
}

/// One credential profile. Field order is the order 1.x wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileConfig {
    pub jenkins_url: String,
    pub jenkins_user: String,
    pub jenkins_api_token: Secret,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_param: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_crumb: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder_depth: Option<u64>,
    /// Per-request HTTP timeout in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Transport retries for idempotent Jenkins requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retries: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_storage: Option<TokenStorage>,
    /// The user chose plaintext storage or declined migration.
    #[serde(skip_serializing_if = "Not::not")]
    pub secure_storage_opt_out: bool,
    /// Read-only profile: writes need `--confirm-protected`.
    #[serde(skip_serializing_if = "Not::not")]
    pub protected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JenkinsConfig {
    pub version: u8,
    /// Insertion order matters: with no valid default, the first profile is used.
    pub profiles: IndexMap<String, ProfileConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub debug: Option<bool>,
}

impl JenkinsConfig {
    pub fn empty() -> JenkinsConfig {
        JenkinsConfig {
            version: CONFIG_VERSION,
            profiles: IndexMap::new(),
            default_profile: None,
            debug: None,
        }
    }

    /// The configured default when it names a profile, else the first profile.
    pub fn default_profile_name(&self) -> Option<String> {
        self.default_profile
            .as_ref()
            .filter(|name| self.profiles.contains_key(*name))
            .or_else(|| self.profiles.keys().next())
            .cloned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedConfig {
    pub config: JenkinsConfig,
    /// The file was the pre-profiles flat format and should be rewritten.
    pub legacy_detected: bool,
}

pub fn normalize_profile_name(name: &str) -> String {
    js_trim(name).to_string()
}

fn config_invalid(message: &str, hint: String) -> CliError {
    CliError::new(ErrorCode::ConfigInvalid, message, hint)
}

/// `Ok(None)` when the file does not exist.
pub fn read_config(config_file: &Path) -> Result<Option<LoadedConfig>, CliError> {
    read_config_inner(config_file, false)
}

/// The config as `auth status` and `auth current` see it: also profiles
/// with a controller and user but no usable token, so the report can say the
/// token is missing instead of that the profile does not exist.
pub fn read_auth_config(config_file: &Path) -> Result<Option<JenkinsConfig>, CliError> {
    Ok(read_config_inner(config_file, true)?.map(|loaded| loaded.config))
}

fn read_config_inner(
    config_file: &Path,
    allow_incomplete: bool,
) -> Result<Option<LoadedConfig>, CliError> {
    let contents = match fs::read_to_string(config_file) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(config_invalid(
                "Unable to read config file.",
                format!("Check permissions for {}.", config_file.display()),
            ));
        }
    };
    parse_config_contents(&contents, config_file, allow_incomplete).map(Some)
}

/// Rewrites a legacy flat file in the v2 format. Best effort: a failed write
/// keeps using the parsed legacy data.
pub fn migrate_legacy_config_if_needed(
    loaded: Option<LoadedConfig>,
    config_dir: &Path,
    config_file: &Path,
) -> Option<LoadedConfig> {
    let mut loaded = loaded?;
    if loaded.legacy_detected && write_config(&loaded.config, config_dir, config_file).is_ok() {
        loaded.legacy_detected = false;
    }
    Some(loaded)
}

/// The input is untyped on purpose: older versions wrote other key names and
/// value types, and a wrong-typed value is skipped rather than rejected.
fn parse_config_contents(
    contents: &str,
    config_file: &Path,
    allow_incomplete: bool,
) -> Result<LoadedConfig, CliError> {
    let parsed: Value = serde_json::from_str(contents).map_err(|_| {
        config_invalid(
            "Invalid config file JSON.",
            format!("Fix the JSON in {}.", config_file.display()),
        )
    })?;
    let Value::Object(record) = parsed else {
        return Err(config_invalid(
            "Invalid config file format.",
            format!("Expected a JSON object in {}.", config_file.display()),
        ));
    };

    let strict_profiles = parse_profiles(&record, config_file, false)?;
    let default_candidate =
        normalize_optional_string(record.get("defaultProfile").and_then(Value::as_str));
    let legacy_profile = if strict_profiles.is_empty() {
        parse_profile_record(&Value::Object(record.clone()), false)
    } else {
        None
    };
    let legacy_detected = legacy_profile.is_some();
    let profiles = match legacy_profile {
        Some(profile) => IndexMap::from([(
            default_candidate
                .clone()
                .unwrap_or_else(|| DEFAULT_PROFILE_NAME.to_string()),
            profile,
        )]),
        None => strict_profiles,
    };
    let mut config = JenkinsConfig {
        version: CONFIG_VERSION,
        profiles,
        default_profile: default_candidate.clone(),
        // A null `debug` falls through to the legacy key, as 1.x read it.
        debug: boolean_flag_value(
            record
                .get("debug")
                .filter(|v| !v.is_null())
                .or(record.get("JENKINS_DEBUG")),
        ),
    };
    config.default_profile = config.default_profile_name();
    if allow_incomplete {
        for (name, profile) in parse_profiles(&record, config_file, true)? {
            config.profiles.entry(name).or_insert(profile);
        }
        config
            .profiles
            .sort_by_cached_key(|name, _| js_key_rank(name));
        if let Some(name) = default_candidate
            && config.profiles.contains_key(&name)
        {
            config.default_profile = Some(name);
        }
    }
    Ok(LoadedConfig {
        config,
        legacy_detected,
    })
}

/// `parseBooleanFlag` over a JSON value: a boolean, or a "true"/"1"/"false"/"0" string.
fn boolean_flag_value(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => parse_boolean_flag(Some(text)),
        _ => None,
    }
}

fn parse_profiles(
    record: &Map<String, Value>,
    config_file: &Path,
    allow_incomplete: bool,
) -> Result<IndexMap<String, ProfileConfig>, CliError> {
    let Some(raw_profiles) = record.get("profiles") else {
        return Ok(IndexMap::new());
    };
    let Value::Object(raw_profiles) = raw_profiles else {
        return Err(config_invalid(
            "Invalid config file format.",
            format!(
                "Expected \"profiles\" to be an object in {}.",
                config_file.display()
            ),
        ));
    };
    let mut raw_entries: Vec<(&String, &Value)> = raw_profiles.iter().collect();
    raw_entries.sort_by_key(|(name, _)| js_key_rank(name));
    let mut profiles = IndexMap::new();
    for (raw_name, raw_profile) in raw_entries {
        let name = normalize_profile_name(raw_name);
        if name.is_empty() {
            continue;
        }
        if let Some(profile) = parse_profile_record(raw_profile, false) {
            profiles.insert(name, profile);
        } else if allow_incomplete
            && !profiles.contains_key(&name)
            && let Some(profile) = parse_profile_record(raw_profile, true)
        {
            profiles.insert(name, profile);
        }
    }
    profiles.sort_by_cached_key(|name, _| js_key_rank(name));
    Ok(profiles)
}

/// A JS object lists integer-like keys ("2", "10") first, ascending, then the
/// rest in insertion order. 1.x kept the profiles in such objects, so this
/// order decides which profile is first, and so the default.
fn js_key_rank(key: &str) -> (bool, u32) {
    match key.parse::<u32>() {
        Ok(index) if index != u32::MAX && index.to_string() == key => (false, index),
        _ => (true, 0),
    }
}

fn pick_string(record: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| normalize_optional_string(record.get(*key).and_then(Value::as_str)))
}

fn first_boolean(record: &Map<String, Value>, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .find_map(|key| record.get(*key).and_then(Value::as_bool))
}

fn int_at_least(value: Option<&Value>, min: u64) -> Option<u64> {
    let n = value?.as_f64()?;
    (n.is_finite() && n >= min as f64).then(|| n.floor() as u64)
}

fn parse_profile_record(raw: &Value, allow_incomplete: bool) -> Option<ProfileConfig> {
    let Value::Object(record) = raw else {
        return None;
    };
    let jenkins_url = pick_string(record, &["jenkinsUrl", "JENKINS_URL"])?;
    let jenkins_user = pick_string(record, &["jenkinsUser", "accountName", "JENKINS_USER"])?;
    let token_keys = &["jenkinsApiToken", "apiToken", "JENKINS_API_TOKEN"];
    let token_storage = (record.get("tokenStorage").and_then(Value::as_str) == Some("keychain"))
        .then_some(TokenStorage::Keychain);
    if allow_incomplete {
        // The first key holding a string wins even when blank, as 1.x read it.
        let token = token_keys
            .iter()
            .find_map(|k| record.get(*k).and_then(Value::as_str))
            .map(|t| js_trim(t).to_string())
            .unwrap_or_default();
        return Some(ProfileConfig {
            jenkins_url,
            jenkins_user,
            jenkins_api_token: Secret::from(token),
            token_storage,
            ..ProfileConfig::default()
        });
    }
    Some(ProfileConfig {
        jenkins_url,
        jenkins_user,
        jenkins_api_token: pick_string(record, token_keys)?.into(),
        branch_param: pick_string(
            record,
            &["branchParam", "jenkinsBranchParam", "JENKINS_BRANCH_PARAM"],
        ),
        use_crumb: first_boolean(
            record,
            &["useCrumb", "jenkinsUseCrumb", "JENKINS_USE_CRUMB"],
        ),
        folder_depth: int_at_least(record.get("folderDepth"), 1),
        timeout_ms: int_at_least(record.get("timeoutMs"), 1),
        retries: int_at_least(record.get("retries"), 0),
        token_storage,
        secure_storage_opt_out: first_boolean(record, &["secureStorageOptOut"]) == Some(true),
        protected: first_boolean(record, &["protected"]) == Some(true),
    })
}

fn normalize_config_for_write(config: &JenkinsConfig) -> JenkinsConfig {
    let profiles: IndexMap<_, _> = config
        .profiles
        .iter()
        .filter_map(|(name, profile)| {
            let name = normalize_profile_name(name);
            (!name.is_empty()).then(|| {
                (
                    name,
                    ProfileConfig {
                        jenkins_url: js_trim(&profile.jenkins_url).to_string(),
                        jenkins_user: js_trim(&profile.jenkins_user).to_string(),
                        jenkins_api_token: js_trim(profile.jenkins_api_token.expose()).into(),
                        branch_param: normalize_optional_string(profile.branch_param.as_deref()),
                        folder_depth: profile.folder_depth.filter(|&d| d >= 1),
                        ..profile.clone()
                    },
                )
            })
        })
        .collect();
    let mut normalized = JenkinsConfig {
        version: CONFIG_VERSION,
        profiles,
        default_profile: config.default_profile.clone(),
        debug: config.debug,
    };
    normalized.default_profile = normalized.default_profile_name();
    normalized
}

/// Pretty JSON with a 2-space indent and a trailing newline, as
/// `JSON.stringify(config, null, 2)` writes it.
pub fn render_config(config: &JenkinsConfig) -> String {
    let mut text =
        serde_json::to_string_pretty(&normalize_config_for_write(config)).unwrap_or_default();
    text.push('\n');
    text
}

/// Writes through a temp file and a rename so an interrupt can never leave a
/// truncated credentials file. Directory 0700, file 0600 on Unix.
pub fn write_config(
    config: &JenkinsConfig,
    config_dir: &Path,
    config_file: &Path,
) -> Result<(), CliError> {
    write_atomic(
        config_dir,
        config_file,
        &format!("{}.", super::paths::CONFIG_FILE_NAME),
        render_config(config).as_bytes(),
        true,
    )
    .map_err(|error| {
        CliError::new(
            ErrorCode::ConfigWriteFailed,
            "Unable to write config file.",
            format!("Check permissions for {}: {error}.", config_file.display()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEGACY: &str = include_str!("../../tests/fixtures/ts-golden/config/legacy-flat.json");
    const MIGRATED: &str =
        include_str!("../../tests/fixtures/ts-golden/config/legacy-flat.migrated.json");

    #[test]
    fn profiles_are_read_in_typescript_object_order() {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Resolved {
            profiles: Vec<(String, String)>,
            default_profile: String,
        }
        let input = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/ts-golden/config/profile-order.json");
        let expected: Resolved = serde_json::from_str(include_str!(
            "../../tests/fixtures/ts-golden/config/profile-order.resolved.json"
        ))
        .unwrap();
        let config = read_config(&input).unwrap().unwrap().config;
        let profiles: Vec<(String, String)> = config
            .profiles
            .iter()
            .map(|(name, profile)| (name.clone(), profile.jenkins_url.clone()))
            .collect();
        assert_eq!(profiles, expected.profiles);
        assert_eq!(
            config.default_profile_name(),
            Some(expected.default_profile)
        );
    }

    #[test]
    fn legacy_flat_file_migrates_to_the_ts_output() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(super::super::paths::CONFIG_FILE_NAME);
        fs::write(&file, LEGACY).unwrap();

        let loaded = read_config(&file).unwrap().unwrap();
        assert!(loaded.legacy_detected);
        let migrated = migrate_legacy_config_if_needed(Some(loaded), dir.path(), &file).unwrap();
        assert!(!migrated.legacy_detected);
        assert_eq!(fs::read_to_string(&file).unwrap(), MIGRATED);
    }

    #[test]
    fn v2_file_round_trips_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("c.json");
        fs::write(&file, MIGRATED).unwrap();
        let loaded = read_config(&file).unwrap().unwrap();
        assert!(!loaded.legacy_detected);
        assert_eq!(render_config(&loaded.config), MIGRATED);
    }

    #[test]
    fn profiles_keep_file_order_and_skip_invalid_entries() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("c.json");
        fs::write(
            &file,
            r#"{
              "profiles": {
                "zeta": {"jenkinsUrl": "https://z", "jenkinsUser": "u", "jenkinsApiToken": "@keychain", "tokenStorage": "keychain", "protected": true},
                "  ": {"jenkinsUrl": "https://blank", "jenkinsUser": "u", "jenkinsApiToken": "t"},
                "no-token": {"jenkinsUrl": "https://n", "jenkinsUser": "u"},
                "alpha": {"jenkinsUrl": "https://a", "jenkinsUser": "u", "jenkinsApiToken": "t", "useCrumb": "yes", "retries": -1}
              },
              "defaultProfile": "missing",
              "debug": "false"
            }"#,
        )
        .unwrap();
        let config = read_config(&file).unwrap().unwrap().config;
        assert_eq!(
            config.profiles.keys().collect::<Vec<_>>(),
            ["zeta", "alpha"]
        );
        assert_eq!(config.default_profile.as_deref(), Some("zeta"));
        assert_eq!(config.debug, Some(false));
        let zeta = &config.profiles["zeta"];
        assert_eq!(zeta.token_storage, Some(TokenStorage::Keychain));
        assert_eq!(zeta.jenkins_api_token.expose(), KEYCHAIN_TOKEN_SENTINEL);
        assert!(zeta.protected);
        let alpha = &config.profiles["alpha"];
        assert_eq!(alpha.use_crumb, None, "a non-boolean useCrumb is ignored");
        assert_eq!(alpha.retries, None, "negative retries are ignored");
    }

    #[test]
    fn malformed_files_are_config_errors() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("c.json");
        for (contents, message) in [
            ("{", "Invalid config file JSON."),
            ("[]", "Invalid config file format."),
            (r#"{"profiles": []}"#, "Invalid config file format."),
        ] {
            fs::write(&file, contents).unwrap();
            let error = read_config(&file).unwrap_err();
            assert_eq!(error.code, ErrorCode::ConfigInvalid);
            assert_eq!(error.message, message);
        }
        assert_eq!(read_config(&dir.path().join("absent.json")).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn writes_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("nested");
        let file = config_dir.join("c.json");
        write_config(&JenkinsConfig::empty(), &config_dir, &file).unwrap();
        assert_eq!(
            fs::metadata(&config_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "{\n  \"version\": 2,\n  \"profiles\": {}\n}\n"
        );
        assert_eq!(
            fs::read_dir(&config_dir).unwrap().count(),
            1,
            "no temp file left behind"
        );
    }
}
