//! `run`: list running builds; interactively, pick one to open in the
//! browser. Ported from `src/commands/run.ts`.

use super::open_session;
use crate::cli::args::{GlobalArgs, JsonArg};
use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::format::json::json_running_build;
use crate::jenkins::models::RunningBuild;
use crate::output::{emit_json_success, print_hint, print_line, print_ok};
use crate::process::open_in_browser;
use crate::prompts::{self, PromptOption};
use crate::session::OutputMode;

pub async fn run(ctx: &Context, global: &GlobalArgs, _args: &JsonArg) -> Result<(), CliError> {
    let session = open_session(ctx, global, "run")?;
    let builds = session.client.list_running_builds().await?;
    if session.mode == OutputMode::Json {
        let data: Vec<_> = builds.iter().map(json_running_build).collect();
        emit_json_success("run", &data);
        return Ok(());
    }
    if builds.is_empty() {
        print_ok("no running builds");
        return Ok(());
    }
    if !session.interactive() {
        for build in &builds {
            print_line(&format!(
                "{}: {}",
                running_build_label(build),
                build.build_url
            ));
        }
        return Ok(());
    }
    let options: Vec<PromptOption> = builds
        .iter()
        .map(|build| PromptOption::new(&build.build_url, running_build_label(build)))
        .collect();
    let Some(selection) = prompts::select("Select a running build", &options, None)? else {
        return Ok(());
    };
    let Some(selected) = builds.iter().find(|build| build.build_url == selection) else {
        return Err(CliError::new(
            ErrorCode::BuildNotFound,
            "Selected running build is no longer available.",
            vec![],
        ));
    };
    if !open_in_browser(&selected.build_url) {
        print_line(&selected.build_url);
        print_hint("Could not open the browser. Open the build URL manually.");
    }
    Ok(())
}

/// `folder/job #12`, as the pickers show a running build.
pub fn running_build_label(build: &RunningBuild) -> String {
    let name = build
        .full_job_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&build.job_name);
    format!("{name} #{}", build.build_number)
}
