//! `artifacts`: list a build's archived files and download them. Ported from
//! `src/commands/artifacts.ts`.

use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use super::{job_query, open_session};
use crate::cli::args::{GlobalArgs, flag};
use crate::cli::commands::ArtifactsArgs;
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::format::format_table;
use crate::jenkins::models::{ArtifactEntry, BuildPermalink};
use crate::output::{emit_json_success, print_hint, print_line, print_ok};
use crate::prompts::{self, PromptOption, Text, operation_cancelled};
use crate::session::{OutputMode, Session};
use crate::targets::{ResolvedTarget, SelectorArgs, parse_build_selection, resolve_build_selector};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonArtifacts {
    build_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_number: Option<i64>,
    artifacts: Vec<ArtifactEntry>,
}

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &ArtifactsArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "artifacts")?;
    let download = flag(args.download, args.no_download) == Some(true);
    let force = flag(args.force, args.no_force) == Some(true);
    let requested: Vec<String> = args
        .artifact
        .iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect();
    if session.mode == OutputMode::Json
        && (download || args.dest.is_some() || !requested.is_empty() || force)
    {
        return Err(CliError::usage(
            "--json supports artifact listing only and cannot be combined with download options.",
            vec!["Remove --download, --dest, --artifact, and --force.".to_string()],
        ));
    }
    let non_interactive = !session.interactive();
    let selector = SelectorArgs {
        job: job_query(&args.job)?,
        job_url: args.job.job_url.clone(),
        build: parse_build_selection(args.build.build.as_deref())?,
        build_url: args.build_url.build_url.clone(),
        ..SelectorArgs::default()
    };
    let target = resolve_build_selector(&session, &selector, non_interactive).await?;
    let (build_url, label) = completed_build(&session, target).await?;
    let listing = session.client.list_artifacts(&build_url).await?;

    if session.mode == OutputMode::Json {
        emit_json_success(
            "artifacts",
            &JsonArtifacts {
                build_url: listing.build_url,
                build_number: listing.build_number,
                artifacts: listing.artifacts,
            },
        );
        return Ok(());
    }

    let artifacts = listing.artifacts;
    if artifacts.is_empty() {
        print_ok(&format!("no artifacts for {label}"));
        return Ok(());
    }
    let mut rows = vec![vec!["File".to_string(), "Relative Path".to_string()]];
    rows.extend(
        artifacts
            .iter()
            .map(|entry| vec![entry.file_name.clone(), entry.relative_path.clone()]),
    );
    print_line(&format_table(&rows));
    print_ok(&format!(
        "{} artifact{} for {label}.",
        artifacts.len(),
        plural(artifacts.len())
    ));

    // A restricting flag without --download still downloads, so scripted
    // callers do not silently get only a listing.
    if !download && requested.is_empty() {
        if non_interactive {
            return Ok(());
        }
        let selected = prompt_for_artifacts(&artifacts)?;
        if selected.is_empty() {
            print_ok("No artifacts selected.");
            return Ok(());
        }
        let dest = prompt_for_dest(args.dest.as_deref())?;
        return download_artifacts(&session, &build_url, &selected, &dest, force).await;
    }
    let selected = if requested.is_empty() {
        artifacts.clone()
    } else {
        filter_artifacts(&artifacts, &requested)?
    };
    let dest = normalize_dest(args.dest.as_deref())?;
    download_artifacts(&session, &build_url, &selected, &dest, force).await
}

