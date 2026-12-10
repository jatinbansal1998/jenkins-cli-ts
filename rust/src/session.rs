//! What a Jenkins command gets before it runs: the resolved connection, a
//! client and whether it may prompt. Ported from `loadContextEnv`,
//! `buildContext` and `prepareContext` in `src/index.ts`.

use std::path::PathBuf;

use crate::auth::keychain::Keychain;
use crate::auth::migration::maybe_migrate_token;
use crate::cli::VERSION;
use crate::cli::args::GlobalArgs;
use crate::config::env::EnvSnapshot;
use crate::config::file::read_config;
use crate::config::resolve::{EnvConfig, LoadEnvOptions, load_env, resolve_api_token};
use crate::context::Context;
use crate::error::CliError;
use crate::jenkins::client::JenkinsClient;
use crate::jenkins::http::{Http, HttpOptions};
use crate::jobs::JobCacheEnv;
use crate::output;

pub struct Session {
    pub env: EnvConfig,
    pub client: JenkinsClient,
    pub cache_dir: PathBuf,
    /// May prompt: a terminal on both ends and no `--non-interactive`,
    /// `--quiet`, `--json` or `--jsonl`.
    pub interactive: bool,
}

impl Session {
    /// `command` is the dispatch name (`wait`, `auth status`); `wait` keeps
    /// `--timeout` as its overall deadline rather than the request timeout.
    pub fn open(
        ctx: &Context,
        global: &GlobalArgs,
        command: &str,
        interactive: bool,
    ) -> Result<Session, CliError> {
        let loaded = read_config(&ctx.paths.config_file())?;
        let config = loaded.as_ref().map(|loaded| loaded.config.clone());
        let env = load_context_env(ctx, global, command, loaded)?;
        if interactive {
            print_intro(global.banner, Some(&prompt_target(&env)));
        }
        let keychain = Keychain::from_env(&ctx.env);
        maybe_migrate_token(&env, config.as_ref(), &keychain, &ctx.paths, interactive);
        let client = build_client(ctx, &env, keychain)?;
        Ok(Session {
            env,
            client,
            cache_dir: ctx.paths.cache_dir.clone(),
            interactive,
        })
    }

    pub fn job_cache_env(&self) -> JobCacheEnv {
        JobCacheEnv::from_env(&self.env)
    }
}

/// `--quiet` implies `--non-interactive`, and structured output never prompts.
pub fn is_interactive(ctx: &Context, global: &GlobalArgs, jsonl: bool) -> bool {
    !global.non_interactive
        && !global.quiet
        && !global.json
        && !jsonl
        && ctx.stdin_is_tty
        && ctx.stdout_is_tty
}

pub fn load_context_env(
    ctx: &Context,
    global: &GlobalArgs,
    command: &str,
    loaded: Option<crate::config::file::LoadedConfig>,
) -> Result<EnvConfig, CliError> {
    let options = LoadEnvOptions {
        profile: global.profile.clone(),
        url: global.url.clone(),
        user: global.user.clone(),
        api_token: global.token.clone(),
        confirm_protected: global.confirm_protected(),
        timeout: if command == "wait" {
            None
        } else {
            global.timeout.clone()
        },
        retries: global.retries.clone(),
    };
    let mut env = load_env(loaded, &options, &ctx.env, &ctx.paths)?;
    if let Some(depth) = global.folder_depth
        && depth.is_finite()
    {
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

/// PEM bundles trusted on top of the OS store, as Bun honoured them.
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

/// The interactive intro on stderr (`src/cli-intro.ts`).
pub fn print_intro(banner: bool, target: Option<&str>) {
    output::write_stderr(&format!("{}\n", format_intro(banner, target)));
}

fn format_intro(banner: bool, target: Option<&str>) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut metadata: Vec<String> = Vec::new();
    if banner {
        lines.extend(["\n".to_string(), ASCII_BANNER.to_string(), "\n".to_string()]);
        metadata.push("CLI".to_string());
    } else {
        lines.push("Jenkins CLI".to_string());
    }
    metadata.push(format!("v{VERSION}"));
    if let Some(target) = target {
        metadata.push(target.to_string());
    }
    lines.push(metadata.join(" | "));
    lines.join("\n")
}

/// `host: <host> | profile: <name>` (`src/tui-target.ts`).
pub fn prompt_target(env: &EnvConfig) -> String {
    let host = url::Url::parse(env.jenkins_url.trim())
        .ok()
        .and_then(|url| {
            let host = url.host_str()?.to_string();
            Some(match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host,
            })
        })
        .unwrap_or_else(|| env.jenkins_url.trim().to_string());
    let profile = env
        .profile_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("env/direct");
    format!("host: {host} | profile: {profile}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intro_names_the_version_and_target() {
        assert_eq!(
            format_intro(false, Some("host: j:8080 | profile: work")),
            format!("Jenkins CLI\nv{VERSION} | host: j:8080 | profile: work")
        );
        assert!(format_intro(true, None).ends_with(&format!("\n\n\nCLI | v{VERSION}")));
    }
}
