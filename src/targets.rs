//! Which job, build or queue item a command acts on. Ported from
//! `src/jenkins-target-url.ts`, `src/build-selector.ts` and
//! `resolveJobTarget` in `src/commands/ops-helpers.ts`.

use crate::error::{CliError, ErrorCode};
use crate::flows::job_picker::{JobPickerResult, pick_jobs};
use crate::jenkins::models::{BuildPermalink, JenkinsJob};
use crate::jenkins::urls::{normalize_job_url, normalize_optional_job_url};
use crate::jobs::fuzzy::{job_display_name, resolve_job_match};
use crate::jobs::{load_jobs, resolve_job_match_refreshing};
use crate::prompts::operation_cancelled;
use crate::session::Session;

/// A URL flag named in messages (`Invalid --job-url value.`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlFlag {
    JobUrl,
    BuildUrl,
    QueueUrl,
    FolderUrl,
    CopyFrom,
}

impl UrlFlag {
    fn as_str(self) -> &'static str {
        match self {
            UrlFlag::JobUrl => "job-url",
            UrlFlag::BuildUrl => "build-url",
            UrlFlag::QueueUrl => "queue-url",
            UrlFlag::FolderUrl => "folder-url",
            UrlFlag::CopyFrom => "copy-from",
        }
    }
}

/// A plain http(s) URL under the active controller, without trailing slash.
/// Anything else would send the profile's credentials to another host.
pub fn normalize_controller_target_url(
    value: &str,
    controller_url: &str,
    flag: UrlFlag,
) -> Result<String, CliError> {
    let label = flag.as_str();
    let invalid = |hint: &str| {
        CliError::new(
            ErrorCode::InvalidBuildSelector,
            format!("Invalid --{label} value."),
            vec![hint.to_string()],
        )
    };
    let mut target =
        url::Url::parse(value.trim()).map_err(|_| invalid("Provide a full Jenkins URL."))?;
    // JS reports an empty `?` or `#` as no query or fragment.
    let has_query = target.query().is_some_and(|query| !query.is_empty());
    let has_fragment = target
        .fragment()
        .is_some_and(|fragment| !fragment.is_empty());
    if (target.scheme() != "http" && target.scheme() != "https")
        || !target.username().is_empty()
        || target.password().is_some()
        || has_query
        || has_fragment
    {
        return Err(invalid(
            "Use a plain http:// or https:// URL without credentials, query parameters, or fragments.",
        ));
    }
    target.set_query(None);
    target.set_fragment(None);

    let controller =
        url::Url::parse(controller_url).map_err(|_| invalid("Provide a full Jenkins URL."))?;
    let controller_path = controller.path().trim_end_matches('/').to_string();
    let target_path = target.path().trim_end_matches('/').to_string();
    let inside = target.origin() == controller.origin()
        && (controller_path.is_empty()
            || target_path == controller_path
            || target_path.starts_with(&format!("{controller_path}/")));
    if !inside {
        return Err(CliError::new(
            ErrorCode::CrossControllerUrl,
            format!("--{label} belongs to a different Jenkins controller."),
            vec![format!(
                "Use a URL under {}, or switch profiles.",
                controller.as_str().trim_end_matches('/')
            )],
        ));
    }
    target.set_path(if target_path.is_empty() {
        "/"
    } else {
        &target_path
    });
    Ok(target.as_str().trim_end_matches('/').to_string())
}