async fn completed_build(
    session: &Session,
    target: ResolvedTarget,
) -> Result<(String, String), CliError> {
    match target {
        ResolvedTarget::Build {
            build_url,
            job_label,
            build_number,
            ..
        } => Ok((build_url, format!("{job_label} #{build_number}"))),
        ResolvedTarget::Job(target) => {
            let completed = session
                .client
                .get_permalink_build(&target.job_url, BuildPermalink::LastCompletedBuild)
                .await?;
            match completed {
                Some(completed) => Ok((
                    completed.build_url,
                    format!("{} #{}", target.job_label, completed.build_number),
                )),
                None => Err(CliError::new(
                    ErrorCode::NoCompletedBuild,
                    format!("No completed builds found for {}.", target.job_label),
                    vec![
                        "Trigger a build first, or pass --build <number> or --build-url <url>."
                            .to_string(),
                    ],
                )),
            }
        }
        ResolvedTarget::Queue { .. } => Err(CliError::usage(
            "Artifacts require a build or job target.",
            vec![],
        )),
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn filter_artifacts(
    artifacts: &[ArtifactEntry],
    requested: &[String],
) -> Result<Vec<ArtifactEntry>, CliError> {
    let mut selected: Vec<ArtifactEntry> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    for value in requested {
        let found = artifacts
            .iter()
            .find(|entry| &entry.relative_path == value || &entry.file_name == value);
        match found {
            Some(entry) if !selected.contains(entry) => selected.push(entry.clone()),
            Some(_) => {}
            None => unknown.push(value.clone()),
        }
    }
    if !unknown.is_empty() {
        return Err(CliError::new(
            ErrorCode::ArtifactNotFound,
            format!(
                "Requested artifact{} not found: {}.",
                plural(unknown.len()),
                unknown.join(", ")
            ),
            vec!["Run `artifacts` without --download to list available artifacts.".to_string()],
        ));
    }
    Ok(selected)
}

/// Esc picks nothing, as in TS.
fn prompt_for_artifacts(artifacts: &[ArtifactEntry]) -> Result<Vec<ArtifactEntry>, CliError> {
    let options: Vec<PromptOption> = artifacts
        .iter()
        .map(|entry| PromptOption::new(&entry.relative_path, &entry.relative_path))
        .collect();
    let chosen =
        prompts::multiselect("Select artifacts to download", &options, false)?.unwrap_or_default();
    Ok(artifacts
        .iter()
        .filter(|entry| chosen.contains(&entry.relative_path))
        .cloned()
        .collect())
}

fn prompt_for_dest(dest: Option<&str>) -> Result<PathBuf, CliError> {
    let fallback = normalize_dest(dest)?;
    let fallback_text = fallback.display().to_string();
    let Some(answer) = prompts::text(Text {
        message: "Destination directory",
        default: Some(&fallback_text),
        ..Text::default()
    })?
    else {
        return Err(operation_cancelled());
    };
    if answer.trim().is_empty() {
        return Ok(fallback);
    }
    normalize_dest(Some(&answer))
}

/// `--dest` resolved against the working directory, like Node's
/// `path.resolve`: absolute and with `.`/`..` folded away.
fn normalize_dest(dest: Option<&str>) -> Result<PathBuf, CliError> {
    let cwd = std::env::current_dir().map_err(|error| {
        CliError::usage(
            "Cannot read the current directory.",
            vec![error.to_string()],
        )
    })?;
    match dest.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => Ok(lexical_join(&cwd, Path::new(value))),
        None => Ok(cwd),
    }
}

/// Joins without touching the filesystem, folding `.` and `..` the way
/// `path.resolve` does. An absolute `path` replaces `base`.
fn lexical_join(base: &Path, path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in base.join(path).components() {
        match component {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            other => result.push(other),
        }
    }
    result
}

fn unsafe_path(artifact: &ArtifactEntry) -> CliError {
    CliError::new(
        ErrorCode::ArtifactPathUnsafe,
        format!("Unsafe artifact path: {}.", artifact.relative_path),
        vec![
            "Jenkins returned an artifact path that would write outside the destination directory."
                .to_string(),
        ],
    )
}

/// Where an artifact lands under `dest`. Jenkins controls `relativePath`, so
/// anything that could escape `dest` (absolute paths on either OS, `..`
/// segments, or a path naming `dest` itself) is refused.
fn artifact_dest_path(dest: &Path, artifact: &ArtifactEntry) -> Result<PathBuf, CliError> {
    let relative = artifact.relative_path.trim();
    let normalized = relative.replace('\\', "/");
    let segments: Vec<&str> = normalized.split('/').collect();
    if relative.is_empty()
        || normalized.starts_with('/')
        || is_windows_drive_path(&normalized)
        || segments.contains(&"..")
    {
        return Err(unsafe_path(artifact));
    }
    let parts: Vec<&str> = segments
        .into_iter()
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    if parts.is_empty() {
        return Err(unsafe_path(artifact));
    }
    let mut path = dest.to_path_buf();
    for part in parts {
        path.push(part);
    }
    Ok(path)
}

/// `C:`, `C:/x` and similar: absolute or drive-relative on Windows.
fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

async fn download_artifacts(
    session: &Session,
    build_url: &str,
    artifacts: &[ArtifactEntry],
    dest: &Path,
    force: bool,
) -> Result<(), CliError> {
    let mut downloaded = 0;
    let mut skipped = 0;
    for artifact in artifacts {
        let dest_path = artifact_dest_path(dest, artifact)?;
        if !force && dest_path.exists() {
            print_hint(&format!(
                "Skipped {} (already exists; pass --force to overwrite).",
                artifact.relative_path
            ));
            skipped += 1;
            continue;
        }
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                CliError::usage(
                    format!("Cannot create directory {}.", parent.display()),
                    vec![error.to_string()],
                )
            })?;
        }
        let bytes = session
            .client
            .download_artifact(build_url, &artifact.relative_path, &dest_path)
            .await?;
        print_ok(&format!(
            "Downloaded {} -> {} ({bytes} bytes)",
            artifact.relative_path,
            dest_path.display()
        ));
        downloaded += 1;
    }
    let skipped_note = if skipped > 0 {
        format!(" ({skipped} skipped)")
    } else {
        String::new()
    };
    print_ok(&format!(
        "Downloaded {downloaded} artifact{} to {}{skipped_note}.",
        plural(downloaded),
        dest.display()
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(relative_path: &str) -> ArtifactEntry {
        ArtifactEntry {
            file_name: relative_path
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string(),
            relative_path: relative_path.to_string(),
        }
    }

    #[test]
    fn artifact_paths_stay_inside_the_destination() {
        let dest = Path::new("/tmp/out");
        assert_eq!(
            artifact_dest_path(dest, &entry("dist/./app.jar")).unwrap(),
            PathBuf::from("/tmp/out/dist/app.jar")
        );
        assert_eq!(
            artifact_dest_path(dest, &entry("dist\\win.zip")).unwrap(),
            PathBuf::from("/tmp/out/dist/win.zip")
        );
        for unsafe_path in [
            "",
            "/etc/passwd",
            "C:/x",
            "c:x",
            "../x",
            "a/../../x",
            "a\\..\\x",
            ".",
            "./",
        ] {
            let error = artifact_dest_path(dest, &entry(unsafe_path)).unwrap_err();
            assert_eq!(error.code, ErrorCode::ArtifactPathUnsafe, "{unsafe_path:?}");
        }
    }

    #[test]
    fn requested_artifacts_match_by_path_or_name_once() {
        let artifacts = vec![entry("dist/app.jar"), entry("report.html")];
        let picked = filter_artifacts(
            &artifacts,
            &["app.jar".to_string(), "dist/app.jar".to_string()],
        )
        .unwrap();
        assert_eq!(picked, vec![entry("dist/app.jar")]);
        let error = filter_artifacts(&artifacts, &["a".to_string(), "b".to_string()]).unwrap_err();
        assert_eq!(error.message, "Requested artifacts not found: a, b.");
    }
}
