//! `--help`, `help --full` and `help --json`, laid out as 1.x laid them out
//! (pinned by the goldens). The text comes from the clap tree (names, help
//! strings, defaults, hidden flags); this module only arranges it, following
//! `usage.js` of 1.x's yargs.

use std::any::TypeId;

use clap::{Arg, ArgAction, CommandFactory};
use serde::Serialize;

use super::commands::Cli;
use super::layout::{Col, Ui};

/// What help text depends on besides the command tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpContext {
    pub script_name: String,
    pub version: String,
    pub config_dir: String,
    pub cache_dir: String,
    /// Help wraps at the terminal width, at most 80, as 1.x printed it.
    pub width: i64,
}

pub const BUILD_METADATA_HELP: &str = "JSON build metadata (status, history, wait):
  branch          Configured branch parameter value (an input, not
                  checkout evidence)
  resolvedBranch  {name, source}: branch (source \"parameter\"), else
                  the branch all checkouts agree on (\"revision\");
                  in history, --repo picks the checkout
  revisions[]     Git-plugin checkout evidence: repo, remote URL(s),
                  branch, SHA. Duplicate checkouts are merged; omitted
                  when the build's metadata could not be fetched.
                  History adds previousSha (the same repo in the next
                  older build) and changesSincePrevious: unchanged;
                  listed (Jenkins listed exactly the new commits;
                  filters and the cap can still trim changeSets); or
                  unlisted (Jenkins' list misses some, as after a
                  branch switch: compare previousSha..sha on the git
                  host)

History only:
  changeSets[]    Commits per checkout, oldest first, at most 20 per
                  build (changesTruncated: `changes --build N --limit`
                  shows more); --no-changes skips them
  failure         Worst stage and failed step; the reason is often
                  only in `logs --stage <name>`
  oldestRetainedBuild  Beside data: older builds were discarded";

pub const REPLAY_HELP: &str = "Replay is the Replay button on a Jenkins build page. Edit the script locally and run it without committing:
  $0 replay --job api --build 25 --print-script > Jenkinsfile
  $0 replay --job api --build 25 --script Jenkinsfile --follow

The new build reuses build 25's parameters; Jenkins cannot change them on a replay, so edit the script to try other values.
Only the main script and scripts loaded with `load` can be replaced, not shared library code (@Library).
Replay needs the Run/Replay permission (Job/Configure implies it); a Pipeline outside the Groovy sandbox also needs Overall/Administer.
Jenkins does not report which build a replay started. The CLI looks for a replay of the source build by you that is newer than the request; two such replays started at the same moment cannot be told apart.
The replay request is never resent. If its response is lost, the command fails with REPLAY_OUTCOME_UNKNOWN; check `history` before replaying again.";

const WATCH_INTERVAL_DEFAULT_LABEL: &str = "1s rising to 5s";
const DEFAULT_LOG_POLL_LABEL: &str = "1s";

/// Shown in place of a default that depends on the run, as 1.x's help showed it.
const DEFAULT_DESCRIPTIONS: &[(&str, &str, &str)] = &[("logs", "follow", "stdout is a TTY")];

/// Every command `help --full` and `help --json` cover, in display order.
pub const FULL_HELP_COMMANDS: &[&[&str]] = &[
    &[],
    &["auth"],
    &["auth", "login"],
    &["auth", "status"],
    &["auth", "list"],
    &["auth", "use"],
    &["auth", "current"],
    &["auth", "rename"],
    &["auth", "logout"],
    &["list"],
    &["params"],
    &["config"],
    &["create"],
    &["build"],
    &["status"],
    &["history"],
    &["wait"],
    &["logs"],
    &["tests"],
    &["changes"],
    &["artifacts"],
    &["run"],
    &["cancel"],
    &["queue"],
    &["nodes"],
    &["rerun"],
    &["replay"],
    &["lint"],
    &["input"],
    &["input", "list"],
    &["input", "approve"],
    &["input", "abort"],
    &["update"],
    &["help"],
];

/// 1.x's root help epilog verbatim, with its interpolations turned into
/// `{name}` placeholders.
const ROOT_EPILOG_TEMPLATE: &str = include_str!("root-epilog.txt");

fn root_epilog(ctx: &HelpContext) -> String {
    ROOT_EPILOG_TEMPLATE
        .trim_end()
        .replace("{build_metadata}", BUILD_METADATA_HELP)
        .replace("{watch_interval}", WATCH_INTERVAL_DEFAULT_LABEL)
        .replace("{log_poll}", DEFAULT_LOG_POLL_LABEL)
        .replace("{config_dir}", &ctx.config_dir)
        .replace("{cache_dir}", &ctx.cache_dir)
}

/// One option or positional as help lists it.
struct HelpEntry {
    switches: String,
    indent: i64,
    describe: String,
    extra: String,
}

fn is_visible_option(arg: &Arg) -> bool {
    !arg.is_hide_set() && !arg.is_positional()
}

fn value_type(arg: &Arg) -> &'static str {
    match arg.get_action() {
        ArgAction::SetTrue | ArgAction::SetFalse => "boolean",
        ArgAction::Append => "array",
        _ if arg.get_value_parser().type_id() == TypeId::of::<f64>() => "number",
        _ => "string",
    }
}

fn default_text(command: &str, arg: &Arg) -> Option<String> {
    let id = arg.get_id().as_str();
    if let Some((_, _, label)) = DEFAULT_DESCRIPTIONS
        .iter()
        .find(|(cmd, arg_id, _)| *cmd == command && *arg_id == id)
    {
        return Some((*label).to_string());
    }
    let value = arg
        .get_default_values()
        .first()?
        .to_string_lossy()
        .to_string();
    Some(if value_type(arg) == "string" {
        format!("\"{value}\"")
    } else {
        value
    })
}

fn describe(arg: &Arg, ctx: &HelpContext) -> String {
    if arg.get_id() == "version" {
        return format!("Show version ({})", ctx.version);
    }
    arg.get_help()
        .map(|help| help.to_string())
        .unwrap_or_default()
}

/// `-v, --version`, `--token, --api-token`: short switches first, then long.
fn switches(arg: &Arg) -> String {
    let mut parts = Vec::new();
    if let Some(short) = arg.get_short() {
        parts.push(format!("-{short}"));
    }
    if let Some(long) = arg.get_long() {
        parts.push(format!("--{long}"));
    }
    for alias in arg.get_visible_aliases().unwrap_or_default() {
        parts.push(format!("--{alias}"));
    }
    parts.join(", ")
}

fn option_entry(command: &str, arg: &Arg, ctx: &HelpContext) -> HelpEntry {
    let mut extras = vec![format!("[{}]", value_type(arg))];
    if let Some(default) = default_text(command, arg) {
        extras.push(format!("[default: {default}]"));
    }
    let switches = switches(arg);
    HelpEntry {
        // Long-only switches line up after `-v, `, as in 1.x's help.
        indent: if switches.starts_with("--") { 4 } else { 0 },
        switches,
        describe: describe(arg, ctx),
        extra: extras.join(" "),
    }
}

fn positional_name(arg: &Arg) -> String {
    arg.get_value_names()
        .and_then(|names| names.first().map(|name| name.to_string()))
        .unwrap_or_else(|| arg.get_id().to_string())
}

fn positional_usage(arg: &Arg) -> String {
    if arg.is_required_set() {
        format!("<{}>", positional_name(arg))
    } else {
        format!("[{}]", positional_name(arg))
    }
}

fn positional_entry(arg: &Arg) -> HelpEntry {
    let mut extra = "[string]".to_string();
    if arg.is_required_set() {
        extra.push_str(" [required]");
    }
    HelpEntry {
        switches: positional_name(arg),
        indent: 0,
        describe: arg
            .get_help()
            .map(|help| help.to_string())
            .unwrap_or_default(),
        extra,
    }
}

/// `name [positional]...`, as a command is listed and as its usage line reads.
fn command_signature(command: &clap::Command) -> String {
    let mut parts = vec![command.get_name().to_string()];
    parts.extend(command.get_positionals().map(positional_usage));
    parts.join(" ")
}

/// Finds the subcommand at `path`, or `None` when a segment is unknown.
fn find_command<'a>(root: &'a clap::Command, path: &[&str]) -> Option<&'a clap::Command> {
    let mut current = root;
    for name in path {
        current = current.find_subcommand(name)?;
    }
    Some(current)
}

