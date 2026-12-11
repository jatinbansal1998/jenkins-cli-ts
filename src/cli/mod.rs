//! Startup, parsing and error reporting.

pub mod args;
pub mod commands;
pub mod help;
pub mod layout;
pub mod startup;
pub mod usage;

use chrono::Utc;
use clap::{CommandFactory, FromArgMatches};

use crate::config::file::read_config;
use crate::config::resolve::debug_default;
use crate::context::Context;
use crate::error::CliError;
use crate::output::{self, JsonErrorBody, JsonLogEvent};
use crate::update::command::{UpdateOptions, run_update, run_update_check_json};
use crate::update::github::{GITHUB_API_BASE, GitHub};
use crate::update::state::read_update_state;
use crate::update::{auto, policy};
use commands::{Cli, Command, UpdateArgs};
use help::{HelpContext, command_path_supports_json, help_catalog, render_full_help, render_help};
use startup::StartupFlags;
use usage::ArgScan;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The release asset name for this build (`linux-x64-musl`, `darwin-arm64`),
/// so `--version` says which binary is installed.
pub fn build_target() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    let libc = if cfg!(target_env = "musl") {
        "-musl"
    } else {
        ""
    };
    format!("{os}-{arch}{libc}")
}

/// Runs one invocation and returns its exit code. `args` excludes the
/// program name.
pub async fn run(args: &[String], ctx: &Context) -> u8 {
    let startup = StartupFlags::scan(args);
    match execute(args, &startup, ctx).await {
        Ok(code) => code,
        Err(error) => {
            report_error(&error, &startup, ctx);
            error.exit_code()
        }
    }
}

/// `Ok` carries the exit code of a command that finished without an error,
/// such as `logs` stopped by Ctrl-C.
async fn execute(args: &[String], startup: &StartupFlags, ctx: &Context) -> Result<u8, CliError> {
    // The detached policy worker must bypass the startup gate below, or it
    // would spawn another worker and could be blocked by the very policy it
    // refreshes.
    if args.first().map(String::as_str) == Some(policy::REFRESH_COMMAND) {
        policy::refresh(ctx, VERSION).await;
        return Ok(0);
    }
    if startup.quiet && (startup.json || startup.jsonl) {
        return Err(CliError::usage(
            "--quiet cannot be combined with --json or --jsonl.",
            vec!["Drop --quiet; structured output already keeps stdout parseable.".to_string()],
        ));
    }
    let help_ctx = help_context(ctx);
    let is_help_command = startup
        .positionals
        .first()
        .is_some_and(|first| first == "help");
    if is_help_command && startup.jsonl {
        return Err(CliError::usage(
            "'help' does not support --jsonl output.",
            vec![],
        ));
    }
    if is_help_command && startup.json {
        output::write_stdout_always(&output::json_success_line("help", &help_catalog(&help_ctx)));
        return Ok(0);
    }
    if is_help_command && startup.full {
        output::write_stdout_always(&format!("{}\n", render_full_help(&help_ctx)));
        return Ok(0);
    }
    // Help was explicitly asked for, so --quiet only silences what follows.
    output::set_quiet(startup.quiet);
    output::set_color(ctx.env.color_enabled(startup.no_color, ctx.stdout_is_tty));

    let update_state = read_update_state(&ctx.paths.config_dir);
    policy::kick_off_refresh(args, startup, &update_state);
    policy::enforce(ctx, VERSION, args, startup, &update_state).await?;
    // The check runs beside the command, and the process waits for both, so a
    // fast command does not cut the check short.
    let auto_update = async {
        if !auto::should_skip(args, startup) {
            auto::run(ctx, VERSION, &update_state).await;
        }
    };
    let (result, ()) = tokio::join!(
        dispatch(args, startup, ctx, &help_ctx, is_help_command),
        auto_update
    );
    result
}