/// `--<label>` must at least parse as a URL.
pub fn ensure_valid_url(value: &str, label: &str) -> Result<(), CliError> {
    if url::Url::parse(value).is_err() {
        return Err(CliError::usage(
            format!("Invalid --{label} value."),
            vec!["Provide a full URL like https://jenkins.example.com/job/example/.".to_string()],
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobTarget {
    /// Without trailing slash.
    pub job_url: String,
    /// The job's display name, or the URL when given one.
    pub job_label: String,
}

/// `--job-url`, else the cached job matching `--job`, else (interactive)
/// the job picker. Cancelling the picker fails with `OPERATION_CANCELLED`.
pub async fn resolve_job_target(
    session: &Session,
    job: Option<&str>,
    job_url: Option<&str>,
    non_interactive: bool,
) -> Result<JobTarget, CliError> {
    let mut targets = resolve_job_targets(session, job, job_url, non_interactive, false).await?;
    Ok(targets.remove(0))
}

/// As `resolve_job_target`; `multiple` lets the picker return several jobs,
/// in the order picked.
pub async fn resolve_job_targets(
    session: &Session,
    job: Option<&str>,
    job_url: Option<&str>,
    non_interactive: bool,
    multiple: bool,
) -> Result<Vec<JobTarget>, CliError> {
    if let Some(provided) = normalize_optional_job_url(job_url) {
        let url =
            normalize_controller_target_url(&provided, &session.env.jenkins_url, UrlFlag::JobUrl)?;
        return Ok(vec![JobTarget {
            job_url: url.clone(),
            job_label: url,
        }]);
    }
    let jobs = load_jobs(
        &session.client,
        &session.job_cache_env(),
        &session.cache_dir,
        false,
    )
    .await?
    .jobs;
    if jobs.is_empty() {
        return Err(CliError::new(
            ErrorCode::JobCacheEmpty,
            "No jobs found in cache.",
            vec!["Run `jenkins-cli list --refresh` to fetch jobs from Jenkins.".to_string()],
        ));
    }
    let query = job.map(str::trim).unwrap_or_default();
    if query.is_empty() && non_interactive {
        return Err(CliError::usage(
            "Missing required --job.",
            vec!["Pass --job <name> or use --job-url <url>.".to_string()],
        ));
    }
    let selected = if non_interactive {
        vec![
            resolve_job_match_refreshing(
                &session.client,
                &session.job_cache_env(),
                &session.cache_dir,
                query,
                &jobs,
            )
            .await?,
        ]
    } else {
        // An unclear query opens the picker over every job, searching for it.
        // Only a query that matched skips the picker: a one-job cache must
        // not turn a typo into that job.
        let matched = if query.is_empty() {
            None
        } else {
            match resolve_job_match(query, &jobs) {
                Ok(job) => Some(job),
                Err(error)
                    if matches!(error.code, ErrorCode::JobAmbiguous | ErrorCode::JobNotFound) =>
                {
                    None
                }
                Err(error) => return Err(error),
            }
        };
        if let (Some(job), false) = (&matched, multiple) {
            vec![job.clone()]
        } else {
            let candidates = matched.map_or(jobs, |job| vec![job]);
            match pick_jobs(
                &session.cache_dir,
                &session.env.jenkins_url,
                &candidates,
                multiple,
                Some(query).filter(|query| !query.is_empty()),
            )? {
                JobPickerResult::Selected(jobs) => jobs,
                JobPickerResult::Cancelled(_) => return Err(operation_cancelled()),
            }
        }
    };
    selected.iter().map(job_target).collect()
}

fn job_target(selected: &JenkinsJob) -> Result<JobTarget, CliError> {
    let Some(job_url) = normalize_optional_job_url(Some(&selected.url)) else {
        return Err(CliError::new(
            ErrorCode::JenkinsInvalidResponse,
            "Selected job has an invalid URL.",
            vec!["Run `jenkins-cli list --refresh` to update the cache.".to_string()],
        ));
    };
    ensure_valid_url(&job_url, "job-url")?;
    let mut labelled = selected.clone();
    labelled.url = job_url.clone();
    Ok(JobTarget {
        job_url,
        job_label: job_display_name(&labelled),
    })
}

/// A `--build` value: a build number or a permalink alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildSelection {
    Number(u64),
    Alias(BuildPermalink),
}

const BUILD_ALIASES: [(&str, BuildPermalink); 4] = [
    ("lastCompleted", BuildPermalink::LastCompletedBuild),
    ("lastFailed", BuildPermalink::LastFailedBuild),
    ("lastStable", BuildPermalink::LastStableBuild),
    ("lastSuccessful", BuildPermalink::LastSuccessfulBuild),
];

fn alias_name(permalink: BuildPermalink) -> &'static str {
    BUILD_ALIASES
        .iter()
        .find(|(_, candidate)| *candidate == permalink)
        .map_or("", |(name, _)| name)
}

/// JS `Number.MAX_SAFE_INTEGER`: larger build numbers were rejected in TS.
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

fn invalid_build_value() -> CliError {
    CliError::new(
        ErrorCode::InvalidBuildNumber,
        "Invalid --build value.",
        vec![
            "Provide a positive build number (for example, --build 184) or one of: lastCompleted, lastFailed, lastStable, lastSuccessful.".to_string(),
        ],
    )
}

fn parse_build_number(text: &str) -> Result<u64, CliError> {
    match text.parse::<f64>() {
        Ok(number) if number > 0.0 && number <= MAX_SAFE_INTEGER as f64 => Ok(number as u64),
        _ => Err(invalid_build_value()),
    }
}

/// The raw `--build` argument; `None` when it was not passed.
pub fn parse_build_selection(value: Option<&str>) -> Result<Option<BuildSelection>, CliError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let text = value.trim();
    if let Some((_, permalink)) = BUILD_ALIASES.iter().find(|(name, _)| *name == text) {
        return Ok(Some(BuildSelection::Alias(*permalink)));
    }
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        return parse_build_number(text).map(|number| Some(BuildSelection::Number(number)));
    }
    Err(invalid_build_value())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedTarget {
    Build {
        job_url: String,
        job_label: String,
        /// With trailing slash.
        build_url: String,
        build_number: u64,
    },
    Queue {
        /// With trailing slash.
        queue_url: String,
        job_url: Option<String>,
        job_label: String,
    },
    Job(JobTarget),
}

/// The selector flags a command accepts.
#[derive(Debug, Clone, Default)]
pub struct SelectorArgs {
    pub job: Option<String>,
    pub job_url: Option<String>,
    pub build: Option<BuildSelection>,
    pub build_url: Option<String>,
    pub queue_url: Option<String>,
    pub allow_queue: bool,
    pub allow_queue_with_job: bool,
}

fn has_text(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(|text| !text.trim().is_empty())
}

fn invalid_selector(message: &str) -> CliError {
    CliError::new(
        ErrorCode::InvalidBuildSelector,
        message,
        vec![
            "Use one exact build target, or omit it to keep the command's latest-build behavior."
                .to_string(),
        ],
    )
}

fn validate_selector_combinations(args: &SelectorArgs) -> Result<(), CliError> {
    let has_job = has_text(&args.job);
    let has_job_url = has_text(&args.job_url);
    let has_build = args.build.is_some();
    let has_build_url = has_text(&args.build_url);
    let has_queue_url = has_text(&args.queue_url);
    let rules = [
        (
            has_job && has_job_url,
            "Provide either --job or --job-url, not both.",
        ),
        (
            has_build_url && has_queue_url,
            "Provide either --build-url or --queue-url, not both.",
        ),
        (
            has_build_url && (has_job || has_job_url),
            "When --build-url is provided, do not pass --job or --job-url.",
        ),
        (
            has_build_url && has_build,
            "When --build-url is provided, do not pass --build.",
        ),
        (
            has_build && has_queue_url,
            "Provide either --build or --queue-url, not both.",
        ),
        (
            has_build && has_job == has_job_url,
            "--build requires exactly one job selector: --job or --job-url.",
        ),
        (
            has_queue_url && !args.allow_queue,
            "--queue-url is not supported by this command.",
        ),
        (
            has_queue_url && (has_job || has_job_url) && !args.allow_queue_with_job,
            "When --queue-url is provided, do not pass --job or --job-url.",
        ),
    ];
    match rules.iter().find(|(broken, _)| *broken) {
        Some((_, message)) => Err(invalid_selector(message)),
        None => Ok(()),
    }
}

pub async fn resolve_build_selector(
    session: &Session,
    args: &SelectorArgs,
    non_interactive: bool,
) -> Result<ResolvedTarget, CliError> {
    validate_selector_combinations(args)?;
    if let Some(build_url) = args
        .build_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        return resolve_direct_build_url(build_url, &session.env.jenkins_url);
    }
    if let Some(queue_url) = args
        .queue_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        let canonical = normalize_controller_target_url(
            queue_url,
            &session.env.jenkins_url,
            UrlFlag::QueueUrl,
        )?;
        let queue_url = format!("{canonical}/");
        if has_text(&args.job) || has_text(&args.job_url) {
            let target = resolve_job_target(
                session,
                args.job.as_deref(),
                args.job_url.as_deref(),
                non_interactive,
            )
            .await?;
            return Ok(ResolvedTarget::Queue {
                queue_url,
                job_url: Some(target.job_url),
                job_label: target.job_label,
            });
        }
        return Ok(ResolvedTarget::Queue {
            job_label: queue_url.clone(),
            queue_url,
            job_url: None,
        });
    }
    let target = resolve_job_target(
        session,
        args.job.as_deref(),
        args.job_url.as_deref(),
        non_interactive,
    )
    .await?;
    let Some(build) = args.build else {
        return Ok(ResolvedTarget::Job(target));
    };
    let build_number = match build {
        BuildSelection::Number(number) => number,
        BuildSelection::Alias(permalink) => {
            let found = session
                .client
                .get_permalink_build(&target.job_url, permalink)
                .await?;
            match found {
                Some(reference) if reference.build_number > 0 => reference.build_number as u64,
                _ => {
                    return Err(CliError::new(
                        ErrorCode::BuildNotFound,
                        format!(
                            "Job {} has no {} build.",
                            target.job_label,
                            alias_name(permalink)
                        ),
                        vec![
                            "Pass a build number with --build, or omit --build for the latest."
                                .to_string(),
                        ],
                    ));
                }
            }
        }
    };
    Ok(ResolvedTarget::Build {
        build_url: format!("{}/{build_number}/", normalize_job_url(&target.job_url)),
        job_url: target.job_url,
        job_label: target.job_label,
        build_number,
    })
}

