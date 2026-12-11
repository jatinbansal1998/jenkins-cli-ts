//! HTTP transport for the Jenkins API: authentication, header deadlines,
//! transport retries, CSRF crumbs and the error mapping every command shows.
//! Ported from `fetchWithTimeout`, `sendPostWithCrumbRetry`, `getCrumb`,
//! `requestJson`, `submitOnce`/`sendOnce` and `raiseHttpError` in
//! `src/jenkins/client.ts`.
//!
//! Write rules (AGENTS.md, plan §3): a non-idempotent POST (trigger a build,
//! create an item, submit an input, replay) commits on the server even when
//! the response is lost, so it is never transport retried. That is why
//! [`WriteKind`] has no default: every POST names which kind it is.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::Utc;
use reqwest::header::HeaderMap;
use reqwest::{Method, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::{CliError, ErrorCode, ErrorDetails};
use crate::logger::{Logger, iso};

const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_TRANSPORT_RETRIES: u32 = 1;
/// Transport retries wait 200-500 ms; jitter spreads out concurrent callers.
const RETRY_DELAY_MIN_MS: u64 = 200;
const RETRY_JITTER_MS: u64 = 300;
const MAX_ERROR_DETAIL_CHARS: usize = 2_000;
const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";

/// Whether a POST may be resent after a transport failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    /// Commits on the server even if the response is lost: never retried.
    NonIdempotent,
    /// Safe to resend (stop a build, cancel a queue item, save config.xml).
    Idempotent,
}

/// Which reqwest client sends the request. reqwest fixes the redirect
/// policy per client, so the transport holds one of each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redirects {
    Follow,
    /// A 3xx comes back as the response. Used where a redirect means an SSO
    /// page intercepted the call, and for POSTs whose crumb header must not
    /// be replayed to another URL.
    Manual,
}

/// Looks the API token up on first use, so commands served from the cache
/// never unlock the OS keychain.
pub type TokenSource = Box<dyn Fn() -> Result<String, CliError> + Send + Sync>;

pub struct HttpOptions {
    pub base_url: String,
    pub user: String,
    pub token: TokenSource,
    pub timeout_ms: Option<u64>,
    pub transport_retries: Option<u64>,
    pub use_crumb: bool,
    /// PEM bundles trusted on top of the OS store (`SSL_CERT_FILE`,
    /// `NODE_EXTRA_CA_CERTS`).
    pub extra_ca_files: Vec<PathBuf>,
    pub logger: Arc<Logger>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct CrumbResponse {
    #[serde(rename = "crumbRequestField")]
    field: Option<String>,
    crumb: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Crumb {
    field: String,
    value: String,
}

/// One POST. `body` is sent as-is with `content_type` (form encoding when
/// unset).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostRequest {
    pub url: String,
    pub context: String,
    pub body: Option<String>,
    pub content_type: Option<String>,
    pub redirects: Redirects,
}

impl PostRequest {
    pub fn new(url: impl Into<String>, context: impl Into<String>) -> PostRequest {
        PostRequest {
            url: url.into(),
            context: context.into(),
            body: None,
            content_type: None,
            redirects: Redirects::Follow,
        }
    }
}

/// Why a single-shot POST was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionKind {
    HttpError,
    Redirect,
    HtmlPage,
}

/// Evidence from one POST that must never be resent. `Rejected` means
/// Jenkins (or something in front of it) answered without committing;
/// `Unconfirmed` means the request may have been applied but the response
/// proves nothing either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostSubmission {
    Accepted,
    Rejected {
        http_status: u16,
        detail: Option<String>,
        kind: RejectionKind,
    },
    Unconfirmed {
        reason: String,
    },
}

pub struct Http {
    base_url: String,
    user: String,
    token_source: TokenSource,
    token: Mutex<Option<String>>,
    timeout: Duration,
    transport_retries: u32,
    use_crumb: bool,
    crumb: Mutex<Option<Crumb>>,
    follow: reqwest::Client,
    manual: reqwest::Client,
    logger: Arc<Logger>,
}

/// `location` resolved against the request, reduced to origin and path;
/// `None` for anything but http(s).
pub fn sanitize_redirect_location(location: &str, request_url: &str) -> Option<String> {
    if location.is_empty() {
        return None;
    }
    let base = url::Url::parse(request_url).ok()?;
    let resolved = base.join(location).ok()?;
    if resolved.scheme() != "http" && resolved.scheme() != "https" {
        return None;
    }
    Some(format!(
        "{}{}",
        resolved.origin().ascii_serialization(),
        resolved.path()
    ))
}

