//! Interactive prompts. Ported from `src/clack.ts` and `src/prompts/*`.
//!
//! Select, confirm, text, password and multiselect are cliclack's; the job
//! picker's autocomplete and the branch picker are our own, on `console` key
//! events, as the TS ones were custom prompts on `@clack/core`.
//!
//! Every prompt returns `Ok(None)` when the user cancels it (Esc or Ctrl-C),
//! like clack's cancel symbol: each caller decides whether that means "back"
//! or `OPERATION_CANCELLED` (exit 130).

mod autocomplete;
mod branch_picker;
mod screen;

use std::io;

pub use autocomplete::{AutocompleteState, autocomplete, autocomplete_multiselect};
pub use branch_picker::{BranchPickerState, branch_picker};
pub use screen::RawMode;

use crate::error::{CliError, ErrorCode};

/// One row of a select-style prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptOption {
    pub value: String,
    pub label: String,
}

impl PromptOption {
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> PromptOption {
        PromptOption {
            value: value.into(),
            label: label.into(),
        }
    }
}

/// A validation rule: `Err(message)` keeps the prompt open with that message.
pub type Validator = Box<dyn Fn(&str) -> Result<(), String>>;

/// The error for an operation the user backed out of (exit 130).
pub fn operation_cancelled() -> CliError {
    CliError::new(
        ErrorCode::OperationCancelled,
        "Operation cancelled.",
        vec![],
    )
}

/// Esc and Ctrl-C come back from cliclack as `Interrupted`.
fn cancelled_or<T>(result: io::Result<T>) -> Result<Option<T>, CliError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(None),
        Err(error) => Err(prompt_failed(error)),
    }
}

fn prompt_failed(error: io::Error) -> CliError {
    CliError::new(
        ErrorCode::UnexpectedError,
        format!("Interactive prompt failed: {error}"),
        vec!["Pass --non-interactive with the needed flags.".to_string()],
    )
}

pub fn select(
    message: &str,
    options: &[PromptOption],
    initial: Option<&str>,
) -> Result<Option<String>, CliError> {
    let _raw = screen::RawMode::enter();
    let mut prompt = cliclack::select(message);
    for option in options {
        prompt = prompt.item(option.value.clone(), &option.label, "");
    }
    if let Some(initial) = initial {
        prompt = prompt.initial_value(initial.to_string());
    }
    cancelled_or(prompt.interact())
}

pub fn confirm(message: &str, initial: bool) -> Result<Option<bool>, CliError> {
    let _raw = screen::RawMode::enter();
    cancelled_or(cliclack::confirm(message).initial_value(initial).interact())
}

/// A text prompt. `default` is what an empty answer becomes (clack's
/// `defaultValue`, and also stands in for its prefilled `initialValue`,
/// which cliclack lacks: Enter on an empty field keeps it).
#[derive(Default)]
pub struct Text<'a> {
    pub message: &'a str,
    pub placeholder: Option<&'a str>,
    pub default: Option<&'a str>,
    pub validate: Option<Validator>,
}

pub fn text(options: Text<'_>) -> Result<Option<String>, CliError> {
    let _raw = screen::RawMode::enter();
    let mut prompt = cliclack::input(options.message).required(false);
    if let Some(placeholder) = options.placeholder.filter(|text| !text.is_empty()) {
        prompt = prompt.placeholder(placeholder);
    }
    if let Some(default) = options.default.filter(|text| !text.is_empty()) {
        prompt = prompt.default_input(default);
    }
    if let Some(validate) = options.validate {
        prompt = prompt.validate(move |input: &String| validate(input));
    }
    cancelled_or(prompt.interact::<String>())
}

pub fn password(message: &str, validate: Option<Validator>) -> Result<Option<String>, CliError> {
    let _raw = screen::RawMode::enter();
    let mut prompt = cliclack::password(message).mask('*').allow_empty();
    if let Some(validate) = validate {
        prompt = prompt.validate(move |input: &String| validate(input));
    }
    cancelled_or(prompt.interact())
}

pub fn multiselect(
    message: &str,
    options: &[PromptOption],
    required: bool,
) -> Result<Option<Vec<String>>, CliError> {
    let _raw = screen::RawMode::enter();
    let mut prompt = cliclack::multiselect(message).required(required);
    for option in options {
        prompt = prompt.item(option.value.clone(), &option.label, "");
    }
    cancelled_or(prompt.interact())
}
