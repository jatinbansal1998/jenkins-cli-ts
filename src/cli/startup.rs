//! Pre-parse flag scan: decides `--json`/`--jsonl` error format and help/version shortcuts.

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
    pub trailing_help: bool,
    pub no_color: bool,
}

impl StartupFlags {
    pub fn scan(args: &[String]) -> StartupFlags {
        let mut flags = StartupFlags::default();
        let (mut i, mut rest) = (0, false);
        while i < args.len() {
            let token = args[i].as_str();
            i += 1;
            if rest || !is_flag(token) {
                flags.positionals.push(token.to_string());
                continue;
            }
            if token == "--" {
                flags.trailing_help = flags.positionals.last().is_some_and(|p| p == "help");
                rest = true;
                continue;
            }
            if let Some(long) = token.strip_prefix("--") {
                if let Some((name, val)) = long.split_once('=') {
                    flags.set(name, val == "true", val == "false");
                } else if let Some(name) = long.strip_prefix("no-") {
                    flags.set(name, false, true);
                } else if BOOLEANS.contains(&long) {
                    let val = args
                        .get(i)
                        .map(String::as_str)
                        .filter(|&v| v == "true" || v == "false");
                    i += usize::from(val.is_some());
                    flags.set(long, val != Some("false"), val == Some("false"));
                } else if args.get(i).is_some_and(|n| !is_flag(n)) {
                    i += 1;
                }
                continue;
            }
            let (letters, inline) = token[1..]
                .split_once('=')
                .map_or((&token[1..], None), |(l, v)| (l, Some(v)));
            let shorts: Vec<char> = letters.chars().collect();
            for (pos, &ch) in shorts.iter().enumerate() {
                let name = ch.to_string();
                let last = pos + 1 == shorts.len();
                if BOOLEANS.contains(&name.as_str()) {
                    let val = if !last {
                        None
                    } else if inline.is_some() {
                        inline
                    } else {
                        let v = args
                            .get(i)
                            .map(String::as_str)
                            .filter(|&v| v == "true" || v == "false");
                        i += usize::from(v.is_some());
                        v
                    };
                    flags.set(&name, val != Some("false"), val == Some("false"));
                } else if last && inline.is_none() && args.get(i).is_some_and(|n| !is_flag(n)) {
                    i += 1;
                }
            }
        }
        if !rest {
            flags.trailing_help = flags.positionals.last().is_some_and(|p| p == "help");
        }
        flags
    }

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
