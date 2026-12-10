//! `jenkins-cli-config.json`: the v2 profile schema, every legacy key the TS
//! CLI still reads, and the flat-file migration. Ported from `src/config.ts`.

use std::fs;
use std::io::Write;
use std::path::Path;

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::error::{CliError, ErrorCode};
use crate::secret::Secret;
use crate::util::{js_trim, normalize_optional_string, parse_boolean_flag};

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

/// One credential profile. Field order is the order the TS CLI writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
    #[serde(skip_serializing_if = "is_false")]
    pub secure_storage_opt_out: bool,
    /// Read-only profile: writes need `--confirm-protected`.
    #[serde(skip_serializing_if = "is_false")]
    pub protected: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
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
        if let Some(name) = &self.default_profile
            && self.profiles.contains_key(name)
        {
            return Some(name.clone());
        }
        self.profiles.keys().next().cloned()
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

/// `Ok(None)` when the file does not exist.
pub fn read_config(config_file: &Path) -> Result<Option<LoadedConfig>, CliError> {
    let contents = match fs::read_to_string(config_file) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(CliError::new(
                ErrorCode::ConfigInvalid,
                "Unable to read config file.",
                vec![format!("Check permissions for {}.", config_file.display())],
            ));
        }
    };
    parse_config_contents(&contents, config_file).map(Some)
}

/// The config as `auth status` and `auth current` see it: also profiles
/// with a controller and user but no usable token, so the report can say the
/// token is missing instead of that the profile does not exist.
pub fn read_auth_config(config_file: &Path) -> Result<Option<JenkinsConfig>, CliError> {
    let Some(loaded) = read_config(config_file)? else {
        return Ok(None);
    };
    let mut config = loaded.config;
    let Ok(text) = fs::read_to_string(config_file) else {
        return Ok(Some(config));
    };
    let Ok(Value::Object(record)) = serde_json::from_str::<Value>(&text) else {
        return Ok(Some(config));
    };
    let Some(Value::Object(raw_profiles)) = record.get("profiles") else {
        return Ok(Some(config));
    };
    let mut raw_entries: Vec<(&String, &Value)> = raw_profiles.iter().collect();
    raw_entries.sort_by_key(|(name, _)| js_key_rank(name));
    for (raw_name, raw_profile) in raw_entries {
        let name = normalize_profile_name(raw_name);
        if name.is_empty() || config.profiles.contains_key(&name) {
            continue;
        }
        if let Some(profile) = parse_incomplete_auth_profile(raw_profile) {
            config.profiles.insert(name, profile);
        }
    }
    // TS adds these to a JS object, so a recovered "2" still lists before a
    // complete "b" and becomes the fallback default.
    config
        .profiles
        .sort_by_cached_key(|name, _| js_key_rank(name));
    let requested_default =
        normalize_optional_string(record.get("defaultProfile").and_then(Value::as_str));
    if let Some(name) = requested_default
        && config.profiles.contains_key(&name)
    {
        config.default_profile = Some(name);
    }
    Ok(Some(config))
}

fn parse_incomplete_auth_profile(raw: &Value) -> Option<ProfileConfig> {
    let Value::Object(record) = raw else {
        return None;
    };
    let jenkins_url = pick_string(record, &["jenkinsUrl", "JENKINS_URL"])?;
    let jenkins_user = pick_string(record, &["jenkinsUser", "accountName", "JENKINS_USER"])?;
    // The first key holding a string wins even when blank, as in TS.
    let token = ["jenkinsApiToken", "apiToken", "JENKINS_API_TOKEN"]
        .iter()
        .find_map(|key| record.get(*key).and_then(Value::as_str))
        .map(|token| js_trim(token).to_string())
        .unwrap_or_default();
    Some(ProfileConfig {
        jenkins_url,
        jenkins_user,
        jenkins_api_token: Secret::from(token),
        branch_param: None,
        use_crumb: None,
        folder_depth: None,
        timeout_ms: None,
        retries: None,
        token_storage: match record.get("tokenStorage").and_then(Value::as_str) {
            Some("keychain") => Some(TokenStorage::Keychain),
            _ => None,
        },
        secure_storage_opt_out: false,
        protected: false,
    })
}

/// Rewrites a legacy flat file in the v2 format. Best effort, as in TS: a
/// failed write keeps using the parsed legacy data.
pub fn migrate_legacy_config_if_needed(
    loaded: Option<LoadedConfig>,
    config_dir: &Path,
    config_file: &Path,
) -> Option<LoadedConfig> {
    let loaded = loaded?;
    if !loaded.legacy_detected {
        return Some(loaded);
    }
    match write_config(&loaded.config, config_dir, config_file) {
        Ok(()) => Some(LoadedConfig {
            config: loaded.config,
            legacy_detected: false,
        }),
        Err(_) => Some(loaded),
    }
}

