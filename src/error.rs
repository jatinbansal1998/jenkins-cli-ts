//! Error codes and process exit codes. Both are public contract: `--json`
//! errors carry the code, and the exit status is derived from it, so scripts
//! can branch on either without parsing text. The README documents the exit
//! code table.

use std::panic::Location;

use serde::Serialize;

pub const EXIT_SUCCESS: u8 = 0;
/// The build or operation finished unsuccessfully, or an unclassified error.
pub const EXIT_FAILURE: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_AUTH: u8 = 3;
pub const EXIT_NOT_FOUND: u8 = 4;
pub const EXIT_PROTECTED_PROFILE: u8 = 5;
/// Jenkins could not be reached, timed out, or answered with an error.
pub const EXIT_JENKINS: u8 = 6;
/// The watched build finished UNSTABLE, so scripts can tell it from FAILURE.
pub const EXIT_UNSTABLE: u8 = 7;
/// The watched build, or its queue item, was aborted on the controller.
pub const EXIT_ABORTED: u8 = 8;
/// The watched build finished NOT_BUILT.
pub const EXIT_NOT_BUILT: u8 = 9;
pub const EXIT_TIMEOUT: u8 = 124;
pub const EXIT_INTERRUPTED: u8 = 130;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    InvalidUsage,
    InvalidBuildNumber,
    InvalidBuildSelector,
    InvalidLimit,
    InvalidLogSelector,
    AmbiguousStageSelector,
    CrossControllerUrl,
    JobAmbiguous,
    InputActionAmbiguous,
    InputConfirmationRequired,
    ConfigInvalid,
    /// The file is not a Declarative Pipeline, the only kind Jenkins validates.
    JenkinsfileNotDeclarative,
    /// HTTP 400: Jenkins refused the request as sent, e.g. an invalid parameter value.
    JenkinsBadRequest,

    CredentialsMissing,
    JenkinsAuthError,
    JenkinsLoginRedirect,
    JenkinsCrumbRejected,
    InputPermissionDenied,
    TestReportPermissionDenied,
    ReplayPermissionDenied,

    JenkinsNotFound,
    JobNotFound,
    JobCacheEmpty,
    BuildNotFound,
    NoBuilds,
    NoCompletedBuild,
    NoActiveBuild,
    QueueItemNotFound,
    PipelineStageNotFound,
    FailedStageUnavailable,
    InputNotPending,
    InputActionNotFound,
    InputActionStale,
    TestReportNotFound,
    ArtifactNotFound,
    ProfileNotFound,
    ReplayUnavailable,
    ReplayScriptNotFound,
    /// The controller lacks the Declarative Pipeline plugin's validator.
    LintUnavailable,

    ProfileProtected,

    JenkinsUnreachable,
    JenkinsTimeout,
    JenkinsHttpError,
    JenkinsInvalidResponse,
    PipelineInputInvalidResponse,
    PipelineInputUnsupported,
    PipelineStageLogUnavailable,
    InputActionUrlInvalid,
    InputSubmissionRejected,
    InputOutcomeUnknown,
    ReplayRejected,
    ReplayOutcomeUnknown,
    InputParametersUnknown,
    TestReportTransportError,
    TestReportMalformed,
    TestReportUnavailable,
    ChangesMalformed,
    TimestampMetadataUnavailable,

    InputParametersUnsupported,
    CancelIncomplete,
    ConfigWriteFailed,
    SecureStoreError,
    ArtifactPathUnsafe,
    BrowserFailed,
    UpdateFailed,
    VersionUnsupported,
    UnexpectedError,

    OperationCancelled,
}

impl ErrorCode {
    /// Exhaustive on purpose: a new code does not compile until it has an exit code.
    pub fn exit_code(self) -> u8 {
        use ErrorCode::*;
        match self {
            InvalidUsage
            | InvalidBuildNumber
            | InvalidBuildSelector
            | InvalidLimit
            | InvalidLogSelector
            | AmbiguousStageSelector
            | CrossControllerUrl
            | JobAmbiguous
            | InputActionAmbiguous
            | InputConfirmationRequired
            | ConfigInvalid
            | JenkinsfileNotDeclarative
            | JenkinsBadRequest => EXIT_USAGE,

            CredentialsMissing
            | JenkinsAuthError
            | JenkinsLoginRedirect
            | JenkinsCrumbRejected
            | InputPermissionDenied
            | TestReportPermissionDenied
            | ReplayPermissionDenied => EXIT_AUTH,

            JenkinsNotFound
            | JobNotFound
            | JobCacheEmpty
            | BuildNotFound
            | NoBuilds
            | NoCompletedBuild
            | NoActiveBuild
            | QueueItemNotFound
            | PipelineStageNotFound
            | FailedStageUnavailable
            | InputNotPending
            | InputActionNotFound
            | InputActionStale
            | TestReportNotFound
            | ArtifactNotFound
            | ProfileNotFound
            | ReplayUnavailable
            | ReplayScriptNotFound
            | LintUnavailable => EXIT_NOT_FOUND,

            ProfileProtected => EXIT_PROTECTED_PROFILE,

            JenkinsUnreachable
            | JenkinsTimeout
            | JenkinsHttpError
            | JenkinsInvalidResponse
            | PipelineInputInvalidResponse
            | PipelineInputUnsupported
            | PipelineStageLogUnavailable
            | InputActionUrlInvalid
            | InputSubmissionRejected
            | InputOutcomeUnknown
            | ReplayRejected
            | ReplayOutcomeUnknown
            | InputParametersUnknown
            | TestReportTransportError
            | TestReportMalformed
            | TestReportUnavailable
            | ChangesMalformed
            | TimestampMetadataUnavailable => EXIT_JENKINS,

            InputParametersUnsupported
            | CancelIncomplete
            | ConfigWriteFailed
            | SecureStoreError
            | ArtifactPathUnsafe
            | BrowserFailed
            | UpdateFailed
            | VersionUnsupported
            | UnexpectedError => EXIT_FAILURE,

            OperationCancelled => EXIT_INTERRUPTED,
        }
    }

