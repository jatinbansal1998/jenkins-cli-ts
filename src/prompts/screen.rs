//! Terminal plumbing for the prompts: raw input for the whole prompt and
//! frame redraws for our own prompts.

use std::io::{self, Write};

use console::{Key, Term, measure_text_width};

/// Raw input (no echo, no line buffering, Ctrl-C as a key) for as long as a
/// prompt is open, as Node's `setRawMode` gave clack. `console` only switches
/// to raw mode while it reads one key, so keys typed ahead of the next read
/// were echoed and line-buffered in between. Output processing stays on, as
/// with libuv's raw mode, so `\n` still returns the carriage.
pub struct RawMode {
    #[cfg(unix)]
    saved: Option<libc::termios>,
    /// The console input mode to restore.
    #[cfg(windows)]
    saved: Option<u32>,
}

impl RawMode {
    #[cfg(unix)]
    pub fn enter() -> RawMode {
        // SAFETY: tcgetattr/tcsetattr on stdin with a zeroed, then filled,
        // termios; failure (not a terminal) leaves the mode untouched.
        unsafe {
            let fd = libc::STDIN_FILENO;
            if libc::isatty(fd) != 1 {
                return RawMode { saved: None };
            }
            let mut termios: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut termios) != 0 {
                return RawMode { saved: None };
            }
            let saved = termios;
            termios.c_iflag &=
                !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
            termios.c_cflag |= libc::CS8;
            termios.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
            termios.c_cc[libc::VMIN] = 1;
            termios.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(fd, libc::TCSADRAIN, &termios) != 0 {
                return RawMode { saved: None };
            }
            RawMode { saved: Some(saved) }
        }
    }

    /// As libuv's raw mode: no line input, no echo, and Ctrl-C a key
    /// rather than a signal.
    #[cfg(windows)]
    pub fn enter() -> RawMode {
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, GetConsoleMode,
            GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
        };
        // SAFETY: reads and sets the mode of the process's own stdin; both
        // calls fail harmlessly when stdin is not a console.
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE);
            let mut mode = 0u32;
            if GetConsoleMode(handle, &mut mode) == 0 {
                return RawMode { saved: None };
            }
            let raw = mode & !(ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT);
            if SetConsoleMode(handle, raw) == 0 {
                return RawMode { saved: None };
            }
            RawMode { saved: Some(mode) }
        }
    }
}

impl Drop for RawMode {
    #[cfg(unix)]
    fn drop(&mut self) {
        if let Some(saved) = &self.saved {
            // SAFETY: restores the termios read in `enter`.
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, saved);
            }
        }
    }

    #[cfg(windows)]
    fn drop(&mut self) {
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode};
        if let Some(saved) = self.saved {
            // SAFETY: restores the mode read in `enter`.
            unsafe {
                SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), saved);
            }
        }
    }
}

/// Draws a prompt's frames on stderr, replacing the previous frame each time.
pub struct Screen {
    term: Term,
    drawn_rows: usize,
    _raw: RawMode,
}

impl Screen {
    pub fn open() -> io::Result<Screen> {
        let term = Term::stderr();
        if !term.is_term() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let raw = RawMode::enter();
        term.hide_cursor()?;
        Ok(Screen {
            term,
            drawn_rows: 0,
            _raw: raw,
        })
    }

    /// `(rows, columns)` of the terminal.
    pub fn size(&self) -> (usize, usize) {
        let (rows, columns) = self.term.size();
        (usize::from(rows), usize::from(columns))
    }

    /// `frame` ends with a newline, so the cursor rests below it.
    pub fn draw(&mut self, frame: &str) -> io::Result<()> {
        let columns = self.size().1.max(1);
        self.term.clear_last_lines(self.drawn_rows)?;
        let mut out = &self.term;
        out.write_all(frame.as_bytes())?;
        out.flush()?;
        self.drawn_rows = frame
            .lines()
            .map(|line| measure_text_width(line).div_ceil(columns).max(1))
            .sum();
        Ok(())
    }

    pub fn read_key(&self) -> io::Result<Key> {
        self.term.read_key_raw()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.term.show_cursor();
    }
}

/// The rows of a scrolling list that fit: `(first, end, dots_above,
/// dots_below)`, as clack's `limitOptions` picks them. The window is at
/// least five rows and keeps the cursor three rows from its bottom.
pub fn visible_window(
    cursor: usize,
    count: usize,
    max_items: Option<usize>,
    terminal_rows: usize,
    reserved_rows: usize,
) -> (usize, usize, bool, bool) {
    let room = terminal_rows.saturating_sub(reserved_rows);
    let size = max_items.unwrap_or(usize::MAX).min(room).max(5);
    let mut start = 0;
    if cursor + 3 >= size {
        start = (cursor + 3 - size).min(count.saturating_sub(size));
    }
    let above = size < count && start > 0;
    let below = size < count && start + size < count;
    let end = (start + size).min(count);
    (
        start + usize::from(above),
        end - usize::from(below),
        above,
        below,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_follows_the_cursor_like_clack() {
        // 20 options, room for 10: dots appear on the side with hidden rows.
        assert_eq!(visible_window(0, 20, Some(10), 40, 6), (0, 9, false, true));
        assert_eq!(visible_window(8, 20, Some(10), 40, 6), (2, 10, true, true));
        assert_eq!(
            visible_window(19, 20, Some(10), 40, 6),
            (11, 20, true, false)
        );
        // Everything fits: no dots.
        assert_eq!(visible_window(3, 4, Some(10), 40, 6), (0, 4, false, false));
        // A short terminal still shows five rows.
        assert_eq!(visible_window(0, 20, None, 8, 6), (0, 4, false, true));
    }
}
