//! HTTP transport for the Jenkins API: authentication, header deadlines,
//! transport retries, CSRF crumbs and the error mapping every command shows.
//!
//! Write rules (AGENTS.md, plan §3): a non-idempotent POST (trigger a build,
//! create an item, submit an input, replay) commits on the server even when
//! the response is lost, so it is never transport retried. That is why
//! [`WriteKind`] has no default: every POST names which kind it is.

use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::Utc;
use regex::Regex;
use reqwest::header::HeaderMap;
use reqwest::{Method, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::{CliError, ErrorCode, ErrorDetails};
use crate::logger::{Logger, iso};
use crate::util::lock_mutex;

const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_TRANSPORT_RETRIES: u32 = 1;
const RETRY_DELAY_MIN_MS: u64 = 200;
const RETRY_JITTER_MS: u64 = 300;
const MAX_ERROR_DETAIL_CHARS: usize = 2_000;
const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    NonIdempotent,
    Idempotent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redirects {
    Follow,
    Manual,
}

pub type TokenSource = Box<dyn Fn() -> Result<String, CliError> + Send + Sync>;

pub struct HttpOptions {
    pub base_url: String,
    pub user: String,
    pub token: TokenSource,
    pub timeout_ms: Option<u64>,
    pub transport_retries: Option<u64>,
    pub use_crumb: bool,
    pub extra_ca_files: Vec<PathBuf>,
    pub logger: Arc<Logger>,
}

#[derive(Deserialize)]
struct CrumbResponse {
    #[serde(rename = "crumbRequestField")]
    field: Option<String>,
    crumb: Option<String>,
}

#[derive(Clone)]
struct Crumb {
    field: String,
    value: String,
}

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

    pub fn body(mut self, body: impl Into<String>) -> Self {
        self.body = Some(body.into());
        self
    }

    pub fn content_type(mut self, ct: impl Into<String>) -> Self {
        self.content_type = Some(ct.into());
        self
    }

    pub fn manual_redirects(mut self) -> Self {
        self.redirects = Redirects::Manual;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionKind {
    HttpError,
    Redirect,
    HtmlPage,
}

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

pub fn sanitize_redirect_location(location: &str, request_url: &str) -> Option<String> {
    if location.is_empty() {
        return None;
    }
    let resolved = url::Url::parse(request_url).ok()?.join(location).ok()?;
    matches!(resolved.scheme(), "http" | "https").then(|| {
        format!(
            "{}{}",
            resolved.origin().ascii_serialization(),
            resolved.path()
        )
    })
}

pub struct SendRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub redirects: Redirects,
    pub retries: u32,
    pub context: String,
}

impl Http {
    pub fn new(options: HttpOptions) -> Result<Http, CliError> {
        let certs = load_extra_certificates(&options.extra_ca_files);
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
            follow: build_client(reqwest::redirect::Policy::limited(20), &certs)?,
            manual: build_client(reqwest::redirect::Policy::none(), &certs)?,
            logger: options.logger,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn default_retries(&self) -> u32 {
        self.transport_retries
    }

    pub fn api_token(&self) -> Result<String, CliError> {
        let mut cached = lock_mutex(&self.token);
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
        Ok(format!(
            "Basic {}",
            basic_credentials(&self.user, &self.api_token()?)
        ))
    }

    pub fn json_headers(&self) -> Result<Vec<(String, String)>, CliError> {
        self.auth_headers(Some("application/json"))
    }

    pub(crate) fn auth_headers(
        &self,
        accept: Option<&str>,
    ) -> Result<Vec<(String, String)>, CliError> {
        let mut headers = vec![("Authorization".to_string(), self.authorization()?)];
        if let Some(accept) = accept {
            headers.push(("Accept".to_string(), accept.to_string()));
        }
        Ok(headers)
    }

    /// Sends one request with a header-only deadline and `retries` transport retries.
    pub async fn send(&self, req: &SendRequest) -> Result<Response, CliError> {
        let mut retries_left = req.retries;
        loop {
            self.log_request(&req.method, &req.url, &req.headers, req.body.is_some());
            let client = match req.redirects {
                Redirects::Follow => &self.follow,
                Redirects::Manual => &self.manual,
            };
            let mut builder = client.request(req.method.clone(), &req.url);
            for (k, v) in &req.headers {
                builder = builder.header(k.as_str(), v.as_str());
            }
            if let Some(body) = &req.body {
                builder = builder.body(body.clone());
            }
            match tokio::time::timeout(self.timeout, builder.send()).await {
                Ok(Ok(response)) => {
                    self.log_response(&req.method, &req.url, &response);
                    return Ok(response);
                }
                Ok(Err(_)) if retries_left > 0 => {
                    retries_left -= 1;
                    tokio::time::sleep(retry_delay()).await;
                }
                Ok(Err(error)) => {
                    let detail = error_chain(&error);
                    self.log_network_error(&req.method, &req.url, &detail);
                    return Err(CliError::new(
                        ErrorCode::JenkinsUnreachable,
                        format!("Network error while trying to {}.", req.context),
                        format!(
                            "Check your network and that {} is reachable.",
                            self.base_url
                        ),
                    )
                    .caused_by_detail(format!("reqwest::Error: {detail}")));
                }
                Err(elapsed) => {
                    self.log_network_error(&req.method, &req.url, "TIMEOUT");
                    return Err(self.timeout_error(&req.context, elapsed));
                }
            }
        }
    }

    pub(crate) async fn request_raw(
        &self,
        method: Method,
        url: &str,
        accept: Option<&str>,
        redirects: Redirects,
        retries: u32,
        context: &str,
    ) -> Result<Response, CliError> {
        self.send(&SendRequest {
            method,
            url: url.to_string(),
            headers: self.auth_headers(accept)?,
            body: None,
            redirects,
            retries,
            context: context.to_string(),
        })
        .await
    }

    pub async fn get(&self, url: &str, context: &str) -> Result<Response, CliError> {
        self.request_raw(
            Method::GET,
            url,
            Some("application/json"),
            Redirects::Follow,
            self.transport_retries,
            context,
        )
        .await
    }

    pub async fn get_once(&self, url: &str, context: &str) -> Result<Response, CliError> {
        self.request_raw(
            Method::GET,
            url,
            Some("application/json"),
            Redirects::Follow,
            0,
            context,
        )
        .await
    }

    pub async fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        context: &str,
    ) -> Result<T, CliError> {
        let response = self
            .expect_ok(self.get(url, context).await?, context)
            .await?;
        read_json(response, context).await
    }

    pub(crate) async fn try_get_json_once<T: DeserializeOwned>(
        &self,
        url: &str,
        context: &str,
    ) -> Option<T> {
        let response = self.get_once(url, context).await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        read_json(response, context).await.ok()
    }

    pub(crate) async fn expect_ok(
        &self,
        response: Response,
        context: &str,
    ) -> Result<Response, CliError> {
        if !response.status().is_success() {
            return Err(self.http_error(response, context).await);
        }
        Ok(response)
    }

    /// POST with CSRF crumb; retries once on 403 with a fresh crumb.
    pub async fn post(&self, request: &PostRequest, kind: WriteKind) -> Result<Response, CliError> {
        let retries = match kind {
            WriteKind::NonIdempotent => 0,
            WriteKind::Idempotent => self.transport_retries,
        };
        for attempt in 0..=1 {
            let mut headers = self.auth_headers(None)?;
            if request.body.is_some() {
                headers.push((
                    "Content-Type".to_string(),
                    request
                        .content_type
                        .clone()
                        .unwrap_or_else(|| FORM_CONTENT_TYPE.to_string()),
                ));
            }
            if self.use_crumb
                && let Some(crumb) = self.crumb().await?
            {
                headers.push((crumb.field, crumb.value));
            }
            let response = self
                .send(&SendRequest {
                    method: Method::POST,
                    url: request.url.clone(),
                    headers,
                    body: request.body.clone(),
                    redirects: request.redirects,
                    retries,
                    context: request.context.clone(),
                })
                .await?;
            if response.status() == StatusCode::FORBIDDEN && attempt == 0 && self.use_crumb {
                *lock_mutex(&self.crumb) = None;
                continue;
            }
            return Ok(response);
        }
        unreachable!()
    }

    pub async fn post_idempotent_ok(&self, request: &PostRequest) -> Result<(), CliError> {
        self.expect_ok(
            self.post(request, WriteKind::Idempotent).await?,
            &request.context,
        )
        .await
        .map(drop)
    }

    /// Single-shot non-idempotent POST with one deadline spanning headers and body.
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
        let mut request = PostRequest::new(url, context).manual_redirects();
        request.body = body;
        let deadline = tokio::time::Instant::now() + self.timeout;
        let response =
            match tokio::time::timeout_at(deadline, self.post(&request, WriteKind::NonIdempotent))
                .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return Ok(PostSubmission::Unconfirmed { reason: e.message }),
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
        let code = status.as_u16();
        let context = &request.context;
        if status.is_redirection() {
            let location = header_text(response.headers(), "location");
            if let (Some(expected), Some(loc)) = (success_redirect, location.as_deref())
                && url_path(loc, Some(&request.url)) == url_path(expected, None)
            {
                return PostSubmission::Accepted;
            }
            return PostSubmission::Rejected {
                http_status: code,
                kind: RejectionKind::Redirect,
                detail: Some(
                    location.map_or_else(|| "redirected".into(), |l| format!("redirected to {l}")),
                ),
            };
        }
        if status.is_success() {
            let ct = content_type_lower(response.headers());
            let body = match tokio::time::timeout_at(deadline, response.text()).await {
                Ok(Ok(b)) => b,
                other => {
                    let why = match other {
                        Ok(Err(e)) => error_chain(&e),
                        Err(_) => {
                            format!("body did not finish within {}ms", self.timeout.as_millis())
                        }
                        _ => unreachable!(),
                    };
                    return PostSubmission::Unconfirmed {
                        reason: format!(
                            "the HTTP {code} response body could not be read while trying to {context} ({why})"
                        ),
                    };
                }
            };
            if success_redirect.is_some() || is_html_body(&ct, &body) {
                return PostSubmission::Rejected {
                    http_status: code,
                    kind: RejectionKind::HtmlPage,
                    detail: Some(if success_redirect.is_some() {
                        "received a page instead of a redirect to the job".into()
                    } else {
                        "received an HTML page instead of a Jenkins response".into()
                    }),
                };
            }
            return PostSubmission::Accepted;
        }
        let detail = read_error_detail_until(response, Some(deadline)).await;
        if is_gateway_error(code) {
            return PostSubmission::Unconfirmed {
                reason: http_error_message(code, context, detail.as_deref()),
            };
        }
        PostSubmission::Rejected {
            http_status: code,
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
        if let Some(crumb) = lock_mutex(&self.crumb).clone() {
            return Ok(Some(crumb));
        }
        tokio::time::timeout(self.timeout, self.fetch_crumb())
            .await
            .map_err(|elapsed| self.timeout_error("fetch crumb", elapsed))?
    }

    async fn fetch_crumb(&self) -> Result<Option<Crumb>, CliError> {
        let response = self
            .get(
                &join_url(&self.base_url, "crumbIssuer/api/json"),
                "fetch crumb",
            )
            .await?;
        let status = response.status();
        if matches!(status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) {
            return Ok(None);
        }
        let data: CrumbResponse = read_json(
            self.expect_ok(response, "fetch crumb").await?,
            "fetch crumb",
        )
        .await?;
        let (Some(field), Some(value)) = (
            data.field.filter(|f| !f.is_empty()),
            data.crumb.filter(|c| !c.is_empty()),
        ) else {
            return Ok(None);
        };
        self.logger.register_secret(&value);
        let crumb = Crumb { field, value };
        *lock_mutex(&self.crumb) = Some(crumb.clone());
        Ok(Some(crumb))
    }

    pub async fn http_error(&self, response: Response, context: &str) -> CliError {
        let status = response.status().as_u16();
        let detail = read_error_detail_until(response, None).await;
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
        let now = Utc::now();
        let mut lines = vec![
            format!("[{}] REQUEST {method} {url}", iso(now)),
            headers_block(headers.iter().map(|(k, v)| (k.as_str(), v.clone()))),
        ];
        if has_body {
            lines.push("Body:\n  <omitted>".to_string());
        }
        self.logger.log_api(&lines, now);
    }

    fn log_response(&self, method: &Method, url: &str, response: &Response) {
        if !self.logger.is_debug() {
            return;
        }
        let now = Utc::now();
        let status = response.status().as_u16();
        let head = if response.status().is_success() {
            format!("[{}] RESPONSE {method} {url} -> {status}", iso(now))
        } else {
            format!("[{}] ERROR {method} {url} -> HTTP {status}", iso(now))
        };
        let headers = headers_block(response.headers().iter().map(|(name, value)| {
            let raw = String::from_utf8_lossy(value.as_bytes());
            let text = if name.as_str() == "location" {
                sanitize_redirect_location(&raw, url).unwrap_or_else(|| "<omitted>".into())
            } else {
                raw.into_owned()
            };
            (name.as_str(), text)
        }));
        self.logger.log_api(&[head, headers], now);
    }

    fn log_network_error(&self, method: &Method, url: &str, error: &str) {
        if !self.logger.is_debug() {
            return;
        }
        let now = Utc::now();
        self.logger.log_api(
            &[format!(
                "[{}] NETWORK_ERROR {method} {url} -> {error}",
                iso(now)
            )],
            now,
        );
    }
}

fn build_client(
    policy: reqwest::redirect::Policy,
    certs: &[reqwest::Certificate],
) -> Result<reqwest::Client, CliError> {
    reqwest::Client::builder()
        .redirect(policy)
        .user_agent(format!("jenkins-cli/{}", crate::cli::VERSION))
        .tls_certs_merge(certs.iter().cloned())
        .build()
        .map_err(|e| {
            CliError::new(
                ErrorCode::UnexpectedError,
                format!("Unable to set up HTTPS: {}", error_chain(&e)),
                (),
            )
        })
}

fn load_extra_certificates(files: &[PathBuf]) -> Vec<reqwest::Certificate> {
    files
        .iter()
        .filter_map(|p| std::fs::read(p).ok())
        .filter_map(|pem| reqwest::Certificate::from_pem_bundle(&pem).ok())
        .flatten()
        .collect()
}

pub fn basic_credentials(user: &str, token: &str) -> String {
    STANDARD.encode(format!("{user}:{token}"))
}

fn retry_delay() -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    Duration::from_millis(RETRY_DELAY_MIN_MS + h.finish() % RETRY_JITTER_MS)
}

