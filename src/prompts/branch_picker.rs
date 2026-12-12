//! The branch chooser: cached branches plus an always-present custom branch
//! row, where nonblank typed text wins over the highlighted branch.

use console::{Key, style};

pub use super::screen::Phase;
use super::screen::{
    S_BAR, S_BAR_END, S_RADIO_ACTIVE, S_RADIO_INACTIVE, Screen, TextInput, push_windowed_rows,
    radio_row, step_cursor,
};
use super::{PromptOption, cancelled_or};
use crate::error::CliError;

const REQUIRED: &str = "Branch is required to trigger a parameterized build.";

#[derive(Debug, Clone)]
pub struct BranchPickerState {
    options: Vec<PromptOption>,
    pub cursor: usize,
    input: TextInput,
    pub phase: Phase,
}

impl BranchPickerState {
    pub fn new(options: Vec<PromptOption>) -> BranchPickerState {
        BranchPickerState {
            options,
            cursor: 0,
            input: TextInput::default(),
            phase: Phase::Active,
        }
    }

    fn typed(&self) -> String {
        self.input.text().trim().to_string()
    }

    /// Typed text when there is any, else the highlighted branch.
    pub fn value(&self) -> String {
        let typed = self.typed();
        if !typed.is_empty() {
            return typed;
        }
        self.options
            .get(self.cursor)
            .map(|o| o.value.clone())
            .unwrap_or_default()
    }

    pub fn on_key(&mut self, key: &Key) {
        if matches!(self.phase, Phase::Error(_)) {
            self.phase = Phase::Active;
        }
        match key {
            Key::Escape | Key::CtrlC => self.phase = Phase::Cancel,
            Key::ArrowUp | Key::ArrowDown => {
                self.cursor = step_cursor(self.cursor, self.options.len(), key);
            }
            Key::Enter => {
                self.phase = if self.value().trim().is_empty() {
                    Phase::Error(REQUIRED.to_string())
                } else {
                    Phase::Submit
                };
            }
            _ => self.input.edit(key),
        }
    }

    fn render(&self, message: &str, placeholder: Option<&str>, rows: usize) -> String {
        let symbol = self.phase.symbol();
        let gray_bar = style(S_BAR).black().bright();
        let title = format!("{gray_bar}\n{symbol}  {message}");
        let typing = !self.typed().is_empty();
        match &self.phase {
            Phase::Submit => {
                return format!("{title}\n{gray_bar}  {}\n", style(self.value()).dim());
            }
            Phase::Cancel => {
                let shown = if typing {
                    self.typed()
                } else {
                    self.options
                        .get(self.cursor)
                        .map(|o| o.label.clone())
                        .unwrap_or_default()
                };
                return format!(
                    "{title}\n{gray_bar}  {}\n{gray_bar}\n",
                    style(shown).strikethrough().dim()
                );
            }
            _ => {}
        }
        let err = self.phase.error();
        let bar = if err.is_some() {
            style(S_BAR).yellow()
        } else {
            style(S_BAR).cyan()
        };
        let footer: Vec<String> = match err {
            Some(err) => std::iter::once(format!("{}", style(S_BAR_END).yellow()))
                .chain(err.lines().map(|l| format!("{}", style(l).yellow())))
                .collect(),
            None => vec![
                format!(
                    "{bar}  {}{}{}{}{}",
                    format!("{} branches", style("↑/↓").dim()),
                    style(" • ").dim(),
                    format!("{} custom branch", style("Type:").dim()),
                    style(" • ").dim(),
                    format!("{} confirm", style("Enter:").dim()),
                ),
                format!("{}", style(S_BAR_END).cyan()),
            ],
        };
        let radio = if typing || self.options.is_empty() {
            style(S_RADIO_ACTIVE).green()
        } else {
            style(S_RADIO_INACTIVE).dim()
        };
        let input_row = format!(
            "{bar}  {radio} {} {}",
            style("Custom branch:").dim(),
            self.input_text(placeholder)
        );
        let mut lines = vec![title];
        push_windowed_rows(
            &mut lines,
            &bar,
            &self.options,
            self.cursor,
            None,
            rows,
            4 + footer.len(),
            |i, o| radio_row(&o.label, i == self.cursor && !typing),
        );
        lines.push(input_row);
        lines.extend(footer);
        format!("{}\n", lines.join("\n"))
    }

    fn input_text(&self, placeholder: Option<&str>) -> String {
        if self.input.chars.is_empty() {
            return match placeholder.filter(|t| !t.is_empty()) {
                Some(text) => {
                    let mut chars = text.chars();
                    let first = chars.next().map(String::from).unwrap_or_default();
                    format!("{}{}", style(first).reverse(), style(chars.as_str()).dim())
                }
                None => format!("{}", style(" ").reverse()),
            };
        }
        self.input
            .render_with_cursor(&format!("{}", style(" ").reverse()))
    }
}

pub fn branch_picker(
    message: &str,
    options: Vec<PromptOption>,
    placeholder: Option<&str>,
) -> Result<Option<String>, CliError> {
    cancelled_or((|| {
        let mut state = BranchPickerState::new(options);
        let mut screen = Screen::open()?;
        loop {
            screen.draw(&state.render(message, placeholder, screen.size().0))?;
            match state.phase {
                Phase::Submit => return Ok(Some(state.value())),
                Phase::Cancel => return Ok(None),
                _ => {}
            }
            let key = screen.read_key()?;
            state.on_key(&key);
        }
    })())
    .map(Option::flatten)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker() -> BranchPickerState {
        BranchPickerState::new(vec![
            PromptOption::new("main", "main"),
            PromptOption::new("develop", "develop"),
        ])
    }

    #[test]
    fn typed_text_wins_over_the_highlighted_branch() {
        let mut state = picker();
        state.on_key(&Key::ArrowDown);
        assert_eq!(state.value(), "develop");
        for c in " feature/x ".chars() {
            state.on_key(&Key::Char(c));
        }
        assert_eq!(state.value(), "feature/x");
        // Editing keys apply at the text cursor.
        state.on_key(&Key::Home);
        state.on_key(&Key::Del);
        state.on_key(&Key::End);
        state.on_key(&Key::Backspace);
        assert_eq!(state.value(), "feature/x");
        for _ in 0..10 {
            state.on_key(&Key::Backspace);
        }
        assert_eq!(state.value(), "develop");
        state.on_key(&Key::ArrowDown);
        assert_eq!(state.value(), "main");
    }

    #[test]
    fn an_empty_answer_is_refused() {
        let mut state = BranchPickerState::new(Vec::new());
        state.on_key(&Key::Enter);
        assert_eq!(state.phase, Phase::Error(REQUIRED.to_string()));
        state.on_key(&Key::Char('x'));
        state.on_key(&Key::Enter);
        assert_eq!(state.phase, Phase::Submit);
        assert_eq!(state.value(), "x");
    }
}
