//! Turns a clap parse error into the yargs message the TS CLI printed, so
//! scripts matching on `Unknown argument: x` keep working.

use clap::error::{ContextKind, ContextValue, ErrorKind};

use super::startup::is_flag;
use crate::error::CliError;

const USAGE_HINT: &str = "Run with --help to see usage.";

pub fn usage_error(error: &clap::Error, root: &clap::Command, args: &[String]) -> CliError {
    let scan = ArgScan::scan(root, args);
    let message = match error.kind() {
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
        ErrorKind::MissingSubcommand | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            match scan.path.as_slice() {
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
        ErrorKind::ArgumentConflict => conflict_message(error, scan.leaf(root)),
        _ => None,
    };
    CliError::usage(
        message.unwrap_or_else(|| clap_message(error)),
        vec![USAGE_HINT.to_string()],
    )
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
struct ArgScan {
    path: Vec<String>,
    positionals: Vec<String>,
    unknown: Vec<String>,
}

impl ArgScan {
    fn scan(root: &clap::Command, args: &[String]) -> ArgScan {
        let mut path = Vec::new();
        let mut current = root;
        let mut positionals = Vec::new();
        let mut unknown = Vec::new();
        let mut index = 0;
        let mut rest = false;
        while index < args.len() {
            let token = args[index].as_str();
            index += 1;
            let next_is_value = args.get(index).is_some_and(|next| !is_flag(next));
            if rest || !is_flag(token) {
                match current.find_subcommand(token) {
                    Some(sub) if positionals.is_empty() && !rest => {
                        current = sub;
                        path.push(token.to_string());
                    }
                    _ => positionals.push(token.to_string()),
                }
                continue;
            }
            if token == "--" {
                rest = true;
                continue;
            }
            if let Some(long) = token.strip_prefix("--") {
                let (name, inline_value) = match long.split_once('=') {
                    Some((name, _)) => (name, true),
                    None => (long, false),
                };
                let negated = name
                    .strip_prefix("no-")
                    .filter(|base| find_long(root, current, base).is_some());
                match (find_long(root, current, name), negated) {
                    (Some(arg), _) => {
                        if !inline_value && next_is_value && consumes_next(arg, &args[index]) {
                            index += 1;
                        }
                    }
                    (None, Some(_)) => {}
                    (None, None) => {
                        // yargs-parser reads `--no-x` as `x: false` and reports `x`.
                        push_unique(&mut unknown, name.strip_prefix("no-").unwrap_or(name));
                        // yargs-parser gives an unknown flag the next word as its value.
                        if !inline_value && next_is_value {
                            index += 1;
                        }
                    }
                }
                continue;
            }
            let shorts: Vec<char> = token[1..].chars().collect();
            for (position, short) in shorts.iter().enumerate() {
                let known = find_short(root, current, *short);
                if known.is_none() {
                    push_unique(&mut unknown, &short.to_string());
                }
                let last = position == shorts.len() - 1;
                if last && next_is_value && known.is_none_or(|arg| consumes_next(arg, &args[index]))
                {
                    index += 1;
                }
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