/// Everything [`Http::send`] needs for one exchange.
pub struct SendRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub redirects: Redirects,
    pub retries: u32,
    /// Finishes "while trying to ..." in error messages.
    pub context: String,
}

impl Http {
    pub fn new(options: HttpOptions) -> Result<Http, CliError> {
        let certificates = load_extra_certificates(&options.extra_ca_files);
        let follow = build_client(reqwest::redirect::Policy::limited(20), &certificates)?;
        let manual = build_client(reqwest::redirect::Policy::none(), &certificates)?;
        Ok(Http {
            base_url: options.base_url,
            user: options.user,
            token_source: options.token,
            token: Mutex::new(None),
            timeout: Duration::from_millis(options.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS)),
            transport_retries: options
                .transport_retries
                .map_or(DEFAULT_TRANSPORT_RETRIES, |n| {
                    n.min(u64::from(u32::MAX)) as u32
                }),
            use_crumb: options.use_crumb,
            crumb: Mutex::new(None),
            follow,
            manual,
            logger: options.logger,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn default_retries(&self) -> u32 {
        self.transport_retries
    }

    /// Resolves the token once and registers it, and its Basic credential,
    /// for redaction before anything can be logged.
    pub fn api_token(&self) -> Result<String, CliError> {
        let mut cached = self
            .token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(token) = cached.as_ref() {
            return Ok(token.clone());
        }
        let token = (self.token_source)()?;
        self.logger.register_secret(&token);
        self.logger
            .register_secret(&basic_credentials(&self.user, &token));
        *cached = Some(token.clone());
        Ok(token)
    }

    pub(crate) fn authorization(&self) -> Result<String, CliError> {
        let token = self.api_token()?;
        Ok(format!("Basic {}", basic_credentials(&self.user, &token)))
    }

    /// `Authorization` plus `Accept: application/json`, the TS `authHeaders`.
    pub fn json_headers(&self) -> Result<Vec<(String, String)>, CliError> {
        Ok(vec![
            ("Authorization".to_string(), self.authorization()?),
            ("Accept".to_string(), "application/json".to_string()),
        ])
    }

    /// One request with a deadline on the response headers only, so a long
    /// body (a followed log, an artifact) is never cut off. Network errors
    /// are retried `retries` times; a timeout is not, since a server that
    /// missed the deadline once will likely miss it again, and an HTTP status
    /// never is.
    pub async fn send(&self, request: &SendRequest) -> Result<Response, CliError> {
        let SendRequest {
            method,
            url,
            headers,
            body,
            redirects,
            retries,
            context,
        } = request;
        let url = url.as_str();
        let mut retries_left = *retries;
        loop {
            self.log_request(method, url, headers, body.is_some());
            let client = match redirects {
                Redirects::Follow => &self.follow,
                Redirects::Manual => &self.manual,
            };
            let mut builder = client.request(method.clone(), url);
            for (name, value) in headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            if let Some(body) = body {
                builder = builder.body(body.clone());
            }
            match tokio::time::timeout(self.timeout, builder.send()).await {
                Ok(Ok(response)) => {
                    self.log_response(method, url, &response);
                    return Ok(response);
                }
                Ok(Err(error)) => {
                    if retries_left > 0 {
                        retries_left -= 1;
                        tokio::time::sleep(retry_delay()).await;
                        continue;
                    }
                    let detail = error_chain(&error);
                    self.log_network_error(method, url, &detail);
                    return Err(CliError::new(
                        ErrorCode::JenkinsUnreachable,
                        format!("Network error while trying to {context}."),
                        vec![format!(
                            "Check your network and that {} is reachable.",
                            self.base_url
                        )],
                    )
                    .caused_by_detail(format!("reqwest::Error: {detail}")));
                }
                Err(elapsed) => {
                    self.log_network_error(method, url, "TIMEOUT");
                    return Err(self.timeout_error(context, elapsed));
                }
            }
        }
    }

    /// GET with the JSON headers and the default retries.
    pub async fn get(&self, url: &str, context: &str) -> Result<Response, CliError> {
        let headers = self.json_headers()?;
        self.send(&SendRequest {
            method: Method::GET,
            url: url.to_string(),
            headers,
            body: None,
            redirects: Redirects::Follow,
            retries: self.transport_retries,
            context: context.to_string(),
        })
        .await
    }

    /// GET with the JSON headers and no transport retry, for reads that
    /// already fall back gracefully or are expensive to repeat.
    pub async fn get_once(&self, url: &str, context: &str) -> Result<Response, CliError> {
        let headers = self.json_headers()?;
        self.send(&SendRequest {
            method: Method::GET,
            url: url.to_string(),
            headers,
            body: None,
            redirects: Redirects::Follow,
            retries: 0,
            context: context.to_string(),
        })
        .await
    }

    /// GET that must answer 2xx with JSON of shape `T` (the TS `requestJson`).
    pub async fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        context: &str,
    ) -> Result<T, CliError> {
        let response = self.get(url, context).await?;
        if !response.status().is_success() {
            return Err(self.http_error(response, context).await);
        }
        read_json(response, context).await
    }

    /// POST with the crumb, retrying once with a fresh crumb on 403 (a 403
    /// means Jenkins rejected the request, so nothing was committed).
    pub async fn post(&self, request: &PostRequest, kind: WriteKind) -> Result<Response, CliError> {
        let retries = match kind {
            WriteKind::NonIdempotent => 0,
            WriteKind::Idempotent => self.transport_retries,
        };
        let mut attempt = 0;
        loop {
            let crumb = if self.use_crumb {
                self.crumb().await?
            } else {
                None
            };
            let mut headers = vec![("Authorization".to_string(), self.authorization()?)];
            if request.body.is_some() {
                headers.push((
                    "Content-Type".to_string(),
                    request
                        .content_type
                        .clone()
                        .unwrap_or_else(|| FORM_CONTENT_TYPE.to_string()),
                ));
            }
            if let Some(crumb) = crumb {
                headers.push((crumb.field, crumb.value));
            }
            let response = self
                .send(&SendRequest {
                    method: Method::POST,
                    url: request.url.to_string(),
                    headers,
                    body: request.body.clone(),
                    redirects: request.redirects,
                    retries,
                    context: request.context.to_string(),
                })
                .await?;
            if response.status() == StatusCode::FORBIDDEN && attempt == 0 && self.use_crumb {
                attempt += 1;
                self.clear_crumb();
                continue;
            }
            return Ok(response);
        }
    }

    /// An idempotent POST that must succeed, the TS `postWithCrumb`. The
    /// name keeps the write rule visible where it is called: only writes that
    /// are safe to resend (stop a build, cancel a queue item) may use it.
    pub async fn post_idempotent_ok(&self, request: &PostRequest) -> Result<(), CliError> {
        let response = self.post(request, WriteKind::Idempotent).await?;
        if !response.status().is_success() {
            return Err(self.http_error(response, &request.context).await);
        }
        Ok(())
    }

    /// Sends a POST that must never be resent and classifies the evidence.
    /// One deadline covers headers and body: a proxy that stalls the body
    /// must not hang the command. The token and crumb are fetched first so
    /// their failures are plain errors rather than an unconfirmed submission.
    /// Success is a non-HTML 2xx, or with `success_redirect`, a redirect to
    /// that URL.
    pub async fn submit_once(
        &self,
        url: &str,
        context: &str,
        body: Option<String>,
        success_redirect: Option<&str>,
    ) -> Result<PostSubmission, CliError> {
        self.api_token()?;
        if self.use_crumb {
            self.crumb().await?;
        }
        let request = PostRequest {
            url: url.to_string(),
            context: context.to_string(),
            body,
            content_type: None,
            // Following a redirect would replay the crumb header elsewhere
            // and turn the POST into a GET.
            redirects: Redirects::Manual,
        };
        let deadline = tokio::time::Instant::now() + self.timeout;
        // Headers that miss the deadline are a timeout like any other
        // request's, not a body that did not finish.
        let response =
            match tokio::time::timeout_at(deadline, self.post(&request, WriteKind::NonIdempotent))
                .await
            {
                Ok(Ok(response)) => response,
                Ok(Err(error)) => {
                    return Ok(PostSubmission::Unconfirmed {
                        reason: error.message,
                    });
                }
                Err(elapsed) => {
                    return Ok(PostSubmission::Unconfirmed {
                        reason: self.timeout_error(context, elapsed).message,
                    });
                }
            };
        Ok(self
            .classify_submission(response, &request, success_redirect, deadline)
            .await)
    }

    async fn classify_submission(
        &self,
        response: Response,
        request: &PostRequest,
        success_redirect: Option<&str>,
        deadline: tokio::time::Instant,
    ) -> PostSubmission {
        let status = response.status();
        let context = &request.context;
        if status.is_redirection() {
            let location = header_text(response.headers(), "location");
            if let (Some(expected), Some(location)) = (success_redirect, location.as_deref())
                && url_path(location, Some(&request.url)) == url_path(expected, None)
            {
                return PostSubmission::Accepted;
            }
            return PostSubmission::Rejected {
                http_status: status.as_u16(),
                kind: RejectionKind::Redirect,
                detail: Some(match location {
                    Some(location) => format!("redirected to {location}"),
                    None => "redirected".to_string(),
                }),
            };
        }
        if status.is_success() {
            let content_type = header_text(response.headers(), "content-type")
                .unwrap_or_default()
                .to_lowercase();
            // An HTML page with 2xx is an SSO/login proxy that swallowed the
            // request, or a Jenkins error page. A body that cannot be read is
            // not evidence of anything.
            let body = match tokio::time::timeout_at(deadline, response.text()).await {
                Ok(Ok(body)) => body,
                Ok(Err(error)) => {
                    return PostSubmission::Unconfirmed {
                        reason: format!(
                            "the HTTP {} response body could not be read while trying to {context} ({})",
                            status.as_u16(),
                            error_chain(&error)
                        ),
                    };
                }
                Err(_elapsed) => {
                    return PostSubmission::Unconfirmed {
                        reason: format!(
                            "the HTTP {} response body could not be read while trying to {context} (body did not finish within {}ms)",
                            status.as_u16(),
                            self.timeout.as_millis()
                        ),
                    };
                }
            };
            // Where Jenkins answers success with a redirect, any page is from
            // something in front of it.
            if success_redirect.is_some() || is_html_body(&content_type, &body) {
                return PostSubmission::Rejected {
                    http_status: status.as_u16(),
                    kind: RejectionKind::HtmlPage,
                    detail: Some(if success_redirect.is_some() {
                        "received a page instead of a redirect to the job".to_string()
                    } else {
                        "received an HTML page instead of a Jenkins response".to_string()
                    }),
                };
            }
            return PostSubmission::Accepted;
        }
        // The status already says what happened; an error body that stalls
        // past the deadline only loses its detail.
        let detail = match x_error_detail(response.headers()) {
            Some(detail) => Some(detail),
            None => {
                let content_type = header_text(response.headers(), "content-type")
                    .unwrap_or_default()
                    .to_lowercase();
                match tokio::time::timeout_at(deadline, response.text()).await {
                    Ok(Ok(body)) => error_detail_from_body(&content_type, &body),
                    _ => None,
                }
            }
        };
        if is_gateway_error(status.as_u16()) {
            // A gateway can lose Jenkins' reply after Jenkins committed the
            // POST, so its error is not evidence of rejection.
            return PostSubmission::Unconfirmed {
                reason: http_error_message(status.as_u16(), context, detail.as_deref()),
            };
        }
        PostSubmission::Rejected {
            http_status: status.as_u16(),
            kind: RejectionKind::HttpError,
            detail,
        }
    }

    fn timeout_error(&self, context: &str, elapsed: tokio::time::error::Elapsed) -> CliError {
        CliError::new(
            ErrorCode::JenkinsTimeout,
            format!(
                "Request timed out while trying to {context}: Jenkins did not respond within {}ms.",
                self.timeout.as_millis()
            ),
            timeout_hints(&self.base_url),
        )
        .caused_by_detail(format!("tokio::time::error::Elapsed: {elapsed}"))
    }

    async fn crumb(&self) -> Result<Option<Crumb>, CliError> {
        if let Some(crumb) = self.cached_crumb() {
            return Ok(Some(crumb));
        }
        // The body read is bounded too (TS bounded only the headers): a
        // controller that stalls the crumb JSON would otherwise hang the
        // write before anything was sent.
        tokio::time::timeout(self.timeout, self.fetch_crumb())
            .await
            .map_err(|elapsed| self.timeout_error("fetch crumb", elapsed))?
    }

    async fn fetch_crumb(&self) -> Result<Option<Crumb>, CliError> {
        let url = join_url(&self.base_url, "crumbIssuer/api/json");
        let response = self.get(&url, "fetch crumb").await?;
        let status = response.status();
        if !status.is_success() {
            if status == StatusCode::NOT_FOUND || status == StatusCode::FORBIDDEN {
                return Ok(None);
            }
            return Err(self.http_error(response, "fetch crumb").await);
        }
        let data: CrumbResponse = read_json(response, "fetch crumb").await?;
        let (Some(field), Some(value)) = (
            data.field.filter(|f| !f.is_empty()),
            data.crumb.filter(|c| !c.is_empty()),
        ) else {
            return Ok(None);
        };
        let crumb = Crumb { field, value };
        self.logger.register_secret(&crumb.value);
        *self
            .crumb
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(crumb.clone());
        Ok(Some(crumb))
    }

    fn cached_crumb(&self) -> Option<Crumb> {
        self.crumb
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn clear_crumb(&self) {
        *self
            .crumb
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// The error for a non-2xx response, with Jenkins' own explanation.
    pub async fn http_error(&self, response: Response, context: &str) -> CliError {
        let status = response.status().as_u16();
        let detail = read_error_detail(response).await;
        http_status_error(status, context, detail.as_deref())
    }

    fn log_request(
        &self,
        method: &Method,
        url: &str,
        headers: &[(String, String)],
        has_body: bool,
    ) {
        if !self.logger.is_debug() {
            return;
        }
        let mut lines = vec![format!("[{}] REQUEST {method} {url}", iso(Utc::now()))];
        lines.push(headers_block(
            headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        ));
        if has_body {
            lines.push("Body:\n  <omitted>".to_string());
        }
        self.logger.log_api(&lines, Utc::now());
    }

    fn log_response(&self, method: &Method, url: &str, response: &Response) {
        if !self.logger.is_debug() {
            return;
        }
        let status = response.status().as_u16();
        let head = if response.status().is_success() {
            format!("[{}] RESPONSE {method} {url} -> {status}", iso(Utc::now()))
        } else {
            format!(
                "[{}] ERROR {method} {url} -> HTTP {status}",
                iso(Utc::now())
            )
        };
        let headers = headers_block(response.headers().iter().map(|(name, value)| {
            let text = String::from_utf8_lossy(value.as_bytes()).to_string();
            // An SSO redirect's query can carry one-time state; keep the route only.
            let text = if name.as_str() == "location" {
                sanitize_redirect_location(&text, url).unwrap_or_else(|| "<omitted>".to_string())
            } else {
                text
            };
            (name.as_str().to_string(), text)
        }));
        self.logger.log_api(&[head, headers], Utc::now());
    }

    fn log_network_error(&self, method: &Method, url: &str, error: &str) {
        self.logger.log_api(
            &[format!(
                "[{}] NETWORK_ERROR {method} {url} -> {error}",
                iso(Utc::now())
            )],
            Utc::now(),
        );
    }
}

fn build_client(
    policy: reqwest::redirect::Policy,
    certificates: &[reqwest::Certificate],
) -> Result<reqwest::Client, CliError> {
    reqwest::Client::builder()
        .redirect(policy)
        .user_agent(format!("jenkins-cli/{}", crate::cli::VERSION))
        .tls_certs_merge(certificates.iter().cloned())
        .build()
        .map_err(|error| {
            CliError::new(
                ErrorCode::UnexpectedError,
                format!("Unable to set up HTTPS: {}", error_chain(&error)),
                vec![],
            )
        })
}

/// Bun honored `NODE_EXTRA_CA_CERTS`, and OpenSSL tools `SSL_CERT_FILE`;
/// both stay trusted so nobody's setup breaks (plan R4). An unreadable file
/// is skipped: the OS store may still be enough.
fn load_extra_certificates(files: &[PathBuf]) -> Vec<reqwest::Certificate> {
    files
        .iter()
        .filter_map(|path| std::fs::read(path).ok())
        .filter_map(|pem| reqwest::Certificate::from_pem_bundle(&pem).ok())
        .flatten()
        .collect()
}

pub fn basic_credentials(user: &str, token: &str) -> String {
    STANDARD.encode(format!("{user}:{token}"))
}

fn retry_delay() -> Duration {
    Duration::from_millis(RETRY_DELAY_MIN_MS + random_below(RETRY_JITTER_MS))
}

/// Jitter only needs to differ between processes, so the std hasher's
/// per-process random keys are enough; no RNG dependency.
fn random_below(bound: u64) -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default(),
    );
    hasher.finish() % bound.max(1)
}

/// reqwest's top-level message hides the cause ("error sending request");
/// the chain names it (connection refused, certificate unknown).
pub fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = vec![error.to_string()];
    let mut source = error.source();
    while let Some(cause) = source {
        parts.push(cause.to_string());
        source = cause.source();
    }
    parts.join(": ")
}