/// The input is untyped on purpose: older versions wrote other key names and
/// value types, and a wrong-typed value is skipped rather than rejected. The
/// typed `JenkinsConfig` is the output.
fn parse_config_contents(contents: &str, config_file: &Path) -> Result<LoadedConfig, CliError> {
    let parsed: Value = serde_json::from_str(contents).map_err(|_| {
        CliError::new(
            ErrorCode::ConfigInvalid,
            "Invalid config file JSON.",
            vec![format!("Fix the JSON in {}.", config_file.display())],
        )
    })?;
    let Value::Object(record) = parsed else {
        return Err(CliError::new(
            ErrorCode::ConfigInvalid,
            "Invalid config file format.",
            vec![format!(
                "Expected a JSON object in {}.",
                config_file.display()
            )],
        ));
    };

    let parsed_profiles = parse_profiles(&record, config_file)?;
    let default_candidate =
        normalize_optional_string(record.get("defaultProfile").and_then(Value::as_str));
    let legacy_profile = if parsed_profiles.is_empty() {
        parse_profile_record(&Value::Object(record.clone()))
    } else {
        None
    };
    let legacy_detected = legacy_profile.is_some();
    let profiles = match legacy_profile {
        Some(profile) => {
            let name = default_candidate
                .clone()
                .unwrap_or_else(|| DEFAULT_PROFILE_NAME.to_string());
            IndexMap::from([(name, profile)])
        }
        None => parsed_profiles,
    };
    let mut config = JenkinsConfig {
        version: CONFIG_VERSION,
        profiles,
        default_profile: None,
        // JS `??`: a null `debug` falls through to the legacy key.
        debug: boolean_flag_value(
            record
                .get("debug")
                .filter(|value| !value.is_null())
                .or(record.get("JENKINS_DEBUG")),
        ),
    };
    config.default_profile = match default_candidate {
        Some(name) if config.profiles.contains_key(&name) => Some(name),
        _ => config.profiles.keys().next().cloned(),
    };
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
) -> Result<IndexMap<String, ProfileConfig>, CliError> {
    let Some(raw_profiles) = record.get("profiles") else {
        return Ok(IndexMap::new());
    };
    let Value::Object(raw_profiles) = raw_profiles else {
        return Err(CliError::new(
            ErrorCode::ConfigInvalid,
            "Invalid config file format.",
            vec![format!(
                "Expected \"profiles\" to be an object in {}.",
                config_file.display()
            )],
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
        if let Some(profile) = parse_profile_record(raw_profile) {
            profiles.insert(name, profile);
        }
    }
    profiles.sort_by_cached_key(|name, _| js_key_rank(name));
    Ok(profiles)
}

/// A JS object lists integer-like keys ("2", "10") first, ascending, then the
/// rest in insertion order. TS reads and builds the profiles as objects, so
/// this order decides which profile is first, and so the default. Both sorts
/// that use it are stable, which keeps the insertion order of the rest.
fn js_key_rank(key: &str) -> (bool, u32) {
    // An array index: the canonical decimal form of a u32 below 2^32 - 1.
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

/// A finite number at least `min`, floored, as `intAtLeast` in TS.
fn int_at_least(value: Option<&Value>, min: u64) -> Option<u64> {
    let number = value?.as_f64()?;
    if number.is_finite() && number >= min as f64 {
        Some(number.floor() as u64)
    } else {
        None
    }
}

fn parse_profile_record(raw: &Value) -> Option<ProfileConfig> {
    let Value::Object(record) = raw else {
        return None;
    };
    let jenkins_url = pick_string(record, &["jenkinsUrl", "JENKINS_URL"])?;
    let jenkins_user = pick_string(record, &["jenkinsUser", "accountName", "JENKINS_USER"])?;
    let jenkins_api_token = pick_string(
        record,
        &["jenkinsApiToken", "apiToken", "JENKINS_API_TOKEN"],
    )?
    .into();
    Some(ProfileConfig {
        jenkins_url,
        jenkins_user,
        jenkins_api_token,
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
        token_storage: match record.get("tokenStorage").and_then(Value::as_str) {
            Some("keychain") => Some(TokenStorage::Keychain),
            _ => None,
        },
        secure_storage_opt_out: first_boolean(record, &["secureStorageOptOut"]) == Some(true),
        protected: first_boolean(record, &["protected"]) == Some(true),
    })
}

fn normalize_config_for_write(config: &JenkinsConfig) -> JenkinsConfig {
    let mut profiles = IndexMap::new();
    for (name, profile) in &config.profiles {
        let name = normalize_profile_name(name);
        if name.is_empty() {
            continue;
        }
        profiles.insert(
            name,
            ProfileConfig {
                jenkins_url: js_trim(&profile.jenkins_url).to_string(),
                jenkins_user: js_trim(&profile.jenkins_user).to_string(),
                jenkins_api_token: js_trim(profile.jenkins_api_token.expose()).into(),
                branch_param: normalize_optional_string(profile.branch_param.as_deref()),
                folder_depth: profile.folder_depth.filter(|depth| *depth >= 1),
                ..profile.clone()
            },
        );
    }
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
    let failed = |error: std::io::Error| {
        CliError::new(
            ErrorCode::ConfigWriteFailed,
            "Unable to write config file.",
            vec![format!(
                "Check permissions for {}: {error}.",
                config_file.display()
            )],
        )
    };
    create_private_dir(config_dir).map_err(failed)?;
    let mut temp = tempfile::Builder::new()
        .prefix(&format!("{}.", super::paths::CONFIG_FILE_NAME))
        .suffix(".tmp")
        .tempfile_in(config_dir)
        .map_err(failed)?;
    temp.write_all(render_config(config).as_bytes())
        .map_err(failed)?;
    // tempfile already creates the file 0600 on Unix; this keeps that
    // explicit, since a world-readable token file is the failure that matters.
    set_private_file_mode(temp.path()).map_err(failed)?;
    temp.persist(config_file)
        .map_err(|error| failed(error.error))?;
    Ok(())
}

#[cfg(unix)]
pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)
}

#[cfg(unix)]
pub(crate) fn set_private_file_mode(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
pub(crate) fn set_private_file_mode(_path: &Path) -> std::io::Result<()> {
    Ok(())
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
