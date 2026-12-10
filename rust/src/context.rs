//! What a run reads from the process once at startup. Commands take this
//! instead of reading the environment, so tests build one by hand and never
//! call `set_var`.

use crate::cli::VERSION;
use crate::config::env::{EnvSnapshot, Platform};
use crate::config::paths::Paths;
use crate::logger::Logger;
use crate::output;

pub struct Context {
    pub env: EnvSnapshot,
    pub platform: Platform,
    pub paths: Paths,
    pub logger: Logger,
    pub stdout_is_tty: bool,
    /// `None` off a terminal.
    pub terminal_columns: Option<usize>,
}

impl Context {
    pub fn from_process() -> Context {
        let env = EnvSnapshot::from_process();
        let platform = Platform::current();
        let paths = Paths::resolve(&env, platform);
        let logger = Logger::new(paths.config_dir.clone(), VERSION);
        let stdout_is_tty = output::stdout_is_terminal();
        Context {
            env,
            platform,
            paths,
            logger,
            stdout_is_tty,
            terminal_columns: if stdout_is_tty {
                output::terminal_columns()
            } else {
                None
            },
        }
    }
}
