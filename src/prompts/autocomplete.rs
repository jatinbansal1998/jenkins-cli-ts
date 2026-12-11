//! Search-as-you-type pickers: one option (the job picker) or several
//! (`status` with several jobs), modeled on the `autocomplete` prompt of 1.x's
//! clack (`AutocompletePrompt` in `@clack/core`).

use console::{Key, style};

use super::screen::{Screen, visible_window};
use super::{PromptOption, cancelled_or};
use crate::error::CliError;

const S_BAR: &str = "│";
const S_BAR_END: &str = "└";
const S_RADIO_ACTIVE: &str = "●";
const S_RADIO_INACTIVE: &str = "○";
const S_CHECKBOX_SELECTED: &str = "◼";
const S_CHECKBOX_INACTIVE: &str = "◻";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Active,
    Error(String),
    Submit,
    Cancel,
}

/// The options shown for what is typed; recomputed whenever it changes.
pub type OptionSource<'a> = dyn FnMut(&str) -> Vec<PromptOption> + 'a;
/// `Some(message)` rejects the chosen values and keeps the prompt open.
pub type SelectionCheck<'a> = dyn Fn(&[String]) -> Option<String> + 'a;

/// The key-handling state, kept apart from drawing so it can be tested.
#[derive(Debug, Clone)]
pub struct AutocompleteState {
    multiple: bool,
    placeholder: Option<String>,
    input: Vec<char>,
    text_cursor: usize,
    filtered_for: String,
    pub options: Vec<PromptOption>,
    pub cursor: usize,
    pub focused: Option<String>,
    /// In the order they were picked.
    pub selected: Vec<String>,
    /// Arrow keys were used last, so Space toggles instead of typing.
    pub navigating: bool,
    /// True only until a non-empty query is entered; erasing a query keeps
    /// showing that query's matches rather than reverting to git-ranked options.
    showing_context: bool,
    pub phase: Phase,
}

impl AutocompleteState {
    pub fn new(
        multiple: bool,
        placeholder: Option<&str>,
        initial_input: &str,
        source: &mut OptionSource<'_>,
    ) -> AutocompleteState {
        let options = source("");
        let mut state = AutocompleteState {
            multiple,
            placeholder: placeholder.map(str::to_string),
            input: Vec::new(),
            text_cursor: 0,
            filtered_for: String::new(),
            focused: options.first().map(|option| option.value.clone()),
            selected: if multiple {
                Vec::new()
            } else {
                options
                    .first()
                    .map(|option| vec![option.value.clone()])
                    .unwrap_or_default()
            },
            options,
            cursor: 0,
            navigating: false,
            showing_context: initial_input.trim().is_empty(),
            phase: Phase::Active,
        };
        state.input = initial_input.chars().collect();
        state.text_cursor = state.input.len();
        state.input_changed(source);
        state
    }

    pub fn user_input(&self) -> String {
        self.input.iter().collect()
    }

    /// One key press, in the order 1.x's picker applied it: the edit to the search
    /// text (and the new options), then navigation and selection, then submit.
    pub fn on_key(&mut self, key: &Key, source: &mut OptionSource<'_>, check: &SelectionCheck<'_>) {
        if matches!(key, Key::Escape | Key::CtrlC) {
            self.phase = Phase::Cancel;
            return;
        }
        // Space while navigating, and Tab, select instead of typing.
        let action_key =
            matches!(key, Key::Tab) || (self.multiple && self.navigating && *key == Key::Char(' '));
        if !action_key {
            self.edit(key);
        }
        self.input_changed(source);
        if matches!(self.phase, Phase::Error(_)) {
            self.phase = Phase::Active;
        }

        match key {
            Key::Tab if self.input.is_empty() && self.has_placeholder() => {
                // Tab on an empty search fills in the placeholder.
                self.input = self
                    .placeholder
                    .clone()
                    .unwrap_or_default()
                    .chars()
                    .collect();
                self.text_cursor = self.input.len();
                self.input_changed(source);
                self.navigating = false;
            }
            Key::ArrowUp | Key::ArrowDown => {
                if !self.options.is_empty() {
                    let last = self.options.len() - 1;
                    self.cursor = match key {
                        Key::ArrowUp if self.cursor == 0 => last,
                        Key::ArrowUp => self.cursor - 1,
                        _ if self.cursor >= last => 0,
                        _ => self.cursor + 1,
                    };
                }
                self.focused = self.options.get(self.cursor).map(|o| o.value.clone());
                if !self.multiple {
                    self.selected = self.focused.iter().cloned().collect();
                }
                self.navigating = true;
            }
            Key::Enter => match check(&self.selected) {
                Some(message) => self.phase = Phase::Error(message),
                None => self.phase = Phase::Submit,
            },
            _ if self.multiple => {
                if let Some(focused) = self.focused.clone()
                    && (*key == Key::Tab || (self.navigating && *key == Key::Char(' ')))
                {
                    self.toggle(&focused);
                } else {
                    self.navigating = false;
                }
            }
            _ => {
                if let Some(focused) = &self.focused {
                    self.selected = vec![focused.clone()];
                }
                self.navigating = false;
            }
        }
    }