/// The help text for `jenkins-cli <path> --help`. `help --help` and an empty
/// path print the root help, as in 1.x.
pub fn render_help(path: &[&str], ctx: &HelpContext) -> String {
    let root = Cli::command();
    let path: &[&str] = if path == ["help"] { &[] } else { path };
    let command = find_command(&root, path).unwrap_or(&root);
    let is_root = path.is_empty();
    let leaf_name = path.join(" ");
    let mut ui = Ui::new(ctx.width);

    if is_root {
        ui.div(vec![Col::new(&format!(
            "Usage: {} [command] [options]",
            ctx.script_name
        ))]);
    } else {
        let parents = path[..path.len() - 1].join(" ");
        let usage = [
            ctx.script_name.as_str(),
            parents.as_str(),
            &command_signature(command),
        ]
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
        ui.div(vec![Col::new(&usage)]);
        let about = command
            .get_about()
            .map(|about| about.to_string())
            .unwrap_or_default();
        ui.div(vec![Col::new(&about).padding([1, 0, 0, 0])]);
    }
    ui.blank();

    render_commands(&mut ui, command, path, ctx);

    let positionals: Vec<HelpEntry> = command
        .get_positionals()
        .filter(|arg| !arg.is_hide_set())
        .map(positional_entry)
        .collect();
    if !positionals.is_empty() {
        render_group(&mut ui, "Positionals:", &positionals, ctx.width);
    }
    render_group(
        &mut ui,
        "Options:",
        &option_entries(&root, command, is_root, &leaf_name, ctx),
        ctx.width,
    );

    let epilog = if is_root {
        Some(root_epilog(ctx))
    } else {
        command.get_after_help().map(|text| text.to_string())
    };
    if let Some(epilog) = epilog {
        ui.div_text(&format!("{}\n", epilog.replace("$0", &ctx.script_name)));
    }
    ui.render().trim_end().to_string()
}

