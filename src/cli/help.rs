//! `--help`, `help --full` and `help --json` layout matching 1.x goldens.

use std::any::TypeId;

use clap::{Arg, ArgAction, CommandFactory};
use serde::Serialize;

use super::commands::Cli;
use super::layout::{Col, Ui};
use super::usage::is_boolean;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpContext {
    pub script_name: String,
    pub version: String,
    pub config_dir: String,
    pub cache_dir: String,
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

const DEFAULT_DESCRIPTIONS: &[(&str, &str, &str)] = &[
    ("build", "watch", "false"),
    ("logs", "follow", "stdout is a TTY"),
];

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

const ROOT_EPILOG_TEMPLATE: &str = include_str!("root-epilog.txt");

struct HelpEntry {
    switches: String,
    indent: i64,
    describe: String,
    extra: Option<String>,
}

fn value_type(arg: &Arg) -> &'static str {
    if is_boolean(arg) {
        "boolean"
    } else if matches!(arg.get_action(), ArgAction::Append) {
        "array"
    } else if arg.get_value_parser().type_id() == TypeId::of::<f64>() {
        "number"
    } else {
        "string"
    }
}

fn default_text(cmd: &str, arg: &Arg) -> Option<String> {
    if let Some((_, _, label)) = DEFAULT_DESCRIPTIONS
        .iter()
        .find(|(c, id, _)| *c == cmd && *id == arg.get_id().as_str())
    {
        return Some((*label).to_string());
    }
    let val = arg.get_default_values().first()?.to_string_lossy();
    Some(if value_type(arg) == "string" {
        format!("\"{val}\"")
    } else {
        val.into_owned()
    })
}

fn option_entry(cmd: &str, arg: &Arg, ctx: &HelpContext) -> HelpEntry {
    let mut parts = Vec::new();
    if let Some(s) = arg.get_short() {
        parts.push(format!("-{s}"));
    }
    if let Some(l) = arg.get_long() {
        parts.push(format!("--{l}"));
    }
    for alias in arg.get_visible_aliases().unwrap_or_default() {
        parts.push(format!("--{alias}"));
    }
    let switches = parts.join(", ");
    let mut extra = format!("[{}]", value_type(arg));
    if let Some(d) = default_text(cmd, arg) {
        extra.push_str(&format!(" [default: {d}]"));
    }
    let describe = if arg.get_id() == "version" {
        format!("Show version ({})", ctx.version)
    } else {
        arg.get_help().map(ToString::to_string).unwrap_or_default()
    };
    HelpEntry {
        indent: if switches.starts_with("--") { 4 } else { 0 },
        switches,
        describe,
        extra: Some(extra),
    }
}

fn positional_name(arg: &Arg) -> String {
    arg.get_value_names()
        .and_then(|n| n.first().map(ToString::to_string))
        .unwrap_or_else(|| arg.get_id().to_string())
}

fn command_signature(cmd: &clap::Command) -> String {
    let mut parts = vec![cmd.get_name().to_string()];
    parts.extend(cmd.get_positionals().map(|a| {
        let name = positional_name(a);
        if a.is_required_set() {
            format!("<{name}>")
        } else {
            format!("[{name}]")
        }
    }));
    parts.join(" ")
}

fn find_command<'a>(root: &'a clap::Command, path: &[&str]) -> Option<&'a clap::Command> {
    path.iter()
        .try_fold(root, |cmd, name| cmd.find_subcommand(name))
}

pub fn render_help(path: &[&str], ctx: &HelpContext) -> String {
    render_help_with(&Cli::command(), path, ctx)
}

