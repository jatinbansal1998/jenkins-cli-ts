//! `params`: a job's parameter definitions. Ported from
//! `src/commands/params.ts`.

use super::{job_query, non_interactive, open_session};
use crate::cli::args::GlobalArgs;
use crate::cli::commands::ParamsArgs;
use crate::context::Context;
use crate::error::CliError;
use crate::format::format_table;
use crate::jenkins::models::JobParameterDefinition;
use crate::output::{emit_json_success, print_line, print_ok};
use crate::session::Session;
use crate::targets::resolve_job_target;

pub async fn run(ctx: &Context, global: &GlobalArgs, args: &ParamsArgs) -> Result<(), CliError> {
    let session = open_session(ctx, global, "params")?;
    run_with(ctx, &session, global, args).await
}

/// `run` on an open session, as the interactive menus call it.
pub async fn run_with(
    ctx: &Context,
    session: &Session,
    global: &GlobalArgs,
    args: &ParamsArgs,
) -> Result<(), CliError> {
    let job = job_query(&args.job)?;
    if job.as_deref().is_some_and(|job| !job.is_empty())
        && args
            .job
            .job_url
            .as_deref()
            .is_some_and(|url| !url.is_empty())
    {
        return Err(CliError::usage(
            "Provide either --job or --job-url, not both.",
            vec!["Remove one of the flags and try again.".to_string()],
        ));
    }
    let target = resolve_job_target(
        session,
        job.as_deref(),
        args.job.job_url.as_deref(),
        non_interactive(ctx, global) || global.json,
    )
    .await?;
    let definitions = session
        .client
        .get_job_parameter_definitions(&target.job_url)
        .await?;
    if global.json {
        let data: Vec<JobParameterDefinition> =
            definitions.into_iter().map(json_definition).collect();
        emit_json_success("params", &data);
        return Ok(());
    }
    if definitions.is_empty() {
        print_ok("No parameter definitions found for this job.");
        return Ok(());
    }
    print_line(&format_parameters_table(&definitions));
    Ok(())
}

/// Sensitive defaults never leave the CLI; the Jenkins class is internal.
fn json_definition(definition: JobParameterDefinition) -> JobParameterDefinition {
    JobParameterDefinition {
        description: definition.description.filter(|text| !text.is_empty()),
        default_value: if definition.sensitive {
            None
        } else {
            definition.default_value
        },
        choices: definition.choices.filter(|choices| !choices.is_empty()),
        jenkins_class: None,
        ..definition
    }
}

pub fn format_parameters_table(definitions: &[JobParameterDefinition]) -> String {
    let mut rows = vec![
        ["NAME", "TYPE", "DEFAULT", "CHOICES", "DESCRIPTION"]
            .iter()
            .map(|cell| cell.to_string())
            .collect::<Vec<String>>(),
    ];
    for definition in definitions {
        rows.push(vec![
            definition.name.clone(),
            definition.kind.as_str().to_string(),
            if definition.sensitive {
                String::new()
            } else {
                definition
                    .default_value
                    .as_ref()
                    .map(|value| value.text())
                    .unwrap_or_default()
            },
            definition
                .choices
                .as_ref()
                .map(|choices| choices.join(", "))
                .unwrap_or_default(),
            definition.description.clone().unwrap_or_default(),
        ]);
    }
    format_table(&rows)
}