pub fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = vec![error.to_string()];
    let mut source = error.source();
    while let Some(cause) = source {
        parts.push(cause.to_string());
        source = cause.source();
    }
    parts.join(": ")
}

fn headers_block<'a>(headers: impl Iterator<Item = (&'a str, String)>) -> String {
    let lines: Vec<String> = headers
        .map(|(name, value)| {
            let low = name.to_lowercase();
            let secret = matches!(low.as_str(), "authorization" | "cookie" | "set-cookie")
                || low.contains("crumb");
            format!("  {name}: {}", if secret { "<redacted>" } else { &value })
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
        "Jenkins or a proxy in front of it probably sent the request to a login page. Check credentials with `auth status`.",
    )
}

pub fn is_gateway_error(status: u16) -> bool {
    matches!(status, 502..=504)
}

pub fn is_jenkins_unavailable(error: &CliError) -> bool {
    matches!(error.details, Some(ErrorDetails::HttpStatus { http_status }) if is_gateway_error(http_status))
        || error.code == ErrorCode::JenkinsUnreachable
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
        Some(d) => format!("Jenkins returned HTTP {status} while trying to {context}: {d}"),
        None => format!("Jenkins returned HTTP {status} while trying to {context}."),
    }
}

pub fn http_status_error(status: u16, context: &str, detail: Option<&str>) -> CliError {
    let message = http_error_message(status, context, detail);
    match status {
        401 | 403 => CliError::new(ErrorCode::JenkinsAuthError, message, ()),
        404 if is_build_resource_context(context) => {
            CliError::new(ErrorCode::BuildNotFound, message, ())
        }
        404 => CliError::new(ErrorCode::JenkinsNotFound, message, ()),
        400 => CliError::new(ErrorCode::JenkinsBadRequest, message, ()),
        _ => CliError::new(ErrorCode::JenkinsHttpError, message, ()).with_details(
            ErrorDetails::HttpStatus {
                http_status: status,
            },
        ),
    }
}

