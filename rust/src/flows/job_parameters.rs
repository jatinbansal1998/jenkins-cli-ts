//! Asks for each discovered job parameter, shows a summary and confirms.
//! Ported from `src/interactive-job-parameters.ts`.

use std::collections::BTreeSet;

use indexmap::IndexMap;

use super::build_pre::ConfiguredParameters;
use crate::error::{CliError, ErrorCode};
use crate::jenkins::models::{JobParameterDefinition, ParameterDefault, ParameterType};
use crate::jenkins::normalize::validate_build_parameters;
use crate::output::print_line;
use crate::prompts::{self, PromptOption, Text};

/// `select_branch` asks for the branch parameter's value when neither
/// `branch` nor the given values have it; it fails with
/// `OPERATION_CANCELLED` when the user backs out. `Ok(None)`: cancelled.
pub async fn prompt_for_discovered_parameters(
    definitions: &[JobParameterDefinition],
    branch_param: &str,
    branch: &str,
    given: &IndexMap<String, String>,
    select_branch: impl AsyncFnOnce() -> Result<String, CliError>,
) -> Result<Option<ConfiguredParameters>, CliError> {
    let mut values = given.clone();
    let mut branch = branch.trim().to_string();
    if !branch.is_empty() && values.contains_key(branch_param) {
        return Err(CliError::usage(
            format!("Parameter key \"{branch_param}\" conflicts with --branch."),
            vec![format!(
                "Remove --param {branch_param}=... or omit --branch."
            )],
        ));
    }

    let mut select_branch = Some(select_branch);
    for definition in definitions {
        if definition.name == branch_param {
            if branch.is_empty() {
                if let Some(supplied) = values.shift_remove(&definition.name) {
                    branch = supplied.trim().to_string();
                } else if let Some(select) = select_branch.take() {
                    match select().await {
                        Ok(selected) => branch = selected,
                        Err(error) if error.code == ErrorCode::OperationCancelled => {
                            return Ok(None);
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            continue;
        }
        if values.contains_key(&definition.name) {
            continue;
        }
        let Some(value) = prompt_for_definition(definition)? else {
            return Ok(None);
        };
        values.insert(definition.name.clone(), value);
    }

    let mut combined = values.clone();
    if !branch.is_empty() {
        combined.insert(branch_param.to_string(), branch.clone());
    }
    let mut validated = validate_build_parameters(definitions, &combined)?;
    if !branch.is_empty() {
        validated.params.shift_remove(branch_param);
    }
    print_parameter_summary(definitions, &combined, &validated.sensitive_names);
    if prompts::confirm("Start build with these parameters?", true)? != Some(true) {
        return Ok(None);
    }
    Ok(Some(ConfiguredParameters {
        branch,
        custom_params: validated.params,
        sensitive_names: validated.sensitive_names,
    }))
}

fn prompt_for_definition(definition: &JobParameterDefinition) -> Result<Option<String>, CliError> {
    let message = match definition.description.as_deref().filter(|d| !d.is_empty()) {
        Some(description) => format!("{} — {description}", definition.name),
        None => definition.name.clone(),
    };
    let default_text = match &definition.default_value {
        Some(ParameterDefault::Text(text)) => Some(text.clone()),
        _ => None,
    };
    if definition.kind == ParameterType::Boolean {
        let initial = matches!(definition.default_value, Some(ParameterDefault::Flag(true)));
        return Ok(prompts::confirm(&message, initial)?.map(|answer| answer.to_string()));
    }
    if definition.kind == ParameterType::Choice
        && let Some(choices) = definition.choices.as_ref().filter(|c| !c.is_empty())
    {
        let options: Vec<PromptOption> = choices
            .iter()
            .map(|choice| PromptOption::new(choice, choice))
            .collect();
        let initial = default_text
            .as_deref()
            .filter(|text| choices.iter().any(|c| c == text));
        return prompts::select(&message, &options, initial);
    }
    if definition.sensitive || definition.kind == ParameterType::Password {
        return prompts::password(&message, None);
    }
    prompts::text(Text {
        message: &message,
        placeholder: definition.description.as_deref(),
        default: default_text.as_deref(),
        validate: None,
    })
}

/// Sensitive values print as `<redacted>`.
pub fn print_parameter_summary(
    definitions: &[JobParameterDefinition],
    params: &IndexMap<String, String>,
    sensitive_names: &BTreeSet<String>,
) {
    print_line("Parameter summary:");
    for (name, value) in params {
        let sensitive = definitions
            .iter()
            .any(|definition| &definition.name == name && definition.sensitive)
            || sensitive_names.contains(name);
        let shown = if sensitive { "<redacted>" } else { value };
        print_line(&format!("  {name}: {shown}"));
    }
}
