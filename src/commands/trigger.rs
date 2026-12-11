//! Every build this CLI starts goes through `trigger`: the job's last build
//! number is read before the POST, the POST is sent once, and the job and
//! branch become recent. The returned handle carries that baseline, so when
//! the build has to be found by the job's builds (no queue `Location`, or
//! the queue item is gone), the watch, its cancel key and the post-build
//! menus' Logs, Cancel and Pending inputs never take an older build, such as
//! someone else's running one, for it.
//!
//! None of them searches the queue: until the build starts they wait or
//! refuse (`watch::started_triggered_build`), so no queue-id baseline is
//! needed here. `replay`, whose response names nothing, must search the
//! queue and captures both baselines itself.

use indexmap::IndexMap;

use crate::error::CliError;
use crate::jenkins::models::TriggerBuildResult;
use crate::jobs::state::{record_branch_selection, record_recent_job};
use crate::output::print_ok;
use crate::session::Session;

/// A build this CLI triggered.
#[derive(Debug, Clone)]
pub struct Triggered {
    pub result: TriggerBuildResult,
    /// The job's last build number before the POST, 0 for a job with no
    /// builds; only a newer build can be the triggered one.
    pub baseline: i64,
}

/// Reads the baseline, triggers (`WriteKind::NonIdempotent`, never
/// retried), then records the job and `branch` as recent. A failed baseline
/// read fails before anything is posted, so the command is safe to repeat.
pub async fn trigger(
    session: &Session,
    job_url: &str,
    params: &IndexMap<String, String>,
    branch: Option<&str>,
) -> Result<Triggered, CliError> {
    // A folder URL fails here, before the POST, which on a multibranch
    // project starts a scan.
    let baseline = session
        .client
        .get_last_build(job_url)
        .await?
        .map_or(0, |last| last.build_number);
    let result = session.client.trigger_build(job_url, params).await?;
    // The build is already queued; a cache write must not fail it.
    if let Some(branch) = branch.filter(|branch| !branch.is_empty()) {
        let _ = record_branch_selection(
            &session.cache_dir,
            &session.env.jenkins_url,
            job_url,
            branch,
        )
        .await;
    }
    record_recent_job(&session.cache_dir, &session.env.jenkins_url, job_url).await;
    Ok(Triggered { result, baseline })
}

/// "Build started at …", "Build queued for …" or "Build triggered for …".
pub fn print_started(display: &str, job_url: &str, triggered: &Triggered) {
    let result = &triggered.result;
    if let Some(build_url) = &result.build_url {
        print_ok(&format!("Build started at {build_url}."));
    } else if result.queue_url.is_some() {
        let tracking = result
            .job_url
            .as_deref()
            .filter(|url| !url.is_empty())
            .unwrap_or(job_url);
        print_ok(&format!("Build queued for {display}. Track at {tracking}."));
    } else {
        print_ok(&format!("Build triggered for {display}."));
    }
}