pub(crate) fn invalid_json_error(context: &str) -> CliError {
    CliError::new(
        ErrorCode::JenkinsInvalidResponse,
        format!("Invalid JSON response while trying to {context}."),
        "Try again, or verify your Jenkins server is healthy.",
    )
}

pub async fn read_json<T: DeserializeOwned>(
    response: Response,
    context: &str,
) -> Result<T, CliError> {
    let bytes = response.bytes().await.map_err(|e| {
        invalid_json_error(context).caused_by_detail(format!("reqwest::Error: {}", error_chain(&e)))
    })?;
    serde_json::from_slice(&bytes).map_err(|e| {
        invalid_json_error(context).caused_by_detail(format!("serde_json::Error: {e}"))
    })
}

pub fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
}

fn content_type_lower(headers: &HeaderMap) -> String {
    header_text(headers, "content-type")
        .unwrap_or_default()
        .to_lowercase()
}

pub fn is_html_body(content_type: &str, body: &str) -> bool {
    if content_type.to_ascii_lowercase().contains("text/html") {
        return true;
    }
    let start = body.trim_start().to_lowercase();
    start
        .strip_prefix("<!doctype")
        .is_some_and(|r| r.starts_with(char::is_whitespace) && r.trim_start().starts_with("html"))
        || start
            .strip_prefix("<html")
            .is_some_and(|r| r.starts_with(|c: char| c.is_whitespace() || c == '>'))
}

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

