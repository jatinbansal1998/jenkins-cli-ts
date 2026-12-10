//! The branch chooser: cached branches plus an always-present custom branch
//! row, where nonblank typed text wins over the highlighted branch. Ported
//! from `src/prompts/branch-picker.ts`.

use console::{Key, style};

use super::screen::{Screen, visible_window};
use super::{PromptOption, cancelled_or};
use crate::error::CliError;

const S_BAR: &str = "│";
const S_BAR_END: &str = "└";
const S_RADIO_ACTIVE: &str = "●";
const S_RADIO_INACTIVE: &str = "○";
const REQUIRED: &str = "Branch is required to trigger a parameterized build.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Active,
    Error(String),
    Submit,
    Cancel,
}

#[derive(Debug, Clone)]
pub struct BranchPickerState {
    options: Vec<PromptOption>,
    pub cursor: usize,
    input: Vec<char>,
    text_cursor: usize,
    pub phase: Phase,
}

impl BranchPickerState {
    pub fn new(options: Vec<PromptOption>) -> BranchPickerState {
        BranchPickerState {
            options,
            cursor: 0,
            input: Vec::new(),
            text_cursor: 0,
            phase: Phase::Active,
        }
    }

    fn typed(&self) -> String {
        self.input.iter().collect::<String>().trim().to_string()
    }

    /// Typed text when there is any, else the highlighted branch.
    pub fn value(&self) -> String {
        let typed = self.typed();
        if !typed.is_empty() {
            return typed;
        }
        self.options
            .get(self.cursor)
            .map(|option| option.value.clone())
            .unwrap_or_default()
    }

    pub fn on_key(&mut self, key: &Key) {
        if matches!(self.phase, Phase::Error(_)) {
            self.phase = Phase::Active;
        }
        match key {
            Key::Escape | Key::CtrlC => self.phase = Phase::Cancel,
            Key::ArrowUp | Key::ArrowDown if !self.options.is_empty() => {
                let last = self.options.len() - 1;
                self.cursor = match key {
                    Key::ArrowUp if self.cursor == 0 => last,
                    Key::ArrowUp => self.cursor - 1,
                    _ if self.cursor >= last => 0,
                    _ => self.cursor + 1,
                };
            }
            Key::Enter => {
                self.phase = if self.value().trim().is_empty() {
                    Phase::Error(REQUIRED.to_string())
                } else {
                    Phase::Submit
                };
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
            Key::Char(c) if !c.is_control() => {
                self.input.insert(self.text_cursor, *c);
                self.text_cursor += 1;
            }
            _ => {}
        }
    }

    fn render(&self, message: &str, placeholder: Option<&str>, rows: usize) -> String {
        let symbol = match self.phase {
            Phase::Active => style("◆").cyan(),
            Phase::Error(_) => style("▲").yellow(),
            Phase::Submit => style("◇").green(),
            Phase::Cancel => style("■").red(),
        };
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
                        .map(|option| option.label.clone())
                        .unwrap_or_default()
                };
                return format!(
                    "{title}\n{gray_bar}  {}\n{gray_bar}\n",
                    style(shown).strikethrough().dim()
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
        let footer: Vec<String> = match &error {
            Some(error) => {
                let mut lines = vec![format!("{}", style(S_BAR_END).yellow())];
                lines.extend(
                    error
                        .lines()
                        .map(|line| format!("{}", style(line).yellow())),
                );
                lines
            }
            None => vec![
                format!(
                    "{bar}  {}",
                    [
                        format!("{} branches", style("↑/↓").dim()),
                        format!("{} custom branch", style("Type:").dim()),
                        format!("{} confirm", style("Enter:").dim()),
                    ]
                    .join(&format!("{}", style(" • ").dim()))
                ),
                format!("{}", style(S_BAR_END).cyan()),
            ],
        };
        let input_active = typing || self.options.is_empty();
        let radio = if input_active {
            style(S_RADIO_ACTIVE).green()
        } else {
            style(S_RADIO_INACTIVE).dim()
        };
        let input_row = format!(
            "{bar}  {radio} {} {}",
            style("Custom branch:").dim(),
            self.input_text(placeholder)
        );
        let (first, end, above, below) = visible_window(
            self.cursor,
            self.options.len(),
            None,
            rows,
            2 + footer.len() + 2,
        );
        let mut lines = vec![title];
        if above {
            lines.push(format!("{bar}  {}", style("...").dim()));
        }
        for (index, option) in self.options.iter().enumerate().take(end).skip(first) {
            let row = if index == self.cursor && !typing {
                format!("{} {}", style(S_RADIO_ACTIVE).green(), option.label)
            } else {
                format!(
                    "{} {}",
                    style(S_RADIO_INACTIVE).dim(),
                    style(&option.label).dim()
                )
            };
            lines.push(format!("{bar}  {row}"));
        }
        if below {
            lines.push(format!("{bar}  {}", style("...").dim()));
        }
        lines.push(input_row);
        lines.extend(footer);
        format!("{}\n", lines.join("\n"))
    }

    fn input_text(&self, placeholder: Option<&str>) -> String {
        if self.input.is_empty() {
            return match placeholder.filter(|text| !text.is_empty()) {
                Some(text) => {
                    let mut chars = text.chars();
                    let first = chars.next().map(String::from).unwrap_or_default();
                    format!("{}{}", style(first).reverse(), style(chars.as_str()).dim())
                }
                None => format!("{}", style(" ").reverse()),
            };
        }
        let before: String = self.input[..self.text_cursor].iter().collect();
        if self.text_cursor >= self.input.len() {
            return format!("{before}{}", style(" ").reverse());
        }
        let at = self.input[self.text_cursor].to_string();
        let after: String = self.input[self.text_cursor + 1..].iter().collect();
        format!("{before}{}{after}", style(at).reverse())
    }
}

/// Returns the typed branch, else the highlighted option's value; `Ok(None)`:
/// cancelled.
pub fn branch_picker(
    message: &str,
    options: Vec<PromptOption>,
    placeholder: Option<&str>,
) -> Result<Option<String>, CliError> {
    let state = BranchPickerState::new(options);
    cancelled_or(run(state, message, placeholder)).map(Option::flatten)
}

fn run(
    mut state: BranchPickerState,
    message: &str,
    placeholder: Option<&str>,
) -> std::io::Result<Option<String>> {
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