fn headers_block(headers: impl Iterator<Item = (String, String)>) -> String {
    let lines: Vec<String> = headers
        .map(|(name, value)| {
            let lower = name.to_lowercase();
            let redacted = matches!(lower.as_str(), "authorization" | "cookie" | "set-cookie")
                || lower.contains("crumb");
            format!("  {name}: {}", if redacted { "<redacted>" } else { &value })
        })
        .collect();
    if lines.is_empty() {
        String::new()
    } else {
        format!("Headers:\n{}", lines.join("\n"))
    }
}

pub fn timeout_hints(base_url: &str) -> Vec<String> {
    vec![
        format!("Check your network and that {base_url} is reachable."),
        "For a slow controller, raise the limit with --timeout or JENKINS_TIMEOUT_MS.".to_string(),
    ]
}

pub fn login_redirect_error(context: &str) -> CliError {
    CliError::new(
        ErrorCode::JenkinsLoginRedirect,
        format!(
            "The Jenkins API request was redirected to another page while trying to {context}."
        ),
        vec!["Jenkins or a proxy in front of it probably sent the request to a login page. Check credentials with `auth status`.".to_string()],
    )
}

pub fn is_gateway_error(status: u16) -> bool {
    matches!(status, 502..=504)
}

/// Whether an error means Jenkins could not answer for now, as while the
/// controller restarts, rather than that it rejected the request. A timeout
/// stays an error: a hung Jenkins is not one that is restarting.
pub fn is_jenkins_unavailable(error: &CliError) -> bool {
    if let Some(ErrorDetails::HttpStatus { http_status }) = error.details {
        return is_gateway_error(http_status);
    }
    error.code == ErrorCode::JenkinsUnreachable
}

