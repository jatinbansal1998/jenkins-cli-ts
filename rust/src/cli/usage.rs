//! Turns a clap parse error into the yargs message the TS CLI printed, so
//! scripts matching on `Unknown argument: x` keep working.

use clap::error::{ContextKind, ContextValue, ErrorKind};

use super::startup::is_flag;
use crate::error::CliError;

const USAGE_HINT: &str = "Run with --help to see usage.";

pub fn usage_error(error: &clap::Error, root: &clap::Command, scan: &ArgScan) -> CliError {
    // yargs asks for the subcommand before it checks the flags.
    let choose = if scan.positionals.is_empty() {
        choose_subcommand_message(&scan.path)
    } else {
        None
    };
    let message = choose.or_else(|| match error.kind() {
        ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand | ErrorKind::TooManyValues => {
            unknown_message(&scan.unknown)
        }
        ErrorKind::InvalidValue | ErrorKind::NoEquals => {
            context_names(error, ContextKind::InvalidArg)
                .first()
                .map(|name| format!("Not enough arguments following: {name}"))
        }
        ErrorKind::MissingRequiredArgument => {
            let need = scan
                .leaf(root)
                .get_positionals()
                .filter(|arg| arg.is_required_set())
                .count();
            Some(format!(
                "Not enough non-option arguments: got {}, need at least {need}",
                scan.positionals.len()
            ))
        }
        ErrorKind::ArgumentConflict => conflict_message(error, scan.leaf(root)),
        _ => None,
    });
    CliError::usage(
        message.unwrap_or_else(|| clap_message(error)),
        vec![USAGE_HINT.to_string()],
    )
}

fn choose_subcommand_message(path: &[String]) -> Option<String> {
    match path {
        [auth] if auth == "auth" => Some(
            "Choose an auth command: login, status, list, use, current, rename, or logout."
                .to_string(),
        ),
        [input] if input == "input" => {
            Some("Choose an input command: list, approve, abort".to_string())
        }
        _ => None,
    }
}

/// yargs' strict-mode error for words no command or option accepts.
pub fn unknown_arguments_error(unknown: &[String]) -> Option<CliError> {
    unknown_message(unknown).map(|message| CliError::usage(message, vec![USAGE_HINT.to_string()]))
}

fn unknown_message(unknown: &[String]) -> Option<String> {
    match unknown {
        [] => None,
        [one] => Some(format!("Unknown argument: {one}")),
        many => Some(format!("Unknown arguments: {}", many.join(", "))),
    }
}

/// yargs names a pair in the order the command declared its options.
fn conflict_message(error: &clap::Error, leaf: &clap::Command) -> Option<String> {
    let mut names = context_names(error, ContextKind::InvalidArg);
    names.extend(context_names(error, ContextKind::PriorArg));
    let position = |name: &String| {
        leaf.get_arguments()
            .position(|arg| arg.get_long() == Some(name.as_str()))
    };
    names.sort_by_key(position);
    match names.as_slice() {
        [first, second, ..] => Some(format!(
            "Arguments {first} and {second} are mutually exclusive"
        )),
        _ => None,
    }
}

/// `--limit <LIMIT>` becomes `limit`.
fn context_names(error: &clap::Error, kind: ContextKind) -> Vec<String> {
    let raw = match error.get(kind) {
        Some(ContextValue::String(value)) => vec![value.clone()],
        Some(ContextValue::Strings(values)) => values.clone(),
        _ => Vec::new(),
    };
    raw.iter()
        .filter_map(|value| value.split_whitespace().next())
        .map(|name| name.trim_start_matches('-').to_string())
        .collect()
}

/// The first line of clap's own message, for the cases yargs has no wording for.
fn clap_message(error: &clap::Error) -> String {
    let rendered = error.render().to_string();
    let first = rendered.lines().next().unwrap_or_default();
    first.strip_prefix("error: ").unwrap_or(first).to_string()
}