    fn has_placeholder(&self) -> bool {
        self.placeholder
            .as_deref()
            .is_some_and(|text| !text.is_empty())
            && !self.options.is_empty()
    }

    fn edit(&mut self, key: &Key) {
        match key {
            Key::Char(c) if !c.is_control() => {
                self.input.insert(self.text_cursor, *c);
                self.text_cursor += 1;
            }
            Key::Backspace if self.text_cursor > 0 => {
                self.text_cursor -= 1;
                self.input.remove(self.text_cursor);
            }
            Key::Del if self.text_cursor < self.input.len() => {
                self.input.remove(self.text_cursor);
            }
            Key::ArrowLeft => self.text_cursor = self.text_cursor.saturating_sub(1),
            Key::ArrowRight => self.text_cursor = (self.text_cursor + 1).min(self.input.len()),
            Key::Home => self.text_cursor = 0,
            Key::End => self.text_cursor = self.input.len(),
            _ => {}
        }
    }

    fn input_changed(&mut self, source: &mut OptionSource<'_>) {
        let typed = self.user_input();
        if typed == self.filtered_for {
            return;
        }
        if !typed.trim().is_empty() {
            self.showing_context = false;
        }
        self.filtered_for = typed.clone();
        self.options = source(&typed);
        self.cursor = self
            .focused
            .as_ref()
            .and_then(|focused| self.options.iter().position(|o| &o.value == focused))
            .unwrap_or(0);
        self.focused = self.options.get(self.cursor).map(|o| o.value.clone());
        if !self.multiple {
            self.selected = self.focused.iter().cloned().collect();
        }
    }

    fn toggle(&mut self, value: &str) {
        if self.options.is_empty() {
            return;
        }
        if let Some(index) = self.selected.iter().position(|v| v == value) {
            self.selected.remove(index);
        } else {
            self.selected.push(value.to_string());
        }
    }

    fn search_text(&self) -> String {
        let typed = self.user_input();
        let placeholder_shown = typed.is_empty() && self.placeholder.is_some();
        if self.navigating || placeholder_shown {
            let text = if placeholder_shown {
                self.placeholder.clone().unwrap_or_default()
            } else {
                typed
            };
            return if text.is_empty() {
                String::new()
            } else {
                format!(" {}", style(text).dim())
            };
        }
        if typed.is_empty() {
            return format!(" {}", style("_").reverse().hidden());
        }
        if self.text_cursor >= self.input.len() {
            return format!(" {typed}\u{2588}");
        }
        let before: String = self.input[..self.text_cursor].iter().collect();
        let at = self.input[self.text_cursor].to_string();
        let after: String = self.input[self.text_cursor + 1..].iter().collect();
        format!(" {before}{}{after}", style(at).reverse())
    }

