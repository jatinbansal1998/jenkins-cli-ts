# Backlog: audit findings

Refreshed after `v2.0.0` (2026-12-12) against the Rust codebase in `src/`.
Performance gains are estimates from reading code unless marked "measured".

How to read this file:

- Every item has three parts. **Today** says what the code does now, with the
  file and symbol to look at. **Why it matters** says who feels it and how.
  **Do** says the concrete change.
- Items are grouped by area and ranked inside each group. P = performance,
  F = feature, H = hygiene (CI, tests, docs, repo).
- Delete items once they ship; git history keeps them. If an item turns out
  to be wrong or not worth doing, move it to a "Rejected" section at the
  bottom with a one-line reason.

## Performance

### Job list

- [ ] **P13. Folders deeper than `folderDepth` are fetched one at a time.**
  - Today: `collect_folder_items` (`src/jenkins/client.rs`) awaits each
    unexpanded folder's request inside a loop.
  - Why it matters: deep folder trees on a slow controller take the sum of
    all latencies during `list --refresh`.
  - Do: gather the unexpanded folders at each level and fetch them with
    capped concurrency (`JENKINS_READ_LIMIT`).

### Logs

- [ ] **P19. Pipeline node insertion scans the graph linearly.**
  - Today: `add_node_recursively` (`src/commands/logs/pipeline.rs`) runs
    `graph.iter().any(|entry| entry.id == id)` for every added node.
    (`is_descendant_of_indexed` already reuses a shared `by_id` map.)
  - Why it matters: only noticeable on pipelines with hundreds of steps.
  - Do: pass a `HashSet<String>` of seen node IDs while building the graph.

### Startup and commands

- [ ] **P18. Log pruning reads the config directory on every exit.**
  - Today: `main` (`src/main.rs`) calls `ctx.logger.prune_old_logs`, which
    runs `fs::read_dir` on every command exit. (Debug API log formatting
    already early-returns on `!logger.is_debug()`.)
  - Why it matters: small per-run filesystem overhead on every CLI call.
  - Do: prune at most once a day using a stamp file or the mtime of today's
    log.

- [ ] **P14 (rest). Multi-job `status` records recent jobs one at a time.**
  - Today: statuses are fetched 6 in flight, but `src/commands/status.rs`
    awaits `record_recent_job` per target in a loop.
  - Why it matters: each selected job takes its own state-file lock, read,
    and write in series.
  - Do: record all picked jobs in one locked state update.

### Already good, do not re-recommend

`tree=` on every JSON query. History uses `{offset,end}` ranges. One nested
depth-3 query lists jobs. Running builds read executors instead of walking
the job tree. Log streaming uses `start` offsets and reads `X-Text-Size` /
`X-More-Data` correctly. Crumbs are cached per client with one retry on 403.
Non-idempotent POSTs never retry. Artifacts stream to disk with backpressure.
The stale job cache is refreshed by a detached background process under an OS
file lock with a 3h TTL. `--grep` is compiled once. `AutocompleteState` caches
`filtered_for` so arrow keys and renders do not re-rank. `reqwest` keep-alive
and `Accept-Encoding: gzip` are enabled.

## Features

Context: open roadmap issue #120 is 6 of 7 done; #126 (shell completion) is
the only open item. There are no TODO or FIXME comments in source.

### High value

- [ ] **F1. Shell completion for bash, zsh and fish.**
  - Today: no `completion` command in `src/cli/commands.rs`. Issue #126, the
    only open roadmap item.
  - Why it matters: users type job names, profile names and option names
    by hand or from `--help`. Completion is the most requested feature of
    any CLI.
  - Do: `jenkins-cli completion bash|zsh|fish` prints a script;
    `completion check <shell>` diagnoses installation. Complete commands,
    nested `auth` and `input` subcommands, options, enum values and local
    profile names. Never contact Jenkins or read the keychain during
    completion.

- [ ] **F5. File parameters are not supported.**
  - Today: `trigger_build` (`src/jenkins/client.rs`) sends form-encoded
    parameters only; `src/flows/job_parameters.rs` has no
    `FileParameterDefinition` handling.
  - Why it matters: jobs with a file parameter cannot be triggered from the
    CLI at all.
  - Do: detect file parameters and send `multipart/form-data` with the
    file and the `json` field Jenkins expects.

