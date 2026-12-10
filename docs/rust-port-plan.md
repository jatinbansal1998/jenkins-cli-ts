# Rust port of jenkins-cli-ts: plan

Status: decisions approved 2026-12-10 (§10). This doc is not yet committed.

## Context

The CLI is TypeScript compiled into a Bun single-file binary: 28k lines in `src/`, 32k in `tests/*.test.ts`, 6k in the integration suites. Release binaries are 94–120 MB each (`gh release view v1.1.1`). The goal is the same CLI as one native Rust binary: same commands, flags, config, keychain entries, `--json` shapes and exit codes, and the same asset names so existing installs self-update onto it. The real-Jenkins suites (`tests/integration/jenkins*.test.ts`) stay in TS/Bun and become the parity check. The repo drops its language suffix.

How the facts were gathered:

- Read `src/`, `scripts/`, the workflows and `cross-keychain`'s dist code at `~/code/jenkins-cli-ts/node_modules`.
- Checked names with `gh repo view` and the crates.io API.
- Checked GitHub redirects with curl against the renamed repo `rust-lang/rustup.rs`.

## 1. Crate layout and module map

**One crate, `jenkins-cli`, with a lib and a bin** (`src/lib.rs` plus a thin `src/main.rs`). No workspace: there is one deliverable, and a workspace only adds hops. The lib split exists so that tests under `tests/*.rs` can call internals.

Where the crate lives:

- During the port: in `rust/`, so it does not collide with the TS `src/`.
- At cutover: moved to the repo root with `git mv`.

| TS                                                                                                                                                                               | Rust module                                                                                                                                        |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| `index.ts`, `cli.ts` (output helpers, `CliError`)                                                                                                                                | `main.rs` (entry, exit code, EPIPE → 0, hidden-worker dispatch), `output.rs` (`print_line` etc.; `--quiet` gate)                                   |
| `cli/*` (yargs registration, options, help epilog, full-help, json-commands)                                                                                                     | `cli/` with clap derive: `args.rs` (global opts), `commands.rs` (subcommand enum), `help.rs` (custom template, epilog, `help --json`/`--full`)     |
| `error-codes.ts`                                                                                                                                                                 | `error.rs`: `enum ErrorCode`, `CliError`, `exit_code_for`                                                                                          |
| `json-output.ts`, `table.ts`, `status-format.ts`, `strings.ts`, `duration.ts`                                                                                                    | `output/json.rs`, `output/table.rs`, `output/status.rs`, `util/`                                                                                   |
| `jenkins/client.ts` (3.2k lines), `types/jenkins/*`, `map-with-limit.ts`, `with-timeout.ts`                                                                                      | `jenkins/http.rs` (timeouts, retries, crumb, `post`), `jenkins/client.rs` (endpoints), `jenkins/models.rs` (serde structs), `jenkins/normalize.rs` |
| `pipeline-logs.ts`, `log-filters.ts`, `pipeline-inputs.ts`, `job-parameters.ts`, `build-selector.ts`, `job-url.ts`, `jenkins-url.ts`, `jenkins-target-url.ts`, `build-target.ts` | `jenkins/pipeline_logs.rs`, `logs/filters.rs`, … (one file each)                                                                                   |
| `commands/*.ts` (30 files)                                                                                                                                                       | `commands/*.rs`, one per command. The `*-deps.ts` files disappear (see §2)                                                                         |
| `flows/*`, `job-picker.ts`, `interactive-job-parameters.ts`, `tui-target.ts`                                                                                                     | `flows/` (state machine plus handlers)                                                                                                             |
| `clack.ts`, `prompts/*`, `cli-intro.ts`                                                                                                                                          | `prompts/`: cliclack wrappers, `branch_picker.rs`, `multiselect.rs`                                                                                |
| `config.ts`, `config-dir.ts`, `user-home.ts`, `env.ts`, `env-keys.ts`, `profile-operations.ts`, `config/fuzzy.ts`                                                                | `config/`: `paths.rs`, `file.rs` (schema plus legacy keys), `profiles.rs`, `resolve.rs` (precedence)                                               |
| `secure-store.ts`, `token-migration.ts`, `auth-diagnostics.ts`                                                                                                                   | `auth/`: `keychain.rs`, `migration.rs`, `diagnostics.rs`                                                                                           |
| `jobs.ts`, `job-state.ts`, `recent-jobs.ts`, `recent-job-data.ts`, `branches.ts`, `stage-count-cache.ts`                                                                         | `cache/`: `jobs.rs` (cache plus `.refreshing` marker), `state.rs` (recent jobs, branches, stage totals; locked)                                    |
| `update.ts`, `github/*`, `github-*.ts`, `release-targets.ts`, `min-version-policy.ts`, `notify.ts`                                                                               | `update/`: `github.rs`, `install.rs`, `targets.rs`, `policy.rs`, `notify.rs`                                                                       |
| `self-invocation.ts`                                                                                                                                                             | deleted: `std::env::current_exe()` replaces the `$bunfs` detection                                                                                 |
| `logger.ts`                                                                                                                                                                      | `logger.rs` (daily `api-`/`error-` logs, 7-day prune, token redaction)                                                                             |

**Crates** (checked against your mapping):

