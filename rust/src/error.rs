//! Error codes and process exit codes. Both are public contract: `--json`
//! errors carry the code, and the exit status is derived from it, so scripts
//! can branch on either without parsing text. Ported from `src/error-codes.ts`
//! and `CliError` in `src/cli.ts`; the README documents the exit code table.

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
            | ReplayScriptNotFound => EXIT_NOT_FOUND,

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
/// serializes to the same object shape the TS CLI emits.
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
}

impl CliError {
    pub fn new(code: ErrorCode, message: impl Into<String>, hints: Vec<String>) -> CliError {
        CliError {
            code,
            message: message.into(),
            hints,
            details: None,
        }
    }

    pub fn with_details(mut self, details: ErrorDetails) -> CliError {
        self.details = Some(details);
        self
    }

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

    /// The full `ERROR_EXIT_CODES` table from `src/error-codes.ts`, by wire name.
    const TS_EXIT_CODES: &[(&str, u8)] = &[
        ("INVALID_USAGE", 2),
        ("INVALID_BUILD_NUMBER", 2),
        ("INVALID_BUILD_SELECTOR", 2),
        ("INVALID_LIMIT", 2),
        ("INVALID_LOG_SELECTOR", 2),
        ("AMBIGUOUS_STAGE_SELECTOR", 2),
        ("CROSS_CONTROLLER_URL", 2),
        ("JOB_AMBIGUOUS", 2),
        ("INPUT_ACTION_AMBIGUOUS", 2),
        ("INPUT_CONFIRMATION_REQUIRED", 2),
        ("CONFIG_INVALID", 2),
        ("JENKINS_BAD_REQUEST", 2),
        ("CREDENTIALS_MISSING", 3),
        ("JENKINS_AUTH_ERROR", 3),
        ("JENKINS_LOGIN_REDIRECT", 3),
        ("JENKINS_CRUMB_REJECTED", 3),
        ("INPUT_PERMISSION_DENIED", 3),
        ("TEST_REPORT_PERMISSION_DENIED", 3),
        ("REPLAY_PERMISSION_DENIED", 3),
        ("JENKINS_NOT_FOUND", 4),
        ("JOB_NOT_FOUND", 4),
        ("JOB_CACHE_EMPTY", 4),
        ("BUILD_NOT_FOUND", 4),
        ("NO_BUILDS", 4),
        ("NO_COMPLETED_BUILD", 4),
        ("NO_ACTIVE_BUILD", 4),
        ("QUEUE_ITEM_NOT_FOUND", 4),
        ("PIPELINE_STAGE_NOT_FOUND", 4),
        ("FAILED_STAGE_UNAVAILABLE", 4),
        ("INPUT_NOT_PENDING", 4),
        ("INPUT_ACTION_NOT_FOUND", 4),
        ("INPUT_ACTION_STALE", 4),
        ("TEST_REPORT_NOT_FOUND", 4),
        ("ARTIFACT_NOT_FOUND", 4),
        ("PROFILE_NOT_FOUND", 4),
        ("REPLAY_UNAVAILABLE", 4),
        ("REPLAY_SCRIPT_NOT_FOUND", 4),
        ("PROFILE_PROTECTED", 5),
        ("JENKINS_UNREACHABLE", 6),
        ("JENKINS_TIMEOUT", 6),
        ("JENKINS_HTTP_ERROR", 6),
        ("JENKINS_INVALID_RESPONSE", 6),
        ("PIPELINE_INPUT_INVALID_RESPONSE", 6),
        ("PIPELINE_INPUT_UNSUPPORTED", 6),
        ("PIPELINE_STAGE_LOG_UNAVAILABLE", 6),
        ("INPUT_ACTION_URL_INVALID", 6),
        ("INPUT_SUBMISSION_REJECTED", 6),
        ("INPUT_OUTCOME_UNKNOWN", 6),
        ("REPLAY_REJECTED", 6),
        ("REPLAY_OUTCOME_UNKNOWN", 6),
        ("INPUT_PARAMETERS_UNKNOWN", 6),
        ("TEST_REPORT_TRANSPORT_ERROR", 6),
        ("TEST_REPORT_MALFORMED", 6),
        ("TEST_REPORT_UNAVAILABLE", 6),
        ("CHANGES_MALFORMED", 6),
        ("TIMESTAMP_METADATA_UNAVAILABLE", 6),
        ("INPUT_PARAMETERS_UNSUPPORTED", 1),
        ("CANCEL_INCOMPLETE", 1),
        ("CONFIG_WRITE_FAILED", 1),
        ("SECURE_STORE_ERROR", 1),
        ("ARTIFACT_PATH_UNSAFE", 1),
        ("BROWSER_FAILED", 1),
        ("UPDATE_FAILED", 1),
        ("VERSION_UNSUPPORTED", 1),
        ("UNEXPECTED_ERROR", 1),
        ("OPERATION_CANCELLED", 130),
    ];

    #[test]
    fn every_ts_code_maps_to_its_ts_exit_code() {
        for (name, exit) in TS_EXIT_CODES {
            let code: ErrorCode = serde_json::from_value(serde_json::json!(name))
                .unwrap_or_else(|_| panic!("{name} is missing from ErrorCode"));
            assert_eq!(code.exit_code(), *exit, "{name}");
            assert_eq!(code.as_str(), *name);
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