- [ ] **F6. Pipeline `input` steps with parameters cannot be approved.**
  - Today: `assert_parameterless_approval` (`src/commands/input.rs`) rejects
    any input that takes parameters with `INPUT_PARAMETERS_UNSUPPORTED`.
    Listed as a non-goal in #127.
  - Why it matters: approval gates that ask "which environment?" are
    common, and the CLI sends the user back to the browser for them.
  - Do: prompt for the parameters (or accept `--param`), and submit them
    through `wfapi/inputSubmit`.

- [ ] **F8. Document proxy/CA env vars and add explicit TLS options.**
  - Today: no `--insecure`, `--ca-cert` or proxy flags. The Rust client
    already honors the OS trust store, `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`
    (`src/session.rs`), and system proxy env vars (`reqwest` `system-proxy`),
    but `README.md` does not document them.
  - Why it matters: corporate Jenkins behind a private CA or a proxy is
    the normal case, and users cannot tell whether it is supported.
  - Do: document those env vars in `README.md`. Add `--ca-cert` and
    `--insecure` (with a loud warning) as profile fields.

- [ ] **F12. No `open` command.**
  - Today: `open_in_browser` (`src/process.rs`) is used only by `run`
    (`src/commands/run.rs`) and `auth login` (`src/commands/auth.rs`).
  - Why it matters: "open this build in the browser" is a two-second task
    that today requires copying a URL.
  - Do: `jenkins-cli open --job X [--build N]` using `open_in_browser`.

- [ ] **F13. `tests` cannot compare with the previous build.**
  - Today: `src/commands/tests.rs` shows one build only.
  - Why it matters: "which tests started failing in this build" is the
    actual question.
  - Do: add `--diff` that fetches the previous completed build's report
    and shows newly failed and newly fixed cases.

- [ ] **F14. No force-kill for stuck builds.**
  - Today: only `stop_build` (`<build>/stop` in `src/jenkins/client.rs`).
    Jenkins also offers `/term` and `/kill` for pipelines that ignore stop.
  - Why it matters: a hung pipeline cannot be killed from the CLI.
  - Do: `cancel --force` escalates stop, then term, then kill.

### Windows

- [ ] **F15.** The `install` script refuses Windows and there is no
      `install.ps1`, winget or scoop manifest. Users download the exe by hand.
- [ ] **F16.** `update` is a no-op on Windows (`src/update/install.rs`,
      "In-place updates are not yet perfectly supported on Windows.").
- [ ] **F17.** No Windows arm64 binary in `.github/workflows/release-build.yml`.

### Deliberately deferred (per #120, leave unless asked)

Job enable/disable/delete/rename, node online/offline,
credentials management, plugin install, script console, safe-restart and
quiet-down, restart-from-stage, views, fingerprints, artifact
upload, bearer/OIDC/mTLS auth.

## Hygiene: CI, tests, docs, repo

- [ ] **H2. CodeQL does not gate PRs.**
  - Today: `.github/workflows/codeql.yml` runs weekly and on manual dispatch
    only.
  - Do: add `pull_request` trigger.

- [ ] **H3. No automated dependency updates.**
  - Today: no `.github/dependabot.yml` or Renovate config.
  - Do: add Dependabot for Cargo, the Bun harness and GitHub Actions, weekly.

- [ ] **H4. CI matrix is x64 only.**
  - Today: Linux arm64 binaries are built at release and post-merge, never
    tested.
  - Do: add a Linux arm64 runner to `ci.yml` for at least the compiled-CLI
    test.

- [ ] **H5. Integration tests run one Jenkins version.**
  - Today: a single `jenkins:lts-jdk21` image with pinned
    `tests/integration/jenkins/plugins.txt`.
  - Do: add one older LTS to the matrix so API regressions show up.

- [ ] **H7. Load tests have no baseline.**
  - Today: `.github/workflows/jenkins-load.yml` is `workflow_dispatch`,
    ubuntu only, and nothing compares results across runs.
  - Do: store the numbers as a workflow artifact and diff against the
    previous run.

- [ ] **H9. JSON output shapes are undocumented.**
  - Today: discoverable only through `help --json`. No page for the
    config file fields or the env vars either.
  - Do: a `docs/json-output.md` and `docs/configuration.md`.

- [ ] **H11. Expected user errors are logged as errors.**
  - Today: `src/cli/mod.rs` calls `ctx.logger.log_cli_error` for every
    `CliError`, so `auth current` with no config writes a "Missing
    JENKINS_URL" entry to `~/.config/jenkins-cli/error-*.log` on every run.
    Measured.
  - Why it matters: the error log fills with noise and a real crash is
    hard to find.
  - Do: only log unexpected errors (not expected usage/auth `CliError`s).

## Suggested order

1. F1 (completion).
2. H11 as a cheap hygiene win.