fn is_build_resource_context(context: &str) -> bool {
    matches!(
        context,
        "fetch build status"
            | "fetch build changes"
            | "fetch build logs"
            | "list build artifacts"
            | "stop build"
    ) || context.starts_with("download artifact ")
}

fn http_error_message(status: u16, context: &str, detail: Option<&str>) -> String {
    match detail {
        Some(detail) => {
            format!("Jenkins returned HTTP {status} while trying to {context}: {detail}")
        }
        None => format!("Jenkins returned HTTP {status} while trying to {context}."),
    }
}

/// Maps an HTTP status to the error code scripts branch on.
pub fn http_status_error(status: u16, context: &str, detail: Option<&str>) -> CliError {
    let message = http_error_message(status, context, detail);
    let code = match status {
        401 | 403 => ErrorCode::JenkinsAuthError,
        404 if is_build_resource_context(context) => ErrorCode::BuildNotFound,
        404 => ErrorCode::JenkinsNotFound,
        400 => ErrorCode::JenkinsBadRequest,
        _ => {
            return CliError::new(ErrorCode::JenkinsHttpError, message, vec![]).with_details(
                ErrorDetails::HttpStatus {
                    http_status: status,
                },
            );
        }
    };
    CliError::new(code, message, vec![])
}

pub async fn read_json<T: DeserializeOwned>(
    response: Response,
    context: &str,
) -> Result<T, CliError> {
    let invalid = |detail: String| {
        CliError::new(
            ErrorCode::JenkinsInvalidResponse,
            format!("Invalid JSON response while trying to {context}."),
            vec!["Try again, or verify your Jenkins server is healthy.".to_string()],
        )
        .caused_by_detail(detail)
    };
    let bytes = response
        .bytes()
        .await
        .map_err(|error| invalid(format!("reqwest::Error: {}", error_chain(&error))))?;
    serde_json::from_slice(&bytes).map_err(|error| invalid(format!("serde_json::Error: {error}")))
}