async fn dispatch(
    args: &[String],
    startup: &StartupFlags,
    ctx: &Context,
    help_ctx: &HelpContext,
    is_help_command: bool,
) -> Result<u8, CliError> {
    // The `help` command takes no positionals, so 1.x rejected `help status`
    // instead of showing that command's help.
    if is_help_command
        && !startup.help
        && let Some(error) = usage::unknown_arguments_error(&startup.positionals[1..])
    {
        return Err(error);
    }
    // 1.x answered --help and --version before it validated anything else,
    // and read a trailing `help` word as --help.
    if startup.help || startup.trailing_help || is_help_command {
        let path = help_path(&startup.positionals);
        output::write_stdout_always(&format!("{}\n", render_help(&path, help_ctx)));
        return Ok(0);
    }
    if startup.version {
        output::write_stdout_always(&format!("{VERSION} ({})\n", build_target()));
        return Ok(0);
    }

    let root = Cli::command();
    let scan = ArgScan::scan(&root, args);
    let argv = std::iter::once("jenkins-cli".to_string()).chain(scan.normalized.iter().cloned());
    let cli = root
        .clone()
        .try_get_matches_from(argv)
        .and_then(|matches| Cli::from_arg_matches(&matches))
        .map_err(|error| usage::usage_error(&error, &root, &scan))?;

    let debug = match cli.global.debug() {
        Some(debug) => debug,
        None => debug_default(&ctx.env, || read_config(&ctx.paths.config_file()))?,
    };
    ctx.logger.set_debug(debug);

    // No command runs `list`, as in 1.x.
    let path = cli
        .command
        .as_ref()
        .map(|command| command.path())
        .unwrap_or_else(|| vec!["list"]);
    let command_name = path.join(" ");
    if cli.global.json && !command_path_supports_json(&path) {
        return Err(CliError::usage(
            format!("'{command_name}' does not support --json output."),
            vec![],
        ));
    }
    run_command(&cli, args, ctx).await
}

/// Runs the parsed command.
async fn run_command(cli: &Cli, args: &[String], ctx: &Context) -> Result<u8, CliError> {
    let result = match &cli.command {
        Some(Command::Auth { command }) => {
            crate::commands::auth::run(ctx, &cli.global, command).await
        }
        None => return crate::commands::list::run(ctx, &cli.global, &cli.list).await,
        Some(Command::List(list)) => {
            return crate::commands::list::run(ctx, &cli.global, &list.options).await;
        }
        Some(Command::Status(status)) => {
            return crate::commands::status::run(ctx, &cli.global, status).await;
        }
        Some(Command::Wait(wait)) => {
            return crate::commands::wait::run(ctx, &cli.global, wait).await;
        }
        Some(Command::Changes(changes)) => {
            crate::commands::changes::run(ctx, &cli.global, changes).await
        }
        Some(Command::Artifacts(artifacts)) => {
            crate::commands::artifacts::run(ctx, &cli.global, artifacts).await
        }
        Some(Command::Tests(tests)) => crate::commands::tests::run(ctx, &cli.global, tests).await,
        Some(Command::History(history)) => {
            crate::commands::history::run(ctx, &cli.global, history).await
        }
        Some(Command::Params(params)) => {
            crate::commands::params::run(ctx, &cli.global, params).await
        }
        Some(Command::Config(config)) => {
            let apply_count = args
                .iter()
                .filter(|arg| *arg == "--apply" || arg.starts_with("--apply="))
                .count();
            crate::commands::config::run(ctx, &cli.global, config, apply_count).await
        }
        Some(Command::Queue(queue)) => crate::commands::queue::run(ctx, &cli.global, queue).await,
        Some(Command::Nodes(nodes)) => crate::commands::nodes::run(ctx, &cli.global, nodes).await,
        Some(Command::RefreshJobCache) => crate::commands::refresh_job_cache::run(ctx).await,
        Some(Command::Update(update_args)) => {
            run_update_command(ctx, update_args, cli.global.json).await
        }
        Some(Command::Logs(logs)) => {
            return crate::commands::logs::run(ctx, &cli.global, logs).await;
        }
        Some(Command::Build(build)) => {
            let branch_param_passed = args.iter().any(|arg| {
                ["--branch-param", "--branchParam"].iter().any(|name| {
                    arg == name
                        || arg
                            .strip_prefix(name)
                            .is_some_and(|rest| rest.starts_with('='))
                })
            });
            return crate::commands::build::run(ctx, &cli.global, build, branch_param_passed).await;
        }
        Some(Command::Run(run)) => crate::commands::run::run(ctx, &cli.global, run).await,
        Some(Command::Cancel(cancel)) => {
            crate::commands::cancel::run(ctx, &cli.global, cancel).await
        }
        Some(Command::Rerun(rerun)) => crate::commands::rerun::run(ctx, &cli.global, rerun).await,
        Some(Command::Replay(replay)) => {
            return crate::commands::replay::run(ctx, &cli.global, replay).await;
        }
        Some(Command::Lint(lint)) => {
            return crate::commands::lint::run(ctx, &cli.global, lint).await;
        }
        Some(Command::Create(create)) => {
            crate::commands::create::run(ctx, &cli.global, create).await
        }
        Some(Command::Input { command }) => {
            crate::commands::input::run(ctx, &cli.global, command).await
        }
        // Only a flag ahead of the command word reaches here; the bare
        // command is answered before parsing.
        Some(Command::RefreshVersionPolicy) => {
            crate::update::policy::refresh(ctx, VERSION).await;
            Ok(())
        }
        Some(Command::Help(_)) => unreachable!("`help` is answered before parsing"),
    };
    result.map(|()| 0)
}