pub fn join_url(dir: &str, path: &str) -> String {
    let base = if dir.ends_with('/') {
        dir.to_string()
    } else {
        format!("{dir}/")
    };
    url::Url::parse(&base)
        .and_then(|b| b.join(path))
        .map_or_else(|_| format!("{base}{path}"), Into::into)
}

async fn read_error_detail_until(
    response: Response,
    deadline: Option<tokio::time::Instant>,
) -> Option<String> {
    if let Some(detail) = header_text(response.headers(), "x-error")
        .filter(|s| !s.trim().is_empty())
        .map(|s| truncate_error_detail(s.trim()))
    {
        return Some(detail);
    }
    let ct = content_type_lower(response.headers());
    let body = match deadline {
        Some(d) => tokio::time::timeout_at(d, response.text())
            .await
            .ok()?
            .ok()?,
        None => response.text().await.unwrap_or_default(),
    };
    error_detail_from_body(&ct, &body)
}

pub fn error_detail_from_body(content_type: &str, body: &str) -> Option<String> {
    if body.trim().is_empty() {
        return None;
    }
    if content_type.contains("json")
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(body)
    {
        return Some(truncate_error_detail(&v.to_string()));
    }
    let norm = normalize_error_body(body);
    (!norm.is_empty()).then(|| truncate_error_detail(&norm))
}