pub fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).to_string())
}

pub fn is_html_body(content_type: &str, body: &str) -> bool {
    if content_type.contains("text/html") {
        return true;
    }
    let start = body.trim_start().to_lowercase();
    if let Some(rest) = start.strip_prefix("<!doctype")
        && rest.starts_with(char::is_whitespace)
        && rest.trim_start().starts_with("html")
    {
        return true;
    }
    start
        .strip_prefix("<html")
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_whitespace() || c == '>'))
}

/// The path of `value` resolved against `base`, with a trailing slash, for
/// comparing job and redirect URLs without their host spelling. Jenkins
/// redirects to `job/x/` while the CLI often holds `job/x`.
pub fn url_path(value: &str, base: Option<&str>) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    let parsed = match base {
        Some(base) => url::Url::parse(base).ok()?.join(value).ok()?,
        None => url::Url::parse(value).ok()?,
    };
    let path = parsed.path();
    Some(if path.ends_with('/') {
        path.to_string()
    } else {
        format!("{path}/")
    })
}

/// `new URL(path, dir)` where `dir` gets a trailing slash first.
pub fn join_url(dir: &str, path: &str) -> String {
    let base = if dir.ends_with('/') {
        dir.to_string()
    } else {
        format!("{dir}/")
    };
    match url::Url::parse(&base).and_then(|base| base.join(path)) {
        Ok(url) => url.to_string(),
        Err(_) => format!("{base}{path}"),
    }
}

