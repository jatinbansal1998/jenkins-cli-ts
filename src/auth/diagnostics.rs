//! Which credentials a run would use and whether Jenkins accepts them, for
//! `auth status` and `auth current`.
//!
//! This skips the normal command bootstrap on purpose: a broken setup is the
//! thing being diagnosed, so expected failures are kept in the result rather
//! than raised.

use std::ops::Not;
use std::path::PathBuf;
use std::sync::Arc;

use reqwest::Method;
use serde::Serialize;

use super::keychain::{Keychain, account_for};
use crate::cli::args::GlobalArgs;
use crate::config::env::EnvSnapshot;
use crate::config::file::{ProfileConfig, TokenStorage, read_auth_config};
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::jenkins::http::{
    Http, HttpOptions, Redirects, SendRequest, basic_credentials, header_text, is_html_body,
    sanitize_redirect_location,
};
use crate::logger::Logger;
use crate::secret::Secret;
use crate::session::extra_ca_files;
use crate::util::{normalize_optional_string, normalize_url, parse_http_url};

const AUTH_PROBE_TIMEOUT_MS: u64 = 10_000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialResolution {
    pub profile_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub controller: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_storage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_present: Option<bool>,
    #[serde(skip_serializing_if = "Not::not")]
    pub keychain_read_error: bool,
    /// Never serialized: reports must not carry the token.
    #[serde(skip)]
    pub token: Option<String>,
    /// Only ever reported as an error, never in a success document.
    #[serde(skip)]
    pub problem: Option<CliError>,
}

