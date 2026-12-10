//! `create`: make a Jenkins item from a config.xml file or by copying a job.
//! Ported from `src/commands/create.ts`.

use serde::Serialize;

use super::config::read_config_xml;
use super::{non_interactive, open_session};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::CreateArgs;
use crate::config::resolve::assert_protected_mutation_allowed;
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::jenkins::client::CreateItemSource;
use crate::jenkins::urls::job_url_to_full_name;
use crate::jobs::invalidate_job_cache;
use crate::output::{emit_json_success, print_ok, print_warning};
use crate::session::Session;
use crate::targets::{UrlFlag, normalize_controller_target_url, resolve_job_target};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CreatedItem {
    name: String,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    copied_from: Option<String>,
    /// Copied jobs Jenkins still will not build until they are saved.
    #[serde(skip_serializing_if = "Option::is_none")]
    held: Option<Vec<String>>,
}

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &CreateArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "create")?;
    let created =
        perform_create(&session, args, non_interactive(ctx, global) || global.json).await?;
    invalidate_job_cache(&session.cache_dir, &session.env.jenkins_url);
    if global.json {
        emit_json_success("create", &created);
    } else {
        print_ok(&format!("Created \"{}\" at {}", created.name, created.url));
    }
    Ok(())
}

async fn perform_create(
    session: &Session,
    args: &CreateArgs,
    non_interactive: bool,
) -> Result<CreatedItem, CliError> {
    let name = args.name.trim().to_string();
    if name.is_empty() {
        return Err(CliError::usage(
            "Missing required <name>.",
            vec!["Run `jenkins-cli create <name> --config <file>` or `jenkins-cli create <name> --copy-from <job>`.".to_string()],
        ));
    }
    if name.contains('/') {
        return Err(CliError::usage(
            "Item names cannot contain '/'.",
            vec!["Pass --folder-url <url> to create the item inside a folder.".to_string()],
        ));
    }
    let present = |value: &Option<String>| value.as_deref().is_some_and(|text| !text.is_empty());
    if present(&args.config) == present(&args.copy_from) {
        return Err(CliError::usage(
            "Provide exactly one of --config <file> or --copy-from <job>.",
            vec![
                "--config posts the file as the item's config.xml.".to_string(),
                "--copy-from copies an existing job or folder.".to_string(),
            ],
        ));
    }
    assert_protected_mutation_allowed(&session.env)?;
    let parent_url = match args.folder_url.as_deref().filter(|url| !url.is_empty()) {
        Some(folder) => Some(normalize_controller_target_url(
            folder,
            &session.env.jenkins_url,
            UrlFlag::FolderUrl,
        )?),
        None => None,
    };
    let client = &session.client;
    if let Some(path) = args.config.as_deref().filter(|path| !path.is_empty()) {
        let config_xml = read_config_xml(path, "--config")?;
        let url = client
            .create_item(
                &name,
                parent_url.as_deref(),
                CreateItemSource::ConfigXml(config_xml),
            )
            .await?;
        return Ok(CreatedItem {
            name,
            url,
            copied_from: None,
            held: None,
        });
    }
    let copy_from = args.copy_from.as_deref().unwrap_or_default().trim();
    let job_url = if url::Url::parse(copy_from).is_ok() {
        normalize_controller_target_url(copy_from, &session.env.jenkins_url, UrlFlag::CopyFrom)?
    } else {
        resolve_job_target(session, Some(copy_from), None, non_interactive)
            .await?
            .job_url
    };
    let Some(full_name) = job_url_to_full_name(&job_url) else {
        return Err(CliError::new(
            ErrorCode::JobNotFound,
            "Could not resolve --copy-from to a Jenkins item.",
            vec!["Pass a job name from `jenkins-cli list` or a full Jenkins job URL.".to_string()],
        ));
    };
    // A leading "/" makes Jenkins resolve the source from the controller root
    // even when the new item is created inside a folder.
    let url = client
        .create_item(
            &name,
            parent_url.as_deref(),
            CreateItemSource::CopyFrom(format!("/{full_name}")),
        )
        .await?;
    let held = release_copy(session, &url).await;
    Ok(CreatedItem {
        name,
        url,
        copied_from: Some(full_name),
        held: Some(held),
    })
}

/// The item already exists, so a failure to release it is a warning:
/// failing the command would invite a retry that hits the duplicate name.
async fn release_copy(session: &Session, url: &str) -> Vec<String> {
    let held = match session.client.release_copied_item(url).await {
        Ok(held) => held,
        Err(error) => {
            print_warning(&format!(
                "Could not save the copy at {url} ({}). Jenkins will not build a copied job until it is saved: open its configure page and click Save.",
                error.message
            ));
            return vec![url.to_string()];
        }
    };
    for job_url in &held {
        print_warning(&format!(
            "Jenkins will not build {job_url} until it is saved. Open {job_url}configure and click Save."
        ));
    }
    held
}
