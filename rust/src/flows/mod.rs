//! Interactive flows as plain state machines. Ported from `src/flows/*`,
//! `src/commands/menu-action.ts`, `src/job-picker.ts` and
//! `src/interactive-job-parameters.ts`.
//!
//! Each flow is an enum of states and a pure `next` function from a state
//! and what happened to the next state or a terminal outcome; the async
//! runner only shows prompts and runs actions. TS checked its string-keyed
//! transition tables at runtime (`validate.ts`); exhaustive `match`es make
//! the compiler do that here.

pub mod build_pre;
pub mod job_parameters;
pub mod job_picker;

use chrono::Utc;

use crate::context::Context;
use crate::error::{CliError, ErrorCode};
use crate::output::print_cli_error;
use crate::prompts::{self, PromptOption};

/// How a flow ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminal {
    ExitCommand,
    ReturnToCaller,
    ReturnToCallerRoot,
    Repeat,
    Complete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step<S> {
    Go(S),
    Done(Terminal),
}

/// What a menu action reports back (`ActionEffectResult`). A protected
/// profile's refusal is `MutationBlocked`, kept apart from `Error` so the
/// menu stays on the current target instead of unwinding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionEffect {
    Ok,
    WatchCancelled,
    Error,
    MutationBlocked,
    Root,
    Exit,
}

/// The follow-up actions the list, status and post-build menus offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    Build,
    RerunLast,
    Rerun,
    ViewParams,
    Status,
    Watch,
    Logs,
    History,
    PendingInputs,
    Cancel,
    Search,
    Exit,
    Done,
}

impl MenuAction {
    const ALL: [MenuAction; 13] = [
        MenuAction::Build,
        MenuAction::RerunLast,
        MenuAction::Rerun,
        MenuAction::ViewParams,
        MenuAction::Status,
        MenuAction::Watch,
        MenuAction::Logs,
        MenuAction::History,
        MenuAction::PendingInputs,
        MenuAction::Cancel,
        MenuAction::Search,
        MenuAction::Exit,
        MenuAction::Done,
    ];

    /// The option value TS used, kept so the menus read the same.
    pub fn value(self) -> &'static str {
        match self {
            MenuAction::Build => "build",
            MenuAction::RerunLast => "rerun_last",
            MenuAction::Rerun => "rerun",
            MenuAction::ViewParams => "view_params",
            MenuAction::Status => "status",
            MenuAction::Watch => "watch",
            MenuAction::Logs => "logs",
            MenuAction::History => "history",
            MenuAction::PendingInputs => "pending_inputs",
            MenuAction::Cancel => "cancel",
            MenuAction::Search => "search",
            MenuAction::Exit => "exit",
            MenuAction::Done => "done",
        }
    }

    fn from_value(value: &str) -> Option<MenuAction> {
        MenuAction::ALL
            .into_iter()
            .find(|action| action.value() == value)
    }
}

// Menus list actions in one shared order (`ACTION_MENU_ORDER`).
const LIST_MENU: [(MenuAction, &str); 12] = [
    (MenuAction::Build, "Build"),
    (MenuAction::RerunLast, "Rerun last build"),
    (MenuAction::Rerun, "Rerun last failed"),
    (MenuAction::ViewParams, "View parameters"),
    (MenuAction::Status, "Status"),
    (MenuAction::Watch, "Watch"),
    (MenuAction::Logs, "Logs"),
    (MenuAction::History, "Build history"),
    (MenuAction::PendingInputs, "Pending inputs"),
    (MenuAction::Cancel, "Cancel"),
    (MenuAction::Search, "Back to search"),
    (MenuAction::Exit, "Exit"),
];

const STATUS_MENU: [(MenuAction, &str); 9] = [
    (MenuAction::Build, "Build now"),
    (MenuAction::RerunLast, "Rerun last build"),
    (MenuAction::Rerun, "Rerun last failed build"),
    (MenuAction::Watch, "Watch"),
    (MenuAction::Logs, "Logs"),
    (MenuAction::History, "Build history"),
    (MenuAction::PendingInputs, "Pending inputs"),
    (MenuAction::Cancel, "Cancel running/queued build"),
    (MenuAction::Done, "Done"),
];