async fn run_update_command(ctx: &Context, args: &UpdateArgs, json: bool) -> Result<(), CliError> {
    let github = GitHub::new(GITHUB_API_BASE, VERSION, None, &ctx.logger)?;
    let options = UpdateOptions {
        tag: args.tag.clone(),
        check: args.check,
        channel: args.channel.clone(),
    };
    let config_dir = &ctx.paths.config_dir;
    if json {
        let data = run_update_check_json(&github, config_dir, VERSION, &options).await?;
        output::emit_json_success("update", &data);
        return Ok(());
    }
    run_update(&github, config_dir, VERSION, &options).await
}

/// The command whose help to show: the leading positionals that name a
/// command, as 1.x resolved them; an unknown word falls back to the root.
fn help_path(positionals: &[String]) -> Vec<&str> {
    let root = Cli::command();
    let mut current = &root;
    let mut path = Vec::new();
    for word in positionals {
        match current.find_subcommand(word) {
            Some(sub) => {
                current = sub;
                path.push(word.as_str());
            }
            None => break,
        }
    }
    path
}

fn help_context(ctx: &Context) -> HelpContext {
    HelpContext {
        script_name: "jenkins-cli".to_string(),
        version: VERSION.to_string(),
        config_dir: ctx.paths.config_dir.display().to_string(),
        cache_dir: ctx.paths.cache_dir.display().to_string(),
        // Help wraps at the terminal width, at most 80, and at 80 off a
        // terminal, as 1.x printed it (pinned by the goldens).
        width: ctx.terminal_columns.map_or(80, |columns| columns.min(80)) as i64,
    }
}

/// The error format follows the raw `--json`/`--jsonl` flags, so even an
/// argument the parser rejected is reported in the format the caller reads.
fn report_error(error: &CliError, startup: &StartupFlags, ctx: &Context) {
    ctx.logger.log_cli_error(error, Utc::now());
    if startup.json {
        output::emit_json_error(error);
    } else if startup.jsonl {
        output::emit_json_log_event(&JsonLogEvent::Error {
            error: JsonErrorBody::from_error(error),
        });
    } else {
        output::print_cli_error(error);
    }
}