fn render_help_with(root: &clap::Command, path: &[&str], ctx: &HelpContext) -> String {
    let path: &[&str] = if path == ["help"] { &[] } else { path };
    let cmd = find_command(root, path).unwrap_or(root);
    let is_root = path.is_empty();
    let leaf = path.join(" ");
    let mut ui = Ui::new(ctx.width);

    if is_root {
        ui.div(vec![Col::new(&format!(
            "Usage: {} [command] [options]",
            ctx.script_name
        ))]);
    } else {
        let parents = path[..path.len() - 1].join(" ");
        let sig = command_signature(cmd);
        let usage = [ctx.script_name.as_str(), parents.as_str(), sig.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        ui.div(vec![Col::new(&usage)]);
        let about = cmd.get_about().map(ToString::to_string).unwrap_or_default();
        ui.div(vec![Col::new(&about).padding([1, 0, 0, 0])]);
    }
    ui.blank();

    render_commands(&mut ui, cmd, path, ctx);

    let positionals: Vec<HelpEntry> = cmd
        .get_positionals()
        .filter(|a| !a.is_hide_set())
        .map(|a| HelpEntry {
            switches: positional_name(a),
            indent: 0,
            describe: a.get_help().map(ToString::to_string).unwrap_or_default(),
            extra: Some(
                if a.is_required_set() {
                    "[string] [required]"
                } else {
                    "[string]"
                }
                .into(),
            ),
        })
        .collect();
    if !positionals.is_empty() {
        render_group(&mut ui, "Positionals:", &positionals, ctx.width, None);
    }
    render_group(
        &mut ui,
        "Options:",
        &option_entries(root, cmd, is_root, &leaf, ctx),
        ctx.width,
        None,
    );

    let epilog = if is_root {
        Some(
            ROOT_EPILOG_TEMPLATE
                .trim_end()
                .replace("{build_metadata}", BUILD_METADATA_HELP)
                .replace("{watch_interval}", "1s rising to 5s")
                .replace("{log_poll}", "1s")
                .replace("{config_dir}", &ctx.config_dir)
                .replace("{cache_dir}", &ctx.cache_dir),
        )
    } else {
        cmd.get_after_help().map(ToString::to_string)
    };
    if let Some(epilog) = epilog {
        ui.div_text(&format!("{}\n", epilog.replace("$0", &ctx.script_name)));
    }
    ui.render().trim_end().to_string()
}

fn option_entries(
    root: &clap::Command,
    cmd: &clap::Command,
    is_root: bool,
    leaf: &str,
    ctx: &HelpContext,
) -> Vec<HelpEntry> {
    let visible = |a: &&Arg| !a.is_hide_set() && !a.is_positional();
    let redefining = if is_root {
        root.find_subcommand("list").unwrap_or(root)
    } else {
        cmd
    };
    let globals: Vec<&Arg> = root.get_arguments().filter(|a| a.is_global_set()).collect();
    let mut entries: Vec<HelpEntry> = globals
        .iter()
        .filter(|a| visible(a))
        .map(|g| {
            let local = redefining
                .get_arguments()
                .find(|a| a.get_id() == g.get_id() && !a.is_global_set());
            option_entry(leaf, local.unwrap_or(g), ctx)
        })
        .collect();
    let own = if is_root { root } else { cmd };
    entries.extend(
        own.get_arguments()
            .filter(|a| visible(a) && !a.is_global_set())
            .filter(|a| !globals.iter().any(|g| g.get_id() == a.get_id()))
            .map(|a| option_entry(leaf, a, ctx)),
    );
    entries
}

fn render_commands(ui: &mut Ui, cmd: &clap::Command, path: &[&str], ctx: &HelpContext) {
    let mut rows = Vec::new();
    for sub in cmd.get_subcommands().filter(|s| !s.is_hide_set()) {
        rows.push((
            command_signature(sub),
            sub.get_about().map(ToString::to_string).unwrap_or_default(),
            false,
        ));
        if path.is_empty() && sub.get_name() == "list" {
            rows.push(("$0".into(), "List Jenkins jobs (default)".into(), true));
        }
    }
    if rows.is_empty() {
        return;
    }
    let parents = if path.is_empty() {
        String::new()
    } else {
        format!("{} ", path.join(" "))
    };
    let modifier = format!("{}{parents}", ctx.script_name);
    let max_w = rows
        .iter()
        .map(|(sig, _, _)| console::measure_text_width(&format!("{modifier} {sig}")) as i64)
        .max()
        .unwrap_or(0)
        .min(ctx.width / 2);
    let entries: Vec<HelpEntry> = rows
        .into_iter()
        .map(|(sig, describe, is_default)| {
            let shown = sig.strip_prefix("$0").unwrap_or(&sig).trim_start();
            HelpEntry {
                switches: format!("{} {parents}{shown}", ctx.script_name),
                indent: 0,
                describe,
                extra: is_default.then(|| "[default]".to_string()),
            }
        })
        .collect();
    render_group(ui, "Commands:", &entries, ctx.width, Some(max_w));
}

fn render_group(ui: &mut Ui, title: &str, entries: &[HelpEntry], width: i64, max_w: Option<i64>) {
    let max_w = max_w.unwrap_or_else(|| {
        entries
            .iter()
            .map(|e| console::measure_text_width(&e.switches) as i64 + e.indent)
            .max()
            .unwrap_or(0)
            .min(width / 2)
    });
    ui.div_text(title);
    for e in entries {
        ui.span(vec![
            Col::new(&e.switches)
                .padding([0, 2, 0, 2 + e.indent])
                .width(max_w + 4),
            Col::new(&e.describe),
        ]);
        match &e.extra {
            Some(extra) => ui.div(vec![Col::new(extra).padding([0, 0, 0, 2]).align_right()]),
            None => ui.blank(),
        }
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HelpCatalog {
    pub version: String,
    pub commands: Vec<HelpCatalogCommand>,
}

fn invocation(path: &[&str], ctx: &HelpContext) -> String {
    let mut parts = vec![ctx.script_name.as_str()];
    parts.extend_from_slice(path);
    parts.push("--help");
    parts.join(" ")
}

pub fn help_catalog(ctx: &HelpContext) -> HelpCatalog {
    let root = Cli::command();
    HelpCatalog {
        version: ctx.version.clone(),
        commands: FULL_HELP_COMMANDS
            .iter()
            .map(|path| HelpCatalogCommand {
                path: path.iter().map(|s| (*s).to_string()).collect(),
                invocation: invocation(path, ctx),
                json: supports_json(&root, path),
                jsonl: *path == ["logs"],
                help: render_help_with(&root, path, ctx),
            })
            .collect(),
    }
}

pub fn render_full_help(ctx: &HelpContext) -> String {
    let root = Cli::command();
    let rule = "=".repeat(72);
    FULL_HELP_COMMANDS
        .iter()
        .map(|path| {
            format!(
                "{rule}\n{}\n{rule}\n{}",
                invocation(path, ctx),
                render_help_with(&root, path, ctx)
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(crate) fn supports_json(root: &clap::Command, path: &[&str]) -> bool {
    path.is_empty()
        || matches!(path, ["update"] | ["help"])
        || find_command(root, path).is_some_and(|cmd| {
            cmd.get_arguments()
                .any(|a| !a.is_global_set() && a.get_id() == "json")
        })
}
