//! `params`: a job's parameter definitions.

use super::{check_job_exclusivity, job_query, open_session};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::ParamsArgs;
use crate::context::Context;
use crate::error::CliError;
use crate::format::{format_table, table_header};
use crate::jenkins::models::JobParameterDefinition;
use crate::output::{emit_json_success, print_line, print_ok};
use crate::session::{OutputMode, Session};
use crate::targets::resolve_job_target;

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &ParamsArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "params")?;
    run_with(&session, args).await
}

pub async fn run_with(session: &Session, args: &ParamsArgs) -> Result<(), CliError> {
    let job = job_query(&args.job)?;
    check_job_exclusivity(job.as_deref(), args.job.job_url.as_deref())?;
    let target = resolve_job_target(
        session,
        job.as_deref(),
        args.job.job_url.as_deref(),
        !session.interactive(),
    )
    .await?;
    let definitions = session
        .client
        .get_job_parameter_definitions(&target.job_url)
        .await?;
    if session.mode == OutputMode::Json {
        let data: Vec<JobParameterDefinition> =
            definitions.into_iter().map(json_definition).collect();
        emit_json_success("params", &data);
        return Ok(());
    }
    if definitions.is_empty() {
        print_ok("No parameter definitions found for this job.");
    } else {
        print_line(&format_parameters_table(&definitions));
    }
    Ok(())
}

fn json_definition(def: JobParameterDefinition) -> JobParameterDefinition {
    JobParameterDefinition {
        description: def.description.filter(|t| !t.is_empty()),
        default_value: (!def.sensitive).then_some(def.default_value).flatten(),
        choices: def.choices.filter(|c| !c.is_empty()),
        jenkins_class: None,
        ..def
    }
}

pub fn format_parameters_table(definitions: &[JobParameterDefinition]) -> String {
    let mut rows = vec![table_header(&[
        "NAME",
        "TYPE",
        "DEFAULT",
        "CHOICES",
        "DESCRIPTION",
    ])];
    for def in definitions {
        rows.push(vec![
            def.name.clone(),
            def.kind.as_str().to_string(),
            if def.sensitive {
                String::new()
            } else {
                def.default_value
                    .as_ref()
                    .map(|v| v.text())
                    .unwrap_or_default()
            },
            def.choices
                .as_ref()
                .map(|c| c.join(", "))
                .unwrap_or_default(),
            def.description.clone().unwrap_or_default(),
        ]);
    }
    format_table(&rows)
}
