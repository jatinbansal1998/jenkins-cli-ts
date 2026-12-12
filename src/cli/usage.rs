//! Translates clap parse errors into 1.x usage messages and normalizes 1.x flag spellings.

use std::any::TypeId;

use clap::error::{ContextKind, ContextValue, ErrorKind};

use super::startup::is_flag;
use crate::error::CliError;

const USAGE_HINT: &str = "Run with --help to see usage.";

pub fn usage_error(error: &clap::Error, root: &clap::Command, scan: &ArgScan) -> CliError {
    let choose = scan
        .positionals
        .is_empty()
        .then(|| match scan.path.as_slice() {
            [s] if s == "auth" => Some(
                "Choose an auth command: login, status, list, use, current, rename, or logout."
                    .into(),
            ),
            [s] if s == "input" => Some("Choose an input command: list, approve, abort".into()),
            _ => None,
        })
        .flatten();
    let msg = choose.or_else(|| match error.kind() {
        ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand | ErrorKind::TooManyValues => {
            unknown_message(&scan.unknown)
        }
        ErrorKind::InvalidValue | ErrorKind::NoEquals => {
            context_names(error, ContextKind::InvalidArg)
                .first()
                .map(|n| format!("Not enough arguments following: {n}"))
        }
        ErrorKind::MissingRequiredArgument => {
            let need = scan
                .leaf(root)
                .get_positionals()
                .filter(|a| a.is_required_set())
                .count();
            Some(format!(
                "Not enough non-option arguments: got {}, need at least {need}",
                scan.positionals.len()
            ))
        }
        ErrorKind::ArgumentConflict => conflict_message(error, scan.leaf(root)),
        _ => None,
    });
    CliError::usage(msg.unwrap_or_else(|| clap_message(error)), USAGE_HINT)
}

pub fn unknown_arguments_error(unknown: &[String]) -> Option<CliError> {
    unknown_message(unknown).map(|m| CliError::usage(m, USAGE_HINT))
}

fn unknown_message(unknown: &[String]) -> Option<String> {
    match unknown {
        [] => None,
        [one] => Some(format!("Unknown argument: {one}")),
        many => Some(format!("Unknown arguments: {}", many.join(", "))),
    }
}

fn conflict_message(error: &clap::Error, leaf: &clap::Command) -> Option<String> {
    let mut names = context_names(error, ContextKind::InvalidArg);
    names.extend(context_names(error, ContextKind::PriorArg));
    names.sort_by_key(|n| {
        leaf.get_arguments()
            .position(|a| a.get_long() == Some(n.as_str()))
    });
    match names.as_slice() {
        [first, second, ..] => Some(format!(
            "Arguments {first} and {second} are mutually exclusive"
        )),
        _ => None,
    }
}

fn context_names(error: &clap::Error, kind: ContextKind) -> Vec<String> {
    let raw = match error.get(kind) {
        Some(ContextValue::String(v)) => vec![v.clone()],
        Some(ContextValue::Strings(vs)) => vs.clone(),
        _ => Vec::new(),
    };
    raw.iter()
        .filter_map(|v| v.split_whitespace().next())
        .map(|n| n.trim_start_matches('-').to_string())
        .collect()
}

fn clap_message(error: &clap::Error) -> String {
    let rendered = error.render().to_string();
    let first = rendered.lines().next().unwrap_or_default();
    first.strip_prefix("error: ").unwrap_or(first).to_string()
}

pub struct ArgScan {
    pub path: Vec<String>,
    positionals: Vec<String>,
    unknown: Vec<String>,
    pub normalized: Vec<String>,
}