/// How yargs read the arguments: the command path, the leaf's positionals
/// and the keys it did not know, flags first, then surplus positionals.
pub struct ArgScan {
    path: Vec<String>,
    positionals: Vec<String>,
    unknown: Vec<String>,
    /// The same arguments in spellings clap reads as yargs did: `--x=false`,
    /// `--x false` and `-x false` become `--no-x` (or nothing), a value that
    /// starts with `-` is attached with `=` (clap would take `-1` for a flag),
    /// and the words after `--` are dropped, as yargs gives them to no option
    /// or positional.
    pub normalized: Vec<String>,
}

impl ArgScan {
    pub fn scan(root: &clap::Command, args: &[String]) -> ArgScan {
        let mut path = Vec::new();
        let mut current = root;
        let mut positionals = Vec::new();
        let mut unknown = Vec::new();
        let mut normalized = Vec::new();
        let mut index = 0;
        while index < args.len() {
            let token = args[index].as_str();
            index += 1;
            let next = args.get(index).map(String::as_str);
            let next_value = next.filter(|next| !is_flag(next));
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
                let (name, inline) = match long.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (long, None),
                };
                let negated = name
                    .strip_prefix("no-")
                    .filter(|base| find_long(root, current, base).is_some());
                match (find_long(root, current, name), negated) {
                    (Some(arg), _) if is_boolean(arg) => {
                        match explicit_boolean(inline, next, &mut index) {
                            Some(on) => normalized.extend(boolean_spelling(root, current, arg, on)),
                            None => normalized.push(token.to_string()),
                        }
                    }
                    (Some(arg), _) => match next_value {
                        Some(value) if inline.is_none() && consumes_next(arg, value) => {
                            index += 1;
                            normalized.push(format!("{token}={value}"));
                        }
                        _ => normalized.push(token.to_string()),
                    },
                    (None, Some(_)) => normalized.push(token.to_string()),
                    (None, None) => {
                        // yargs-parser reads `--no-x` as `x: false` and reports `x`.
                        push_unknown_key(&mut unknown, name.strip_prefix("no-").unwrap_or(name));
                        normalized.push(token.to_string());
                        // yargs-parser gives an unknown flag the next word as its value.
                        if let Some(value) = next_value.filter(|_| inline.is_none()) {
                            index += 1;
                            normalized.push(value.to_string());
                        }
                    }
                }
                continue;
            }
            let (letters, inline) = match token[1..].split_once('=') {
                Some((letters, value)) => (letters, Some(value)),
                None => (&token[1..], None),
            };
            let shorts: Vec<char> = letters.chars().collect();
            for short in &shorts {
                if find_short(root, current, *short).is_none() {
                    push_unique(&mut unknown, &short.to_string());
                }
            }
            // Only the last letter of a group can take a value.
            let leading: String = shorts.iter().take(shorts.len().saturating_sub(1)).collect();
            let last = shorts
                .last()
                .and_then(|short| find_short(root, current, *short));
            match last {
                Some(arg) if is_boolean(arg) => match explicit_boolean(inline, next, &mut index) {
                    Some(on) => {
                        if !leading.is_empty() {
                            normalized.push(format!("-{leading}"));
                        }
                        normalized.extend(boolean_spelling(root, current, arg, on));
                    }
                    None => normalized.push(token.to_string()),
                },
                known => match next_value {
                    Some(value)
                        if inline.is_none()
                            && known.is_none_or(|arg| consumes_next(arg, value)) =>
                    {
                        index += 1;
                        if known.is_some() {
                            normalized.push(format!("{token}={value}"));
                        } else {
                            normalized.push(token.to_string());
                            normalized.push(value.to_string());
                        }
                    }
                    _ => normalized.push(token.to_string()),
                },
            }
        }
        let capacity = if current
            .get_positionals()
            .any(|arg| matches!(arg.get_action(), clap::ArgAction::Append))
        {
            usize::MAX
        } else {
            current.get_positionals().count()
        };
        for surplus in positionals.iter().skip(capacity) {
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
            .try_fold(root, |command, name| command.find_subcommand(name))
            .unwrap_or(root)
    }
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    if !list.iter().any(|existing| existing == value) {
        list.push(value.to_string());
    }
}