    /// The wire name, e.g. `INVALID_USAGE`.
    pub fn as_str(self) -> String {
        match serde_json::to_value(self) {
            Ok(serde_json::Value::String(name)) => name,
            _ => format!("{self:?}"),
        }
    }
}

pub fn exit_code_for_build_result(result: &str) -> u8 {
    match result {
        "SUCCESS" => EXIT_SUCCESS,
        "UNSTABLE" => EXIT_UNSTABLE,
        "ABORTED" => EXIT_ABORTED,
        "NOT_BUILT" => EXIT_NOT_BUILT,
        _ => EXIT_FAILURE,
    }
}

/// A job the caller may have meant. `name` is the full display name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobCandidate {
    pub name: String,
    pub url: String,
}

/// Machine-readable context for `--json` consumers. Untagged so each variant
/// serializes to the object shape 1.x emitted, which `--json` consumers parse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ErrorDetails {
    /// Carried by `JENKINS_HTTP_ERROR`.
    HttpStatus {
        #[serde(rename = "httpStatus")]
        http_status: u16,
    },
    /// Carried by `JOB_AMBIGUOUS` and `JOB_NOT_FOUND`.
    Candidates { candidates: Vec<JobCandidate> },
}

/// Structured error with hints for user guidance. `code` sets the exit code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct CliError {
    pub code: ErrorCode,
    pub message: String,
    pub hints: Vec<String>,
    pub details: Option<ErrorDetails>,
    /// What failed underneath. Only the error log shows it.
    pub cause: Option<Box<ErrorCause>>,
    /// Where the error was created. The error log prints it in place of a
    /// stack trace, so a report points at the code that failed.
    pub location: &'static Location<'static>,
}

/// The `cause` of a `CliError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorCause {
    /// A wrapped CLI error, such as a timeout behind a test-report error.
    Cli(CliError),
    /// A library error that has no `CliError` of its own (a reset
    /// connection, a JSON syntax error), as its display text.
    Detail(String),
}

impl CliError {
    #[track_caller]
    pub fn new(code: ErrorCode, message: impl Into<String>, hints: Vec<String>) -> CliError {
        CliError {
            code,
            message: message.into(),
            hints,
            details: None,
            cause: None,
            location: Location::caller(),
        }
    }

    pub fn caused_by(mut self, cause: CliError) -> CliError {
        self.cause = Some(Box::new(ErrorCause::Cli(cause)));
        self
    }

    pub fn caused_by_detail(mut self, detail: impl Into<String>) -> CliError {
        self.cause = Some(Box::new(ErrorCause::Detail(detail.into())));
        self
    }

    pub fn with_details(mut self, details: ErrorDetails) -> CliError {
        self.details = Some(details);
        self
    }

    #[track_caller]
    pub fn usage(message: impl Into<String>, hints: Vec<String>) -> CliError {
        CliError::new(ErrorCode::InvalidUsage, message, hints)
    }

    pub fn exit_code(&self) -> u8 {
        self.code.exit_code()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exit code table captured from the 1.x CLI.
    const TS_EXIT_CODES: &str = include_str!("../tests/fixtures/ts-golden/exit-codes.json");

    #[test]
    fn every_ts_code_maps_to_its_ts_exit_code() {
        let table: Vec<(String, u8)> = serde_json::from_str(TS_EXIT_CODES).unwrap();
        assert_eq!(table.len(), 66);
        for (name, exit) in &table {
            let code: ErrorCode = serde_json::from_value(serde_json::json!(name))
                .unwrap_or_else(|_| panic!("{name} is missing from ErrorCode"));
            assert_eq!(code.exit_code(), *exit, "{name}");
            assert_eq!(code.as_str(), name.as_str());
        }
    }

    #[test]
    fn build_results_map_to_exit_codes() {
        assert_eq!(exit_code_for_build_result("SUCCESS"), 0);
        assert_eq!(exit_code_for_build_result("UNSTABLE"), 7);
        assert_eq!(exit_code_for_build_result("ABORTED"), 8);
        assert_eq!(exit_code_for_build_result("NOT_BUILT"), 9);
        assert_eq!(exit_code_for_build_result("FAILURE"), 1);
    }

    #[test]
    fn details_serialize_like_ts() {
        let http = ErrorDetails::HttpStatus { http_status: 502 };
        assert_eq!(
            serde_json::to_string(&http).unwrap(),
            r#"{"httpStatus":502}"#
        );
        let candidates = ErrorDetails::Candidates {
            candidates: vec![JobCandidate {
                name: "api".to_string(),
                url: "https://ci/job/api/".to_string(),
            }],
        };
        assert_eq!(
            serde_json::to_string(&candidates).unwrap(),
            r#"{"candidates":[{"name":"api","url":"https://ci/job/api/"}]}"#
        );
    }
}
