//! The flags read before the full parse, as `src/index.ts` reads them with
//! yargs-parser: they pick the error format (`--json`/`--jsonl`) and the help
//! shortcuts even when the full parse later rejects the arguments.

/// The booleans yargs-parser is told about; every other `--flag` takes the
/// next token as its value, which keeps a value like `--profile help` from
/// being read as the `help` command.
const BOOLEANS: &[&str] = &[
    "non-interactive",
    "nonInteractive",
    "banner",
    "json",
    "quiet",
    "color",
    "debug",
    "confirm-protected",
    "confirmProtected",
    "full",
    "jsonl",
    "help",
    "h",
    "version",
    "v",
];

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StartupFlags {
    pub positionals: Vec<String>,
    pub json: bool,
    pub jsonl: bool,
    pub quiet: bool,
    pub full: bool,
    pub help: bool,
    pub version: bool,
    /// The last positional before any `--` is `help` (`status help`).
    pub trailing_help: bool,
    /// `--no-color` (or `--color=false`) was the last word on color.
    pub no_color: bool,
}

impl StartupFlags {
    pub fn scan(args: &[String]) -> StartupFlags {
        let mut flags = StartupFlags::default();
        let mut index = 0;
        let mut rest = false;
        while index < args.len() {
            let token = args[index].as_str();
            index += 1;
            if rest || !is_flag(token) {
                flags.positionals.push(token.to_string());
                continue;
            }
            if token == "--" {
                flags.trailing_help = flags.positionals.last().is_some_and(|last| last == "help");
                rest = true;
                continue;
            }
            if let Some(long) = token.strip_prefix("--") {
                if let Some((name, value)) = long.split_once('=') {
                    flags.set(name, value == "true", value == "false");
                } else if let Some(name) = long.strip_prefix("no-") {
                    flags.set(name, false, true);
                } else if BOOLEANS.contains(&long) {
                    let next = args.get(index).map(String::as_str);
                    if next == Some("true") || next == Some("false") {
                        index += 1;
                    }
                    flags.set(long, next != Some("false"), next == Some("false"));
                } else if args.get(index).is_some_and(|next| !is_flag(next)) {
                    index += 1;
                }
                continue;
            }
            // `-v=false`: the value belongs to the last letter.
            let (letters, inline) = match token[1..].split_once('=') {
                Some((letters, value)) => (letters, Some(value)),
                None => (&token[1..], None),
            };
            let shorts: Vec<char> = letters.chars().collect();
            for (position, short) in shorts.iter().enumerate() {
                let name = short.to_string();
                let last = position == shorts.len() - 1;
                if BOOLEANS.contains(&name.as_str()) {
                    let value = match inline {
                        Some(value) if last => Some(value),
                        None if last => {
                            let next = args.get(index).map(String::as_str);
                            let value = next.filter(|next| *next == "true" || *next == "false");
                            index += usize::from(value.is_some());
                            value
                        }
                        _ => None,
                    };
                    flags.set(&name, value != Some("false"), value == Some("false"));
                } else if last
                    && inline.is_none()
                    && args.get(index).is_some_and(|next| !is_flag(next))
                {
                    index += 1;
                }
            }
        }
        if !rest {
            flags.trailing_help = flags.positionals.last().is_some_and(|last| last == "help");
        }
        flags
    }

    /// Records the last value seen; `off` is an explicit false (`--no-x`,
    /// `--x=false`), which only `--color` distinguishes from absent.
    fn set(&mut self, name: &str, on: bool, off: bool) {
        match name {
            "json" => self.json = on,
            "jsonl" => self.jsonl = on,
            "quiet" => self.quiet = on,
            "full" => self.full = on,
            "help" => self.help = on,
            "version" | "v" => self.version = on,
            "color" => self.no_color = off,
            _ => {}
        }
    }
}

/// yargs-parser reads a negative number as a value, not a flag.
pub fn is_flag(token: &str) -> bool {
    token.len() > 1 && token.starts_with('-') && token.parse::<f64>().is_err()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(args: &[&str]) -> StartupFlags {
        StartupFlags::scan(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn last_boolean_wins_in_every_spelling() {
        assert!(scan(&["status", "--json"]).json);
        assert!(!scan(&["--json", "--no-json"]).json);
        assert!(!scan(&["--json=false"]).json);
        assert!(!scan(&["--json", "false", "status"]).json);
        assert!(scan(&["--no-json", "--json=true"]).json);
        assert!(scan(&["--no-color"]).no_color);
        assert!(!scan(&["--no-color", "--color"]).no_color);
    }

    #[test]
    fn option_values_are_not_positionals() {
        assert_eq!(scan(&["--profile", "help", "list"]).positionals, ["list"]);
        assert_eq!(scan(&["--json", "help"]).positionals, ["help"]);
        assert_eq!(scan(&["history", "--limit", "-5"]).positionals, ["history"]);
        assert_eq!(scan(&["--", "--json"]).positionals, ["--json"]);
        assert!(!scan(&["--", "--json"]).json);
    }

    #[test]
    fn short_version_flag_counts() {
        assert!(scan(&["-v"]).version);
        assert!(!scan(&["-x", "v"]).version);
        assert!(scan(&["-v", "true"]).version);
        assert!(!scan(&["-v", "false", "--bogus"]).version);
        assert!(!scan(&["-v=false"]).version);
        assert_eq!(scan(&["-v", "false", "list"]).positionals, ["list"]);
    }

    #[test]
    fn a_trailing_help_word_before_any_dashdash_asks_for_help() {
        assert!(scan(&["status", "help"]).trailing_help);
        assert!(scan(&["status", "a", "help", "--json"]).trailing_help);
        assert!(scan(&["status", "help", "--", "x"]).trailing_help);
        assert!(!scan(&["status", "--", "help"]).trailing_help);
        assert!(!scan(&["status", "help", "job"]).trailing_help);
        assert!(!scan(&["status", "--profile", "help"]).trailing_help);
        assert!(!scan(&["list", "--bogus", "help"]).trailing_help);
    }
}
