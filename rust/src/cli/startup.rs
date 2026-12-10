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
            let shorts: Vec<char> = token[1..].chars().collect();
            for (position, short) in shorts.iter().enumerate() {
                let name = short.to_string();
                if BOOLEANS.contains(&name.as_str()) {
                    flags.set(&name, true, false);
                } else if position == shorts.len() - 1
                    && args.get(index).is_some_and(|next| !is_flag(next))
                {
                    index += 1;
                }
            }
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
    }
}
