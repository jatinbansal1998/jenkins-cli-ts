//! A port of the text layout yargs uses for `--help`: cliui 9 (columns,
//! padding, right-aligned hints drawn inline) and wrap-ansi 9 in hard-wrap
//! mode. `help --json` embeds this text, and scripts and agents compare it to
//! 1.x's, so the algorithm is copied rather than approximated.
//! Help text carries no ANSI codes, so the escape handling is left out.

use console::measure_text_width;

fn width_of(text: &str) -> i64 {
    measure_text_width(text) as i64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

/// One cell: text plus `[top, right, bottom, left]` padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Col {
    pub text: String,
    pub padding: [i64; 4],
    pub width: Option<i64>,
    pub align: Align,
}

const TOP: usize = 0;
const RIGHT: usize = 1;
const BOTTOM: usize = 2;
const LEFT: usize = 3;

impl Col {
    pub fn new(text: &str) -> Col {
        Col {
            text: text.to_string(),
            padding: [0, 0, 0, 0],
            width: None,
            align: Align::Left,
        }
    }

    pub fn padding(mut self, padding: [i64; 4]) -> Col {
        self.padding = padding;
        self
    }

    pub fn width(mut self, width: i64) -> Col {
        self.width = Some(width);
        self
    }

    pub fn align_right(mut self) -> Col {
        self.align = Align::Right;
        self
    }

    /// cliui `colFromString`: leading and trailing whitespace become padding,
    /// but the text keeps it too.
    fn from_string(text: &str) -> Col {
        Col::new(text).padding(measure_padding(text))
    }
}

fn measure_padding(text: &str) -> [i64; 4] {
    let leading = text.len() - text.trim_start().len();
    let trailing = text.len() - text.trim_end().len();
    [0, trailing as i64, 0, leading as i64]
}

struct Row {
    cols: Vec<Col>,
    span: bool,
}

struct Line {
    text: String,
    span: bool,
    hidden: bool,
}

pub struct Ui {
    width: i64,
    rows: Vec<Row>,
}

impl Ui {
    pub fn new(width: i64) -> Ui {
        Ui {
            width,
            rows: Vec::new(),
        }
    }

    pub fn div(&mut self, cols: Vec<Col>) {
        self.rows.push(Row { cols, span: false });
    }

    /// A row whose next row may be drawn on the same line when it fits
    /// (yargs puts the `[string]` hints there).
    pub fn span(&mut self, cols: Vec<Col>) {
        self.rows.push(Row { cols, span: true });
    }

    /// `ui.div("text")`: text with a tab or newline goes through cliui's
    /// layout DSL, other text becomes one padded column.
    pub fn div_text(&mut self, text: &str) {
        if text.contains(['\t', '\n']) {
            self.apply_layout_dsl(text);
        } else {
            self.div(vec![Col::from_string(text)]);
        }
    }

    /// `ui.div()`: an empty row.
    pub fn blank(&mut self) {
        self.div(vec![Col::from_string("")]);
    }

    fn apply_layout_dsl(&mut self, text: &str) {
        let rows: Vec<Vec<&str>> = text
            .split('\n')
            .map(|row| row.split('\t').collect())
            .collect();
        let mut left_column_width = 0;
        for columns in &rows {
            if columns.len() > 1 && width_of(columns[0]) > left_column_width {
                left_column_width = (self.width / 2).min(width_of(columns[0]));
            }
        }
        for columns in rows {
            let count = columns.len();
            let cols = columns
                .iter()
                .enumerate()
                .map(|(index, column)| Col {
                    text: column.trim().to_string(),
                    padding: measure_padding(column),
                    width: if index == 0 && count > 1 {
                        Some(left_column_width)
                    } else {
                        None
                    },
                    align: Align::Left,
                })
                .collect();
            self.div(cols);
        }
    }

