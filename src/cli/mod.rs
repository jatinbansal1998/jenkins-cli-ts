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
use commands::{Cli, Command};
use help::{HelpContext, help_catalog, render_full_help, render_help, supports_json};
use startup::StartupFlags;
use usage::ArgScan;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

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

pub async fn run(args: &[String], ctx: &Context) -> u8 {
    let startup = StartupFlags::scan(args);
    match execute(args, &startup, ctx).await {
        Ok(code) => code,
        Err(error) => {
            ctx.logger.log_cli_error(&error, Utc::now());
            if startup.json {
                output::emit_json_error(&error);
            } else if startup.jsonl {
                output::emit_json_log_event(&JsonLogEvent::Error {
                    error: JsonErrorBody::from_error(&error),
                });
            } else {
                output::print_cli_error(&error);
            }
            error.exit_code()
        }
    }
}

async fn execute(args: &[String], startup: &StartupFlags, ctx: &Context) -> Result<u8, CliError> {
    if args.first().map(String::as_str) == Some(policy::REFRESH_COMMAND) {
        policy::refresh(ctx, VERSION).await;
        return Ok(0);
    }
    if startup.quiet && (startup.json || startup.jsonl) {
        return Err(CliError::usage(
            "--quiet cannot be combined with --json or --jsonl.",
            "Drop --quiet; structured output already keeps stdout parseable.",
        ));
    }
    let help_ctx = HelpContext {
        script_name: "jenkins-cli".to_string(),
        version: VERSION.to_string(),
        config_dir: ctx.paths.config_dir.display().to_string(),
        cache_dir: ctx.paths.cache_dir.display().to_string(),
        width: ctx.terminal_columns.map_or(80, |c| c.min(80)) as i64,
    };
    let is_help = startup.positionals.first().is_some_and(|p| p == "help");
    if is_help && startup.jsonl {
        return Err(CliError::usage(
            "'help' does not support --jsonl output.",
            (),
        ));
    }
    if is_help && startup.json {
        output::write_stdout_always(&output::json_success_line("help", &help_catalog(&help_ctx)));
        return Ok(0);
    }
    if is_help && startup.full {
        output::write_stdout_always(&format!("{}\n", render_full_help(&help_ctx)));
        return Ok(0);
    }
    output::set_quiet(startup.quiet);
    output::set_color(ctx.env.color_enabled(startup.no_color, ctx.stdout_is_tty));

    let update_state = read_update_state(&ctx.paths.config_dir);
    policy::kick_off_refresh(args, startup, &update_state);
    policy::enforce(ctx, VERSION, args, startup, &update_state).await?;
    let auto_update = async {
        if !auto::should_skip(args, startup) {
            auto::run(ctx, VERSION, &update_state).await;
        }
    };
    let (result, ()) = tokio::join!(
        dispatch(args, startup, ctx, &help_ctx, is_help),
        auto_update
    );
    result
}

async fn dispatch(
    args: &[String],
    startup: &StartupFlags,
    ctx: &Context,
    help_ctx: &HelpContext,
    is_help: bool,
) -> Result<u8, CliError> {
    if is_help
        && !startup.help
        && let Some(err) = usage::unknown_arguments_error(&startup.positionals[1..])
    {
        return Err(err);
    }
    let root = Cli::command();
    if startup.help || startup.trailing_help || is_help {
        let mut cur = &root;
        let mut path = Vec::new();
        for w in &startup.positionals {
            let Some(sub) = cur.find_subcommand(w) else {
                break;
            };
            cur = sub;
            path.push(w.as_str());
        }
        output::write_stdout_always(&format!("{}\n", render_help(&path, help_ctx)));
        return Ok(0);
    }
    if startup.version {
        output::write_stdout_always(&format!("{VERSION} ({})\n", build_target()));
        return Ok(0);
    }
    let scan = ArgScan::scan(&root, args);
    let argv = std::iter::once("jenkins-cli".to_string()).chain(scan.normalized.iter().cloned());
    let cli = root
        .clone()
        .try_get_matches_from(argv)
        .and_then(|m| Cli::from_arg_matches(&m))
        .map_err(|e| usage::usage_error(&e, &root, &scan))?;

    let debug = match cli.global.debug() {
        Some(d) => d,
        None => debug_default(&ctx.env, || read_config(&ctx.paths.config_file()))?,
    };
    ctx.logger.set_debug(debug);

    let path: Vec<&str> = if scan.path.is_empty() {
        vec!["list"]
    } else {
        scan.path.iter().map(String::as_str).collect()
    };
    if cli.global.json && !supports_json(&root, &path) {
        return Err(CliError::usage(
            format!("'{}' does not support --json output.", path.join(" ")),
            (),
        ));
    }
    run_command(&cli, &scan.normalized, ctx).await
}

