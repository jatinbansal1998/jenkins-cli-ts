//! Command handlers. Each module is the port of the TS file of the same name
//! under `src/commands/`.

pub mod auth;
pub mod refresh_job_cache;

use crate::error::{CliError, ErrorCode};

/// The error for a path whose TS behavior needs a prompt. Prompts arrive
/// with PR 2c; until then the non-interactive behavior is all that runs.
pub fn not_ported(feature: &str) -> CliError {
    CliError::new(
        ErrorCode::UnexpectedError,
        format!("'{feature}' is not ported to Rust yet."),
        vec!["Pass --non-interactive with the needed flags.".to_string()],
    )
}