impl CredentialResolution {
    fn new(profile_label: &str) -> CredentialResolution {
        CredentialResolution {
            profile_label: profile_label.to_string(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProbeKind {
    Authenticated,
    Anonymous,
    Unauthorized,
    Forbidden,
    Redirect,
    #[default]
    UnexpectedResponse,
    Timeout,
    NetworkError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnexpectedReason {
    Html,
    MalformedJson,
    IdentityShape,
    HttpStatus,
}

/// One `whoAmI` request's outcome. Field order is the `--json` order 1.x printed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    pub kind: ProbeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jenkins_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authenticated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anonymous: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jenkins_user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect_location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unexpected_reason: Option<UnexpectedReason>,
}

impl ProbeResult {
    fn bare(kind: ProbeKind) -> ProbeResult {
        ProbeResult {
            kind,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthDiagnostics {
    #[serde(flatten)]
    pub credentials: CredentialResolution,
    pub config_file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe: Option<ProbeResult>,
    pub success: bool,
}

/// Direct flags, then the named profile, then the default profile, then
/// `JENKINS_*` variables: the precedence every command uses.
pub fn resolve_auth_credentials(global: &GlobalArgs, ctx: &Context) -> CredentialResolution {
    let cli_url = normalize_optional_string(global.url.as_deref());
    let cli_user = normalize_optional_string(global.user.as_deref());
    let cli_token = normalize_optional_string(global.token.as_ref().map(Secret::expose));
    let requested_profile = normalize_optional_string(global.profile.as_deref());

    match (cli_url, cli_user, cli_token) {
        (Some(url), Some(user), Some(token)) => return direct_credentials(&url, user, token),
        (url, user, token)
            if global.url.is_some() || global.user.is_some() || global.token.is_some() =>
        {
            return CredentialResolution {
                controller: url
                    .as_deref()
                    .and_then(|u| normalize_controller_url(u).ok()),
                username: user,
                token_storage: Some("Command line".to_string()),
                token_present: Some(token.is_some()),
                problem: Some(CliError::usage(
                    "Incomplete direct Jenkins credentials.",
                    [
                        "Pass --url, --user, and --token together.",
                        "Or omit all three options to use a configured profile or environment credentials.",
                    ],
                )),
                ..CredentialResolution::new("Direct credentials")
            };
        }
        _ => {}
    }

    let config = match read_auth_config(&ctx.paths.config_file()) {
        Ok(config) => config,
        Err(_) => {
            return CredentialResolution {
                problem: Some(CliError::new(
                    ErrorCode::ConfigInvalid,
                    "Unable to read the Jenkins CLI configuration.",
                    "Check the config file format and permissions.",
                )),
                ..CredentialResolution::new(requested_profile.as_deref().unwrap_or("Unknown"))
            };
        }
    };

    let keychain = Keychain::from_env(&ctx.env);
    if let Some(requested) = requested_profile {
        return match config.as_ref().and_then(|c| c.profiles.get(&requested)) {
            Some(profile) => configured_profile(&requested, profile, &keychain),
            None => CredentialResolution {
                problem: Some(CliError::new(
                    ErrorCode::ProfileNotFound,
                    format!("Profile \"{requested}\" is not configured."),
                    [
                        "Run `jenkins-cli auth list` to see configured profiles.".to_string(),
                        format!("Run `jenkins-cli auth login --profile {requested}` to create it."),
                    ],
                )),
                ..CredentialResolution::new(&requested)
            },
        };
    }

    if let Some(config) = &config
        && let Some(name) = config.default_profile_name()
        && let Some(profile) = config.profiles.get(&name)
    {
        return configured_profile(&name, profile, &keychain);
    }
    environment_credentials(&ctx.env)
}

fn direct_credentials(url: &str, username: String, token: String) -> CredentialResolution {
    match normalize_controller_url(url) {
        Ok(controller) => CredentialResolution {
            controller: Some(controller),
            username: Some(username),
            token_storage: Some("Command line".to_string()),
            token_present: Some(true),
            token: Some(token),
            ..CredentialResolution::new("Direct credentials")
        },
        Err(_) => invalid_controller(
            "Direct credentials",
            Some(username),
            "Command line",
            Some(true),
        ),
    }
}

fn configured_profile(
    profile_name: &str,
    profile: &ProfileConfig,
    keychain: &Keychain,
) -> CredentialResolution {
    let in_keychain = profile.token_storage == Some(TokenStorage::Keychain);
    let username = normalize_optional_string(Some(&profile.jenkins_user));
    let Ok(controller) = normalize_controller_url(&profile.jenkins_url) else {
        let storage = if in_keychain {
            "OS secure store"
        } else {
            "Config file"
        };
        let present = (!in_keychain)
            .then(|| normalize_optional_string(Some(profile.jenkins_api_token.expose())).is_some());
        return invalid_controller(profile_name, username, storage, present);
    };
    let mut res = CredentialResolution {
        controller: Some(controller.clone()),
        username,
        ..CredentialResolution::new(profile_name)
    };
    if !in_keychain {
        let token = normalize_optional_string(Some(profile.jenkins_api_token.expose()));
        res.token_storage = Some("Config file".to_string());
        res.token_present = Some(token.is_some());
        res.token = token;
        return res;
    }
    res.token_storage = Some(keychain.label().to_string());
    match account_for(profile_name, &controller)
        .ok()
        .and_then(|acc| keychain.get_token(&acc).ok())
    {
        Some(token) => {
            let token = normalize_optional_string(token.as_deref());
            res.token_present = Some(token.is_some());
            res.token = token;
        }
        None => res.keychain_read_error = true,
    }
    res
}

fn environment_credentials(env: &EnvSnapshot) -> CredentialResolution {
    let raw_url = normalize_optional_string(env.jenkins_url.as_deref());
    let username = normalize_optional_string(env.jenkins_user.as_deref());
    let token = normalize_optional_string(env.jenkins_api_token.as_ref().map(Secret::expose));
    let mut res = CredentialResolution {
        token_storage: Some("Environment variables".to_string()),
        token_present: Some(token.is_some()),
        ..CredentialResolution::new("Environment")
    };
    let Some(raw_url) = raw_url else {
        res.username = username;
        res.problem = Some(CliError::new(
            ErrorCode::CredentialsMissing,
            "Missing JENKINS_URL.",
            "Set JENKINS_URL or run `jenkins-cli auth login`.",
        ));
        return res;
    };
    let Ok(controller) = normalize_controller_url(&raw_url) else {
        return invalid_controller(
            "Environment",
            username,
            "Environment variables",
            Some(token.is_some()),
        );
    };
    res.controller = Some(controller);
    res.token = token;
    if username.is_none() {
        res.problem = Some(CliError::new(
            ErrorCode::CredentialsMissing,
            "Missing JENKINS_USER.",
            "Set JENKINS_USER or run `jenkins-cli auth login`.",
        ));
    } else {
        res.username = username;
    }
    res
}

fn invalid_controller(
    profile_label: &str,
    username: Option<String>,
    token_storage: &str,
    token_present: Option<bool>,
) -> CredentialResolution {
    CredentialResolution {
        username,
        token_storage: Some(token_storage.to_string()),
        token_present,
        problem: Some(CliError::new(
            ErrorCode::ConfigInvalid,
            "The Jenkins controller URL is invalid.",
            "Use a full http:// or https:// Jenkins URL.",
        )),
        ..CredentialResolution::new(profile_label)
    }
}

/// The controller root without credentials, query or fragment.
pub fn normalize_controller_url(value: &str) -> Result<String, CliError> {
    let mut url = parse_http_url(&normalize_url(value)?)?;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// The one read-only Jenkins identity request: `whoAmI/api/json`, manual
/// redirects so an SSO bounce is reported as such, no retry.
pub async fn probe_jenkins_identity(
    controller: &str,
    username: Option<&str>,
    token: Option<&str>,
    logger: Arc<Logger>,
    extra_ca_files: Vec<PathBuf>,
) -> ProbeResult {
    let request_url = format!("{controller}/whoAmI/api/json");
    let mut headers = vec![("Accept".to_string(), "application/json".to_string())];
    if let (Some(username), Some(token)) = (username, token) {
        let encoded = basic_credentials(username, token);
        logger.register_secret(token);
        logger.register_secret(&encoded);
        headers.push(("Authorization".to_string(), format!("Basic {encoded}")));
    }
    let Ok(http) = Http::new(HttpOptions {
        base_url: controller.to_string(),
        user: username.unwrap_or_default().to_string(),
        token: Box::new(|| Ok(String::new())),
        timeout_ms: Some(AUTH_PROBE_TIMEOUT_MS),
        transport_retries: Some(0),
        use_crumb: false,
        extra_ca_files,
        logger,
    }) else {
        return ProbeResult::bare(ProbeKind::NetworkError);
    };
    // One deadline for headers and body: a controller that sends 200 and then stalls still times out.
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(AUTH_PROBE_TIMEOUT_MS);
    let response = match http
        .send(&SendRequest {
            method: Method::GET,
            url: request_url.clone(),
            headers,
            body: None,
            redirects: Redirects::Manual,
            retries: 0,
            context: "check Jenkins authentication".to_string(),
        })
        .await
    {
        Ok(r) => r,
        Err(e) if e.code == ErrorCode::JenkinsTimeout => {
            return ProbeResult::bare(ProbeKind::Timeout);
        }
        Err(_) => return ProbeResult::bare(ProbeKind::NetworkError),
    };

    let status = response.status().as_u16();
    let mut result = ProbeResult {
        http_status: Some(status),
        content_type: normalize_optional_string(
            header_text(response.headers(), "content-type").as_deref(),
        ),
        jenkins_version: normalize_optional_string(
            header_text(response.headers(), "x-jenkins").as_deref(),
        ),
        ..Default::default()
    };
    match status {
        401 => {
            result.kind = ProbeKind::Unauthorized;
            return result;
        }
        403 => {
            result.kind = ProbeKind::Forbidden;
            return result;
        }
        300..=399 => {
            let loc = header_text(response.headers(), "location").unwrap_or_default();
            result.kind = ProbeKind::Redirect;
            result.redirect_location = sanitize_redirect_location(&loc, &request_url);
            return result;
        }
        200 => {}
        _ => {
            result.unexpected_reason = Some(UnexpectedReason::HttpStatus);
            return result;
        }
    }

    let body = match tokio::time::timeout_at(deadline, response.text()).await {
        Ok(Ok(body)) => body,
        Ok(Err(_)) => return ProbeResult::bare(ProbeKind::NetworkError),
        Err(_) => return ProbeResult::bare(ProbeKind::Timeout),
    };
    // Drop a leading BOM: reqwest keeps it, and serde_json rejects it.
    let body = body.strip_prefix('\u{feff}').unwrap_or(&body);
    if is_html(result.content_type.as_deref(), body) {
        result.unexpected_reason = Some(UnexpectedReason::Html);
        return result;
    }
    let Ok(identity) = serde_json::from_str::<serde_json::Value>(body) else {
        result.unexpected_reason = Some(UnexpectedReason::MalformedJson);
        return result;
    };
    // Untyped on purpose: each field is checked for its type independently.
    result.authenticated = identity
        .get("authenticated")
        .and_then(serde_json::Value::as_bool);
    result.anonymous = identity
        .get("anonymous")
        .and_then(serde_json::Value::as_bool);
    result.jenkins_user =
        normalize_optional_string(identity.get("name").and_then(serde_json::Value::as_str));
    if result.authenticated == Some(true)
        && result.anonymous == Some(false)
        && result.jenkins_user.is_some()
    {
        result.kind = ProbeKind::Authenticated;
    } else if result.authenticated == Some(false) && result.anonymous == Some(true) {
        result.kind = ProbeKind::Anonymous;
    } else {
        result.unexpected_reason = Some(UnexpectedReason::IdentityShape);
    }
    result
}

fn is_html(content_type: Option<&str>, body: &str) -> bool {
    is_html_body(content_type.unwrap_or(""), body)
        || body
            .trim_start()
            .to_lowercase()
            .strip_prefix("<!doctype")
            .is_some_and(|r| r.trim_start().starts_with("html"))
}

pub async fn diagnose_authentication(global: &GlobalArgs, ctx: &Context) -> AuthDiagnostics {
    let mut credentials = resolve_auth_credentials(global, ctx);
    let probe = match &credentials.controller {
        Some(controller) => Some(
            probe_jenkins_identity(
                controller,
                credentials.username.as_deref(),
                credentials.token.as_deref(),
                ctx.logger.clone(),
                extra_ca_files(&ctx.env),
            )
            .await,
        ),
        None => None,
    };
    let success = credentials.problem.is_none()
        && !credentials.keychain_read_error
        && credentials.token_present == Some(true)
        && probe
            .as_ref()
            .is_some_and(|p| p.kind == ProbeKind::Authenticated);
    credentials.token = None;
    AuthDiagnostics {
        credentials,
        config_file: ctx.paths.config_file().display().to_string(),
        probe,
        success,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_urls_drop_credentials_query_and_fragment() {
        assert_eq!(
            normalize_controller_url("https://u:p@jenkins.example.com/ci/?x=1#f").unwrap(),
            "https://jenkins.example.com/ci"
        );
        assert!(normalize_controller_url("ftp://jenkins").is_err());
    }

    #[test]
    fn html_detection_matches_doctype_and_html_tags() {
        assert!(is_html(Some("text/HTML; charset=utf-8"), "{}"));
        assert!(is_html(None, "  <!DOCTYPE  html><p>"));
        assert!(is_html(None, "<html>"));
        assert!(!is_html(None, "<htmlish>"));
        assert!(!is_html(None, "{\"name\":\"a\"}"));
    }

    #[test]
    fn the_token_never_reaches_the_json_report() {
        let diagnostics = AuthDiagnostics {
            credentials: CredentialResolution {
                token: Some("secret-token".to_string()),
                ..CredentialResolution::new("work")
            },
            config_file: "/c.json".to_string(),
            probe: None,
            success: false,
        };
        let text = serde_json::to_string(&diagnostics).unwrap();
        assert!(!text.contains("secret-token"));
        assert_eq!(
            text,
            r#"{"profileLabel":"work","configFile":"/c.json","success":false}"#
        );
    }
}
