//! Search-as-you-type pickers: one option (the job picker) or several
//! (`status` with several jobs), modeled on the `autocomplete` prompt of 1.x's
//! clack (`AutocompletePrompt` in `@clack/core`).

use console::{Key, style};

pub use super::screen::Phase;
use super::screen::{
    S_BAR, S_BAR_END, S_CHECKBOX_INACTIVE, S_CHECKBOX_SELECTED, TextInput, push_windowed_rows,
    radio_row, step_cursor,
};
use super::{PromptOption, cancelled_or};
use crate::error::CliError;

pub type OptionSource<'a> = dyn FnMut(&str) -> Vec<PromptOption> + 'a;
pub type SelectionCheck<'a> = dyn Fn(&[String]) -> Option<String> + 'a;

#[derive(Debug, Clone)]
pub struct AutocompleteState {
    multiple: bool,
    placeholder: Option<String>,
    input: TextInput,
    filtered_for: String,
    pub options: Vec<PromptOption>,
    pub cursor: usize,
    pub focused: Option<String>,
    pub selected: Vec<String>,
    pub navigating: bool,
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
        let focused = options.first().map(|o| o.value.clone());
        let mut state = AutocompleteState {
            multiple,
            placeholder: placeholder.map(str::to_string),
            input: TextInput::default(),
            filtered_for: String::new(),
            selected: if multiple {
                Vec::new()
            } else {
                focused.iter().cloned().collect()
            },
            focused,
            options,
            cursor: 0,
            navigating: false,
            showing_context: initial_input.trim().is_empty(),
            phase: Phase::Active,
        };
        state.input.set(initial_input);
        state.input_changed(source);
        state
    }

    pub fn user_input(&self) -> String {
        self.input.text()
    }

    pub fn on_key(&mut self, key: &Key, source: &mut OptionSource<'_>, check: &SelectionCheck<'_>) {
        if matches!(key, Key::Escape | Key::CtrlC) {
            self.phase = Phase::Cancel;
            return;
        }
        let action_key =
            matches!(key, Key::Tab) || (self.multiple && self.navigating && *key == Key::Char(' '));
        if !action_key {
            self.input.edit(key);
        }
        self.input_changed(source);
        if matches!(self.phase, Phase::Error(_)) {
            self.phase = Phase::Active;
        }

        match key {
            Key::Tab
                if self.input.chars.is_empty()
                    && !self.options.is_empty()
                    && self.placeholder.as_deref().is_some_and(|t| !t.is_empty()) =>
            {
                let ph = self.placeholder.clone().unwrap_or_default();
                self.input.set(&ph);
                self.input_changed(source);
                self.navigating = false;
            }
            Key::ArrowUp | Key::ArrowDown => {
                self.cursor = step_cursor(self.cursor, self.options.len(), key);
                self.sync_focus();
                self.navigating = true;
            }
            Key::Enter => {
                self.phase = match check(&self.selected) {
                    Some(msg) => Phase::Error(msg),
                    None => Phase::Submit,
                };
            }
            _ if self.multiple => {
                if let Some(focused) = self.focused.clone()
                    && (*key == Key::Tab || (self.navigating && *key == Key::Char(' ')))
                {
                    if !self.options.is_empty() {
                        if let Some(i) = self.selected.iter().position(|v| v == &focused) {
                            self.selected.remove(i);
                        } else {
                            self.selected.push(focused);
                        }
                    }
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

    fn sync_focus(&mut self) {
        self.focused = self.options.get(self.cursor).map(|o| o.value.clone());
        if !self.multiple {
            self.selected = self.focused.iter().cloned().collect();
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
            .and_then(|f| self.options.iter().position(|o| &o.value == f))
            .unwrap_or(0);
        self.sync_focus();
    }

    fn search_text(&self) -> String {
        let typed = self.user_input();
        let show_ph = typed.is_empty() && self.placeholder.is_some();
        if self.navigating || show_ph {
            let text = if show_ph {
                self.placeholder.as_deref().unwrap_or("")
            } else {
                &typed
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
        format!(" {}", self.input.render_with_cursor("\u{2588}"))
    }

    fn render(
        &self,
        message: &str,
        context_label: Option<&str>,
        max_items: usize,
        rows: usize,
    ) -> String {
        let symbol = self.phase.symbol();
        let gray_bar = style(S_BAR).black().bright();
        let title = format!("{gray_bar}\n{symbol}  {message}\n");
        match &self.phase {
            Phase::Submit => {
                let summary = if self.multiple {
                    format!("{} items selected", self.selected.len())
                } else {
                    self.options
                        .iter()
                        .filter(|o| self.selected.contains(&o.value))
                        .map(|o| o.label.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                return format!("{title}{gray_bar}  {}\n", style(summary).dim());
            }
            Phase::Cancel => {
                return format!(
                    "{title}{gray_bar}  {}\n",
                    style(self.user_input()).strikethrough().dim()
                );
            }
            _ => {}
        }
        let err = self.phase.error();
        let (bar, bar_end) = if err.is_some() {
            (style(S_BAR).yellow(), style(S_BAR_END).yellow())
        } else {
            (style(S_BAR).cyan(), style(S_BAR_END).cyan())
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
        if self.options.is_empty() && !self.input.chars.is_empty() {
            lines.push(format!("{bar}  {}", style("No matches found").yellow()));
        }
        if let Some(err) = err {
            lines.push(format!("{bar}  {}", style(err).yellow()));
        }
        let instructions = if self.multiple {
            let toggle = if self.navigating {
                "Space/Tab:"
            } else {
                "Tab:"
            };
            format!(
                "{} to navigate • {} select • {} confirm • {} to search",
                style("↑/↓").dim(),
                style(toggle).dim(),
                style("Enter:").dim(),
                style("Type:").dim()
            )
        } else {
            format!(
                "{} to select • {} confirm • {} to search",
                style("↑/↓").dim(),
                style("Enter:").dim(),
                style("Type:").dim()
            )
        };
        let footer = [format!("{bar}  {instructions}"), format!("{bar_end}")];
        let reserved = lines.len() + footer.len();
        push_windowed_rows(
            &mut lines,
            &bar,
            &self.options,
            self.cursor,
            Some(max_items),
            rows,
            reserved,
            |i, o| self.format_option(o, i == self.cursor),
        );
        lines.extend(footer);
        format!("{}\n", lines.join("\n"))
    }

    fn format_option(&self, option: &PromptOption, active: bool) -> String {
        if !self.multiple {
            return radio_row(&option.label, active);
        }
        let cb = if self.selected.contains(&option.value) {
            style(S_CHECKBOX_SELECTED).green()
        } else {
            style(S_CHECKBOX_INACTIVE).dim()
        };
        if active {
            format!(
                "{}",
                style(format!("{cb} {}", option.label))
                    .italic()
                    .underlined()
            )
        } else {
            format!("{cb} {}", style(&option.label).dim())
        }
    }
}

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
    let mut screen = super::screen::Screen::open()?;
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