| TS dependency                                   | Rust crate                                                                                                                                                                            | Note                                                                                                                                                                                                            |
| ----------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| yargs                                           | `clap` 4 (derive)                                                                                                                                                                     | yargs quirks need explicit work (§10, R1)                                                                                                                                                                       |
| clack                                           | `cliclack` for select, confirm, text, password and spinner                                                                                                                            | The branch picker and autocomplete-multiselect are custom prompts on `console` key events, as today on `@clack/core`                                                                                            |
| cross-keychain                                  | Linux and Windows: `keyring` 3 with features `sync-secret-service` and `crypto-rust` (pure-Rust D-Bus via zbus, so musl and cross builds need no libdbus). macOS: `/usr/bin/security` | macOS calls go through Apple's own tool so users see no access dialog (R2)                                                                                                                                      |
| proper-lockfile                                 | `fs4` (OS `flock`/`LockFileEx`)                                                                                                                                                       | §4                                                                                                                                                                                                              |
| fetch                                           | `reqwest` with rustls, using native roots (§10 R4)                                                                                                                                    |                                                                                                                                                                                                                 |
| JSON                                            | `serde`, `serde_json`                                                                                                                                                                 | `to_string_pretty` already uses 2-space indent, like today's config files                                                                                                                                       |
| Bun.spawn                                       | `std::process::Command`                                                                                                                                                               | Detached workers: `process_group(0)` on Unix, `DETACHED_PROCESS` on Windows                                                                                                                                     |
| stringWidth / sliceAnsi / stripANSI / styleText | `console` (`measure_text_width`, `truncate_str`, `strip_ansi_codes`, `style`)                                                                                                         | `NO_COLOR`/`FORCE_COLOR` mapped once at startup                                                                                                                                                                 |
| Bun.semver                                      | `semver`                                                                                                                                                                              |                                                                                                                                                                                                                 |
| CryptoHasher                                    | `sha2` plus `base64` (url-safe, no pad)                                                                                                                                               |                                                                                                                                                                                                                 |
| timers                                          | `tokio`, `futures`                                                                                                                                                                    |                                                                                                                                                                                                                 |
| oxlint / oxfmt / knip                           | `clippy` / `rustfmt` / `cargo-machete`                                                                                                                                                | `scripts/lint-guards.ts`: its print-only-via-output rule becomes clippy `disallowed-macros` (`println!`, `eprintln!`) allowed only in `output.rs`; the other two rules are Bun- and JS-specific and are dropped |
| bun test                                        | `cargo test` plus `wiremock`, `insta`, `assert_cmd`, `tempfile`                                                                                                                       |                                                                                                                                                                                                                 |

## 2. Key design calls

**Async with tokio and reqwest, single-threaded runtime** (`#[tokio::main(flavor = "current_thread")]`).

- Why: the TS code is promise-shaped throughout: `mapWithLimit(6)`, `Promise.all` pairs, timeouts, a spinner beside a poll loop, Ctrl-C. Async maps it 1:1.
  - `map_with_limit` becomes `stream::iter(items).map(f).buffered(6)`, which keeps order like the TS version.
  - Ctrl-C becomes `tokio::select!` on `signal::ctrl_c()`, giving exit 130.
- Java comparison: an `async fn` is a method returning `CompletableFuture`, and `.await` is a non-blocking `join()`. The single-thread runtime is like a one-thread event loop (Netty/Vert.x): concurrent I/O with no shared-memory locking, so no `Arc<Mutex>` noise.
- Blocking `ureq` plus threads was considered and rejected: the fan-out, cancellation and spinner code would all be hand-rolled.
- Prompts block the thread; nothing else runs while a prompt is open.

**Error model.** One `CliError { code: ErrorCode, message, hints: Vec<String>, details: Option<ErrorDetails>, source }`, using `thiserror`.

- `ErrorCode` is an enum serialized as `SCREAMING_SNAKE_CASE`. It carries every code from `error-codes.ts` and has `fn exit_code()`, which reproduces the table in `error-codes.ts:31-103`.
- `ErrorDetails` is an enum, matching today's typed details: `HttpStatus`, `Candidates`.
- Functions return `Result<T, CliError>`. `anyhow` is used only in tests and build tooling, because it erases the code that drives the exit status.
- Java comparison: `Result<T, E>` is a checked exception the compiler forces you to handle, and `?` is "rethrow". `CliError` is today's single exception class with an error-code enum. `anyhow` would be catching `Exception` and losing the type.

**Test seams without `mock.module`.** Rust has no module mocking, and per your rules none is added:

- **Jenkins and GitHub HTTP:** the concrete `JenkinsClient` points at a `wiremock` server, a real HTTP server in-process (the same idea as Java's WireMock). There is no client trait, since there is only one implementation.
- **Env and paths:** read once into a `Context { env: EnvSnapshot, paths: Paths, … }` and passed down; tests build one around a `tempdir`. Process env is never mutated in tests (`set_var` is `unsafe` in Rust 2024). Java comparison: inject a config bean instead of calling `System.getenv()` everywhere.
- **Keychain:** a test `Context` uses `keyring`'s built-in mock credential store. The CLI keeps honoring `TS_KEYRING_BACKEND=null` (the suites set it), meaning "no OS keychain, plaintext token".
- **Prompts:** none in unit tests. Flow logic is a pure state machine tested directly, and real prompts are covered by the integration harness's PTY steps.
- **Clock and sleep:** `tokio::time::pause()` in tests makes poll loops (watch, replay locate, wait) run instantly and deterministically.

## 3. Jenkins write rules (carried over exactly)

`jenkins/http.rs` exposes one write function:

```rust
pub async fn post(&self, req: Post<'_>, kind: WriteKind) -> Result<Response, CliError>
pub enum WriteKind { NonIdempotent, Idempotent } // no Default
```

- **No transport retry on non-idempotent POSTs:** `NonIdempotent` means 0 transport retries. The type makes every call site choose, so the compiler enforces AGENTS.md (Java comparison: a required enum constructor argument instead of an optional int).
  - `NonIdempotent`: `triggerBuild`, `createItem`, `sendOnce` (input submit and replay).
  - `Idempotent` (keeps `--retries`, default 1): cancel queue item, stop build, `config.xml` POST, `releaseCopiedItem`.
- **Transport-retry semantics as today:** retry only on network errors; never on a timeout or any HTTP status; 200 ms plus 0–300 ms jitter. GETs that pass 0 retries today (artifact download, node log, timestamps, build details, queue wait, test-report capability) keep 0.
- **Crumb:** fetch `crumbIssuer/api/json` and cache it without expiry; 403/404 means no crumb. A 403 on the first POST with crumbs on clears the cache and retries once. This is always safe: Jenkins rejected the request, so nothing was committed.
- **Redirects:** reqwest sets redirect policy per client, not per request, so `http.rs` holds two clients over one connection pool: `follow` and `manual`. A 3xx on a `manual` call raises `JENKINS_LOGIN_REDIRECT`. `sendOnce`'s accepted / rejected / unconfirmed classification is ported as an enum (`PostSubmission`).
- **Timeouts:** the TS deadline covers response headers only, except `submitOnce`, which also covers the body. reqwest's per-request `timeout` covers the whole body and would kill `logs --follow` and artifact downloads. So headers get `tokio::time::timeout(send())`, and the body gets a deadline only in `submit_once`.
- **Baselines** (in the commands, as today):
  - Build/run/rerun/wait: `last_build` before the trigger. With no queue `Location`, accept only `lastBuild.number > baseline`.
  - Replay: `last_build` and `max(queue ids)` captured in parallel before the POST. The search then applies both baselines: builds above the build baseline with a matching `ReplayCause` and user, and queue items above the queue baseline. Poll every 500 ms for 10 s. A 4xx rejection skips the search.
  - Each search place gets a wiremock test containing a pre-existing match that must be ignored: `find_watched_build`, replay builds, replay queue.

## 4. Compatibility that must not break

| Surface            | Contract (source)                                                                                                                                                                                                                                                          | How Rust keeps it                                                                                                                                                                                            |
| ------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Config dir         | `JENKINS_CLI_CONFIG_DIR`, then `$XDG_CONFIG_HOME/jenkins-cli` (any OS), then `%APPDATA%\jenkins-cli` (Windows), then `~/.config/jenkins-cli` (`config-dir.ts:15-33`); `$HOME` rules in `user-home.ts`                                                                      | Hand-written in `config/paths.rs`. Not the `dirs` crate: it puts macOS config in `Library/Application Support`                                                                                               |
| Config file        | `jenkins-cli-config.json`, `version: 2`, profiles, `"@keychain"` sentinel, 10 legacy keys, flat-file migration; dir 0700, file 0600, temp file plus rename                                                                                                                 | serde with `#[serde(alias)]` for legacy keys; golden-file tests using fixtures captured from TS                                                                                                              |
| Caches             | `jobs-<safeHost>-<sha256[:16]>.json`, `state-<key>.json`, `.refreshing` marker (`wx` create, 10-minute stale), `update-state.json`, `api-`/`error-YYYY-MM-DD.log`; cache dir per OS (`jobs.ts:44-63`)                                                                      | Same names and formats; the integration suites already assert them                                                                                                                                           |
| State-file locking | proper-lockfile: a `<file>.lock` **directory**, 12 retries at 20–100 ms, stale after 10 s (library default)                                                                                                                                                                | See below                                                                                                                                                                                                    |
| Keychain           | service `jenkins-cli`; account `v1.` + base64url(sha256(`JSON.stringify([profile, normalizedUrl])`)) (`secure-store.ts:73-83`)                                                                                                                                             | Same function. serde_json escapes the same way as `JSON.stringify` for this input; locked by golden vectors from TS                                                                                          |
| Env vars           | `JENKINS_URL`, `JENKINS_USER`, `JENKINS_API_TOKEN`, `JENKINS_BRANCH_PARAM`, `JENKINS_USE_CRUMB`, `JENKINS_TIMEOUT_MS`, `JENKINS_RETRIES`, `JENKINS_DEBUG`, `JENKINS_CLI_CONFIG_DIR`, `NO_COLOR`, `FORCE_COLOR`, XDG/APPDATA/LOCALAPPDATA, `TS_KEYRING_BACKEND`             | Precedence ported from `env.ts:93-222`; one table-driven test                                                                                                                                                |
| `--json`           | `{ok:true, command, data}` and `{ok:false, error:{code, message, hints, details?}}`; NDJSON `start/chunk/complete/error`; `help --json` shape                                                                                                                              | `insta` snapshots, seeded from TS output captured before deletion                                                                                                                                            |
| Exit codes         | 0–9, 124, 130, plus the code map                                                                                                                                                                                                                                           | `ErrorCode::exit_code()` with an exhaustive `match`; adding a code without an exit code won't compile                                                                                                        |
| CLI surface        | Every command and flag in the explore notes; `$0` means `list`; strict unknown-argument errors; `ERROR:`/`HINT:` on stderr; `Usage: jenkins-cli [command] [options]` (the Homebrew test asserts it)                                                                        | clap custom help template. yargs parse errors are mapped to `INVALID_USAGE` with the same text and exit 2                                                                                                    |
| Self-update        | Asset names `jenkins-cli-{linux,darwin}-{x64,arm64}[-musl]` and `jenkins-cli-windows-x64.exe`; `releases/latest`, `releases?per_page=20`, `releases/tags/<t>`; `version-policy.json` from raw `main`; Homebrew detection via `/Cellar/jenkins-cli/`; no install on Windows | Asset names **must not change**: they are how installed 1.x binaries move onto Rust. `version-policy.json` stays at the repo root. The Rust updater addresses the repo by ID and verifies a checksum (below) |
| `--version`        | `<ver> (bun-linux-x64)`                                                                                                                                                                                                                                                    | Becomes `<ver> (linux-x64)` / `(linux-x64-musl)` / `(windows-x64)`. Only CI asserts the `bun-` prefix; the updater detects musl at compile time with `cfg!(target_env = "musl")`                             |

**Lock-semantics change.** proper-lockfile creates `<file>.lock/` as a directory, refreshes its mtime and treats it as stale after 10 s. `fs4` takes an OS lock on an open file, and the OS frees it when the process dies, so there is no stale detection to port.

What changes in practice:

1. **A TS process and a Rust process no longer see each other's locks.** This only matters for the minutes when an old background worker still runs right after self-update. The worst case is one lost recent-job or branch entry in `state-*.json`. Writes are atomic (temp plus rename), so nothing can corrupt the file.
2. **The lock file needs a different name.** Rust locks `<file>.flock`; a leftover `<file>.lock` directory from TS would block a file of the same name.
3. **`flock` is advisory and unreliable on some NFS home directories.** proper-lockfile's `mkdir` lock worked there. The cost is the same lost-update case; the likelihood is low.

The retry budget stays the same (about 1 s). On timeout, Rust does what TS does today.

### Update source and integrity (new behavior)

Two problems with 1.x:

- **It finds the repo by name.** If the name `jatinbansal1998/jenkins-cli-ts` were ever claimed by someone else, every install would download that person's "update". That happens if you re-create a repo with that name, or rename or delete your account (repojacking).
- **It installs whatever it downloads without checking it.** `checksums.txt` is published with each release but never read.

**Repo ID instead of name.** `src/update/github.rs` holds `GITHUB_REPO_ID: u64 = 1146710815` from `gh api repos/jatinbansal1998/jenkins-cli-ts -q .id`. The ID survives renames and can't be claimed by anyone else. Every updater call uses it, and each URL below returned 200 when tested with curl on 2026-12-10, without auth:

| Call           | URL                                                                                                                                                                                                  |
| -------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Releases       | `https://api.github.com/repositories/1146710815/releases/latest`, `…/releases?per_page=20`, `…/releases/tags/<t>`                                                                                    |
| Asset download | `https://api.github.com/repositories/1146710815/releases/assets/<asset id>` with `Accept: application/octet-stream`. GitHub answers with a redirect to its file storage, which reqwest follows.      |
| Version policy | `https://api.github.com/repositories/1146710815/contents/version-policy.json?ref=main` with `Accept: application/vnd.github.raw+json`. This replaces the name-based `raw.githubusercontent.com` URL. |

- The asset download uses the asset's `id`, not `browser_download_url` or `url`, because both embed the repo name.
- This adds no API calls: the policy fetch moves from raw to the API, still at most hourly. Unauthenticated limit: 60 requests per hour per IP.
- The repo slug stays only for human-facing text: help, the user agent, and docs links.

**Checksum check.** The Rust updater:

1. downloads `checksums.txt` from the same release, also by asset ID;
2. computes SHA-256 of the downloaded binary while streaming it to the temp file;
3. compares it with the line `<hash>  <asset name>`.

If the line is missing, there is more than one, or the hash doesn't match, it fails with `UPDATE_FAILED` before `chmod` and rename, so the installed binary is never touched. The `install` script does the same with `sha256sum`, or `shasum -a 256` on macOS, and stops if neither tool exists.

**What the checksum does and doesn't prove.** It catches corrupted, truncated or swapped downloads. It does **not** prove who built the release: anyone able to upload release assets can upload a matching `checksums.txt`. Proving authorship needs signing, for example GitHub artifact attestations checked with `gh attestation verify`, or minisign. That is not in scope (§10).

**Tests** (wiremock):

- the updater calls `/repositories/1146710815/...` and never `/repos/`;
- mismatch, missing line and duplicate line each fail and leave the existing binary byte-identical.

The mismatch test is proved red by disabling the comparison once. The same three failure cases get a shell test for the `install` script.

**Installs still on 1.x** keep finding the repo by name and skip the check until they update to Rust (R8).

## 5. Unit tests

Your rules apply: one focused test per behavior, bounded runs, and new tests proved red against broken code.

| TS today (lines are approximate)                                                                                                      | Rust                                                                                                                                                                                                             |
| ------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Client with mocked `fetch`: 4.6k (`client`, `replay-client`, `pending-inputs-client`, …)                                              | **Port.** wiremock tests in `jenkins/`. These guard the write rules, retries, crumb, redirects and error mapping. About 3k lines                                                                                 |
| Pure logic: 4.5k (log filters, job URL, status format, params, flow definition, watch utils, policy, logger, config, token migration) | **Port** as in-module `#[cfg(test)]` table-driven tests. About 2.5k lines                                                                                                                                        |
| Command behavior with a mocked client: 17k                                                                                            | **Mostly drop**; the integration suites cover it. Keep only what a real controller can't produce on demand: baseline edge cases, unconfirmed or rejected submissions, timeouts, rare JSON errors. About 2k lines |
| CLI subprocess and help/output: 2.9k, plus `compiled-cli` 0.5k                                                                        | **Replace** with `assert_cmd` plus `insta` snapshots of help, `help --json`, usage errors and version. About 0.6k lines                                                                                          |
| Update: 1k                                                                                                                            | **Port** with wiremock for the GitHub API and a tempdir install. About 0.5k lines                                                                                                                                |
| Prompt widgets: 0.8k                                                                                                                  | Port the key-handling state logic only                                                                                                                                                                           |
| Scripts and harness tests: 0.6k (`run-bounded`, `network-audit`, `integration-harness`, …)                                            | **Stay in TS**                                                                                                                                                                                                   |
| `build-plugins`, Bun-isolation helpers                                                                                                | Delete                                                                                                                                                                                                           |

The estimate is about 9k lines of Rust tests instead of 32k (a guess). Unit tests run bounded: `bun scripts/run-bounded.ts --minutes 10 --memory 4G -- cargo test` behind the `bun run test` script. The memory cap goes from 3G to 4G because rustc's peak can pass 3 GB on a cold build; this is measured in PR 1 before being kept.

**Mutation testing.** `scripts/test-mutation.ts` is rewritten to apply its 11 exact-string mutations to `jenkins/http.rs` and `client.rs`, run `cargo build`, then run the same contract and network suites. The `test:mutation:jenkins` CI job keeps its meaning. `cargo-mutants` could be added later for unit-level coverage; it is not in scope.

## 6. Harness changes, build, release, CI

**Integration harness** (stays TS/Bun):

1. Drop the three `src/` imports by copying the code into `tests/integration/jenkins/`:
   - `shellEscape` (harness.ts:1)
   - `splitLogLines` (pipelines:4)
   - `JENKINS_READ_LIMIT`, set to 6 (pipelines:5)
2. `scripts/test-jenkins-integration.ts`:
   - The default build becomes `cargo build --release`, and the default path becomes `target/release/jenkins-cli[.exe]`. `JENKINS_INTEGRATION_CLI_PATH` is unchanged.
   - The `--load` guard that rejects an external binary (:119-126) is removed.
3. Delete `jenkins.test.ts:26-33`, the `CredMan` bytes check. It was a Bun bundling artifact.
4. The Windows action `run-acceptance.ps1` stops running `bun -e` against `src/config`, `src/secure-store` and `cross-keychain`. Instead it reads the config file directly and checks the credential with PowerShell `CredRead` on the computed target. The account hash is a 10-line copy in the harness.
5. `ci.yml`, `release.yml` and the Windows action stop expecting `bun-*` in `--version`; `expected-credential-backend` is updated.
6. The interactive PTY matcher (line equals the text, or ends with two spaces plus the text) should already match cliclack's `│  text` layout. To confirm in PR 1.

**Cross-compilation**, on native runners plus `cargo-zigbuild` (no Docker, unlike `cross`):

| Asset                             | Target                                                                                     | Runner                                                              |
| --------------------------------- | ------------------------------------------------------------------------------------------ | ------------------------------------------------------------------- |
| linux-x64 / linux-arm64           | `{x86_64,aarch64}-unknown-linux-gnu.2.17` (zigbuild pins glibc 2.17 so old distros run it) | ubuntu                                                              |
| linux-x64-musl / linux-arm64-musl | `{x86_64,aarch64}-unknown-linux-musl` (static)                                             | ubuntu (zigbuild)                                                   |
| darwin-x64 / darwin-arm64         | `{x86_64,aarch64}-apple-darwin`                                                            | macos-latest (Apple SDK; zig can't link Security.framework cleanly) |
| windows-x64.exe                   | `x86_64-pc-windows-msvc`                                                                   | windows-latest                                                      |

**Binary size.** The release profile uses `lto = "fat"`, `codegen-units = 1`, `strip = true` and `panic = "abort"`. Expect about 6–12 MB, against 94–120 MB today (a guess; PR 1 measures it).

**Release.**

- `release.yml` becomes a build matrix job, followed by the existing release job.
- `scripts/build.ts --release` keeps its packaging half (tarballs, `checksums.txt`, Homebrew formula, tag-equals-version check), now reading `Cargo.toml`. `Bun.build` is gone.
- Homebrew: the formula shape is unchanged; the URLs follow the repo slug. `validate-release-assets` stays as it is, apart from the identity strings.

**CI.**

- `ci.yml` `quality`: `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo machete`, oxfmt/oxlint/typecheck on the remaining TS harness, and lychee.
- `test` (3 OS): `cargo test` (bounded), `--version`, keyring wrapper on Linux.
- `jenkins-integration`: both shards on ubuntu and macOS, plus mutation and the Windows action, exactly as today. All of these run on PRs (`pull-request.yml`) and after merge (`post-merge.yml`).
- Tooling: `dtolnay/rust-toolchain` plus `Swatinem/rust-cache`, and `rust-toolchain.toml` pinning a stable version.
- CodeQL languages become `actions` and `rust`.

## 7. Deleted at cutover (same PR as the switch, per AGENTS.md)

- **Deleted:**
  - `src/**` (TS), the 32k lines of unit tests except the harness tests, `tests/setup.ts`, `tests/helpers.*` (except those the harness uses)
  - `bunfig.toml`, `knip.json`
  - `scripts/build-local.ts`, `scripts/build-plugins.ts`, `scripts/lint-guards.ts`
  - `docs/tui-state-diagrams.md` if it describes TS internals (checked at cutover)
- **Slimmed:**
  - `package.json`: name `jenkins-cli-harness`, no runtime deps; devDeps `@types/bun`, oxfmt and oxlint only; scripts `test`, `test:integration:jenkins`, `test:mutation:jenkins`, `test:network:jenkins`, `test:load:jenkins`, `format`, `lint`. `bun.lock` and `tsconfig.json` are kept for the harness. Decision D3.
  - `.oxlintrc.json` and `.oxfmtrc.json` are kept and scoped to `scripts/` and `tests/`.
- **Surviving Bun scripts** (harness only): `run-bounded.ts`, `run-with-linux-keyring.ts`, `test-jenkins-integration.ts`, `test-mutation.ts` (rewritten), `build.ts` (packaging only), and `tests/integration/**`.
- **Rewritten:**
  - `AGENTS.md` (`CLAUDE.md` and `GEMINI.md` are symlinks to it): the "Default to Bun" and "Test isolation (Bun)" sections become Cargo/clippy/rustfmt validation. The Jenkins-write, bounded-run and real-Jenkins sections are kept, with paths updated.
  - `CONTRIBUTING.md` and `docs/testing.md`.
  - `.agents/skills/release/`: bump `Cargo.toml`/`Cargo.lock` instead of `package.json`; read the version with `cargo metadata`.
  - `.devcontainer` (Rust image) and `.coderabbit.yaml` paths.

## 8. Repo rename

**Recommendation: `jenkins-cli`.** It matches the binary, the Homebrew formula, the config dir and the keychain service, and it doesn't build the implementation language into the name, which is the `-ts` problem again.

- `gh repo view` shows that neither `jatinbansal1998/jenkins-cli` nor `jatinbansal1998/jenkins-cli-rs` exists. The query ran under your own login, so private repos were included.
- The crate name `jenkins-cli` is also free on crates.io (API returned 404); publishing there is not planned.

**Redirects**, tested on a real renamed repo (`rust-lang/rustup.rs` → `rustup`):

| Request                          | Result                      |
| -------------------------------- | --------------------------- |
| API `GET /repos/old`             | 301 to `/repositories/<id>` |
| `github.com/old/releases/latest` | 301 to the new name         |
| raw.githubusercontent old path   | 200, served directly        |

Git remotes also keep working, per GitHub's documentation.

So installed 1.x binaries keep self-updating with the old slug compiled in:

- Bun's `fetch` follows redirects.
- The asset URL comes from `browser_download_url` in the API response, which already carries the new name.
- The min-version policy URL still resolves.

Two things break this, and both are in your hands:

1. **A new repo named `jenkins-cli-ts` under your account.** It kills every redirect. Never reuse the name.
2. **Renaming or deleting your GitHub account.** `jatinbansal1998` becomes free for anyone to register, along with `jenkins-cli-ts`. GitHub retires the old name only if the repo had more than 100 clones in the week before. Don't rely on that.

Installs on Rust are immune to both because they look the repo up by ID (§4). Installs still on 1.x are exposed until they update (R8).

**Order: rename first** (PR 0), before any Rust lands. It is small, and it tests the redirect path with today's proven TS updater (`jenkins-cli update --check` from an installed 1.1.1). A redirect problem then can't get mixed up with a port bug, and the Rust code is written with the final slug from the start.

**Reference sweep** (`grep -r jenkins-cli-ts`: 70 hits in 14 files):

- `src/github-constants.ts` (`GITHUB_REPO_SLUG`, the user agent)
- `scripts/build.ts:30` (`REPO_SLUG`)
- `install:99`
- `README.md` (badges, install URL, releases link)
- `CHANGELOG.md` (about 50 compare/tag links; sed them, though they would also redirect)
- `SECURITY.md`, `docs/homebrew.md` (twice)
- `.github/ISSUE_TEMPLATE/config.yml` (3)
- `.devcontainer/devcontainer.json` (name, `workspaceFolder`)
- `.agents/skills/release/SKILL.md` and `references/release-notes-format.md`
- `tests/update.test.ts` (4 URLs)
- `package.json` `name`
- Outside the repo:
  - the Homebrew tap formula `homepage` and URLs (regenerated on the next release)
  - your local `origin` remote (`git remote set-url`)
  - the `~/code/jenkins-cli-ts` checkout folder (optional)

Repo secrets (`HOMEBREW_TAP_TOKEN`), branch protection and the CodeRabbit install are keyed to the repo ID and survive a rename.

## 9. PRs

All PRs branch from an up-to-date `main`. TS keeps shipping until PR 3, so each PR's CI stays green on the existing jobs.

| PR   | Content                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | Size (guess)                  |
| ---- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------- |
| 0    | Rename sweep. You rename the repo in GitHub settings first (an outward-facing change: your call).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | about 100 changed lines       |
| 1    | Rust skeleton plus CI. Lands in `rust/`. Contents: the full clap command tree with help, `help --json`, `--version`, the error model and JSON envelope, config/env/paths, keychain, and logger. Commands not yet ported return `UNEXPECTED_ERROR`. Also: the harness changes in §6 (no `src/` imports and so on), the cross-build matrix (build only), and a **keychain hand-off test** on 3 OS (release 1.1.1 runs `auth login` with keychain, then the Rust build reads the token). Plus captured TS goldens: `help --json`, `help --full`, the error envelope, config fixtures, keychain account vectors. | Rust about 4k plus tests 1.5k |
| 2a   | Jenkins client (`http.rs`, `client.rs`, models) plus read commands: list, status, history, logs, tests, changes, artifacts, params, queue, nodes, config                                                                                                                                                                                                                                                                                                                                                                                                                                                     | about 9k plus 3k              |
| 2b   | Write commands: build, run, rerun, replay, cancel, input, create, wait, plus the baselines                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | about 5k plus 2k              |
| 2c   | Interactive flows and prompts (menu, pickers, branch picker)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | about 4k plus 1k              |
| 2d   | Update, version policy, background workers, notify. Includes lookup by repo ID and the checksum check in the Rust updater, and the checksum check in the `install` script (§4).                                                                                                                                                                                                                                                                                                                                                                                                                              | about 2.7k plus 1.2k          |
| 3    | Cutover: CI and release switch to the Rust binary, delete the TS (§7), `git mv rust/* .`, docs and AGENTS rewrite, version bump. Every shard runs on 3 OS against Rust.                                                                                                                                                                                                                                                                                                                                                                                                                                      | about +1k / −60k              |
| then | Tag `v2.0.0-rc.N` (the prerelease channel gets it), soak, then `v2.0.0` stable. Bump `version-policy.json` `minVersion` only after stable has soaked.                                                                                                                                                                                                                                                                                                                                                                                                                                                        | —                             |

From PR 1 onward a `jenkins-integration (rust)` CI leg runs both shards against the Rust binary. It is **marked non-blocking** until PR 3, because unported commands fail by design. The pass count is reported in the job summary, and PR 3 makes the leg required. If you'd rather review it all as one PR, 2a–2d fold into one; the order stays the same.

## 10. Risks and open questions

**Risks**

- **R1. yargs parsing quirks clap lacks:**
  - camelCase aliases (`--jobUrl`), so users' scripts may use them
  - automatic `--no-<flag>` for every boolean
  - number coercion
  - repeated flags becoming arrays

  _Mitigation:_ the PR 1 golden test diffs Rust `help --json` against TS. Add explicit `--no-*` flags and hidden camelCase aliases for every multi-word flag (cheap with a clap `alias`).

- **R2. macOS keychain prompts. Decided: every macOS keychain call goes through `/usr/bin/security`.**
  - **Proof of today's backend.** The v1.1.1 `jenkins-cli-darwin-arm64` asset does not contain the native keyring module. Bun's bundler replaced its import with `throw new Error("Cannot require module ./keyring.darwin-arm64.node")`, and no keyring-rs strings are present (checked with `grep -a` on the downloaded asset). So cross-keychain falls back to its `macos` backend, which runs `security add-generic-password -s jenkins-cli -a <account> -U -w <token>` and `find-generic-password … -w`.
  - **Why that means no prompt today.** An item's access list trusts the program that created it, here Apple's `/usr/bin/security`. Later reads through the same tool are silent.
  - **What would prompt.** A Rust binary calling Security.framework directly (the `keyring` crate) is a different program. macOS would show "jenkins-cli wants to use your confidential information stored in "jenkins-cli"", asking for the login keychain password. Clicking "Always Allow" trusts only that exact binary, because it is unsigned (no Developer ID). After each self-update the binary changes and the dialog returns.
  - **Design.**
    - Path: `/usr/bin/security` by absolute path, never looked up on `PATH`.
    - Read: `find-generic-password -s jenkins-cli -a <account> -w`.
    - Write: `add-generic-password … -U` with the token sent on stdin through `security -i`, not in argv. Today's TS puts the token in argv, where `ps` can see it. If `-i` misbehaves on a Mac, keep argv as today and record it as pre-existing.
    - `keyring` is used only on Linux and Windows.
  - **Proof in PR 1, on a GitHub macOS runner.** CI has no screen, so anything that would show a dialog fails with `errSecInteractionNotAllowed` (-25308) instead.
    1. Release 1.1.1 runs `auth login --keychain`.
    2. The Rust build reads the token through `/usr/bin/security`; this must succeed.
    3. Negative control: a direct Security.framework read of the same item must fail with -25308. That shows the test really detects a would-be dialog.
- **R2b. Linux and Windows don't prompt.**
  - **Linux:** Secret Service (gnome-keyring or KWallet) has no per-program access list. Any process in your login session can read an unlocked item, as `secret-tool` does today. It prompts only if the keyring itself is locked, same as today.
  - **Linux without a desktop session** (SSH, headless): there is no Secret Service, so the token stays plaintext in the config, as today. Rust must treat a missing D-Bus session as "unavailable" quickly, not hang on the connection.
  - **Windows:** Credential Manager has no per-program access list and never prompts. The target name must match (R3).
- **R3. Windows Credential Manager target name.** cross-keychain's PowerShell backend writes target `jenkins-cli:<account>`; `keyring`'s default is `<account>.jenkins-cli`. Rust must use `Entry::new_with_target("jenkins-cli:<account>", …)`, then fall back to the other form for tokens written by local `native-windows` builds.

  Linux is fine: `secret-tool` entries carry `{service, username, application=ts-keyring}`, and keyring-rs searches by `{service, username}`, a subset match (verify in PR 1).

- **R4. TLS trust.** Bun ships its own Mozilla root bundle and honors `NODE_EXTRA_CA_CERTS`. Rust with native roots trusts the OS store instead, which helps corporate CAs installed in the OS but drops `NODE_EXTRA_CA_CERTS`.

  _Recommendation:_ load native roots, plus `SSL_CERT_FILE` and `NODE_EXTRA_CA_CERTS` when set, so nobody's setup breaks. reqwest honors `HTTP(S)_PROXY`/`NO_PROXY` like Bun.

- **R5. Look of the interactive UI.** cliclack is close to clack but not identical (you said that's fine). The risk is only harness text matching, covered by PR 1.
- **R6. Rust learning curve on a 25k-line port.** Keep the code plain: owned `String`s and `.clone()` over lifetimes, no generics or traits beyond what serde and clap need.
- **R8. 1.x installs depend on the repo name until they update.** They find the repo by name and install without checking. Losing the name (§8) would let someone else push a binary to them.

  _Mitigation:_ after `v2.0.0` stable has soaked, raise `minVersion` in `version-policy.json` to 2.0.0. 1.x then forces the update (interactive) or refuses to run (`VERSION_UNSUPPORTED`), which shortens the window. Until then, don't reuse the name and don't rename the account.

- **R7. Stray remote.** This clone has a `me-jatin-bansal` remote pointing at `market-data`. It is unrelated, but worth removing so nothing gets pushed there by mistake.

**Not in scope** (new behavior, so it should come as separate follow-ups):

- **Release signing** (GitHub artifact attestations or minisign). This would prove who built a release; the checksum check in §4 only proves the download is intact.
- **In-place self-update on Windows** (the `self-replace` crate).
- **`cargo-mutants`.**

**Decisions** (2026-12-10: you approved all of my recommendations):

- **D1. Repo name:** `jenkins-cli`.
- **D2. First Rust release:** 2.0.0. The CLI contract is meant to be unchanged, but help text, prompt look and parser edge cases differ, and a major version tells users that.
- **D3. Harness:** keep a slimmed root `package.json` and `bun.lock` for the TS harness only. `bun run test:integration:jenkins`, the paths and the CI step names stay the same.
- **D4. PRs:** stacked 2a–2d.
- **D5. macOS keychain:** through `/usr/bin/security`, so users see no dialogs (R2).
- **D6. Rename timing:** first (PR 0).
- **D7. `--version` format:** `2.0.0 (linux-x64-musl)`, using the asset-style name.

## Verification

Checked after each PR:

- `cargo fmt --check`
- `cargo clippy -D warnings`
- bounded `cargo test`
- `bun run test:integration:jenkins` (all shards, locally against `target/release/jenkins-cli`)
- the TS harness lint/typecheck
- the CI run IDs, quoted in the PR

Before stable:

- download `v2.0.0-rc.1` with the existing `install` script on Linux glibc and musl (Docker alpine)
- `brew upgrade` from the tap on macOS
- `jenkins-cli update` from an installed **1.1.1** binary, the real migration path: it must land on the Rust binary and still read the existing keychain token without a prompt
- `validate-release-assets` green on 3 OS
- `jenkins-cli update` on the Rust rc, run against a copy of the release with one byte of the asset changed (wiremock or a local mirror). It must fail with `UPDATE_FAILED` and leave the installed binary unchanged.
- `strace -e trace=connect`, or the debug log, during `update --check` shows only `api.github.com/repositories/1146710815/...`, never a name-based URL.