    fn render(
        &self,
        message: &str,
        context_label: Option<&str>,
        max_items: usize,
        rows: usize,
    ) -> String {
        let symbol = match self.phase {
            Phase::Active => style("◆").cyan(),
            Phase::Error(_) => style("▲").yellow(),
            Phase::Submit => style("◇").green(),
            Phase::Cancel => style("■").red(),
        };
        let gray_bar = style(S_BAR).black().bright();
        let title = format!("{gray_bar}\n{symbol}  {message}\n");
        match &self.phase {
            Phase::Submit => {
                let summary = if self.multiple {
                    format!("{} items selected", self.selected.len())
                } else {
                    self.options
                        .iter()
                        .filter(|option| self.selected.contains(&option.value))
                        .map(|option| option.label.clone())
                        .collect::<Vec<String>>()
                        .join(", ")
                };
                return format!("{title}{gray_bar}  {}\n", style(summary).dim());
            }
            Phase::Cancel => {
                let typed = self.user_input();
                return format!(
                    "{title}{gray_bar}  {}\n",
                    style(typed).strikethrough().dim()
                );
            }
            _ => {}
        }
        let error = match &self.phase {
            Phase::Error(message) => Some(message.clone()),
            _ => None,
        };
        let bar = if error.is_some() {
            style(S_BAR).yellow()
        } else {
            style(S_BAR).cyan()
        };
        let bar_end = if error.is_some() {
            style(S_BAR_END).yellow()
        } else {
            style(S_BAR_END).cyan()
        };
        let mut lines = vec![format!("{gray_bar}"), format!("{symbol}  {message}")];
        if let Some(label) = context_label.filter(|_| self.showing_context) {
            lines.push(format!("{bar}  {}", style(label).dim()));
        } else {
            lines.push(format!("{bar}"));
        }
        lines.push(format!(
            "{bar}  {}{}",
            style("Search:").dim(),
            self.search_text()
        ));
        if self.options.is_empty() && !self.input.is_empty() {
            lines.push(format!("{bar}  {}", style("No matches found").yellow()));
        }
        if let Some(error) = error {
            lines.push(format!("{bar}  {}", style(error).yellow()));
        }
        let instructions = if self.multiple {
            [
                format!("{} to navigate", style("↑/↓").dim()),
                format!(
                    "{} select",
                    style(if self.navigating {
                        "Space/Tab:"
                    } else {
                        "Tab:"
                    })
                    .dim()
                ),
                format!("{} confirm", style("Enter:").dim()),
                format!("{} to search", style("Type:").dim()),
            ]
            .join(" • ")
        } else {
            [
                format!("{} to select", style("↑/↓").dim()),
                format!("{} confirm", style("Enter:").dim()),
                format!("{} to search", style("Type:").dim()),
            ]
            .join(" • ")
        };
        let footer = [format!("{bar}  {instructions}"), format!("{bar_end}")];
        let (first, end, above, below) = visible_window(
            self.cursor,
            self.options.len(),
            Some(max_items),
            rows,
            lines.len() + footer.len(),
        );
        if above {
            lines.push(format!("{bar}  {}", style("...").dim()));
        }
        for (index, option) in self.options.iter().enumerate().take(end).skip(first) {
            lines.push(format!(
                "{bar}  {}",
                self.format_option(option, index == self.cursor)
            ));
        }
        if below {
            lines.push(format!("{bar}  {}", style("...").dim()));
        }
        lines.extend(footer);
        format!("{}\n", lines.join("\n"))
    }

    fn format_option(&self, option: &PromptOption, active: bool) -> String {
        if !self.multiple {
            return if active {
                format!("{} {}", style(S_RADIO_ACTIVE).green(), option.label)
            } else {
                format!(
                    "{} {}",
                    style(S_RADIO_INACTIVE).dim(),
                    style(&option.label).dim()
                )
            };
        }
        let checkbox = if self.selected.contains(&option.value) {
            style(S_CHECKBOX_SELECTED).green()
        } else {
            style(S_CHECKBOX_INACTIVE).dim()
        };
        if active {
            // The focused row is italic and underlined.
            format!(
                "{}",
                style(format!("{checkbox} {}", option.label))
                    .italic()
                    .underlined()
            )
        } else {
            format!("{checkbox} {}", style(&option.label).dim())
        }
    }
}

/// Picks one option. `Ok(None)`: cancelled.
pub fn autocomplete(
    message: &str,
    placeholder: &str,
    initial_input: &str,
    context_label: Option<&str>,
    max_items: usize,
    source: &mut OptionSource<'_>,
    check: &SelectionCheck<'_>,
) -> Result<Option<Vec<String>>, CliError> {
    let state = AutocompleteState::new(false, Some(placeholder), initial_input, source);
    cancelled_or(run(state, message, context_label, max_items, source, check)).map(Option::flatten)
}

/// Picks several options, in the order picked. `Ok(None)`: cancelled.
pub fn autocomplete_multiselect(
    message: &str,
    placeholder: &str,
    max_items: usize,
    source: &mut OptionSource<'_>,
    check: &SelectionCheck<'_>,
) -> Result<Option<Vec<String>>, CliError> {
    let state = AutocompleteState::new(true, Some(placeholder), "", source);
    let required = |values: &[String]| {
        if values.is_empty() {
            Some("Please select at least one item".to_string())
        } else {
            check(values)
        }
    };
    cancelled_or(run(state, message, None, max_items, source, &required)).map(Option::flatten)
}

