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

macro_rules! error_codes {
    ($($exit:expr => [$($variant:ident),+ $(,)?]),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
        #[cfg_attr(test, derive(serde::Deserialize))]
        #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
        pub enum ErrorCode {
            $($($variant,)+)+
        }

        impl ErrorCode {
            pub fn exit_code(self) -> u8 {
                match self {
                    $($(Self::$variant)|+ => $exit,)+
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
    };
}

error_codes! {
    EXIT_USAGE => [
        InvalidUsage, InvalidBuildNumber, InvalidBuildSelector, InvalidLimit,
        InvalidLogSelector, AmbiguousStageSelector, CrossControllerUrl, JobAmbiguous,
        InputActionAmbiguous, InputConfirmationRequired, ConfigInvalid,
        JenkinsfileNotDeclarative, JenkinsBadRequest,
    ],
    EXIT_AUTH => [
        CredentialsMissing, JenkinsAuthError, JenkinsLoginRedirect, JenkinsCrumbRejected,
        InputPermissionDenied, TestReportPermissionDenied, ReplayPermissionDenied,
    ],
    EXIT_NOT_FOUND => [
        JenkinsNotFound, JobNotFound, JobCacheEmpty, BuildNotFound, NoBuilds,
        NoCompletedBuild, NoActiveBuild, QueueItemNotFound, PipelineStageNotFound,
        FailedStageUnavailable, InputNotPending, InputActionNotFound, InputActionStale,
        TestReportNotFound, ArtifactNotFound, ProfileNotFound, ReplayUnavailable,
        ReplayScriptNotFound, LintUnavailable,
    ],
    EXIT_PROTECTED_PROFILE => [ProfileProtected],
    EXIT_JENKINS => [
        JenkinsUnreachable, JenkinsTimeout, JenkinsHttpError, JenkinsInvalidResponse,
        PipelineInputInvalidResponse, PipelineInputUnsupported, PipelineStageLogUnavailable,
        InputActionUrlInvalid, InputSubmissionRejected, InputOutcomeUnknown,
        ReplayRejected, ReplayOutcomeUnknown, InputParametersUnknown,
        TestReportTransportError, TestReportMalformed, TestReportUnavailable,
        ChangesMalformed, TimestampMetadataUnavailable,
    ],
    EXIT_FAILURE => [
        InputParametersUnsupported, CancelIncomplete, ConfigWriteFailed, SecureStoreError,
        ArtifactPathUnsafe, BrowserFailed, UpdateFailed, VersionUnsupported, UnexpectedError,
    ],
    EXIT_INTERRUPTED => [OperationCancelled],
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
    HttpStatus {
        #[serde(rename = "httpStatus")]
        http_status: u16,
    },
    Candidates {
        candidates: Vec<JobCandidate>,
    },
}

/// Structured error with hints for user guidance. `code` sets the exit code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct CliError {
    pub code: ErrorCode,
    pub message: String,
    pub hints: Vec<String>,
    pub details: Option<ErrorDetails>,
    pub cause: Option<Box<ErrorCause>>,
    pub location: &'static Location<'static>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorCause {
    Cli(CliError),
    Detail(String),
}

/// Lets `CliError::new`/`usage` accept `()`, `&str`, `String`, `[&str; N]`, `[String; N]`,
/// `Option<String>`, or `Vec<String>` without `vec!["...".to_string()]` noise.
pub trait IntoHints {
    fn into_hints(self) -> Vec<String>;
}

impl IntoHints for () {
    fn into_hints(self) -> Vec<String> {
        Vec::new()
    }
}
impl IntoHints for Vec<String> {
    fn into_hints(self) -> Vec<String> {
        self
    }
}
impl IntoHints for &str {
    fn into_hints(self) -> Vec<String> {
        vec![self.to_string()]
    }
}
impl IntoHints for String {
    fn into_hints(self) -> Vec<String> {
        vec![self]
    }
}
impl IntoHints for Option<String> {
    fn into_hints(self) -> Vec<String> {
        self.into_iter().collect()
    }
}
impl<const N: usize> IntoHints for [&str; N] {
    fn into_hints(self) -> Vec<String> {
        self.into_iter().map(str::to_string).collect()
    }
}
impl<const N: usize> IntoHints for [String; N] {
    fn into_hints(self) -> Vec<String> {
        self.into_iter().collect()
    }
}

impl CliError {
    #[track_caller]
    pub fn new(code: ErrorCode, message: impl Into<String>, hints: impl IntoHints) -> CliError {
        CliError {
            code,
            message: message.into(),
            hints: hints.into_hints(),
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
    pub fn usage(message: impl Into<String>, hints: impl IntoHints) -> CliError {
        CliError::new(ErrorCode::InvalidUsage, message, hints)
    }

    pub fn exit_code(&self) -> u8 {
        self.code.exit_code()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frozen exit-code contract table.
    const GOLDEN_EXIT_CODES: &str = include_str!("../tests/fixtures/cli-golden/exit-codes.json");

    #[test]
    fn every_golden_code_maps_to_its_exit_code() {
        let table: Vec<(String, u8)> = serde_json::from_str(GOLDEN_EXIT_CODES).unwrap();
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
