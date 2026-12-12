//! What a Jenkins command gets before it runs: the resolved connection, a
//! client and its output mode.

use std::path::PathBuf;
use std::sync::OnceLock;

use crate::auth::keychain::Keychain;
use crate::auth::migration::maybe_migrate_token;
use crate::cli::VERSION;
use crate::cli::args::GlobalArgs;
use crate::config::env::EnvSnapshot;
use crate::config::file::read_config;
use crate::config::resolve::{EnvConfig, LoadEnvOptions, load_env, resolve_api_token};
use crate::context::Context;
use crate::error::CliError;
use crate::git::{self, GitContext};
use crate::jenkins::client::JenkinsClient;
use crate::jenkins::http::{Http, HttpOptions};
use crate::jobs::JobCacheEnv;
use crate::output;

pub struct Session {
    pub env: EnvConfig,
    pub client: JenkinsClient,
    pub cache_dir: PathBuf,
    pub mode: OutputMode,
    /// Detected lazily on commands that use repo-aware job inference.
    pub git: OnceLock<Option<GitContext>>,
}

/// How a run talks to its user, decided once from the flags and terminals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    /// Prompts, pickers and menus.
    Interactive,
    /// Text without prompts.
    Plain,
    /// `--json` or `--jsonl`: nothing but the document on stdout.
    Json,
}

/// The flags `OutputMode::decide` reads, from parsed arguments or, before
/// parsing, from the raw ones.
#[derive(Debug, Clone, Copy, Default)]
pub struct ModeFlags {
    pub non_interactive: bool,
    pub quiet: bool,
    pub json: bool,
    pub jsonl: bool,
}

impl OutputMode {
    /// Structured output never prompts. `--quiet` implies
    /// `--non-interactive`, and so does no terminal on stdin or stdout:
    /// piped stdio, as agents and scripts run commands, would fail the first
    /// prompt.
    pub fn decide(flags: ModeFlags, stdin_is_tty: bool, stdout_is_tty: bool) -> OutputMode {
        if flags.json || flags.jsonl {
            OutputMode::Json
        } else if flags.non_interactive || flags.quiet || !stdin_is_tty || !stdout_is_tty {
            OutputMode::Plain
        } else {
            OutputMode::Interactive
        }
    }
}

impl Session {
    /// `command` is the dispatch name (`wait`, `auth status`); `wait` keeps
    /// `--timeout` as its overall deadline rather than the request timeout.
    /// `jsonl` is `logs --jsonl`, the one command-level structured flag.
    pub fn open(
        ctx: &Context,
        global: &GlobalArgs,
        command: &str,
        jsonl: bool,
    ) -> Result<Session, CliError> {
        let mode = OutputMode::decide(
            ModeFlags {
                non_interactive: global.non_interactive,
                quiet: global.quiet,
                json: global.json,
                jsonl,
            },
            ctx.stdin_is_tty,
            ctx.stdout_is_tty,
        );
        let interactive = mode == OutputMode::Interactive;
        let loaded = read_config(&ctx.paths.config_file())?;
        let config = loaded.as_ref().map(|loaded| loaded.config.clone());
        let env = load_context_env(ctx, global, command, loaded)?;
        if interactive {
            print_intro(global.banner, Some(&prompt_target(&env)));
        }
        let keychain = Keychain::from_env(&ctx.env);
        maybe_migrate_token(&env, config.as_ref(), &keychain, &ctx.paths, interactive);
        Ok(Session {
            client: build_client(ctx, &env, keychain)?,
            env,
            cache_dir: ctx.paths.cache_dir.clone(),
            mode,
            git: OnceLock::new(),
        })
    }

    pub fn job_cache_env(&self) -> JobCacheEnv {
        JobCacheEnv::from_env(&self.env)
    }

    pub fn interactive(&self) -> bool {
        self.mode == OutputMode::Interactive
    }

    /// Local git facts, probed at most once per session.
    pub fn git_context(&self) -> Option<&GitContext> {
        self.git.get_or_init(git::detect).as_ref()
    }
}

pub fn load_context_env(
    ctx: &Context,
    global: &GlobalArgs,
    command: &str,
    loaded: Option<crate::config::file::LoadedConfig>,
) -> Result<EnvConfig, CliError> {
    let mut env = load_env(
        loaded,
        &LoadEnvOptions {
            profile: global.profile.clone(),
            url: global.url.clone(),
            user: global.user.clone(),
            api_token: global.token.clone(),
            confirm_protected: global.confirm_protected(),
            timeout: (command != "wait")
                .then(|| global.timeout.clone())
                .flatten(),
            retries: global.retries.clone(),
        },
        &ctx.env,
        &ctx.paths,
    )?;
    if let Some(depth) = global.folder_depth.filter(|d| d.is_finite()) {
        env.folder_depth = depth.floor().max(1.0) as u64;
    }
    Ok(env)
}

