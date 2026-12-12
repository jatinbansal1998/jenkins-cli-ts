//! `artifacts`: list a build's archived files and download them.

use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use super::{build_selector, open_session, resolve_completed_build};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::ArtifactsArgs;
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::format::{format_table, plural_s, table_header};
use crate::jenkins::models::ArtifactEntry;
use crate::output::{emit_json_success, print_hint, print_line, print_ok};
use crate::prompts::{self, PromptOption, Text, operation_cancelled};
use crate::session::{OutputMode, Session};
use crate::targets::resolve_build_selector;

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
    let requested: Vec<String> = args
        .artifact
        .iter()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect();
    if session.mode == OutputMode::Json
        && (args.download || args.dest.is_some() || !requested.is_empty() || args.force)
    {
        return Err(CliError::usage(
            "--json supports artifact listing only and cannot be combined with download options.",
            vec!["Remove --download, --dest, --artifact, and --force.".to_string()],
        ));
    }
    let non_interactive = !session.interactive();
    let selector = build_selector(
        &args.job,
        args.build.build.as_deref(),
        args.build_url.build_url.as_deref(),
        None,
    )?;
    let target = resolve_build_selector(&session, &selector, non_interactive).await?;
    let (build_url, label, _) =
        resolve_completed_build(&session, target, "Artifacts require a build or job target.")
            .await?;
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
    let mut rows = vec![table_header(&["File", "Relative Path"])];
    rows.extend(
        artifacts
            .iter()
            .map(|e| vec![e.file_name.clone(), e.relative_path.clone()]),
    );
    print_line(&format_table(&rows));
    print_ok(&format!(
        "{} artifact{} for {label}.",
        artifacts.len(),
        plural_s(artifacts.len())
    ));

    if !args.download && requested.is_empty() {
        if non_interactive {
            return Ok(());
        }
        let selected = prompt_for_artifacts(&artifacts)?;
        if selected.is_empty() {
            print_ok("No artifacts selected.");
            return Ok(());
        }
        let dest = prompt_for_dest(args.dest.as_deref())?;
        return download_artifacts(&session, &build_url, &selected, &dest, args.force).await;
    }
    let selected = if requested.is_empty() {
        artifacts
    } else {
        filter_artifacts(&artifacts, &requested)?
    };
    let dest = normalize_dest(args.dest.as_deref())?;
    download_artifacts(&session, &build_url, &selected, &dest, args.force).await
}

fn filter_artifacts(
    artifacts: &[ArtifactEntry],
    requested: &[String],
) -> Result<Vec<ArtifactEntry>, CliError> {
    let mut selected = Vec::new();
    let mut unknown = Vec::new();
    for value in requested {
        match artifacts
            .iter()
            .find(|e| &e.relative_path == value || &e.file_name == value)
        {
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
                plural_s(unknown.len()),
                unknown.join(", ")
            ),
            vec!["Run `artifacts` without --download to list available artifacts.".to_string()],
        ));
    }
    Ok(selected)
}

fn prompt_for_artifacts(artifacts: &[ArtifactEntry]) -> Result<Vec<ArtifactEntry>, CliError> {
    let options: Vec<PromptOption> = artifacts
        .iter()
        .map(|e| PromptOption::new(&e.relative_path, &e.relative_path))
        .collect();
    let chosen =
        prompts::multiselect("Select artifacts to download", &options, false)?.unwrap_or_default();
    Ok(artifacts
        .iter()
        .filter(|e| chosen.contains(&e.relative_path))
        .cloned()
        .collect())
}

fn prompt_for_dest(dest: Option<&str>) -> Result<PathBuf, CliError> {
    let fallback = normalize_dest(dest)?;
    let fallback_text = fallback.display().to_string();
    let answer = prompts::text(Text {
        message: "Destination directory",
        default: Some(&fallback_text),
        ..Text::default()
    })?
    .ok_or_else(operation_cancelled)?;
    if answer.trim().is_empty() {
        Ok(fallback)
    } else {
        normalize_dest(Some(&answer))
    }
}

fn normalize_dest(dest: Option<&str>) -> Result<PathBuf, CliError> {
    let cwd = std::env::current_dir()
        .map_err(|e| CliError::usage("Cannot read the current directory.", vec![e.to_string()]))?;
    match dest.map(str::trim).filter(|v| !v.is_empty()) {
        Some(value) => Ok(lexical_join(&cwd, Path::new(value))),
        None => Ok(cwd),
    }
}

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

fn artifact_dest_path(dest: &Path, artifact: &ArtifactEntry) -> Result<PathBuf, CliError> {
    let relative = artifact.relative_path.trim();
    let normalized = relative.replace('\\', "/");
    let bytes = normalized.as_bytes();
    let is_win_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let segments: Vec<&str> = normalized.split('/').collect();
    if relative.is_empty()
        || normalized.starts_with('/')
        || is_win_drive
        || segments.contains(&"..")
    {
        return Err(unsafe_path(artifact));
    }
    let parts: Vec<&str> = segments
        .into_iter()
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if parts.is_empty() {
        return Err(unsafe_path(artifact));
    }
    let mut path = dest.to_path_buf();
    path.extend(parts);
    Ok(path)
}

async fn download_artifacts(
    session: &Session,
    build_url: &str,
    artifacts: &[ArtifactEntry],
    dest: &Path,
    force: bool,
) -> Result<(), CliError> {
    let (mut downloaded, mut skipped) = (0, 0);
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
            std::fs::create_dir_all(parent).map_err(|e| {
                CliError::usage(
                    format!("Cannot create directory {}.", parent.display()),
                    vec![e.to_string()],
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
        plural_s(downloaded),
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