fn run(
    mut state: AutocompleteState,
    message: &str,
    context_label: Option<&str>,
    max_items: usize,
    source: &mut OptionSource<'_>,
    check: &SelectionCheck<'_>,
) -> std::io::Result<Option<Vec<String>>> {
    let mut screen = Screen::open()?;
    loop {
        screen.draw(&state.render(message, context_label, max_items, screen.size().0))?;
        match state.phase {
            Phase::Submit => return Ok(Some(state.selected)),
            Phase::Cancel => return Ok(None),
            _ => {}
        }
        let key = screen.read_key()?;
        state.on_key(&key, source, check);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jobs(query: &str) -> Vec<PromptOption> {
        ["alpha", "beta", "gamma"]
            .iter()
            .filter(|name| name.contains(query))
            .map(|name| PromptOption::new(*name, *name))
            .collect()
    }

    fn press(state: &mut AutocompleteState, keys: &[Key]) {
        for key in keys {
            state.on_key(key, &mut jobs, &|_| None);
        }
    }

    #[test]
    fn space_toggles_only_after_navigating_and_keeps_pick_order() {
        let mut state = AutocompleteState::new(true, Some("e.g. api"), "", &mut jobs);
        // The status scenario: third, first, then second.
        press(
            &mut state,
            &[
                Key::ArrowDown,
                Key::ArrowDown,
                Key::Char(' '),
                Key::ArrowUp,
                Key::ArrowUp,
                Key::Char(' '),
                Key::ArrowDown,
                Key::Char(' '),
                Key::Enter,
            ],
        );
        assert_eq!(state.selected, ["gamma", "alpha", "beta"]);
        assert_eq!(state.phase, Phase::Submit);
        assert_eq!(state.user_input(), "");

        // Without navigating first, Space is search text.
        let mut typing = AutocompleteState::new(true, None, "", &mut jobs);
        press(&mut typing, &[Key::Char('a'), Key::Char(' ')]);
        assert_eq!(typing.user_input(), "a ");
        assert!(typing.selected.is_empty());
    }

    #[test]
    fn typing_filters_and_the_single_picker_follows_the_focus() {
        let mut state = AutocompleteState::new(false, None, "", &mut jobs);
        assert_eq!(state.selected, ["alpha"]);
        // Up wraps to the last option.
        press(&mut state, &[Key::ArrowUp]);
        assert_eq!(state.selected, ["gamma"]);
        // The focused job is filtered out, so the first match takes over.
        press(&mut state, &[Key::Char('b')]);
        assert_eq!(state.options.len(), 1);
        assert_eq!(state.selected, ["beta"]);
        press(&mut state, &[Key::Enter]);
        assert_eq!(state.phase, Phase::Submit);
    }

    #[test]
    fn a_rejected_choice_shows_the_error_until_the_next_key() {
        let mut state = AutocompleteState::new(false, None, "zzz", &mut jobs);
        assert!(state.options.is_empty());
        state.on_key(&Key::Enter, &mut jobs, &|values| {
            values
                .is_empty()
                .then(|| "Select a job to continue.".to_string())
        });
        assert_eq!(
            state.phase,
            Phase::Error("Select a job to continue.".to_string())
        );
        press(&mut state, &[Key::Backspace]);
        assert_eq!(state.phase, Phase::Active);
        press(&mut state, &[Key::Escape]);
        assert_eq!(state.phase, Phase::Cancel);
    }

    #[test]
    fn context_label_stays_hidden_after_erasing_a_typed_search() {
        let mut state = AutocompleteState::new(false, None, "", &mut jobs);
        let initial = state.render("Job", Some("from git: acme/app @ main"), 10, 40);
        assert!(initial.contains("from git: acme/app @ main"));

        press(&mut state, &[Key::Char('b')]);
        let filtered = state.render("Job", Some("from git: acme/app @ main"), 10, 40);
        assert!(!filtered.contains("from git: acme/app @ main"));

        press(&mut state, &[Key::Backspace]);
        assert_eq!(state.user_input(), "");
        let erased = state.render("Job", Some("from git: acme/app @ main"), 10, 40);
        assert!(!erased.contains("from git: acme/app @ main"));
    }
}