impl ArgScan {
    pub fn scan(root: &clap::Command, args: &[String]) -> ArgScan {
        let (mut path, mut positionals, mut unknown, mut normalized) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut current, mut i, mut failed_active) = (root, 0, false);
        while i < args.len() {
            let token = args[i].as_str();
            i += 1;
            let next = args.get(i).map(String::as_str);
            let next_val = next.filter(|n| !is_flag(n));
            if !is_flag(token) {
                match current.find_subcommand(token) {
                    Some(sub) if positionals.is_empty() => {
                        current = sub;
                        path.push(token.to_string());
                    }
                    _ => positionals.push(token.to_string()),
                }
                normalized.push(token.to_string());
                continue;
            }
            if token == "--" {
                break;
            }
            if let Some(long) = token.strip_prefix("--") {
                let (name, inline) = long
                    .split_once('=')
                    .map_or((long, None), |(n, v)| (n, Some(v)));
                if let Some(arg) = find_long(root, current, name) {
                    let canon = arg.get_long().unwrap_or(name);
                    if is_boolean(arg) {
                        match explicit_boolean(inline, next, &mut i) {
                            Some(on) => push_bool(&mut normalized, canon, on, &mut failed_active),
                            None if inline.is_some() => {
                                normalized.push(format!("--{canon}={}", inline.unwrap()))
                            }
                            None => push_bool(&mut normalized, canon, true, &mut failed_active),
                        }
                    } else if let Some(val) = inline {
                        normalized.push(format!("--{canon}={val}"));
                    } else if let Some(val) = next_val {
                        i += 1;
                        normalized.push(format!("--{canon}={val}"));
                    } else {
                        normalized.push(format!("--{canon}"));
                    }
                } else if let Some(base) = name.strip_prefix("no-")
                    && let Some(arg) = find_long(root, current, base)
                {
                    let canon = arg.get_long().unwrap_or(base);
                    if is_boolean(arg) && supports_negation(canon) {
                        match explicit_boolean(inline, next, &mut i) {
                            Some(true) => {
                                push_bool(&mut normalized, canon, false, &mut failed_active);
                            }
                            None if inline.is_none() => {
                                push_bool(&mut normalized, canon, false, &mut failed_active);
                            }
                            Some(false) => {
                                // Legacy `--no-x false` / `--no-x=false` was a no-op.
                            }
                            None => normalized.push(token.to_string()),
                        }
                    } else {
                        normalized.push(token.to_string());
                    }
                } else {
                    let key = name.strip_prefix("no-").unwrap_or(name);
                    push_unique(&mut unknown, key);
                    if key.contains('-') {
                        push_unique(&mut unknown, &camel_case(key));
                    }
                    normalized.push(token.to_string());
                    if let Some(val) = next_val.filter(|_| inline.is_none()) {
                        i += 1;
                        normalized.push(val.to_string());
                    }
                }
                continue;
            }
            let (letters, inline) = token[1..]
                .split_once('=')
                .map_or((&token[1..], None), |(l, v)| (l, Some(v)));
            let shorts: Vec<char> = letters.chars().collect();
            for &ch in &shorts {
                if find_short(root, current, ch).is_none() {
                    push_unique(&mut unknown, &ch.to_string());
                }
            }
            let leading: String = shorts.iter().take(shorts.len().saturating_sub(1)).collect();
            let last = shorts.last().and_then(|&ch| find_short(root, current, ch));
            match last {
                Some(arg) if is_boolean(arg) => {
                    if !leading.is_empty() {
                        normalized.push(format!("-{leading}"));
                    }
                    let canon = arg.get_long().unwrap_or_default();
                    match explicit_boolean(inline, next, &mut i) {
                        Some(on) => push_bool(&mut normalized, canon, on, &mut failed_active),
                        None if inline.is_some() => {
                            normalized.push(format!("--{canon}={}", inline.unwrap()))
                        }
                        None => push_bool(&mut normalized, canon, true, &mut failed_active),
                    }
                }
                known => match next_val {
                    Some(val) if inline.is_none() => {
                        i += 1;
                        if known.is_some() {
                            normalized.push(format!("{token}={val}"));
                        } else {
                            normalized.push(token.to_string());
                            normalized.push(val.to_string());
                        }
                    }
                    _ => normalized.push(token.to_string()),
                },
            }
        }
        let cap = if current
            .get_positionals()
            .any(|a| matches!(a.get_action(), clap::ArgAction::Append))
        {
            usize::MAX
        } else {
            current.get_positionals().count()
        };
        for surplus in positionals.iter().skip(cap) {
            push_unique(&mut unknown, surplus);
        }
        ArgScan {
            path,
            positionals,
            unknown,
            normalized,
        }
    }

    fn leaf<'a>(&self, root: &'a clap::Command) -> &'a clap::Command {
        self.path
            .iter()
            .try_fold(root, |cmd, name| cmd.find_subcommand(name))
            .unwrap_or(root)
    }
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    if !list.iter().any(|e| e == value) {
        list.push(value.to_string());
    }
}

fn camel_case(key: &str) -> String {
    let source = if key != key.to_lowercase() && key != key.to_uppercase() {
        key.to_string()
    } else {
        key.to_lowercase()
    };
    let start = source.len() - source.trim_start_matches('-').len();
    let (mut out, mut upper) = (String::new(), false);
    for (pos, ch) in source.char_indices().skip_while(|(i, _)| *i < start) {
        if ch == '-' || ch == '_' {
            upper |= pos != 0;
        } else if upper {
            out.extend(ch.to_uppercase());
            upper = false;
        } else {
            out.push(ch);
        }
    }
    out
}

fn supports_negation(canon: &str) -> bool {
    !matches!(canon, "version" | "help" | "default-branch")
}

fn push_bool(normalized: &mut Vec<String>, canon: &str, on: bool, failed_active: &mut bool) {
    if canon == "failed" {
        if on {
            *failed_active = true;
            normalized.push("--failed=true".to_string());
        } else if *failed_active {
            *failed_active = false;
            normalized.push("--failed=false".to_string());
        }
    } else {
        normalized.push(format!("--{canon}={on}"));
    }
}

pub(crate) fn is_boolean(arg: &clap::Arg) -> bool {
    arg.get_value_parser().type_id() == TypeId::of::<bool>()
        || matches!(
            arg.get_action(),
            clap::ArgAction::SetTrue | clap::ArgAction::SetFalse
        )
}

fn explicit_boolean(inline: Option<&str>, next: Option<&str>, i: &mut usize) -> Option<bool> {
    let val = match inline {
        Some(v) => v,
        None => {
            let v = next.filter(|&v| v == "true" || v == "false")?;
            *i += 1;
            v
        }
    };
    match val {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn known_args<'a>(
    root: &'a clap::Command,
    current: &'a clap::Command,
) -> impl Iterator<Item = &'a clap::Arg> {
    root.get_arguments()
        .filter(|a| a.is_global_set())
        .chain(current.get_arguments())
}

fn matches_long(candidate: &str, name: &str) -> bool {
    candidate == name || (candidate.contains('-') && camel_case(candidate) == name)
}

fn find_long<'a>(
    root: &'a clap::Command,
    current: &'a clap::Command,
    name: &str,
) -> Option<&'a clap::Arg> {
    known_args(root, current).find(|arg| {
        arg.get_long().is_some_and(|l| matches_long(l, name))
            || arg
                .get_all_aliases()
                .is_some_and(|aliases| aliases.into_iter().any(|a| matches_long(a, name)))
    })
}

fn find_short<'a>(
    root: &'a clap::Command,
    current: &'a clap::Command,
    short: char,
) -> Option<&'a clap::Arg> {
    known_args(root, current).find(|a| a.get_short() == Some(short))
}
