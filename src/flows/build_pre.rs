//! Before an interactive build: pick the job, then the branch, custom
//! parameters or the job's discovered parameters.
//!
//! Each handler returns the next step directly, so the transitions sit
//! next to the decisions that pick them and are tested through the handlers.

use std::collections::BTreeSet;
use std::path::PathBuf;

use indexmap::IndexMap;

use super::{Step, Terminal};
use crate::error::{CliError, ErrorCode};
use crate::jenkins::models::{JenkinsJob, JobParameterDefinition};
use crate::jobs::fuzzy::job_display_name;
use crate::jobs::state::{
    cached_branch_history, cached_branches, dedupe_case_insensitive, remove_branch,
    remove_cached_branch,
};
use crate::output::{print_error, print_hint};
use crate::prompts::{self, PromptOption, Text};

pub const BRANCH_REMOVE_VALUE: &str = "__jenkins_cli_remove_branch__";
const BUILD_WITH_PARAMS_VALUE: &str = "__jenkins_cli_build_with_params__";
const BUILD_WITH_CUSTOM_PARAMS_VALUE: &str = "__jenkins_cli_build_with_custom_params__";
const BUILD_WITHOUT_PARAMS_VALUE: &str = "__jenkins_cli_build_without_params__";
const BUILD_CONFIGURE_DISCOVERED_VALUE: &str = "__jenkins_cli_configure_discovered_params__";
const CUSTOM_MORE_ADD_VALUE: &str = "__jenkins_cli_custom_more_add__";
const CUSTOM_MORE_BUILD_VALUE: &str = "__jenkins_cli_custom_more_build__";
const CUSTOM_MORE_CANCEL_VALUE: &str = "__jenkins_cli_custom_more_cancel__";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildPreState {
    /// The job picker.
    Entry,
    DiscoveredMode,
    ConfigureDiscovered,
    BranchMode,
    PrepareBranch,
    BranchSelect,
    BranchRemove,
    BranchEntry,
    CustomConfirm,
    CustomKey,
    CustomValue,
    CustomMore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterMode {
    Branch,
    Custom,
    Without,
    Discovered,
}

/// What the build will be triggered with, filled in as the flow runs.
#[derive(Debug, Clone, Default)]
pub struct BuildPreContext {
    pub cache_dir: PathBuf,
    pub jenkins_url: String,
    /// `--job-url` was given, so Esc from the build mode exits instead of
    /// reopening the job picker.
    pub job_selection_locked: bool,
    pub initial_query: Option<String>,
    pub selected_job_url: Option<String>,
    pub selected_job_label: Option<String>,
    pub branch_param: String,
    pub branch: String,
    pub custom_params: IndexMap<String, String>,
    /// Trigger with Jenkins' defaults.
    pub default_branch: bool,
    pub parameter_mode: Option<ParameterMode>,
    pub build_mode_prompted: bool,
    pub branch_choices: Vec<String>,
    pub removable_branches: Vec<String>,
    pub pending_custom_param_key: Option<String>,
    pub last_added_custom_param_key: Option<String>,
    pub parameter_definitions: Option<Vec<JobParameterDefinition>>,
    pub parameter_discovery_attempted: bool,
    pub sensitive_parameter_names: BTreeSet<String>,
    /// Current local git branch, offered first in branch choices when set.
    pub git_branch: Option<String>,
}

/// Branch choices with the current git branch first (deduplicated
/// case-insensitively against cached/default branches).
pub fn branch_choices_with_git(cached: &[String], git_branch: Option<&str>) -> Vec<String> {
    let mut combined = Vec::with_capacity(cached.len() + 1);
    if let Some(branch) = git_branch.map(str::trim).filter(|b| !b.is_empty()) {
        combined.push(branch.to_string());
    }
    combined.extend(cached.iter().cloned());
    dedupe_case_insensitive(&combined)
}

/// Builds picker rows, labelling the current git branch while keeping the
/// raw branch name as the submitted value.
pub fn branch_picker_options(
    choices: &[String],
    removable: &[String],
    git_branch: Option<&str>,
) -> Vec<PromptOption> {
    let git_branch = git_branch.map(str::trim).filter(|b| !b.is_empty());
    let mut options: Vec<PromptOption> = choices
        .iter()
        .map(|branch| {
            let label = if git_branch.is_some_and(|current| current.eq_ignore_ascii_case(branch)) {
                format!("{branch} (current git branch)")
            } else {
                branch.clone()
            };
            PromptOption::new(branch, label)
        })
        .collect();
    if !removable.is_empty() {
        options.push(PromptOption::new(
            BRANCH_REMOVE_VALUE,
            "Remove cached branch",
        ));
    }
    options
}

/// The job picker's answer.
pub enum JobPick {
    Selected(Box<JenkinsJob>),
    /// What was typed, offered again if the picker reopens.
    Cancelled(String),
}

/// The discovered parameters as answered by the user (`None`: cancelled).
pub struct ConfiguredParameters {
    pub branch: String,
    pub custom_params: IndexMap<String, String>,
    pub sensitive_names: BTreeSet<String>,
}

impl BuildPreContext {
    pub fn picked(&mut self, pick: JobPick) -> Step<BuildPreState> {
        match pick {
            JobPick::Cancelled(typed) => {
                self.initial_query = Some(typed);
                Step::Done(Terminal::ExitCommand)
            }
            JobPick::Selected(job) => {
                self.selected_job_url = Some(job.url.clone());
                self.selected_job_label = Some(job_display_name(&job));
                self.initial_query = None;
                self.build_mode_prompted = false;
                self.parameter_mode = None;
                self.parameter_definitions = None;
                self.parameter_discovery_attempted = false;
                Step::Go(BuildPreState::PrepareBranch)
            }
        }
    }

    fn reset_values(&mut self) {
        self.branch.clear();
        self.custom_params.clear();
        self.pending_custom_param_key = None;
        self.last_added_custom_param_key = None;
    }

    pub fn select_build_mode(&mut self, value: &str) -> Step<BuildPreState> {
        self.build_mode_prompted = true;
        match value {
            BUILD_WITHOUT_PARAMS_VALUE => {
                self.parameter_mode = Some(ParameterMode::Without);
                self.default_branch = true;
                self.reset_values();
                Step::Done(Terminal::Complete)
            }
            BUILD_WITH_CUSTOM_PARAMS_VALUE => {
                self.parameter_mode = Some(ParameterMode::Custom);
                self.default_branch = false;
                self.reset_values();
                Step::Go(BuildPreState::CustomKey)
            }
            BUILD_WITH_PARAMS_VALUE => {
                self.parameter_mode = Some(ParameterMode::Branch);
                self.default_branch = false;
                self.reset_values();
                Step::Go(BuildPreState::PrepareBranch)
            }
            _ => {
                self.parameter_mode = Some(ParameterMode::Branch);
                Step::Go(BuildPreState::PrepareBranch)
            }
        }
    }

    pub fn select_discovered_mode(&mut self, value: &str) -> Step<BuildPreState> {
        self.build_mode_prompted = true;
        if value == BUILD_WITHOUT_PARAMS_VALUE {
            self.parameter_mode = Some(ParameterMode::Without);
            self.default_branch = true;
            self.branch.clear();
            self.custom_params.clear();
            return Step::Done(Terminal::Complete);
        }
        self.parameter_mode = Some(ParameterMode::Discovered);
        self.default_branch = false;
        Step::Go(BuildPreState::ConfigureDiscovered)
    }

    /// Esc from a build-mode menu.
    pub fn leave_build_mode(&self) -> Step<BuildPreState> {
        if self.job_selection_locked {
            Step::Done(Terminal::ExitCommand)
        } else {
            Step::Go(BuildPreState::Entry)
        }
    }

    /// After discovery: which question comes next. Branch choices are read
    /// only when the branch picker will show them.
    pub fn after_discovery(&mut self) -> Step<BuildPreState> {
        if self
            .parameter_definitions
            .as_ref()
            .is_some_and(|definitions| !definitions.is_empty())
        {
            let has_values = !self.branch.trim().is_empty() || !self.custom_params.is_empty();
            if has_values || self.parameter_mode == Some(ParameterMode::Discovered) {
                self.parameter_mode = Some(ParameterMode::Discovered);
                return Step::Go(BuildPreState::ConfigureDiscovered);
            }
            if self.default_branch {
                return Step::Done(Terminal::Complete);
            }
            return Step::Go(BuildPreState::DiscoveredMode);
        }

        self.branch = self.branch.trim().to_string();
        if self.default_branch || !self.branch.is_empty() || !self.custom_params.is_empty() {
            return Step::Done(Terminal::Complete);
        }
        if !self.build_mode_prompted {
            self.build_mode_prompted = true;
            return Step::Go(BuildPreState::BranchMode);
        }
        match self.parameter_mode {
            Some(ParameterMode::Custom) => return Step::Go(BuildPreState::CustomKey),
            Some(ParameterMode::Branch) => {}
            _ => return Step::Go(BuildPreState::BranchMode),
        }
        let job_url = self.job_url();
        if job_url.is_empty() {
            return Step::Go(BuildPreState::Entry);
        }
        self.branch_choices = branch_choices_with_git(
            &cached_branches(&self.cache_dir, &self.jenkins_url, &job_url),
            self.git_branch.as_deref(),
        );
        self.removable_branches = dedupe_case_insensitive(&cached_branch_history(
            &self.cache_dir,
            &self.jenkins_url,
            &job_url,
        ));
        if self.branch_choices.is_empty() {
            Step::Go(BuildPreState::BranchEntry)
        } else {
            Step::Go(BuildPreState::BranchSelect)
        }
    }

    fn job_url(&self) -> String {
        self.selected_job_url
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    }

    /// A branch from the picker or the text prompt; blank asks again.
    pub fn submit_branch(&mut self, value: &str) -> Step<BuildPreState> {
        let branch = value.trim();
        if branch.is_empty() {
            print_error("Branch is required to trigger a parameterized build.");
            print_hint(
                "Enter a branch name (e.g. main), or go back and choose another build mode.",
            );
            return Step::Go(BuildPreState::BranchEntry);
        }
        self.parameter_mode = Some(ParameterMode::Branch);
        self.default_branch = false;
        self.branch = branch.to_string();
        Step::Go(BuildPreState::CustomConfirm)
    }

    pub fn submit_custom_param_key(&mut self, value: &str) -> Step<BuildPreState> {
        let key = value.trim();
        let retry = |message: String, hint: String| {
            print_error(&message);
            print_hint(&hint);
            Step::Go(BuildPreState::CustomKey)
        };
        if key.is_empty() {
            return retry(
                "Parameter name is required.".to_string(),
                "Enter a parameter name (e.g. DEPLOY_ENV).".to_string(),
            );
        }
        if self.custom_params.contains_key(key) {
            return retry(
                format!("Parameter \"{key}\" is already set."),
                "Use unique parameter names when adding custom parameters.".to_string(),
            );
        }
        if !self.branch.is_empty() && key == self.branch_param {
            return retry(
                format!("Parameter \"{key}\" is reserved for --branch."),
                format!("Use a different key, or run without --branch to set \"{key}\" manually."),
            );
        }
        self.pending_custom_param_key = Some(key.to_string());
        Step::Go(BuildPreState::CustomValue)
    }

    pub fn submit_custom_param_value(&mut self, value: &str) -> Step<BuildPreState> {
        let Some(key) = self
            .pending_custom_param_key
            .take()
            .filter(|key| !key.trim().is_empty())
        else {
            return Step::Go(BuildPreState::CustomKey);
        };
        self.custom_params.insert(key.clone(), value.to_string());
        self.last_added_custom_param_key = Some(key);
        Step::Go(BuildPreState::CustomMore)
    }

    /// Esc from the parameter name.
    pub fn cancel_custom_param_entry(&mut self) -> Step<BuildPreState> {
        self.pending_custom_param_key = None;
        if self.parameter_mode == Some(ParameterMode::Custom) && self.custom_params.is_empty() {
            self.parameter_mode = None;
            self.build_mode_prompted = false;
            return Step::Go(BuildPreState::BranchMode);
        }
        if !self.custom_params.is_empty() {
            return Step::Go(BuildPreState::CustomMore);
        }
        Step::Done(Terminal::Complete)
    }

    /// Esc from the "Custom parameter options" menu reopens the last value.
    pub fn revisit_last_custom_param(&mut self) -> Step<BuildPreState> {
        match self
            .last_added_custom_param_key
            .clone()
            .filter(|key| !key.trim().is_empty())
        {
            Some(key) => {
                self.pending_custom_param_key = Some(key);
                Step::Go(BuildPreState::CustomValue)
            }
            None => Step::Go(BuildPreState::CustomKey),
        }
    }

    pub fn configured(&mut self, configured: Option<ConfiguredParameters>) -> Step<BuildPreState> {
        let Some(configured) = configured else {
            return Step::Done(Terminal::ExitCommand);
        };
        self.branch = configured.branch;
        self.custom_params = configured.custom_params;
        self.sensitive_parameter_names = configured.sensitive_names;
        self.default_branch = false;
        Step::Done(Terminal::Complete)
    }
}

/// Runs the flow from `start` (`Entry`, or `PrepareBranch` when the job is
/// already known). `discover` reads the job's parameter definitions and
/// `configure` asks for their values (`None`: cancelled).
pub async fn run_build_pre_flow(
    context: &mut BuildPreContext,
    start: BuildPreState,
    mut pick: impl AsyncFnMut(Option<&str>) -> Result<JobPick, CliError>,
    mut discover: impl AsyncFnMut(&str) -> Result<Vec<JobParameterDefinition>, CliError>,
    mut configure: impl AsyncFnMut(
        &[JobParameterDefinition],
        &BuildPreContext,
    ) -> Result<Option<ConfiguredParameters>, CliError>,
) -> Result<Terminal, CliError> {
    use BuildPreState::*;
    let mut state = start;
    loop {
        let step = match state {
            Entry => {
                let picked = pick(context.initial_query.as_deref()).await?;
                context.picked(picked)
            }
            PrepareBranch => {
                let job_url = context.job_url();
                if !context.parameter_discovery_attempted && !job_url.is_empty() {
                    context.parameter_discovery_attempted = true;
                    context.parameter_definitions = match discover(&job_url).await {
                        Ok(definitions) => Some(definitions),
                        Err(error) if error.code == ErrorCode::JenkinsAuthError => {
                            return Err(error);
                        }
                        Err(_) => {
                            print_hint(
                                "Could not discover job parameters; continuing with manual parameter entry.",
                            );
                            None
                        }
                    };
                }
                context.after_discovery()
            }
            DiscoveredMode => match select(
                "Build parameters",
                &[
                    (BUILD_CONFIGURE_DISCOVERED_VALUE, "Configure parameters"),
                    (BUILD_WITHOUT_PARAMS_VALUE, "Run with default parameters"),
                ],
            )? {
                Some(value) => context.select_discovered_mode(&value),
                None => context.leave_build_mode(),
            },
            ConfigureDiscovered => {
                let definitions = context.parameter_definitions.clone().unwrap_or_default();
                let configured = configure(&definitions, context).await?;
                context.configured(configured)
            }
            BranchMode => match select(
                "Build mode",
                &[
                    (BUILD_WITH_PARAMS_VALUE, "Select a branch"),
                    (BUILD_WITH_CUSTOM_PARAMS_VALUE, "Enter custom parameters"),
                    (BUILD_WITHOUT_PARAMS_VALUE, "Run with default parameters"),
                ],
            )? {
                Some(value) => context.select_build_mode(&value),
                None => context.leave_build_mode(),
            },
            BranchSelect => {
                let options = branch_picker_options(
                    &context.branch_choices,
                    &context.removable_branches,
                    context.git_branch.as_deref(),
                );
                match prompts::branch_picker(
                    "Branch name (press Esc for build mode)",
                    options,
                    Some("e.g. main"),
                )? {
                    None => Step::Go(BranchMode),
                    Some(value)
                        if value == BRANCH_REMOVE_VALUE
                            && !context.removable_branches.is_empty() =>
                    {
                        Step::Go(BranchRemove)
                    }
                    Some(value) => match context.submit_branch(&value) {
                        Step::Go(BranchEntry) => Step::Go(BranchSelect),
                        step => step,
                    },
                }
            }
            BranchRemove => {
                let options: Vec<PromptOption> = context
                    .removable_branches
                    .iter()
                    .map(|branch| PromptOption::new(branch, branch))
                    .collect();
                match prompts::select("Remove cached branch", &options, None)? {
                    None => Step::Go(BranchSelect),
                    Some(branch) => {
                        remove_branch_choice(context, branch.trim()).await?;
                        Step::Go(BranchSelect)
                    }
                }
            }
            BranchEntry => match prompts::text(Text {
                message: "Branch name",
                placeholder: Some("e.g. main"),
                ..Text::default()
            })? {
                Some(value) => context.submit_branch(&value),
                None => Step::Go(BranchMode),
            },
            CustomConfirm => match prompts::confirm("Add custom parameters?", false)? {
                Some(true) => Step::Go(CustomKey),
                _ => Step::Done(Terminal::Complete),
            },
            CustomKey => match prompts::text(Text {
                message: "Parameter name",
                placeholder: Some("e.g. DEPLOY_ENV"),
                ..Text::default()
            })? {
                Some(value) => context.submit_custom_param_key(&value),
                None => context.cancel_custom_param_entry(),
            },
            CustomValue => {
                let key = context.pending_custom_param_key.clone().unwrap_or_default();
                let message = if key.is_empty() {
                    "Parameter value".to_string()
                } else {
                    format!("Value for {key}")
                };
                let current = context.custom_params.get(key.trim()).cloned();
                match prompts::text(Text {
                    message: &message,
                    default: current.as_deref(),
                    ..Text::default()
                })? {
                    Some(value) => context.submit_custom_param_value(&value),
                    None => Step::Go(CustomKey),
                }
            }
            CustomMore => match select(
                "Custom parameter options",
                &[
                    (CUSTOM_MORE_ADD_VALUE, "Add another parameter"),
                    (CUSTOM_MORE_BUILD_VALUE, "Start build"),
                    (CUSTOM_MORE_CANCEL_VALUE, "Cancel build"),
                ],
            )?
            .as_deref()
            {
                None => context.revisit_last_custom_param(),
                Some(CUSTOM_MORE_ADD_VALUE) => Step::Go(CustomKey),
                Some(CUSTOM_MORE_BUILD_VALUE) => Step::Done(Terminal::Complete),
                Some(_) => Step::Done(Terminal::ExitCommand),
            },
        };
        match step {
            Step::Go(next) => state = next,
            Step::Done(terminal) => return Ok(terminal),
        }
    }
}

fn select(message: &str, options: &[(&str, &str)]) -> Result<Option<String>, CliError> {
    let options: Vec<PromptOption> = options
        .iter()
        .map(|(value, label)| PromptOption::new(*value, *label))
        .collect();
    prompts::select(message, &options, None)
}

async fn remove_branch_choice(context: &mut BuildPreContext, branch: &str) -> Result<(), CliError> {
    let job_url = context.job_url();
    if job_url.is_empty() || branch.is_empty() {
        return Ok(());
    }
    if remove_cached_branch(&context.cache_dir, &context.jenkins_url, &job_url, branch).await? {
        context.removable_branches = remove_branch(&context.removable_branches, branch);
        if !context
            .git_branch
            .as_deref()
            .is_some_and(|current| current.to_lowercase() == branch.to_lowercase())
        {
            context.branch_choices = remove_branch(&context.branch_choices, branch);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jenkins::models::ParameterType;
    use crate::jobs::state::record_branch_selection;

    const JOB: &str = "https://jenkins.example.com/job/api";

    fn context(cache_dir: &std::path::Path) -> BuildPreContext {
        BuildPreContext {
            cache_dir: cache_dir.to_path_buf(),
            jenkins_url: "https://jenkins.example.com".to_string(),
            selected_job_url: Some(JOB.to_string()),
            branch_param: "BRANCH".to_string(),
            ..BuildPreContext::default()
        }
    }

    fn definition(name: &str) -> JobParameterDefinition {
        JobParameterDefinition {
            name: name.to_string(),
            kind: ParameterType::String,
            description: None,
            default_value: None,
            choices: None,
            sensitive: false,
            jenkins_class: None,
        }
    }

    #[test]
    fn a_job_without_parameters_asks_for_the_build_mode_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(dir.path());
        assert_eq!(ctx.after_discovery(), Step::Go(BuildPreState::BranchMode));
        // Choosing "Select a branch" lists cached branches plus the defaults.
        assert_eq!(
            ctx.select_build_mode(BUILD_WITH_PARAMS_VALUE),
            Step::Go(BuildPreState::PrepareBranch)
        );
        assert_eq!(ctx.after_discovery(), Step::Go(BuildPreState::BranchSelect));
        assert!(ctx.branch_choices.contains(&"master".to_string()));
        assert!(ctx.removable_branches.is_empty());
        assert_eq!(
            ctx.submit_branch("  "),
            Step::Go(BuildPreState::BranchEntry)
        );
        assert_eq!(
            ctx.submit_branch(" dev "),
            Step::Go(BuildPreState::CustomConfirm)
        );
        assert_eq!(ctx.branch, "dev");
        // A known branch completes without asking again.
        assert_eq!(ctx.after_discovery(), Step::Done(Terminal::Complete));
    }

    #[tokio::test]
    async fn removing_a_cached_branch_drops_it_from_both_lists() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(dir.path());
        record_branch_selection(dir.path(), &ctx.jenkins_url, JOB, "feature/a")
            .await
            .unwrap();
        ctx.parameter_mode = Some(ParameterMode::Branch);
        ctx.build_mode_prompted = true;
        assert_eq!(ctx.after_discovery(), Step::Go(BuildPreState::BranchSelect));
        assert_eq!(ctx.removable_branches, ["feature/a"]);
        remove_branch_choice(&mut ctx, "feature/a").await.unwrap();
        assert!(ctx.removable_branches.is_empty());
        assert!(!ctx.branch_choices.contains(&"feature/a".to_string()));
    }

    #[test]
    fn discovered_parameters_take_over_from_manual_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(dir.path());
        ctx.parameter_definitions = Some(vec![definition("TARGET")]);
        assert_eq!(
            ctx.after_discovery(),
            Step::Go(BuildPreState::DiscoveredMode)
        );
        assert_eq!(
            ctx.select_discovered_mode(BUILD_CONFIGURE_DISCOVERED_VALUE),
            Step::Go(BuildPreState::ConfigureDiscovered)
        );
        assert_eq!(ctx.configured(None), Step::Done(Terminal::ExitCommand));
        // A value given up front goes straight to configuring.
        let mut given = context(dir.path());
        given.parameter_definitions = Some(vec![definition("TARGET")]);
        given.branch = "main".to_string();
        assert_eq!(
            given.after_discovery(),
            Step::Go(BuildPreState::ConfigureDiscovered)
        );
        // "Run with default parameters" completes with nothing set.
        let mut defaults = context(dir.path());
        defaults.parameter_definitions = Some(vec![definition("TARGET")]);
        assert_eq!(
            defaults.select_discovered_mode(BUILD_WITHOUT_PARAMS_VALUE),
            Step::Done(Terminal::Complete)
        );
        assert!(defaults.default_branch);
    }

    #[test]
    fn custom_parameters_reject_blank_duplicate_and_branch_keys() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(dir.path());
        assert_eq!(
            ctx.select_build_mode(BUILD_WITH_CUSTOM_PARAMS_VALUE),
            Step::Go(BuildPreState::CustomKey)
        );
        // Esc before any parameter goes back to the build mode.
        assert_eq!(
            ctx.cancel_custom_param_entry(),
            Step::Go(BuildPreState::BranchMode)
        );
        ctx.select_build_mode(BUILD_WITH_CUSTOM_PARAMS_VALUE);
        assert_eq!(
            ctx.submit_custom_param_key(" "),
            Step::Go(BuildPreState::CustomKey)
        );
        assert_eq!(
            ctx.submit_custom_param_key("ENV"),
            Step::Go(BuildPreState::CustomValue)
        );
        assert_eq!(
            ctx.submit_custom_param_value("prod"),
            Step::Go(BuildPreState::CustomMore)
        );
        assert_eq!(
            ctx.submit_custom_param_key("ENV"),
            Step::Go(BuildPreState::CustomKey)
        );
        // Esc from the options menu reopens the last value.
        assert_eq!(
            ctx.revisit_last_custom_param(),
            Step::Go(BuildPreState::CustomValue)
        );
        assert_eq!(ctx.pending_custom_param_key.as_deref(), Some("ENV"));
        ctx.branch = "main".to_string();
        assert_eq!(
            ctx.submit_custom_param_key("BRANCH"),
            Step::Go(BuildPreState::CustomKey)
        );
        // Esc with parameters set goes to their menu.
        assert_eq!(
            ctx.cancel_custom_param_entry(),
            Step::Go(BuildPreState::CustomMore)
        );
    }

    #[test]
    fn esc_from_the_build_mode_reopens_the_picker_unless_the_job_was_given() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(dir.path());
        assert_eq!(ctx.leave_build_mode(), Step::Go(BuildPreState::Entry));
        ctx.job_selection_locked = true;
        assert_eq!(ctx.leave_build_mode(), Step::Done(Terminal::ExitCommand));
        assert_eq!(
            ctx.picked(JobPick::Cancelled("ap".to_string())),
            Step::Done(Terminal::ExitCommand)
        );
        assert_eq!(ctx.initial_query.as_deref(), Some("ap"));
    }

    #[test]
    fn current_git_branch_comes_first_in_branch_choices_with_label() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(dir.path());
        ctx.git_branch = Some("feature/infer".to_string());
        ctx.build_mode_prompted = true;
        ctx.parameter_mode = Some(ParameterMode::Branch);
        assert_eq!(ctx.after_discovery(), Step::Go(BuildPreState::BranchSelect));
        assert_eq!(ctx.branch_choices[0], "feature/infer");
        let options = branch_picker_options(
            &ctx.branch_choices,
            &ctx.removable_branches,
            ctx.git_branch.as_deref(),
        );
        assert_eq!(options[0].value, "feature/infer");
        assert_eq!(options[0].label, "feature/infer (current git branch)");
        assert_eq!(options[1].value, "development");
        assert_eq!(options[1].label, "development");
    }

    #[tokio::test]
    async fn removing_unicode_case_equivalent_cached_branch_keeps_current_git_branch() {
        let dir = tempfile::tempdir().unwrap();
        record_branch_selection(dir.path(), "https://jenkins.example.com", JOB, "äfeature")
            .await
            .unwrap();
        let mut ctx = context(dir.path());
        ctx.git_branch = Some("Äfeature".to_string());
        ctx.build_mode_prompted = true;
        ctx.parameter_mode = Some(ParameterMode::Branch);
        assert_eq!(ctx.after_discovery(), Step::Go(BuildPreState::BranchSelect));
        assert_eq!(ctx.branch_choices[0], "Äfeature");

        remove_branch_choice(&mut ctx, "äfeature").await.unwrap();
        assert_eq!(ctx.branch_choices[0], "Äfeature");
        assert!(ctx.removable_branches.is_empty());
    }
}