const BUILD_POST_MENU: [(MenuAction, &str); 8] = [
    (MenuAction::RerunLast, "Rerun last build"),
    (MenuAction::Rerun, "Rerun same inputs"),
    (MenuAction::Watch, "Watch"),
    (MenuAction::Logs, "Logs"),
    (MenuAction::History, "Build history"),
    (MenuAction::PendingInputs, "Pending inputs"),
    (MenuAction::Cancel, "Cancel"),
    (MenuAction::Done, "Done"),
];

/// Shows an action menu; `Ok(None)` is Esc.
fn choose_action(
    message: &str,
    menu: &[(MenuAction, &str)],
) -> Result<Option<MenuAction>, CliError> {
    let options: Vec<PromptOption> = menu
        .iter()
        .map(|(action, label)| PromptOption::new(action.value(), *label))
        .collect();
    Ok(prompts::select(message, &options, None)?.and_then(|value| MenuAction::from_value(&value)))
}

/// Prints a failed menu action like the top-level handler, then maps it to
/// the flow outcome: a protected-profile refusal keeps the menu open, any
/// other failure takes `fallback`.
pub fn menu_action_result(ctx: &Context, result: Result<ActionEffect, CliError>) -> ActionEffect {
    match result {
        Ok(effect) => effect,
        Err(error) => {
            print_menu_action_error(ctx, &error);
            if error.code == ErrorCode::ProfileProtected {
                ActionEffect::MutationBlocked
            } else {
                ActionEffect::Error
            }
        }
    }
}

pub fn print_menu_action_error(ctx: &Context, error: &CliError) {
    ctx.logger.log_cli_error(error, Utc::now());
    print_cli_error(error);
}

// --- list: pick a job, then act on it ----------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListState {
    SelectJob,
    ActionMenu,
    RunAction(MenuAction),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListEvent {
    PickCancelled,
    Picked,
    Esc,
    Chose(MenuAction),
    Ran(ActionEffect),
}

pub fn list_next(state: ListState, event: ListEvent) -> Step<ListState> {
    use ListEvent::*;
    use ListState::*;
    match (state, event) {
        (SelectJob, PickCancelled) => Step::Done(Terminal::ExitCommand),
        (SelectJob, _) => Step::Go(ActionMenu),
        (ActionMenu, Esc | Chose(MenuAction::Search)) => Step::Go(SelectJob),
        (ActionMenu, Chose(MenuAction::Exit)) => Step::Done(Terminal::ExitCommand),
        (ActionMenu, Chose(action)) => Step::Go(RunAction(action)),
        (RunAction(_), Ran(ActionEffect::Ok | ActionEffect::MutationBlocked)) => {
            Step::Go(ActionMenu)
        }
        (RunAction(_), Ran(ActionEffect::Exit)) => Step::Done(Terminal::ExitCommand),
        (RunAction(_), _) => Step::Go(SelectJob),
        (ActionMenu, _) => Step::Go(ActionMenu),
    }
}

/// `pick` shows the job picker (`None`: cancelled) and `perform` runs an
/// action on the picked job.
pub async fn run_list_flow<J: Clone>(
    mut pick: impl AsyncFnMut() -> Result<Option<J>, CliError>,
    label: impl Fn(&J) -> String,
    mut perform: impl AsyncFnMut(MenuAction, &J) -> ActionEffect,
) -> Result<Terminal, CliError> {
    let mut state = ListState::SelectJob;
    let mut selected: Option<J> = None;
    loop {
        let event = match state {
            ListState::SelectJob => match pick().await? {
                Some(job) => {
                    selected = Some(job);
                    ListEvent::Picked
                }
                None => ListEvent::PickCancelled,
            },
            ListState::ActionMenu => {
                let name = selected.as_ref().map_or_else(|| "job".to_string(), &label);
                match choose_action(&format!("Action for {name}"), &LIST_MENU)? {
                    Some(action) => ListEvent::Chose(action),
                    None => ListEvent::Esc,
                }
            }
            ListState::RunAction(action) => match &selected {
                Some(job) => ListEvent::Ran(perform(action, job).await),
                None => ListEvent::Ran(ActionEffect::Error),
            },
        };
        match list_next(state, event) {
            Step::Go(next) => state = next,
            Step::Done(terminal) => return Ok(terminal),
        }
    }
}

// --- status: act on the shown job, then offer another ------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusState {
    ActionMenu,
    RunAction(MenuAction),
    AgainConfirm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusEvent {
    Esc,
    Chose(MenuAction),
    Ran(ActionEffect),
    Confirmed(bool),
}

