//! Which credentials a run would use and whether Jenkins accepts them, for
//! `auth status` and `auth current`. Ported from `src/auth-diagnostics.ts`.
//!
//! This skips the normal command bootstrap on purpose: a broken setup is the
//! thing being diagnosed, so expected failures are kept in the result rather
//! than raised.

use std::path::PathBuf;
use std::sync::Arc;

use reqwest::Method;
use serde::Serialize;

use super::keychain::{Keychain, account_for};
use crate::config::env::EnvSnapshot;
use crate::config::file::{JenkinsConfig, ProfileConfig, TokenStorage, read_auth_config};
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::jenkins::http::{
    Http, HttpOptions, Redirects, SendRequest, basic_credentials, header_text,
    sanitize_redirect_location,
};
use crate::logger::Logger;
use crate::secret::Secret;
use crate::session::extra_ca_files;
use crate::util::{normalize_optional_string, normalize_url};

const AUTH_PROBE_TIMEOUT_MS: u64 = 10_000;

/// The `--profile`/`--url`/`--user`/`--token` flags as passed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthOptions {
    pub profile: Option<String>,
    pub url: Option<String>,
    pub user: Option<String>,
    pub api_token: Option<String>,
}

impl AuthOptions {
    fn has_direct_flag(&self) -> bool {
        self.url.is_some() || self.user.is_some() || self.api_token.is_some()
    }
}

/// Why the credentials cannot even be tried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialProblem {
    pub code: ErrorCode,
    pub message: String,
    pub hints: Vec<String>,
}