/// Jenkins' explanation for an error response: the `X-Error` header, a JSON
/// body, or readable text from an HTML page, made safe for a terminal.
pub async fn read_error_detail(response: Response) -> Option<String> {
    if let Some(detail) = x_error_detail(response.headers()) {
        return Some(detail);
    }
    let content_type = header_text(response.headers(), "content-type")
        .unwrap_or_default()
        .to_lowercase();
    let body = response.text().await.unwrap_or_default();
    error_detail_from_body(&content_type, &body)
}

fn x_error_detail(headers: &HeaderMap) -> Option<String> {
    header_text(headers, "x-error")
        .filter(|x_error| !x_error.trim().is_empty())
        .map(|x_error| truncate_error_detail(x_error.trim()))
}

pub fn error_detail_from_body(content_type: &str, body: &str) -> Option<String> {
    if body.trim().is_empty() {
        return None;
    }
    if content_type.contains("json")
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(body)
    {
        return Some(truncate_error_detail(&value.to_string()));
    }
    let normalized = normalize_error_body(body);
    if normalized.is_empty() {
        None
    } else {
        Some(truncate_error_detail(&normalized))
    }
}

fn normalize_error_body(body: &str) -> String {
    use std::sync::LazyLock;
    static STYLE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?is)<style\b[^>]*>.*?</style>").unwrap());
    static SCRIPT: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?is)<script\b[^>]*>.*?</script>").unwrap());
    static TAG: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"<[^>]+>").unwrap());
    static SPACE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\s+").unwrap());
    static MESSAGE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)\bMESSAGE:\s*").unwrap());
    static MESSAGE_END: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)\s+(?:SERVLET|URI|STATUS):").unwrap());

    // A Jenkins page wraps its message in the whole layout (header, search,
    // user menu, footer); only the main panel says what went wrong.
    let body = match body.find("<div id=\"main-panel\"") {
        Some(start) => {
            let panel = &body[start..];
            &panel[..panel.find("<footer").unwrap_or(panel.len())]
        }
        None => body,
    };
    let without_code = SCRIPT
        .replace_all(&STYLE.replace_all(body, " "), " ")
        .to_string();
    let readable = decode_basic_html_entities(&TAG.replace_all(&without_code, " "));
    let readable = SPACE.replace_all(&readable, " ").trim().to_string();
    // Jetty's error page: "MESSAGE: <text> SERVLET: ... URI: ... STATUS: ...".
    if let Some(found) = MESSAGE.find(&readable) {
        let rest = &readable[found.end()..];
        let first_len = rest.chars().next().map_or(0, char::len_utf8);
        let end = MESSAGE_END
            .find_at(rest, first_len)
            .map_or(rest.len(), |m| m.start());
        let message = rest[..end].trim();
        if !message.is_empty() {
            return message.to_string();
        }
    }
    readable
}