fn resolve_direct_build_url(value: &str, controller_url: &str) -> Result<ResolvedTarget, CliError> {
    let normalized = normalize_controller_target_url(value, controller_url, UrlFlag::BuildUrl)?;
    let invalid = || {
        CliError::new(
            ErrorCode::InvalidBuildNumber,
            "Invalid --build-url value.",
            vec![
                "Provide a canonical numeric build URL such as https://jenkins.example.com/job/api/184/.".to_string(),
            ],
        )
    };
    let mut url = url::Url::parse(&normalized).map_err(|_| invalid())?;
    let path = url.path().trim_end_matches('/').to_string();
    let mut segments: Vec<&str> = path.split('/').collect();
    let raw_number = segments.pop().unwrap_or_default();
    if raw_number.is_empty() || !raw_number.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    let build_number = parse_build_number(raw_number)?;
    let job_path = segments.join("/");
    url.set_path(if job_path.is_empty() { "/" } else { &job_path });
    let job_url = url.as_str().trim_end_matches('/').to_string();
    Ok(ResolvedTarget::Build {
        job_label: job_url.clone(),
        build_url: format!("{job_url}/{build_number}/"),
        job_url,
        build_number,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTROLLER: &str = "https://jenkins.example.com/ci";

    #[test]
    fn target_urls_must_stay_on_the_controller() {
        assert_eq!(
            normalize_controller_target_url(
                " https://jenkins.example.com/ci/job/app/// ",
                CONTROLLER,
                UrlFlag::JobUrl
            )
            .unwrap(),
            "https://jenkins.example.com/ci/job/app"
        );
        let other = normalize_controller_target_url(
            "https://jenkins.example.com/cid/job/app/",
            CONTROLLER,
            UrlFlag::JobUrl,
        )
        .unwrap_err();
        assert_eq!(other.code, ErrorCode::CrossControllerUrl);
        assert_eq!(
            other.hints,
            ["Use a URL under https://jenkins.example.com/ci, or switch profiles."]
        );
        let with_query = normalize_controller_target_url(
            "https://jenkins.example.com/ci/job/app/?x=1",
            CONTROLLER,
            UrlFlag::BuildUrl,
        )
        .unwrap_err();
        assert_eq!(with_query.message, "Invalid --build-url value.");
    }

    #[test]
    fn build_selection_accepts_numbers_and_aliases() {
        assert_eq!(
            parse_build_selection(Some(" 184 ")).unwrap(),
            Some(BuildSelection::Number(184))
        );
        assert_eq!(
            parse_build_selection(Some("lastFailed")).unwrap(),
            Some(BuildSelection::Alias(BuildPermalink::LastFailedBuild))
        );
        for bad in ["0", "-1", "1.5", "last", ""] {
            assert_eq!(
                parse_build_selection(Some(bad)).unwrap_err().code,
                ErrorCode::InvalidBuildNumber,
                "{bad}"
            );
        }
        assert_eq!(parse_build_selection(None).unwrap(), None);
    }

    #[test]
    fn a_build_url_splits_into_job_and_number() {
        assert_eq!(
            resolve_direct_build_url("https://jenkins.example.com/ci/job/app/42", CONTROLLER)
                .unwrap(),
            ResolvedTarget::Build {
                job_url: "https://jenkins.example.com/ci/job/app".to_string(),
                job_label: "https://jenkins.example.com/ci/job/app".to_string(),
                build_url: "https://jenkins.example.com/ci/job/app/42/".to_string(),
                build_number: 42,
            }
        );
        assert_eq!(
            resolve_direct_build_url("https://jenkins.example.com/ci/job/app/", CONTROLLER)
                .unwrap_err()
                .message,
            "Invalid --build-url value."
        );
    }

    #[test]
    fn selector_combinations_are_checked_in_ts_order() {
        let args = SelectorArgs {
            job: Some("a".to_string()),
            build: Some(BuildSelection::Number(1)),
            queue_url: Some("q".to_string()),
            ..SelectorArgs::default()
        };
        assert_eq!(
            validate_selector_combinations(&args).unwrap_err().message,
            "Provide either --build or --queue-url, not both."
        );
    }
}
