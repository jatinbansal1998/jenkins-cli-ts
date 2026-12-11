//! The hidden command run by the detached process `load_jobs` starts when
//! the job cache is stale. Ported from `src/commands/refresh-job-cache.ts`.
//! The parent hands over its resolved credentials on stdin, so this process
//! never reads the config or the keychain.

use std::io::Read;

use crate::context::Context;
use crate::error::CliError;
use crate::jenkins::client::JenkinsClient;
use crate::jenkins::http::{Http, HttpOptions};
use crate::jobs::{JobCacheEnv, clear_refresh_lock, load_jobs, parse_refresh_payload};
use crate::session::extra_ca_files;

pub async fn run(ctx: &Context) -> Result<(), CliError> {
    let mut raw = String::new();
    // An unreadable stdin is the same as an empty one: a malformed payload.
    let _ = std::io::stdin().read_to_string(&mut raw);
    let payload = parse_refresh_payload(&raw)?;
    let env = JobCacheEnv {
        jenkins_url: payload.jenkins_url.clone(),
        jenkins_user: payload.jenkins_user.clone(),
        use_crumb: payload.use_crumb,
        folder_depth: payload.folder_depth.max(1.0) as u64,
        timeout_ms: payload.timeout_ms.map(|ms| ms as u64),
        transport_retries: payload.transport_retries.map(|retries| retries as u64),
    };
    let token = payload.jenkins_api_token.clone();
    let http = Http::new(HttpOptions {
        base_url: env.jenkins_url.clone(),
        user: env.jenkins_user.clone(),
        token: Box::new(move || Ok(token.clone())),
        timeout_ms: env.timeout_ms,
        transport_retries: env.transport_retries,
        use_crumb: env.use_crumb,
        extra_ca_files: extra_ca_files(&ctx.env),
        logger: ctx.logger.clone(),
    })?;
    let client = JenkinsClient::new(http, &env.jenkins_user, Some(env.folder_depth));
    let result = load_jobs(&client, &env, &ctx.paths.cache_dir, true).await;
    clear_refresh_lock(&ctx.paths.cache_dir, &env.jenkins_url);
    result.map(|_cache| ())
}