fn normalize_error_body(body: &str) -> String {
    static CODE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<style\b[^>]*>.*?</style>|<script\b[^>]*>.*?</script>").unwrap()
    });
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
    static MESSAGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\bMESSAGE:\s*(.+?)(?:\s+(?:SERVLET|URI|STATUS):|$)").unwrap()
    });
    let body = match body.find("<div id=\"main-panel\"") {
        Some(start) => {
            let panel = &body[start..];
            &panel[..panel.find("<footer").unwrap_or(panel.len())]
        }
        None => body,
    };
    let readable = decode_basic_html_entities(&TAG.replace_all(&CODE.replace_all(body, " "), " "));
    let readable = readable.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(m) = MESSAGE.captures(&readable).and_then(|c| c.get(1)) {
        let msg = m.as_str().trim();
        if !msg.is_empty() {
            return msg.to_string();
        }
    }
    readable
}

fn decode_basic_html_entities(value: &str) -> String {
    static ENTITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)&(?:nbsp|quot|#39|apos|lt|gt|amp);").unwrap());
    ENTITY
        .replace_all(value, |c: &regex::Captures| {
            match c[0].to_lowercase().as_str() {
                "&nbsp;" => " ",
                "&quot;" => "\"",
                "&#39;" | "&apos;" => "'",
                "&lt;" => "<",
                "&gt;" => ">",
                _ => "&",
            }
        })
        .into_owned()
}

pub fn truncate_error_detail(value: &str) -> String {
    let safe: String = console::strip_ansi_codes(value)
        .chars()
        .filter(|&c| matches!(c, '\t' | '\n' | '\r') || (c >= ' ' && c != '\u{7f}'))
        .collect();
    truncate_with_ellipsis(&safe, MAX_ERROR_DETAIL_CHARS)
}

pub(crate) fn truncate_with_ellipsis(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut cut: String = value.chars().take(max_chars - 1).collect();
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