/// Globals first (a command's own definition of a global replaces its text
/// in place), then `--version` and `--help`, then the command's own options.
fn option_entries(
    root: &clap::Command,
    command: &clap::Command,
    is_root: bool,
    leaf: &str,
    ctx: &HelpContext,
) -> Vec<HelpEntry> {
    // The root runs `list`, so its help shows `list`'s text for a redefined global.
    let redefining = if is_root {
        root.find_subcommand("list").unwrap_or(root)
    } else {
        command
    };
    let local = |id: &str| -> Option<&Arg> {
        redefining
            .get_arguments()
            .find(|arg| arg.get_id() == id && !arg.is_global_set())
    };
    let globals: Vec<&Arg> = root
        .get_arguments()
        .filter(|arg| arg.is_global_set())
        .collect();
    let mut entries: Vec<HelpEntry> = globals
        .iter()
        .filter(|arg| is_visible_option(arg))
        .map(|global| option_entry(leaf, local(global.get_id().as_str()).unwrap_or(global), ctx))
        .collect();
    let own = if is_root { root } else { command };
    entries.extend(
        own.get_arguments()
            .filter(|arg| is_visible_option(arg) && !arg.is_global_set())
            .filter(|arg| !globals.iter().any(|global| global.get_id() == arg.get_id()))
            .map(|arg| option_entry(leaf, arg, ctx)),
    );
    entries
}