pub fn status_next(state: StatusState, event: StatusEvent) -> Step<StatusState> {
    use StatusEvent::*;
    use StatusState::*;
    match (state, event) {
        (ActionMenu, Esc | Chose(MenuAction::Done)) => Step::Go(AgainConfirm),
        (ActionMenu, Chose(action)) => Step::Go(RunAction(action)),
        (RunAction(_), Ran(ActionEffect::Ok | ActionEffect::MutationBlocked)) => {
            Step::Go(ActionMenu)
        }
        (RunAction(_), Ran(ActionEffect::Exit)) => Step::Done(Terminal::ExitCommand),
        (RunAction(_), _) => Step::Go(AgainConfirm),
        (AgainConfirm, Confirmed(true)) => Step::Done(Terminal::Repeat),
        (AgainConfirm, _) => Step::Done(Terminal::ExitCommand),
        (ActionMenu, _) => Step::Go(ActionMenu),
    }
}

/// With no single target (several jobs shown) the flow starts at the
/// "Check another job?" question.
pub async fn run_status_flow(
    target_label: Option<&str>,
    mut perform: impl AsyncFnMut(MenuAction) -> ActionEffect,
) -> Result<Terminal, CliError> {
    let mut state = match target_label {
        Some(_) => StatusState::ActionMenu,
        None => StatusState::AgainConfirm,
    };
    let label = target_label.unwrap_or("selected jobs");
    loop {
        let event = match state {
            StatusState::ActionMenu => {
                match choose_action(&format!("Action for {label}"), &STATUS_MENU)? {
                    Some(action) => StatusEvent::Chose(action),
                    None => StatusEvent::Esc,
                }
            }
            StatusState::RunAction(action) => StatusEvent::Ran(perform(action).await),
            StatusState::AgainConfirm => match prompts::confirm("Check another job?", false)? {
                Some(answer) => StatusEvent::Confirmed(answer),
                None => StatusEvent::Esc,
            },
        };
        match status_next(state, event) {
            Step::Go(next) => state = next,
            Step::Done(terminal) => return Ok(terminal),
        }
    }
}

// --- after a build: follow it up, then offer another --------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildPostState {
    ActionMenu,
    RunAction(MenuAction),
    RepeatConfirm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildPostEvent {
    Esc,
    Chose(MenuAction),
    Ran(ActionEffect),
    Confirmed(bool),
}

/// `return_to_caller`: launched from another menu, which gets control back
/// instead of the "Trigger another build?" question.
pub fn build_post_next(
    state: BuildPostState,
    event: BuildPostEvent,
    return_to_caller: bool,
) -> Step<BuildPostState> {
    use BuildPostEvent::*;
    use BuildPostState::*;
    let leave = |terminal| {
        if return_to_caller {
            Step::Done(terminal)
        } else {
            Step::Go(RepeatConfirm)
        }
    };
    match (state, event) {
        (ActionMenu, Esc | Chose(MenuAction::Done)) => leave(Terminal::ReturnToCaller),
        (ActionMenu, Chose(action)) => Step::Go(RunAction(action)),
        (RunAction(_), Ran(ActionEffect::Ok | ActionEffect::MutationBlocked)) => {
            Step::Go(ActionMenu)
        }
        (RunAction(_), Ran(ActionEffect::Exit)) => Step::Done(Terminal::ExitCommand),
        (RunAction(_), _) => leave(Terminal::ReturnToCallerRoot),
        (RepeatConfirm, Confirmed(true)) => Step::Done(Terminal::Repeat),
        (RepeatConfirm, _) => Step::Done(Terminal::ExitCommand),
        (ActionMenu, _) => Step::Go(ActionMenu),
    }
}