async fn run_command(cli: &Cli, norm: &[String], ctx: &Context) -> Result<u8, CliError> {
    use crate::commands as cmd;
    let res = match &cli.command {
        None => return cmd::list::run(ctx, &cli.global, &cli.list).await,
        Some(Command::List(a)) => return cmd::list::run(ctx, &cli.global, &a.options).await,
        Some(Command::Status(a)) => return cmd::status::run(ctx, &cli.global, a).await,
        Some(Command::Wait(a)) => return cmd::wait::run(ctx, &cli.global, a).await,
        Some(Command::Logs(a)) => return cmd::logs::run(ctx, &cli.global, a).await,
        Some(Command::Replay(a)) => return cmd::replay::run(ctx, &cli.global, a).await,
        Some(Command::Lint(a)) => return cmd::lint::run(ctx, &cli.global, a).await,
        Some(Command::Build(a)) => {
            let bp = norm
                .iter()
                .any(|t| t == "--branch-param" || t.starts_with("--branch-param="));
            return cmd::build::run(ctx, &cli.global, a, bp).await;
        }
        Some(Command::Auth { command }) => cmd::auth::run(ctx, &cli.global, command).await,
        Some(Command::Changes(a)) => cmd::changes::run(ctx, &cli.global, a).await,
        Some(Command::Artifacts(a)) => cmd::artifacts::run(ctx, &cli.global, a).await,
        Some(Command::Tests(a)) => cmd::tests::run(ctx, &cli.global, a).await,
        Some(Command::History(a)) => cmd::history::run(ctx, &cli.global, a).await,
        Some(Command::Params(a)) => cmd::params::run(ctx, &cli.global, a).await,
        Some(Command::Config(a)) => {
            let n = norm
                .iter()
                .filter(|t| *t == "--apply" || t.starts_with("--apply="))
                .count();
            cmd::config::run(ctx, &cli.global, a, n).await
        }
        Some(Command::Queue(a)) => cmd::queue::run(ctx, &cli.global, a).await,
        Some(Command::Nodes(a)) => cmd::nodes::run(ctx, &cli.global, a).await,
        Some(Command::Run(a)) => cmd::run::run(ctx, &cli.global, a).await,
        Some(Command::Cancel(a)) => cmd::cancel::run(ctx, &cli.global, a).await,
        Some(Command::Rerun(a)) => cmd::rerun::run(ctx, &cli.global, a).await,
        Some(Command::Create(a)) => cmd::create::run(ctx, &cli.global, a).await,
        Some(Command::Input { command }) => cmd::input::run(ctx, &cli.global, command).await,
        Some(Command::RefreshJobCache) => cmd::refresh_job_cache::run(ctx).await,
        Some(Command::RefreshVersionPolicy) => {
            policy::refresh(ctx, VERSION).await;
            Ok(())
        }
        Some(Command::Update(a)) => {
            let gh = GitHub::new(GITHUB_API_BASE, VERSION, None, &ctx.logger)?;
            let opts = UpdateOptions {
                tag: a.tag.clone(),
                check: a.check,
                channel: a.channel.clone(),
            };
            if cli.global.json {
                let data =
                    run_update_check_json(&gh, &ctx.paths.config_dir, VERSION, &opts).await?;
                output::emit_json_success("update", &data);
                Ok(())
            } else {
                run_update(&gh, &ctx.paths.config_dir, VERSION, &opts).await
            }
        }
        Some(Command::Help(_)) => unreachable!("`help` is answered before parsing"),
    };
    res.map(|()| 0)
}
