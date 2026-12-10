//! `run`: list running builds. Ported from `src/commands/run.ts`; picking
//! one to open in the browser is PR 2c.

use super::{non_interactive, not_ported, open_session};
use crate::cli::args::{GlobalArgs, JsonArg};
use crate::context::Context;
use crate::error::CliError;
use crate::format::json::json_running_build;
use crate::output::{emit_json_success, print_line, print_ok};

pub async fn run(ctx: &Context, global: &GlobalArgs, _args: &JsonArg) -> Result<(), CliError> {
    let session = open_session(ctx, global, "run")?;
    let builds = session.client.list_running_builds().await?;
    if global.json {
        let data: Vec<_> = builds.iter().map(json_running_build).collect();
        emit_json_success("run", &data);
        return Ok(());
    }
    if builds.is_empty() {
        print_ok("no running builds");
        return Ok(());
    }
    if !non_interactive(global) {
        return Err(not_ported("the running-build picker"));
    }
    for build in &builds {
        let name = build
            .full_job_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&build.job_name);
        print_line(&format!(
            "{name} #{}: {}",
            build.build_number, build.build_url
        ));
    }
    Ok(())
}