    pub fn render(mut self) -> String {
        let mut lines: Vec<Line> = Vec::new();
        let width = self.width;
        for row in &mut self.rows {
            row_to_string(width, row, &mut lines);
        }
        lines
            .into_iter()
            .filter(|line| !line.hidden)
            .map(|line| line.text)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn negate_padding(col: &Col) -> i64 {
    col.width.unwrap_or(0) - col.padding[LEFT] - col.padding[RIGHT]
}

fn column_widths(total: i64, row: &[Col]) -> Vec<i64> {
    let mut unset = row.len() as i64;
    let mut remaining = total;
    for col in row {
        if let Some(width) = col.width {
            unset -= 1;
            remaining -= width;
        }
    }
    let unset_width = if unset > 0 {
        remaining.div_euclid(unset)
    } else {
        0
    };
    row.iter()
        .map(|col| match col.width {
            Some(width) => width,
            None => unset_width.max(1 + col.padding[LEFT] + col.padding[RIGHT]),
        })
        .collect()
}

/// Each column's wrapped lines, laid out as rows of cells.
fn rasterize(total: i64, row: &mut [Col]) -> Vec<Vec<String>> {
    let widths = column_widths(total, row);
    let mut rrows: Vec<Vec<String>> = Vec::new();
    for (c, col) in row.iter_mut().enumerate() {
        col.width = Some(widths[c]);
        let mut wrapped: Vec<String> = wrap(&col.text, negate_padding(col))
            .split('\n')
            .map(str::to_string)
            .collect();
        for _ in 0..col.padding[TOP] {
            wrapped.insert(0, String::new());
        }
        for _ in 0..col.padding[BOTTOM] {
            wrapped.push(String::new());
        }
        for (r, text) in wrapped.into_iter().enumerate() {
            if rrows.len() <= r {
                rrows.push(Vec::new());
            }
            let rrow = &mut rrows[r];
            while rrow.len() < c {
                rrow.push(String::new());
            }
            rrow.push(text);
        }
    }
    rrows
}

fn row_to_string(total: i64, row: &mut Row, lines: &mut Vec<Line>) {
    let rrows = rasterize(total, &mut row.cols);
    for (r, rrow) in rrows.into_iter().enumerate() {
        let mut line = String::new();
        for (c, cell) in rrow.into_iter().enumerate() {
            let col = &row.cols[c];
            let wrap_width = negate_padding(col);
            let mut ts = cell;
            let cell_width = width_of(&ts);
            if wrap_width > cell_width {
                ts.push_str(&spaces(wrap_width - cell_width));
            }
            if col.align == Align::Right {
                ts = align_right(&ts, wrap_width);
                let ts_width = width_of(&ts);
                if ts_width < wrap_width {
                    ts.push_str(&spaces(col.width.unwrap_or(0) - ts_width - 1));
                }
            }
            line.push_str(&spaces(col.padding[LEFT]));
            line.push_str(&ts);
            line.push_str(&spaces(col.padding[RIGHT]));
            if r == 0 && !lines.is_empty() {
                line = render_inline(line, lines);
            }
        }
        lines.push(Line {
            text: line.trim_end_matches(' ').to_string(),
            span: row.span,
            hidden: false,
        });
    }
}

/// Draws `source` onto the previous (span) line when its leading spaces
/// leave room for the previous line's text.
fn render_inline(source: String, lines: &mut [Line]) -> String {
    let Some(previous) = lines.last_mut() else {
        return source;
    };
    if !previous.span {
        return source;
    }
    let leading = (source.len() - source.trim_start_matches(' ').len()) as i64;
    let target = previous.text.trim_end().to_string();
    let target_width = width_of(&target);
    if leading < target_width {
        return source;
    }
    previous.hidden = true;
    format!(
        "{target}{}{}",
        spaces(leading - target_width),
        source.trim_start()
    )
}

fn align_right(text: &str, width: i64) -> String {
    let trimmed = text.trim();
    let text_width = width_of(trimmed);
    if text_width < width {
        format!("{}{trimmed}", spaces(width - text_width))
    } else {
        trimmed.to_string()
    }
}

fn spaces(count: i64) -> String {
    " ".repeat(count.max(0) as usize)
}

/// wrap-ansi 9 with `{ hard: true }` (and its default `trim: true`), per line.
pub fn wrap(text: &str, columns: i64) -> String {
    text.replace("\r\n", "\n")
        .split('\n')
        .map(|line| wrap_line(line, columns))
        .collect::<Vec<_>>()
        .join("\n")
}

fn wrap_line(text: &str, columns: i64) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let words: Vec<&str> = text.split(' ').collect();
    let mut rows: Vec<String> = vec![String::new()];
    for (index, word) in words.iter().enumerate() {
        let last = rows.len() - 1;
        rows[last] = rows[last].trim_start().to_string();
        let mut row_length = width_of(&rows[last]);
        if index != 0 && row_length > 0 {
            rows[last].push(' ');
            row_length += 1;
        }
        let length = width_of(word);
        if length > columns {
            let remaining = columns - row_length;
            // Float division, as cliui does it: a narrow column (cliui passes 0
            // on an 8-column terminal) gives Infinity or NaN here instead of a
            // panic.
            let breaks_this_line = 1.0 + js_floor_div(length - remaining - 1, columns);
            let breaks_next_line = js_floor_div(length - 1, columns);
            if breaks_next_line < breaks_this_line {
                rows.push(String::new());
            }
            wrap_word(&mut rows, word, columns);
            continue;
        }
        if row_length + length > columns && row_length > 0 && length > 0 {
            rows.push(String::new());
        }
        let last = rows.len() - 1;
        rows[last].push_str(word);
    }
    rows.iter()
        .map(|row| trim_spaces_right(row))
        .collect::<Vec<_>>()
        .join("\n")
}

fn js_floor_div(dividend: i64, divisor: i64) -> f64 {
    (dividend as f64 / divisor as f64).floor()
}

/// Splits a word longer than a row across rows, filling the current row first.
fn wrap_word(rows: &mut Vec<String>, word: &str, columns: i64) {
    let characters: Vec<char> = word.chars().collect();
    let mut visible = width_of(rows.last().map(String::as_str).unwrap_or(""));
    for (index, character) in characters.iter().enumerate() {
        let character_width = width_of(&character.to_string());
        if visible + character_width <= columns {
            if let Some(last) = rows.last_mut() {
                last.push(*character);
            }
        } else {
            rows.push(character.to_string());
            visible = 0;
        }
        visible += character_width;
        if visible == columns && index < characters.len() - 1 {
            rows.push(String::new());
            visible = 0;
        }
    }
    if visible == 0 && rows.len() > 1 && rows.last().is_some_and(|last| !last.is_empty()) {
        let last = rows.pop().unwrap_or_default();
        if let Some(previous) = rows.last_mut() {
            previous.push_str(&last);
        }
    }
}

/// Drops trailing space-separated words that have no visible width.
fn trim_spaces_right(text: &str) -> String {
    let words: Vec<&str> = text.split(' ').collect();
    let mut last = words.len();
    while last > 0 && width_of(words[last - 1]) == 0 {
        last -= 1;
    }
    if last == words.len() {
        return text.to_string();
    }
    format!("{}{}", words[..last].join(" "), words[last..].join(""))
}

#[cfg(test)]
mod tests {
    // Expected strings come from running cliui 9 and wrap-ansi 9 (hard, trim)
    // on the same input under Bun.
    use super::*;

