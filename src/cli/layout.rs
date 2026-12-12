//! Help text layout matching 1.x's cliui 9 + wrap-ansi 9 (hard-wrap, trim).

use console::measure_text_width;

fn width_of(text: &str) -> i64 {
    measure_text_width(text) as i64
}

fn spaces(count: i64) -> String {
    " ".repeat(count.max(0) as usize)
}

pub struct Col {
    text: String,
    padding: [i64; 4], // [top, right, bottom, left]
    width: Option<i64>,
    right_align: bool,
}

impl Col {
    pub fn new(text: &str) -> Col {
        Col {
            text: text.to_string(),
            padding: [0; 4],
            width: None,
            right_align: false,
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
        self.right_align = true;
        self
    }

    fn padded_text(text: &str, trim: bool) -> Col {
        let leading = (text.len() - text.trim_start().len()) as i64;
        let trailing = (text.len() - text.trim_end().len()) as i64;
        Col::new(if trim { text.trim() } else { text }).padding([0, trailing, 0, leading])
    }
}

pub struct Ui {
    width: i64,
    lines: Vec<(String, bool, bool)>, // (text, span, hidden)
}

impl Ui {
    pub fn new(width: i64) -> Ui {
        Ui {
            width,
            lines: Vec::new(),
        }
    }

    pub fn div(&mut self, cols: Vec<Col>) {
        self.push_row(cols, false);
    }

    pub fn span(&mut self, cols: Vec<Col>) {
        self.push_row(cols, true);
    }

    pub fn div_text(&mut self, text: &str) {
        if text.contains('\n') {
            for line in text.split('\n') {
                self.div(vec![Col::padded_text(line, true)]);
            }
        } else {
            self.div(vec![Col::padded_text(text, false)]);
        }
    }

    pub fn blank(&mut self) {
        self.div(vec![Col::new("")]);
    }

    fn push_row(&mut self, mut cols: Vec<Col>, span: bool) {
        let mut unset = cols.len() as i64;
        let mut remaining = self.width;
        for col in &cols {
            if let Some(w) = col.width {
                unset -= 1;
                remaining -= w;
            }
        }
        let unset_w = if unset > 0 {
            remaining.div_euclid(unset)
        } else {
            0
        };
        let mut rrows: Vec<Vec<String>> = Vec::new();
        for (c, col) in cols.iter_mut().enumerate() {
            let w = col
                .width
                .unwrap_or_else(|| unset_w.max(1 + col.padding[3] + col.padding[1]));
            col.width = Some(w);
            let mut wrapped: Vec<String> = wrap(&col.text, w - col.padding[3] - col.padding[1])
                .split('\n')
                .map(str::to_string)
                .collect();
            for _ in 0..col.padding[0] {
                wrapped.insert(0, String::new());
            }
            for _ in 0..col.padding[2] {
                wrapped.push(String::new());
            }
            for (r, text) in wrapped.into_iter().enumerate() {
                if rrows.len() <= r {
                    rrows.push(Vec::new());
                }
                while rrows[r].len() < c {
                    rrows[r].push(String::new());
                }
                rrows[r].push(text);
            }
        }
        for (r, rrow) in rrows.into_iter().enumerate() {
            let mut line = String::new();
            for (c, mut ts) in rrow.into_iter().enumerate() {
                let col = &cols[c];
                let wrap_w = col.width.unwrap_or(0) - col.padding[3] - col.padding[1];
                let cell_w = width_of(&ts);
                if wrap_w > cell_w {
                    ts.push_str(&spaces(wrap_w - cell_w));
                }
                if col.right_align {
                    let t = ts.trim();
                    let tw = width_of(t);
                    ts = if tw < wrap_w {
                        format!("{}{t}", spaces(wrap_w - tw))
                    } else {
                        t.to_string()
                    };
                }
                line.push_str(&spaces(col.padding[3]));
                line.push_str(&ts);
                line.push_str(&spaces(col.padding[1]));
                if r == 0
                    && let Some(prev) = self.lines.last_mut().filter(|p| p.1)
                {
                    let leading = (line.len() - line.trim_start_matches(' ').len()) as i64;
                    let target = prev.0.trim_end();
                    let target_w = width_of(target);
                    if leading >= target_w {
                        prev.2 = true;
                        line = format!(
                            "{target}{}{}",
                            spaces(leading - target_w),
                            line.trim_start()
                        );
                    }
                }
            }
            self.lines
                .push((line.trim_end_matches(' ').to_string(), span, false));
        }
    }

    pub fn render(self) -> String {
        self.lines
            .into_iter()
            .filter(|(_, _, hidden)| !hidden)
            .map(|(text, _, _)| text)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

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
    let mut rows = vec![String::new()];
    for (index, word) in text.split(' ').enumerate() {
        let last = rows.last_mut().unwrap();
        *last = last.trim_start().to_string();
        let mut row_len = width_of(last);
        if index != 0 && row_len > 0 {
            last.push(' ');
            row_len += 1;
        }
        let len = width_of(word);
        if len > columns {
            let breaks_here =
                1.0 + ((len - (columns - row_len) - 1) as f64 / columns as f64).floor();
            let breaks_next = ((len - 1) as f64 / columns as f64).floor();
            if breaks_next < breaks_here {
                rows.push(String::new());
            }
            wrap_word(&mut rows, word, columns);
        } else {
            if row_len + len > columns && row_len > 0 && len > 0 {
                rows.push(String::new());
            }
            rows.last_mut().unwrap().push_str(word);
        }
    }
    rows.iter()
        .map(|r| r.trim_end_matches(' '))
        .collect::<Vec<_>>()
        .join("\n")
}

fn wrap_word(rows: &mut Vec<String>, word: &str, columns: i64) {
    let chars: Vec<char> = word.chars().collect();
    let mut visible = width_of(rows.last().map(String::as_str).unwrap_or(""));
    let mut buf = [0u8; 4];
    for (i, &ch) in chars.iter().enumerate() {
        let cw = width_of(ch.encode_utf8(&mut buf));
        if visible + cw <= columns {
            rows.last_mut().unwrap().push(ch);
        } else {
            rows.push(ch.to_string());
            visible = 0;
        }
        visible += cw;
        if visible == columns && i + 1 < chars.len() {
            rows.push(String::new());
            visible = 0;
        }
    }
    if visible == 0 && rows.len() > 1 && rows.last().is_some_and(|l| !l.is_empty()) {
        let tail = rows.pop().unwrap_or_default();
        rows.last_mut().unwrap().push_str(&tail);
    }
}

#[cfg(test)]
mod tests {
    // Expected strings come from running 1.x's cliui 9 and wrap-ansi 9 (hard,
    // trim) on the same input under Bun.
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