impl CredentialProblem {
    pub fn to_error(&self) -> CliError {
        CliError::new(self.code, self.message.clone(), self.hints.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub keychain_read_error: bool,
    /// Never serialized: reports must not carry the token.
    #[serde(skip)]
    pub token: Option<String>,
    /// Only ever reported as an error, never in a success document.
    #[serde(skip)]
    pub problem: Option<CredentialProblem>,
}

impl CredentialResolution {
    fn new(profile_label: &str) -> CredentialResolution {
        CredentialResolution {
            profile_label: profile_label.to_string(),
            controller: None,
            username: None,
            token_storage: None,
            token_present: None,
            keychain_read_error: false,
            token: None,
            problem: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProbeKind {
    Authenticated,
    Anonymous,
    Unauthorized,
    Forbidden,
    Redirect,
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

/// One `whoAmI` request's outcome. Field order follows the TS object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
            http_status: None,
            content_type: None,
            jenkins_version: None,
            authenticated: None,
            anonymous: None,
            jenkins_user: None,
            redirect_location: None,
            unexpected_reason: None,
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
pub fn resolve_auth_credentials(options: &AuthOptions, ctx: &Context) -> CredentialResolution {
    let cli_url = normalize_optional_string(options.url.as_deref());
    let cli_user = normalize_optional_string(options.user.as_deref());
    let cli_token = normalize_optional_string(options.api_token.as_deref());
    let requested_profile = normalize_optional_string(options.profile.as_deref());

    match (cli_url, cli_user, cli_token) {
        (Some(url), Some(user), Some(token)) => return direct_credentials(&url, user, token),
        (url, user, token) if options.has_direct_flag() => {
            return CredentialResolution {
                controller: url.as_deref().and_then(|url| normalize_controller_url(url).ok()),
                username: user,
                token_storage: Some("Command line".to_string()),
                token_present: Some(token.is_some()),
                problem: Some(CredentialProblem {
                    code: ErrorCode::InvalidUsage,
                    message: "Incomplete direct Jenkins credentials.".to_string(),
                    hints: vec![
                        "Pass --url, --user, and --token together.".to_string(),
                        "Or omit all three options to use a configured profile or environment credentials.".to_string(),
                    ],
                }),
                ..CredentialResolution::new("Direct credentials")
            };
        }
        _ => {}
    }

    let config: Option<JenkinsConfig> = match read_auth_config(&ctx.paths.config_file()) {
        Ok(config) => config,
        Err(_) => {
            return CredentialResolution {
                problem: Some(CredentialProblem {
                    code: ErrorCode::ConfigInvalid,
                    message: "Unable to read the Jenkins CLI configuration.".to_string(),
                    hints: vec!["Check the config file format and permissions.".to_string()],
                }),
                ..CredentialResolution::new(requested_profile.as_deref().unwrap_or("Unknown"))
            };
        }
    };

    if let Some(requested) = requested_profile {
        let Some(profile) = config
            .as_ref()
            .and_then(|config| config.profiles.get(&requested))
        else {
            return CredentialResolution {
                problem: Some(CredentialProblem {
                    code: ErrorCode::ProfileNotFound,
                    message: format!("Profile \"{requested}\" is not configured."),
                    hints: vec![
                        "Run `jenkins-cli auth list` to see configured profiles.".to_string(),
                        format!("Run `jenkins-cli auth login --profile {requested}` to create it."),
                    ],
                }),
                ..CredentialResolution::new(&requested)
            };
        };
        return configured_profile(&requested, profile, &Keychain::from_env(&ctx.env));
    }

    if let Some(config) = &config
        && let Some(name) = config.default_profile_name()
        && let Some(profile) = config.profiles.get(&name)
    {
        return configured_profile(&name, profile, &Keychain::from_env(&ctx.env));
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
        return invalid_controller(
            profile_name,
            username,
            if in_keychain {
                "OS secure store"
            } else {
                "Config file"
            },
            if in_keychain {
                None
            } else {
                Some(normalize_optional_string(Some(profile.jenkins_api_token.expose())).is_some())
            },
        );
    };
    if !in_keychain {
        let token = normalize_optional_string(Some(profile.jenkins_api_token.expose()));
        return CredentialResolution {
            controller: Some(controller),
            username,
            token_storage: Some("Config file".to_string()),
            token_present: Some(token.is_some()),
            token,
            ..CredentialResolution::new(profile_name)
        };
    }

    let label = keychain.label().to_string();
    let read = account_for(profile_name, &controller)
        .map_err(|_| ())
        .and_then(|account| keychain.get_token(&account).map_err(|_| ()));
    match read {
        Ok(token) => {
            let token = normalize_optional_string(token.as_deref());
            CredentialResolution {
                controller: Some(controller),
                username,
                token_storage: Some(label),
                token_present: Some(token.is_some()),
                token,
                ..CredentialResolution::new(profile_name)
            }
        }
        Err(()) => CredentialResolution {
            controller: Some(controller),
            username,
            token_storage: Some(label),
            keychain_read_error: true,
            ..CredentialResolution::new(profile_name)
        },
    }
}

fn environment_credentials(env: &EnvSnapshot) -> CredentialResolution {
    let raw_url = normalize_optional_string(env.jenkins_url.as_deref());
    let username = normalize_optional_string(env.jenkins_user.as_deref());
    let token = normalize_optional_string(env.jenkins_api_token.as_ref().map(Secret::expose));
    let base = CredentialResolution {
        token_storage: Some("Environment variables".to_string()),
        token_present: Some(token.is_some()),
        ..CredentialResolution::new("Environment")
    };
    let Some(raw_url) = raw_url else {
        return CredentialResolution {
            username,
            problem: Some(CredentialProblem {
                code: ErrorCode::CredentialsMissing,
                message: "Missing JENKINS_URL.".to_string(),
                hints: vec!["Set JENKINS_URL or run `jenkins-cli auth login`.".to_string()],
            }),
            ..base
        };
    };
    let Ok(controller) = normalize_controller_url(&raw_url) else {
        return invalid_controller(
            "Environment",
            username,
            "Environment variables",
            Some(token.is_some()),
        );
    };
    if username.is_none() {
        return CredentialResolution {
            controller: Some(controller),
            token,
            problem: Some(CredentialProblem {
                code: ErrorCode::CredentialsMissing,
                message: "Missing JENKINS_USER.".to_string(),
                hints: vec!["Set JENKINS_USER or run `jenkins-cli auth login`.".to_string()],
            }),
            ..base
        };
    }
    CredentialResolution {
        controller: Some(controller),
        username,
        token,
        ..base
    }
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
        problem: Some(CredentialProblem {
            code: ErrorCode::ConfigInvalid,
            message: "The Jenkins controller URL is invalid.".to_string(),
            hints: vec!["Use a full http:// or https:// Jenkins URL.".to_string()],
        }),
        ..CredentialResolution::new(profile_label)
    }
}

/// The controller root without credentials, query or fragment.
pub fn normalize_controller_url(value: &str) -> Result<String, CliError> {
    let normalized = normalize_url(value)?;
    let mut url = url::Url::parse(&normalized)
        .map_err(|_| CliError::new(ErrorCode::ConfigInvalid, "Invalid JENKINS_URL.", vec![]))?;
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
    let http = match Http::new(HttpOptions {
        base_url: controller.to_string(),
        user: username.unwrap_or_default().to_string(),
        token: Box::new(|| Ok(String::new())),
        timeout_ms: Some(AUTH_PROBE_TIMEOUT_MS),
        transport_retries: Some(0),
        use_crumb: false,
        extra_ca_files,
        logger,
    }) {
        Ok(http) => http,
        Err(_) => return ProbeResult::bare(ProbeKind::NetworkError),
    };
    // One deadline for headers and body, as TS kept its abort timer running
    // through `response.text()`: a controller that sends 200 and then stalls
    // must still end as a timeout.
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(AUTH_PROBE_TIMEOUT_MS);
    let sent = http
        .send(&SendRequest {
            method: Method::GET,
            url: request_url.clone(),
            headers,
            body: None,
            redirects: Redirects::Manual,
            retries: 0,
            context: "check Jenkins authentication".to_string(),
        })
        .await;
    let response = match sent {
        Ok(response) => response,
        Err(error) if error.code == ErrorCode::JenkinsTimeout => {
            return ProbeResult::bare(ProbeKind::Timeout);
        }
        Err(_) => return ProbeResult::bare(ProbeKind::NetworkError),
    };

    let status = response.status().as_u16();
    let common = ProbeResult {
        http_status: Some(status),
        content_type: normalize_optional_string(
            header_text(response.headers(), "content-type").as_deref(),
        ),
        jenkins_version: normalize_optional_string(
            header_text(response.headers(), "x-jenkins").as_deref(),
        ),
        ..ProbeResult::bare(ProbeKind::UnexpectedResponse)
    };
    match status {
        401 => {
            return ProbeResult {
                kind: ProbeKind::Unauthorized,
                ..common
            };
        }
        403 => {
            return ProbeResult {
                kind: ProbeKind::Forbidden,
                ..common
            };
        }
        300..=399 => {
            let location = header_text(response.headers(), "location").unwrap_or_default();
            return ProbeResult {
                kind: ProbeKind::Redirect,
                redirect_location: sanitize_redirect_location(&location, &request_url),
                ..common
            };
        }
        200 => {}
        _ => {
            return ProbeResult {
                unexpected_reason: Some(UnexpectedReason::HttpStatus),
                ..common
            };
        }
    }

    let body = match tokio::time::timeout_at(deadline, response.text()).await {
        Ok(Ok(body)) => body,
        Ok(Err(_)) => return ProbeResult::bare(ProbeKind::NetworkError),
        Err(_) => return ProbeResult::bare(ProbeKind::Timeout),
    };
    // TS `response.text()` decodes as UTF-8, which drops a leading BOM;
    // reqwest keeps it, and serde_json rejects it.
    let body = body.strip_prefix('\u{feff}').unwrap_or(&body);
    if is_html(common.content_type.as_deref(), body) {
        return ProbeResult {
            unexpected_reason: Some(UnexpectedReason::Html),
            ..common
        };
    }
    let Ok(identity) = serde_json::from_str::<serde_json::Value>(body) else {
        return ProbeResult {
            unexpected_reason: Some(UnexpectedReason::MalformedJson),
            ..common
        };
    };
    // Untyped on purpose: each field is checked for its type independently,
    // and a wrong type is a finding to report, not a parse failure.
    let authenticated = identity
        .get("authenticated")
        .and_then(serde_json::Value::as_bool);
    let anonymous = identity
        .get("anonymous")
        .and_then(serde_json::Value::as_bool);
    let jenkins_user =
        normalize_optional_string(identity.get("name").and_then(serde_json::Value::as_str));
    let with_fields = ProbeResult {
        authenticated,
        anonymous,
        jenkins_user: jenkins_user.clone(),
        ..common
    };
    if authenticated == Some(true) && anonymous == Some(false) && jenkins_user.is_some() {
        return ProbeResult {
            kind: ProbeKind::Authenticated,
            ..with_fields
        };
    }
    if authenticated == Some(false) && anonymous == Some(true) {
        return ProbeResult {
            kind: ProbeKind::Anonymous,
            ..with_fields
        };
    }
    ProbeResult {
        unexpected_reason: Some(UnexpectedReason::IdentityShape),
        ..with_fields
    }
}

fn is_html(content_type: Option<&str>, body: &str) -> bool {
    if content_type.is_some_and(|value| value.to_lowercase().contains("text/html")) {
        return true;
    }
    let start = body.trim_start().to_lowercase();
    start.starts_with("<!doctype") && start["<!doctype".len()..].trim_start().starts_with("html")
        || start.starts_with("<html")
            && start[5..]
                .chars()
                .next()
                .is_some_and(|next| next == '>' || next.is_whitespace())
}

pub async fn diagnose_authentication(options: &AuthOptions, ctx: &Context) -> AuthDiagnostics {
    let credentials = resolve_auth_credentials(options, ctx);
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
            .is_some_and(|probe| probe.kind == ProbeKind::Authenticated);
    AuthDiagnostics {
        credentials: CredentialResolution {
            token: None,
            ..credentials
        },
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
