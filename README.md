# Jenkins CLI: the agent-ready Jenkins command line

[![CI](https://github.com/jatinbansal1998/jenkins-cli/actions/workflows/post-merge.yml/badge.svg?branch=main)](https://github.com/jatinbansal1998/jenkins-cli/actions/workflows/post-merge.yml?query=branch%3Amain)
[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/jatinbansal1998/jenkins-cli)
[![CodeQL](https://github.com/jatinbansal1998/jenkins-cli/actions/workflows/codeql.yml/badge.svg)](https://github.com/jatinbansal1998/jenkins-cli/actions/workflows/codeql.yml)
[![stable](https://img.shields.io/github/v/release/jatinbansal1998/jenkins-cli?color=blue&label=stable)](https://github.com/jatinbansal1998/jenkins-cli/releases/latest)
[![prerelease](https://img.shields.io/github/v/release/jatinbansal1998/jenkins-cli?include_prereleases&color=orange&label=prerelease)](https://github.com/jatinbansal1998/jenkins-cli/releases)
[![built with Rust](https://img.shields.io/badge/built%20with-Rust-000000?logo=rust)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/github/license/jatinbansal1998/jenkins-cli?color=green)](LICENSE)

A Jenkins CLI built for AI coding agents (Claude Code, Codex, Cursor) and the
people who use them. Trigger builds, stream logs, find the failing stage, and
manage multiple Jenkins profiles from your terminal. Interactive job search and
menus for daily use; JSON output for scripts and agents. Ships as a single
native executable. No Java or other runtime required.

![Jenkins CLI demo](docs/media/jenkins-cli-demo.gif)

## Built for agents

- **Stable JSON contract.** Every command takes `--json` and returns one
  document: `ok`, `command` and `data`, or `ok: false` and `error`. Logs stream
  as `--jsonl`.
- **Errors an agent can act on.** Each error has a typed `code`, `hints` with
  the next step, and the candidate jobs when a name is ambiguous. Exit codes
  are grouped by kind: `3` auth, `4` not found, `6` Jenkins unreachable.
- **Never hangs on a prompt.** With no terminal attached, every command runs
  non-interactive.
- **Self-describing.** `jenkins-cli help --json` lists every command and flag.
- **Fewer calls, fewer tokens.** One `history --json` call returns each build's
  result, stages, failed stage and commits. `logs --failed` prints only the
  failing stage, and Jenkins' hidden console markup is stripped.
- **Safe to hand over.** A build trigger is never retried, so a lost response
  can't start a second build. Protected profiles refuse writes. Tokens stay in
  the OS keychain.
- **Fast.** 0.55 ms startup and under 10 MiB of memory, so an agent can call it
  hundreds of times per session. See [Performance](#performance).

Teach your agent to use it with the bundled [skill](skills/jenkins-cli/SKILL.md):

```bash
npx skills add jatinbansal1998/jenkins-cli
```

Details are in [Scripts and agents](#scripts-and-agents).

## Install

On macOS or Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/jatinbansal1998/jenkins-cli/main/install | bash
```

The installer puts `jenkins-cli` in `~/.local/bin`. Add that directory to your
`PATH` if needed.

With Homebrew:

```bash
brew tap jatinbansal1998/tap
brew install jatinbansal1998/tap/jenkins-cli
```

Native binaries for macOS and Linux (x64/arm64, including Linux musl) and Windows
(x64) are also available from [GitHub Releases](https://github.com/jatinbansal1998/jenkins-cli/releases).

Upgrade standalone installs with `jenkins-cli update`, or Homebrew installs with
`brew upgrade jenkins-cli`. On Windows, download the new executable from Releases.

## Quick start

```bash
jenkins-cli auth login --profile work
jenkins-cli auth status
jenkins-cli
```

Login prompts for the Jenkins URL, username, and API token. The first profile
becomes the default. Running `jenkins-cli` opens the job picker, where you can
search jobs, start builds, inspect results, and view logs.

For a direct build:

```bash
jenkins-cli build api --branch main --watch
```

## Common commands

```bash
jenkins-cli list --refresh
jenkins-cli params --job api
jenkins-cli build api --param DEPLOY_ENV=staging --watch
jenkins-cli status --job api
jenkins-cli history --job api
jenkins-cli logs --job api --build 42
jenkins-cli logs --job api --build lastSuccessful
jenkins-cli tests --job api --build 42
jenkins-cli artifacts --job api --build 42 --download --dest ./artifacts
```

Use `--job-url` or `--build-url` when you already have a Jenkins URL. Commands
such as `status` and `logs` use the latest build unless you select one explicitly.
`--build` also accepts `lastSuccessful`, `lastStable`, `lastFailed`, or
`lastCompleted`.

| Task            | Commands                                                             |
| --------------- | -------------------------------------------------------------------- |
| Monitor work    | `run`, `queue`, `nodes`, `wait`                                      |
| Inspect a build | `status`, `history`, `logs`, `tests`, `changes`, `artifacts`         |
| Change work     | `build`, `cancel`, `rerun`, `replay`, `input approve`, `input abort` |
| Manage items    | `config`, `create`                                                   |
| Check a change  | `lint`                                                               |

`replay` runs a Pipeline build again with an edited Jenkinsfile, without
committing it, like the Replay button in Jenkins. The new build reuses the
source build's parameters:

```bash
jenkins-cli replay --job api --build 25 --print-script > Jenkinsfile
# edit Jenkinsfile
jenkins-cli replay --job api --build 25 --script Jenkinsfile --follow
```

`lint` asks Jenkins to validate a Declarative Jenkinsfile before you push it.
It reads `./Jenkinsfile` unless you pass a path, or `-` for stdin, and prints
each error to stderr as `ERROR: file:line:column: message`. An invalid file exits `1`; with
`--json` it is `ok: true` with `valid: false` and `errors` (`message`, plus
`line` and `column` when Jenkins gives them). Jenkins checks the Declarative
structure, not step names: a misspelled step passes until the build runs.
Validation commits nothing, so a read-only profile can lint.

```bash
jenkins-cli lint
jenkins-cli lint ci/Jenkinsfile --json
```

Jenkins validates only Declarative Pipelines. A Scripted Pipeline (`node { }`)
fails with `JENKINSFILE_NOT_DECLARATIVE` (exit `2`); try it with `replay
--script` instead. A controller without the Pipeline: Declarative plugin fails
with `LINT_UNAVAILABLE` (exit `4`).

`config` prints a job's or folder's `config.xml`; `config --apply` replaces it,
for example to change a Pipeline job's script for good. Jenkins validates the XML
and keeps the old config if it rejects it:

```bash
jenkins-cli config api > config.xml
# edit config.xml
jenkins-cli config api --apply config.xml
```

Find options and examples in the CLI:

```bash
jenkins-cli --help
jenkins-cli build --help
jenkins-cli help --full
```

## Profiles and credentials

```bash
jenkins-cli auth login --profile prod
jenkins-cli auth list
jenkins-cli auth use work
jenkins-cli auth current
jenkins-cli status --job api --profile prod
```

`auth current` shows which credentials would be used without contacting Jenkins.
`auth status` checks authentication with Jenkins. `auth logout --profile work`
removes local credentials; it does not revoke the token in Jenkins.

For scripted logins, pipe the token with `--token-stdin` so it never appears in
command-line arguments:

```bash
printf '%s\n' "$JENKINS_API_TOKEN" | jenkins-cli auth login \
  --profile work --url https://jenkins.example.com --user ci --token-stdin
```

Tokens use macOS Keychain, Linux Secret Service, or Windows Credential Manager
when available. If the secure store is unavailable, login warns and stores the
token in plaintext in `jenkins-cli-config.json` in the config directory.
`auth login --no-keychain` explicitly selects plaintext storage.

Credentials come from a complete `--url --user --token` set, then an explicit
`--profile`, then the default profile. With no configured profiles, the CLI uses
`JENKINS_URL`, `JENKINS_USER`, and `JENKINS_API_TOKEN`.

To block writes through a profile unless `--confirm-protected` is supplied:

```bash
jenkins-cli auth login --profile prod --protected
```

CSRF crumbs are enabled by default. Controllers that do not need them can opt out
with `JENKINS_USE_CRUMB=false` or `"useCrumb": false` in the profile.

The config directory holds the config file, logs, and update state. It is
`JENKINS_CLI_CONFIG_DIR` when set (an absolute path, used as-is), else
`$XDG_CONFIG_HOME/jenkins-cli` when `XDG_CONFIG_HOME` is set, else
`%APPDATA%\jenkins-cli` on Windows, else `~/.config/jenkins-cli`. `auth status`
and `--help` print the resolved path. The job cache lives in the platform cache
directory instead.

Each Jenkins request times out after 10 seconds and a failed connection is
retried once. For a slow controller, for example one behind a VPN, raise them per
run, per shell, or per profile. The flag beats the env var, which beats the
profile field:

| Setting           | Flag              | Env var              | Profile field        | Default |
| ----------------- | ----------------- | -------------------- | -------------------- | ------- |
| Request timeout   | `--timeout <dur>` | `JENKINS_TIMEOUT_MS` | `"timeoutMs": 30000` | `10s`   |
| Transport retries | `--retries <n>`   | `JENKINS_RETRIES`    | `"retries": 3`       | `1`     |

Durations use the same syntax as `wait --timeout`: `500ms`, `30s`, `2m`, `1h`,
or a bare number of milliseconds. Under `wait`, `--timeout` stays the overall
wait deadline, so set the request timeout there with `JENKINS_TIMEOUT_MS` or the
profile. Retries apply only to requests that are safe to repeat: triggering a
build, creating an item, and approving or aborting an input never retry, because
a lost response may hide a request that Jenkins already carried out.

`build --watch`, `wait`, and `logs --follow` ride out a Jenkins restart. While
Jenkins answers with HTTP 502, 503, or 504 or refuses the connection, they print
one notice and keep polling with backoff. The notice goes to stderr unless a
live terminal spinner shows it, so `--json` and `--jsonl` output stays valid.
After 10 minutes without an answer they stop watching with exit code `6`. They
do not cancel the build, which may finish while Jenkins is unavailable, so
check it with `status` once Jenkins is back.

## Scripts and agents

Use `--json` for structured output and `help --json` to discover supported
commands and options:

```bash
jenkins-cli help --json
jenkins-cli status --job api --json
jenkins-cli history --job api --limit 20 --json
jenkins-cli list --search api --limit 10 --json
jenkins-cli build api --branch main --watch --json
jenkins-cli logs --job api --build 42 --jsonl
```

`--json` disables prompts and writes one JSON document to stdout, with `ok`,
`command`, and `data` on success or `ok: false` and `error` on failure. Log
streaming uses `--jsonl` instead. Diagnostics go to stderr. When stdout is
not a terminal, log text, including `--jsonl` chunk text, leaves out
Jenkins' hidden console notes (`ESC[8mha:…ESC[0m`); chunk offsets still
count bytes of the raw Jenkins log.

A failure is `{ ok: false, error: { code, message, hints, details? } }`.
`hints` holds the same next steps the text output prints, and is `[]` when
there are none. `details` is present only for codes that carry structured
context. `JENKINS_HTTP_ERROR` carries the response status as `httpStatus`.
`JOB_AMBIGUOUS` and `JOB_NOT_FOUND` list the jobs the name could mean:

```json
{
  "ok": false,
  "error": {
    "code": "JOB_AMBIGUOUS",
    "message": "Job name is ambiguous for \"deploy\".",
    "hints": [
      "Options: team/deploy-api, team/deploy-web",
      "Pass `--job <exact name>` or `--job-url <url>`."
    ],
    "details": {
      "candidates": [
        {
          "name": "team/deploy-api",
          "url": "https://jenkins.example.com/job/team/job/deploy-api"
        },
        {
          "name": "team/deploy-web",
          "url": "https://jenkins.example.com/job/team/job/deploy-web"
        }
      ]
    }
  }
}
```

A `--jsonl` stream ends with `{ "type": "error", "error": { ... } }` carrying
the same `error` body.

`history --limit <n>` sets how many builds each page holds (default 5) and works
with `--offset`; with `--json` it returns up to `n` builds in one document.
Each build carries its result, duration, stages, failed stage, git checkouts
and commits, so one `history --json` call answers "what ran, did it pass, how
long, what shipped". Each checkout in `revisions[]` names the previous
build's commit of the same repo (`previousSha`) and says how Jenkins' commit
list relates to that range (`changesSincePrevious`): `listed` when Jenkins
listed exactly the new commits, `unlisted` when it missed some, as after a
branch switch (compare `previousSha..sha` on the git host), and `unchanged`.
The verdict is about Jenkins' list: the commit filters and the 20-commit cap
can still trim `changeSets`. `--no-changes` and `--no-stages` trim the output
and the requests; `--exclude-author`, `--repo` and the other commit filters
work on `history` and `changes` alike:

```bash
jenkins-cli history --job api --json --repo api-service --exclude-author release-bot
```

With an author or message filter the CLI asks Jenkins for up to 200 commits
per repo (or `--limit`, if higher), so matches past the first 20 are found;
without one the request is the same as before. When `changesTruncated` (or
`pagination.truncated`) is true, run `changes --build <n> --limit <more>`.
Jenkins lists a repo's commits oldest first and names no repo, so the CLI ties
a list to its checkout by the checkout's head commit. A list cut short at the
limit lacks it; then one more request fetches just the commit IDs of the
builds on the page, so the cut list keeps its repo and `--repo` keeps it.

`oldestRetainedBuild`, beside `data`, is the oldest build Jenkins still keeps;
history before it was discarded by the job's retention settings.
`list --limit <n>` prints or returns at most `n` jobs after `--search` and
`--active-only`.

`list` reads a job cache per controller, refreshed in the background once it is
older than 3h, so each job's `lastBuild` can be that old. `list --json` adds a
top-level `cachedAt`, the UTC time the jobs were fetched from Jenkins.
`list --refresh` fetches them first.

For text output without prompts, pass `--non-interactive`. Without a
terminal on stdin or stdout, as when a script or agent pipes the output,
every command except `auth` already runs that way. `auth` still needs
`--non-interactive` or `--quiet`, because there they also stand for consent:
`auth logout` deletes stored credentials without asking. Pipeline input
approval and abort also require `--yes` in non-interactive runs.

`--quiet` prints nothing except errors, which still go to stderr, so a script
can read the result from the exit code alone. It implies `--non-interactive`,
skips the background update check, and cannot be combined with `--json` or
`--jsonl`. Help and `--version` still print.

Color is used only on a terminal. `--no-color` or `NO_COLOR=1` turns it off;
`FORCE_COLOR=1` keeps it on when output is piped.

## Exit codes

For an error, the exit code is derived from the error `code` in `--json`
output, so both stay in step. When a watch ends, the exit code follows the
build result instead, which `--json` reports as `data.result` with `ok: true`.

| Exit  | Meaning                                                                                      | Example error codes                                            |
| ----- | -------------------------------------------------------------------------------------------- | -------------------------------------------------------------- |
| `0`   | Success                                                                                      |                                                                |
| `1`   | The build finished `FAILURE` under a watch, `lint` found errors, or another error            | `CANCEL_INCOMPLETE`, `UPDATE_FAILED`, `UNEXPECTED_ERROR`       |
| `2`   | Usage: invalid flags, arguments, or config file, or a request Jenkins rejected with HTTP 400 | `INVALID_USAGE`, `INVALID_BUILD_SELECTOR`, `CONFIG_INVALID`    |
| `3`   | Authentication: missing, unreadable, or rejected credentials                                 | `CREDENTIALS_MISSING`, `JENKINS_AUTH_ERROR`                    |
| `4`   | Not found: job, build, stage, queue item, input, artifact, or profile                        | `JOB_NOT_FOUND`, `BUILD_NOT_FOUND`, `JENKINS_NOT_FOUND`        |
| `5`   | A write was refused because the profile is read-only                                         | `PROFILE_PROTECTED`                                            |
| `6`   | Jenkins was unreachable, timed out, or returned an error or unexpected response              | `JENKINS_UNREACHABLE`, `JENKINS_TIMEOUT`, `JENKINS_HTTP_ERROR` |
| `7`   | The build finished `UNSTABLE` under a watch                                                  |                                                                |
| `8`   | The build, or its queue item, was aborted on Jenkins under a watch                           |                                                                |
| `9`   | The build finished `NOT_BUILT` under a watch                                                 |                                                                |
| `124` | `wait --timeout` elapsed before the build finished                                           |                                                                |
| `130` | Interrupted with Ctrl+C, or a prompt was cancelled                                           | `OPERATION_CANCELLED`                                          |

A watch is `build --watch`, `wait`, `replay --follow`, or `status --watch`
when it skips the interactive job menu (with `--non-interactive`, `--quiet`,
`--build`, `--build-url`, or no terminal).

The full list of error codes and their exit codes is in
[`src/error.rs`](src/error.rs) (`ErrorCode::exit_code`).

## Performance

Measured on `v2.0.0-rc.4` (Rust) against `v1.1.1`, the last TypeScript release.
Medians of 30 runs on a 4 vCPU AMD EPYC Linux VM against a local Jenkins
2.568.1, warm job cache, output to `/dev/null`. Wall time from `hyperfine -N
--warmup 3`, CPU time (user + sys) from `wait4()`, peak memory from
`/usr/bin/time -v`.

| Command                            | Wall time, TS → Rust  | CPU time, TS → Rust   | Peak memory, TS → Rust |
| ---------------------------------- | --------------------- | --------------------- | ---------------------- |
| `--version` (startup)              | 14.0 → 0.55 ms (26×)  | 15.1 → 0.48 ms (31×)  | 45.7 → 4.9 MiB         |
| `--help`                           | 57.2 → 1.79 ms (32×)  | 101.1 → 1.63 ms (62×) | 87.6 → 6.1 MiB         |
| `list --json` (cached, no network) | 24.8 → 2.20 ms (11×)  | 33.5 → 2.14 ms (16×)  | 62.2 → 8.2 MiB         |
| `status --job … --json`            | 36.3 → 5.84 ms (6.2×) | 48.7 → 3.25 ms (15×)  | 79.8 → 8.6 MiB         |
| `history --job … --json`           | 38.2 → 7.63 ms (5.0×) | 53.1 → 3.56 ms (15×)  | 78.6 → 8.6 MiB         |
| `logs --tail 200` (4.9 MB console) | 70.3 → 48.6 ms (1.4×) | 75.9 → 4.25 ms (18×)  | 84.3 → 9.6 MiB         |
| `auth status --json`               | 25.5 → 2.85 ms (8.9×) | 37.0 → 2.43 ms (15×)  | 67.3 → 8.5 MiB         |

The `v2.0.0` linux-x64 binary is 11.9 MB (was 120.3 MB in `v1.1.1`) and its
gzip tarball 5.0 MB (was 56.5 MB). Commands that call Jenkins gain less wall
time because most of it is spent waiting on the controller: `logs` takes 49 ms
but only 4 ms of CPU.

### Compressed responses

The CLI asks Jenkins for gzip-compressed responses. The job list that
`list --refresh` and the background cache refresh download shrinks 22–26×, which
matters most on a VPN or a remote controller. Medians of 12 runs of
`list --refresh --json` on a 4 vCPU Linux VM against a local Jenkins 2.568.1,
with synthetic jobs each built once; slower links simulated with Toxiproxy
(bandwidth limit and latency on responses).

| Measure                  | 344 jobs, plain → gzip | 5,044 jobs, plain → gzip |
| ------------------------ | ---------------------- | ------------------------ |
| Job list on the wire     | 143 → 6.4 KB (22×)     | 2,270 → 87 KB (26×)      |
| Local (loopback)         | 20 → 20 ms             | 96 → 103 ms              |
| 10 Mbit/s, 20 ms latency | 134 → 42 ms (3.2×)     | 1,867 → 136 ms (13.7×)   |
| 2 Mbit/s, 50 ms latency  | 594 → 71 ms (8.4×)     | 9,183 → 433 ms (21×)     |

On loopback, compressing costs Jenkins about what the smaller transfer saves.

## Diagnostics and privacy

Use `auth status` to diagnose credentials and `--debug` for API diagnostics.
Local logs are stored in the config directory as `error-YYYY-MM-DD.log` and
`api-YYYY-MM-DD.log` and retained for seven days. Active API tokens are masked,
but other error details can contain sensitive data. Review logs before sharing.

No usage analytics or automatic error reports are sent. Update and minimum-version
checks contact GitHub.

## Development

The CLI is written in Rust; rustup installs the toolchain pinned in
`rust-toolchain.toml`. The real-Jenkins test harness runs on
[Bun](https://bun.sh). Or open the repository in its dev container:

```bash
bun install
cargo run -- --help
bun run lint:rust
bun run test
bun run test:integration:jenkins
```

`lint:rust` checks formatting and clippy lints, and `test` runs `cargo test`.
The integration suite builds the release binary and exercises it against a
disposable Jenkins. See [Testing](docs/testing.md) for prerequisites and
focused suites.

See [Contributing](CONTRIBUTING.md) before opening a pull request, and
[Security](SECURITY.md) to report a vulnerability privately.

- [Homebrew publishing](docs/homebrew.md)