/// Keychain tokens are read on the first Jenkins request, so commands served
/// from the local cache never unlock the keychain.
pub fn build_client(
    ctx: &Context,
    env: &EnvConfig,
    keychain: Keychain,
) -> Result<JenkinsClient, CliError> {
    let token_env = env.clone();
    let http = Http::new(HttpOptions {
        base_url: env.jenkins_url.clone(),
        user: env.jenkins_user.clone(),
        token: Box::new(move || resolve_api_token(&token_env, &keychain)),
        timeout_ms: env.timeout_ms,
        transport_retries: env.transport_retries,
        use_crumb: env.use_crumb,
        extra_ca_files: extra_ca_files(&ctx.env),
        logger: ctx.logger.clone(),
    })?;
    Ok(JenkinsClient::new(
        http,
        &env.jenkins_user,
        Some(env.folder_depth),
    ))
}

/// PEM bundles trusted on top of the OS store, as 1.x honoured them.
pub fn extra_ca_files(env: &EnvSnapshot) -> Vec<PathBuf> {
    [&env.ssl_cert_file, &env.node_extra_ca_certs]
        .into_iter()
        .flatten()
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .collect()
}

const ASCII_BANNER: &str = "     ██╗███████╗███╗   ██╗██╗  ██╗██╗███╗   ██╗███████╗
     ██║██╔════╝████╗  ██║██║ ██╔╝██║████╗  ██║██╔════╝
     ██║█████╗  ██╔██╗ ██║█████╔╝ ██║██╔██╗ ██║███████╗
██   ██║██╔══╝  ██║╚██╗██║██╔═██╗ ██║██║╚██╗██║╚════██║
╚█████╔╝███████╗██║ ╚████║██║  ██╗██║██║ ╚████║███████║
 ╚════╝ ╚══════╝╚═╝  ╚═══╝╚═╝  ╚═╝╚═╝╚═╝  ╚═══╝╚══════╝";

/// The interactive intro on stderr.
pub fn print_intro(banner: bool, target: Option<&str>) {
    output::write_stderr(&format!("{}\n", format_intro(banner, target)));
}

fn format_intro(banner: bool, target: Option<&str>) -> String {
    let mut meta = Vec::with_capacity(3);
    if banner {
        meta.push("CLI".to_string());
    }
    meta.push(format!("v{VERSION}"));
    if let Some(target) = target {
        meta.push(target.to_string());
    }
    let meta = meta.join(" | ");
    if banner {
        format!("\n\n{ASCII_BANNER}\n\n\n{meta}")
    } else {
        format!("Jenkins CLI\n{meta}")
    }
}

/// `host: <host> | profile: <name>`.
pub fn prompt_target(env: &EnvConfig) -> String {
    let trimmed = env.jenkins_url.trim();
    let host = url::Url::parse(trimmed)
        .ok()
        .and_then(|u| {
            let h = u.host_str()?;
            Some(
                u.port()
                    .map_or_else(|| h.to_string(), |p| format!("{h}:{p}")),
            )
        })
        .unwrap_or_else(|| trimmed.to_string());
    let profile = env
        .profile_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("env/direct");
    format!("host: {host} | profile: {profile}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_mode_follows_flags_then_terminals() {
        use OutputMode::{Interactive, Json, Plain};
        let none = ModeFlags::default();
        let non_interactive = ModeFlags {
            non_interactive: true,
            ..none
        };
        let quiet = ModeFlags {
            quiet: true,
            ..none
        };
        let json = ModeFlags { json: true, ..none };
        let jsonl = ModeFlags {
            jsonl: true,
            ..none
        };
        // Columns: both terminals, no stdin terminal, no stdout terminal.
        let cases = [
            ("no flags", none, [Interactive, Plain, Plain]),
            ("--non-interactive", non_interactive, [Plain, Plain, Plain]),
            ("--quiet", quiet, [Plain, Plain, Plain]),
            ("--json", json, [Json, Json, Json]),
            ("--jsonl", jsonl, [Json, Json, Json]),
            (
                "--json --non-interactive",
                ModeFlags {
                    json: true,
                    non_interactive: true,
                    ..none
                },
                [Json, Json, Json],
            ),
        ];
        for (name, flags, expected) in cases {
            let actual = [
                OutputMode::decide(flags, true, true),
                OutputMode::decide(flags, false, true),
                OutputMode::decide(flags, true, false),
            ];
            assert_eq!(actual, expected, "{name}");
        }
    }

    #[test]
    fn intro_names_the_version_and_target() {
        assert_eq!(
            format_intro(false, Some("host: j:8080 | profile: work")),
            format!("Jenkins CLI\nv{VERSION} | host: j:8080 | profile: work")
        );
        assert!(format_intro(true, None).ends_with(&format!("\n\n\nCLI | v{VERSION}")));
    }
}
