//! Polling helpers shared by the commands that follow a build. Ported from
//! `src/commands/watch-utils.ts`; `wait` and `status --watch` (PR 2b) add
//! the rest.

use std::time::Instant;

use crate::error::{CliError, ErrorCode};
use crate::format::format_duration;
use crate::jenkins::http::is_jenkins_unavailable;
use crate::output::print_warning;

/// How long a watch keeps polling while Jenkins cannot answer.
pub const JENKINS_UNAVAILABLE_LIMIT_MS: u64 = 10 * 60_000;
/// While Jenkins is unavailable, polls back off up to this delay.
const UNAVAILABLE_MAX_DELAY_MS: u64 = 30_000;

/// Keeps a watch polling while Jenkins is temporarily unavailable, as while
/// the controller restarts. Watches only read an existing build or queue
/// item, so repeating a poll is safe.
pub struct JenkinsOutage {
    poll_interval_ms: u64,
    started_at: Option<Instant>,
    delay_ms: u64,
}

impl JenkinsOutage {
    pub fn new(poll_interval_ms: u64) -> JenkinsOutage {
        JenkinsOutage {
            poll_interval_ms,
            started_at: None,
            delay_ms: poll_interval_ms,
        }
    }

    /// How long to wait before the next poll, or `error` back when it does
    /// not mean Jenkins is unavailable or the outage outlasted the limit.
    pub fn retry_delay_ms(&mut self, error: CliError) -> Result<u64, CliError> {
        if !is_jenkins_unavailable(&error) {
            return Err(error);
        }
        let Some(started_at) = self.started_at else {
            self.started_at = Some(Instant::now());
            self.delay_ms = self.poll_interval_ms;
            print_warning(&format!(
                "Jenkins is unavailable, retrying for up to {}. {}",
                format_duration(JENKINS_UNAVAILABLE_LIMIT_MS as i64),
                error.message
            ));
            return Ok(self.delay_ms);
        };
        let elapsed_ms = started_at.elapsed().as_millis() as u64;
        if elapsed_ms >= JENKINS_UNAVAILABLE_LIMIT_MS {
            return Err(CliError::new(
                ErrorCode::JenkinsUnreachable,
                format!(
                    "Jenkins stayed unavailable for {}, so the watch stopped. {}",
                    format_duration(elapsed_ms as i64),
                    error.message
                ),
                vec![
                    "The build may still be running. Check it with `status`, or resume with `wait`."
                        .to_string(),
                ],
            )
            .caused_by(error));
        }
        self.delay_ms =
            (self.delay_ms * 2).min(self.poll_interval_ms.max(UNAVAILABLE_MAX_DELAY_MS));
        Ok(self.delay_ms)
    }

    /// Call after a poll succeeds.
    pub fn recovered(&mut self) {
        if let Some(started_at) = self.started_at.take() {
            print_warning(&format!(
                "Jenkins is reachable again after {}.",
                format_duration(started_at.elapsed().as_millis() as i64)
            ));
        }
    }
}