fn render_commands(ui: &mut Ui, command: &clap::Command, path: &[&str], ctx: &HelpContext) {
    // (signature, description, is the default command)
    let mut rows: Vec<(String, String, bool)> = Vec::new();
    for sub in command.get_subcommands().filter(|sub| !sub.is_hide_set()) {
        let about = sub
            .get_about()
            .map(|about| about.to_string())
            .unwrap_or_default();
        rows.push((command_signature(sub), about, false));
        if path.is_empty() && sub.get_name() == "list" {
            // 1.x listed `$0` (no command means `list`) right after `list`.
            rows.push((
                "$0".to_string(),
                "List Jenkins jobs (default)".to_string(),
                true,
            ));
        }
    }
    if rows.is_empty() {
        return;
    }
    ui.div_text("Commands:");
    let parents = if path.is_empty() {
        String::new()
    } else {
        format!("{} ", path.join(" "))
    };
    // 1.x measured `${$0}${parents} ${command}`; the result equals the
    // displayed width because both forms have exactly one separator.
    let modifier = format!("{}{parents}", ctx.script_name);
    let max_width = rows
        .iter()
        .map(|(signature, _, _)| measure(&format!("{modifier} {signature}")))
        .max()
        .unwrap_or(0)
        .min(ctx.width / 2);
    for (signature, about, is_default) in rows {
        let shown = signature
            .strip_prefix("$0")
            .unwrap_or(&signature)
            .trim_start();
        let text = format!("{} {parents}{shown}", ctx.script_name);
        ui.span(vec![
            Col::new(&text).padding([0, 2, 0, 2]).width(max_width + 4),
            Col::new(&about),
        ]);
        if is_default {
            ui.div(vec![
                Col::new("[default]").padding([0, 0, 0, 2]).align_right(),
            ]);
        } else {
            ui.blank();
        }
    }
    ui.blank();
}

fn measure(text: &str) -> i64 {
    console::measure_text_width(text) as i64
}

fn render_group(ui: &mut Ui, title: &str, entries: &[HelpEntry], width: i64) {
    let max_width = entries
        .iter()
        .map(|entry| measure(&entry.switches) + entry.indent)
        .max()
        .unwrap_or(0)
        .min(width / 2);
    ui.div_text(title);
    for entry in entries {
        ui.span(vec![
            Col::new(&entry.switches)
                .padding([0, 2, 0, 2 + entry.indent])
                .width(max_width + 4),
            Col::new(&entry.describe),
        ]);
        ui.div(vec![
            Col::new(&entry.extra).padding([0, 0, 0, 2]).align_right(),
        ]);
    }
    ui.blank();
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HelpCatalogCommand {
    pub path: Vec<String>,
    pub invocation: String,
    pub json: bool,
    pub jsonl: bool,
    pub help: String,
}

/// The `data` of `help --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HelpCatalog {
    pub version: String,
    pub commands: Vec<HelpCatalogCommand>,
}

pub fn help_catalog(ctx: &HelpContext) -> HelpCatalog {
    HelpCatalog {
        version: ctx.version.clone(),
        commands: FULL_HELP_COMMANDS
            .iter()
            .map(|path| HelpCatalogCommand {
                path: path.iter().map(|segment| segment.to_string()).collect(),
                invocation: invocation(path, ctx),
                json: command_path_supports_json(path),
                jsonl: command_path_supports_jsonl(path),
                help: render_help(path, ctx),
            })
            .collect(),
    }
}

fn invocation(path: &[&str], ctx: &HelpContext) -> String {
    let mut parts = vec![ctx.script_name.as_str()];
    parts.extend_from_slice(path);
    parts.push("--help");
    parts.join(" ")
}

/// Every command's help in one document, for automation and AI agents.
pub fn render_full_help(ctx: &HelpContext) -> String {
    let rule = "=".repeat(72);
    FULL_HELP_COMMANDS
        .iter()
        .map(|path| {
            format!(
                "{rule}\n{}\n{rule}\n{}",
                invocation(path, ctx),
                render_help(path, ctx)
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Commands whose `--json` flag emits the structured envelope (`:` joins a
/// path).
const JSON_COMMANDS: &[&str] = &[
    "list",
    "params",
    "build",
    "status",
    "history",
    "wait",
    "tests",
    "changes",
    "artifacts",
    "run",
    "cancel",
    "config",
    "create",
    "queue",
    "nodes",
    "rerun",
    "replay",
    "lint",
    "input:list",
    "input:approve",
    "input:abort",
    "auth:status",
    "auth:list",
    "auth:current",
    "update",
    "help",
];

pub fn command_path_supports_json(path: &[&str]) -> bool {
    path.is_empty() || JSON_COMMANDS.contains(&path.join(":").as_str())
}

pub fn command_path_supports_jsonl(path: &[&str]) -> bool {
    path == ["logs"]
}