    #[test]
    fn wrap_breaks_on_spaces_and_hard_wraps_long_words() {
        assert_eq!(wrap("aaa bbb ccc", 7), "aaa bbb\nccc");
        assert_eq!(wrap("  lead", 10), "lead");
        assert_eq!(wrap("abcdefghij", 4), "abcd\nefgh\nij");
        assert_eq!(wrap("x abcdefghij", 4), "x ab\ncdef\nghij");
        assert_eq!(wrap("", 4), "");
    }

    #[test]
    fn wrap_at_zero_or_negative_width_puts_each_character_on_a_row() {
        assert_eq!(wrap("abc", 0), "\na\nb\nc");
        assert_eq!(wrap("ab cd", 0), "\na\nb\nc\nd");
        assert_eq!(wrap("abc", -2), "\na\nb\nc");
    }

    #[test]
    fn span_draws_hints_inline_when_they_fit() {
        let mut ui = Ui::new(40);
        ui.span(vec![
            Col::new("--x").padding([0, 2, 0, 2]).width(10),
            Col::new("desc"),
        ]);
        ui.div(vec![
            Col::new("[boolean]").padding([0, 0, 0, 2]).align_right(),
        ]);
        assert_eq!(ui.render(), "  --x     desc                 [boolean]");
    }

    #[test]
    fn span_moves_hints_to_a_new_line_when_they_do_not_fit() {
        let mut ui = Ui::new(30);
        ui.span(vec![
            Col::new("--x").padding([0, 2, 0, 2]).width(10),
            Col::new("a long description"),
        ]);
        ui.div(vec![
            Col::new("[boolean]").padding([0, 0, 0, 2]).align_right(),
        ]);
        assert_eq!(
            ui.render(),
            "  --x     a long description\n                     [boolean]"
        );
    }

    #[test]
    fn layout_dsl_keeps_leading_indent_on_wrapped_lines() {
        let mut ui = Ui::new(20);
        ui.div_text("  one two three four five\n");
        assert_eq!(ui.render(), "  one two three four\n  five\n");
    }
}