pub async fn run_build_post_flow(
    job_label: &str,
    return_to_caller: bool,
    mut perform: impl AsyncFnMut(MenuAction) -> ActionEffect,
) -> Result<Terminal, CliError> {
    let mut state = BuildPostState::ActionMenu;
    loop {
        let event = match state {
            BuildPostState::ActionMenu => {
                match choose_action(&format!("Next action for {job_label}"), &BUILD_POST_MENU)? {
                    Some(action) => BuildPostEvent::Chose(action),
                    None => BuildPostEvent::Esc,
                }
            }
            BuildPostState::RunAction(action) => BuildPostEvent::Ran(perform(action).await),
            BuildPostState::RepeatConfirm => {
                match prompts::confirm("Trigger another build?", false)? {
                    Some(answer) => BuildPostEvent::Confirmed(answer),
                    None => BuildPostEvent::Esc,
                }
            }
        };
        match build_post_next(state, event, return_to_caller) {
            Step::Go(next) => state = next,
            Step::Done(terminal) => return Ok(terminal),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EFFECTS: [ActionEffect; 6] = [
        ActionEffect::Ok,
        ActionEffect::WatchCancelled,
        ActionEffect::Error,
        ActionEffect::MutationBlocked,
        ActionEffect::Root,
        ActionEffect::Exit,
    ];

    #[test]
    fn list_actions_return_to_the_menu_or_the_search() {
        let after: Vec<Step<ListState>> = EFFECTS
            .iter()
            .map(|effect| {
                list_next(
                    ListState::RunAction(MenuAction::Build),
                    ListEvent::Ran(*effect),
                )
            })
            .collect();
        use ListState::*;
        assert_eq!(
            after,
            [
                Step::Go(ActionMenu),
                Step::Go(SelectJob),
                Step::Go(SelectJob),
                // A protected-profile refusal keeps the selected job.
                Step::Go(ActionMenu),
                Step::Go(SelectJob),
                Step::Done(Terminal::ExitCommand),
            ]
        );
        assert_eq!(list_next(ActionMenu, ListEvent::Esc), Step::Go(SelectJob));
        assert_eq!(
            list_next(ActionMenu, ListEvent::Chose(MenuAction::Search)),
            Step::Go(SelectJob)
        );
        assert_eq!(
            list_next(ActionMenu, ListEvent::Chose(MenuAction::Exit)),
            Step::Done(Terminal::ExitCommand)
        );
        assert_eq!(
            list_next(SelectJob, ListEvent::PickCancelled),
            Step::Done(Terminal::ExitCommand)
        );
    }

    #[test]
    fn status_actions_end_at_the_check_another_question() {
        use StatusState::*;
        let after: Vec<Step<StatusState>> = EFFECTS
            .iter()
            .map(|effect| status_next(RunAction(MenuAction::Logs), StatusEvent::Ran(*effect)))
            .collect();
        assert_eq!(
            after,
            [
                Step::Go(ActionMenu),
                Step::Go(AgainConfirm),
                Step::Go(AgainConfirm),
                Step::Go(ActionMenu),
                Step::Go(AgainConfirm),
                Step::Done(Terminal::ExitCommand),
            ]
        );
        assert_eq!(
            status_next(ActionMenu, StatusEvent::Esc),
            Step::Go(AgainConfirm)
        );
        assert_eq!(
            status_next(AgainConfirm, StatusEvent::Confirmed(true)),
            Step::Done(Terminal::Repeat)
        );
        assert_eq!(
            status_next(AgainConfirm, StatusEvent::Esc),
            Step::Done(Terminal::ExitCommand)
        );
    }

    #[test]
    fn a_nested_build_menu_hands_control_back_to_its_caller() {
        use BuildPostState::*;
        assert_eq!(
            build_post_next(ActionMenu, BuildPostEvent::Chose(MenuAction::Done), true),
            Step::Done(Terminal::ReturnToCaller)
        );
        assert_eq!(
            build_post_next(ActionMenu, BuildPostEvent::Esc, false),
            Step::Go(RepeatConfirm)
        );
        assert_eq!(
            build_post_next(
                RunAction(MenuAction::Watch),
                BuildPostEvent::Ran(ActionEffect::WatchCancelled),
                true
            ),
            Step::Done(Terminal::ReturnToCallerRoot)
        );
        assert_eq!(
            build_post_next(
                RunAction(MenuAction::Cancel),
                BuildPostEvent::Ran(ActionEffect::MutationBlocked),
                true
            ),
            Step::Go(ActionMenu)
        );
        assert_eq!(
            build_post_next(RepeatConfirm, BuildPostEvent::Confirmed(true), false),
            Step::Done(Terminal::Repeat)
        );
    }

    #[test]
    fn menus_keep_the_shared_action_order() {
        let position = |action: &MenuAction| {
            MenuAction::ALL
                .iter()
                .position(|candidate| candidate == action)
        };
        for menu in [&LIST_MENU[..], &STATUS_MENU[..], &BUILD_POST_MENU[..]] {
            let positions: Vec<_> = menu.iter().map(|(action, _)| position(action)).collect();
            assert!(
                positions.windows(2).all(|pair| pair[0] < pair[1]),
                "{menu:?}"
            );
        }
    }
}