/// yargs-parser also sets the camelCase alias of a dashed key, and strict
/// mode reports both (`bo-gus, boGus`).
fn push_unknown_key(unknown: &mut Vec<String>, key: &str) {
    push_unique(unknown, key);
    if key.contains('-') {
        push_unique(unknown, &camel_case(key));
    }
}

/// yargs-parser's `camelCase`: an all-lower or all-upper key is lowercased
/// first; a mixed-case key keeps its case.
fn camel_case(key: &str) -> String {
    let mixed = key != key.to_lowercase() && key != key.to_uppercase();
    let source = if mixed {
        key.to_string()
    } else {
        key.to_lowercase()
    };
    let start = source.len() - source.trim_start_matches('-').len();
    let mut result = String::new();
    let mut upper_next = false;
    for (position, character) in source.char_indices().skip_while(|(i, _)| *i < start) {
        let separator = character == '-' || character == '_';
        if upper_next && !separator {
            result.extend(character.to_uppercase());
            upper_next = false;
        } else if position != 0 && separator {
            upper_next = true;
        } else if !separator {
            result.push(character);
        }
    }
    result
}

fn is_boolean(arg: &clap::Arg) -> bool {
    matches!(
        arg.get_action(),
        clap::ArgAction::SetTrue | clap::ArgAction::SetFalse
    )
}

/// yargs takes `true`/`false` after a boolean, or after its `=`, as its value.
/// `None` is a bare flag, or a value other than `true`/`false`, which is left
/// for clap to reject.
fn explicit_boolean(inline: Option<&str>, next: Option<&str>, index: &mut usize) -> Option<bool> {
    let value = match inline {
        Some(value) => value,
        None => {
            let value = next.filter(|next| *next == "true" || *next == "false")?;
            *index += 1;
            value
        }
    };
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// clap's flags take no value: true is the flag itself, false its hidden
/// `--no-` twin, or nothing when it has none (`--version=false`).
fn boolean_spelling(
    root: &clap::Command,
    current: &clap::Command,
    arg: &clap::Arg,
    on: bool,
) -> Option<String> {
    let long = arg.get_long()?;
    if on {
        return Some(format!("--{long}"));
    }
    let negation = format!("no-{long}");
    find_long(root, current, &negation).map(|_| format!("--{negation}"))
}

/// A value option takes the next word; a yargs boolean takes only `true`/`false`.
fn consumes_next(arg: &clap::Arg, next: &str) -> bool {
    match arg.get_action() {
        clap::ArgAction::Set | clap::ArgAction::Append => true,
        _ => next == "true" || next == "false",
    }
}
/// Globals live on the root; everything else is the current command's own.
fn known_args<'a>(
    root: &'a clap::Command,
    current: &'a clap::Command,
) -> impl Iterator<Item = &'a clap::Arg> {
    root.get_arguments()
        .filter(|arg| arg.is_global_set())
        .chain(current.get_arguments())
}

fn find_long<'a>(
    root: &'a clap::Command,
    current: &'a clap::Command,
    name: &str,
) -> Option<&'a clap::Arg> {
    known_args(root, current).find(|arg| {
        arg.get_long() == Some(name)
            || arg
                .get_all_aliases()
                .is_some_and(|aliases| aliases.contains(&name))
    })
}

fn find_short<'a>(
    root: &'a clap::Command,
    current: &'a clap::Command,
    short: char,
) -> Option<&'a clap::Arg> {
    known_args(root, current).find(|arg| arg.get_short() == Some(short))
}