fn decode_basic_html_entities(value: &str) -> String {
    use std::sync::LazyLock;
    static ENTITY: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)&(?:nbsp|quot|#39|apos|lt|gt|amp);").unwrap());
    // One pass gives the TS result: it decodes `&amp;` last, so `&amp;lt;`
    // stays `&lt;` there too.
    ENTITY
        .replace_all(value, |caps: &regex::Captures| {
            match caps[0].to_lowercase().as_str() {
                "&nbsp;" => " ",
                "&quot;" => "\"",
                "&#39;" | "&apos;" => "'",
                "&lt;" => "<",
                "&gt;" => ">",
                _ => "&",
            }
            .to_string()
        })
        .to_string()
}

/// Strips ANSI sequences and control characters (keeping tab, newline and
/// carriage return) so a hostile body cannot drive the terminal, then caps
/// the length.
pub fn truncate_error_detail(value: &str) -> String {
    let stripped = console::strip_ansi_codes(value);
    let safe: String = stripped
        .chars()
        .filter(|&c| c == '\t' || c == '\n' || c == '\r' || (c >= ' ' && c != '\u{7f}'))
        .collect();
    if safe.chars().count() <= MAX_ERROR_DETAIL_CHARS {
        return safe;
    }
    let mut cut: String = safe.chars().take(MAX_ERROR_DETAIL_CHARS - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_codes_map_like_ts() {
        let auth = http_status_error(403, "fetch jobs", None);
        assert_eq!(auth.code, ErrorCode::JenkinsAuthError);
        assert_eq!(
            auth.message,
            "Jenkins returned HTTP 403 while trying to fetch jobs."
        );
        assert_eq!(
            http_status_error(404, "fetch build status", None).code,
            ErrorCode::BuildNotFound
        );
        assert_eq!(
            http_status_error(404, "download artifact a.txt", None).code,
            ErrorCode::BuildNotFound
        );
        assert_eq!(
            http_status_error(404, "fetch jobs", None).code,
            ErrorCode::JenkinsNotFound
        );
        let bad = http_status_error(400, "trigger build", Some("Nope"));
        assert_eq!(bad.code, ErrorCode::JenkinsBadRequest);
        assert_eq!(
            bad.message,
            "Jenkins returned HTTP 400 while trying to trigger build: Nope"
        );
        let other = http_status_error(502, "fetch jobs", None);
        assert_eq!(other.code, ErrorCode::JenkinsHttpError);
        assert_eq!(
            other.details,
            Some(ErrorDetails::HttpStatus { http_status: 502 })
        );
        assert!(is_jenkins_unavailable(&other));
        assert!(!is_jenkins_unavailable(&http_status_error(500, "x", None)));
    }

    #[test]
    fn error_detail_reads_jetty_pages_and_json() {
        let page = "<html><head><style>p{}</style><script>x()</script></head><body><h2>HTTP ERROR 500 boom</h2><table><tr><th>URI:</th><td>/job/x/</td></tr><tr><th>STATUS:</th><td>500</td></tr><tr><th>MESSAGE:</th><td>Something &amp; broke</td></tr><tr><th>SERVLET:</th><td>Stapler</td></tr></table></body></html>";
        assert_eq!(
            error_detail_from_body("text/html", page).as_deref(),
            Some("Something & broke")
        );
        assert_eq!(
            error_detail_from_body("application/json", "{ \"a\" : 1 }").as_deref(),
            Some("{\"a\":1}")
        );
        assert_eq!(error_detail_from_body("text/plain", "  \n"), None);
        assert_eq!(
            error_detail_from_body("text/plain", "<p>Hello&nbsp;<b>there</b></p>").as_deref(),
            Some("Hello there")
        );
    }

    #[test]
    fn error_detail_is_terminal_safe_and_capped() {
        assert_eq!(truncate_error_detail("a\u{1b}[31mred\u{7}\tb"), "ared\tb");
        let long = "x".repeat(2_500);
        let cut = truncate_error_detail(&long);
        assert_eq!(cut.chars().count(), 2_000);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn html_bodies_are_detected() {
        assert!(is_html_body("text/html;charset=utf-8", "{}"));
        assert!(is_html_body("", "  <!DOCTYPE html><p>"));
        assert!(is_html_body("", "<html lang=en>"));
        assert!(!is_html_body("application/json", "{\"html\":1}"));
        assert!(!is_html_body("", "<htmlx>"));
    }

    #[test]
    fn urls_join_like_whatwg() {
        assert_eq!(
            join_url("https://ci/job/a", "api/json"),
            "https://ci/job/a/api/json"
        );
        assert_eq!(
            url_path("/job/a/", Some("https://ci/job/a/build")).as_deref(),
            Some("/job/a/")
        );
    }
}
