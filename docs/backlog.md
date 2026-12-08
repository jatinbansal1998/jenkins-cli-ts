# Backlog: audit findings

Audit date: 2026-09-29, at v1.0.0-rc.1. Read-only code review plus a few
measurements of the built binary. Performance gains are estimates from reading
code unless marked "measured".

How to read this file:

- Every item has three parts. **Today** says what the code does now, with the
  file and line to look at. **Why it matters** says who feels it and how.
  **Do** says the concrete change.
- Items are grouped by area and ranked inside each group. P = performance,
  F = feature, H = hygiene (CI, tests, docs, repo).
- Delete items once they ship; git history keeps them. If an item turns out
  to be wrong or not worth doing, move it to a "Rejected" section at the
  bottom with a one-line reason.

## Measured baseline (Linux x64, `dist/jenkins-cli`)

| Command                                 | Time  | RSS  |
| --------------------------------------- | ----- | ---- |
| `--version`                             | 0.09s | 48MB |
| `--help`                                | 0.24s | 89MB |
| `auth current` warm                     | 0.12s | 60MB |
| `auth current` cold (hourly GitHub hit) | 0.60s | 60MB |
| Unit suite, 1021 tests / 97 files       | 82s   |      |
| Binary size                             | 89MB  |      |

Startup is fast enough and not the problem. The cost users feel is in how many
HTTP requests each command sends to Jenkins, and how often the local job-cache
file is read and rewritten. Most of the perf list below is one of those two.

## Performance

### Job list and picker

- [ ] **P6. The interactive job picker re-ranks every job about 3 times per
      keypress, including arrow keys.** - Today: `job-picker.ts:52-66` passes `options` to clack as a function.
      clack's `get options()` calls it on every access: in the key handler
      (every key, including up/down), in the input handler, and in render.
      Each call runs `rankJobs`, which normalizes every candidate string
      (two regex replaces), splits tokens and does the fuzzy match. - Why it matters: with thousands of jobs, typing in the picker lags and
      arrow-key navigation stutters. - Do: pre-normalize candidates and tokens once per jobs array (a
      `WeakMap` keyed on the array). Memoize the last query and its result so
      repeated calls with the same input are free. For an empty query return
      only the top `maxItems` preferred jobs instead of mapping all N.

- [ ] **P10. `listRunningBuilds` walks the entire job tree to find a handful
      of running builds.** - Today: `client.ts:160-190` fetches the depth-3 nested tree of every
      job, plus extra requests for deeper folders, then filters for
      `building`. - Why it matters: `run` gets slower in proportion to how many jobs the
      controller has, not how many builds are running. - Do: query executors instead:
      `computer/api/json?tree=computer[executors[currentExecutable[url,number,building,fullDisplayName,timestamp]],oneOffExecutors[currentExecutable[...]]]`.
      Cost then scales with executors. Pipeline builds appear under
      `oneOffExecutors`.

- [ ] **P13. Folders deeper than `folderDepth` are fetched one at a time.** - Today: `collectFolderItems` (`client.ts:211`) `await`s each folder's
      request inside a loop. - Why it matters: deep folder trees on a slow controller take the sum of
      all latencies during `list --refresh`. - Do: gather the unexpanded folders at each level and fetch them with
      capped concurrency (~6).

### Logs

- [ ] **P9. The interactive `logs` build picker fetches pipeline details for
      10 builds and shows none of it.** - Today: `logs.ts:285-289` calls `listBuildHistory(limit 10)`. That
      method (`client.ts:484-495`) also calls `wfapi/describe` per build, and
      a stage-node fetch for failed ones. `formatInteractiveBuildLabel`
      (`logs.ts:938-945`) only displays number, result and building. - Why it matters: 10-20 wasted requests before the picker appears. - Do: add an `enrich: false` option to `listBuildHistory`, or a separate
      method that runs only the `builds[...]{0,10}` tree query.

- [ ] **P19. Pipeline graph building has quadratic loops.** - Today: `pipeline-logs.ts:223` uses `graph.find` for every added node.
      `isDescendantOf` (`:342-361`) rebuilds a `byId` map for every node
      inside the filter at `:61-69`, and uses `pending.shift()`. - Why it matters: only noticeable on pipelines with hundreds of steps. - Do: build one `Map` at the start and reuse it.

### HTTP client

- [ ] **P18. Debug logging does string work even when debug is off; log
      pruning runs on every exit.** - Today: `logApiRequest`, `logApiResponse`, `logApiError`
      (`logger.ts:216-257`) build a timestamp and format headers before
      `logBlock` checks `debugMode`. `pruneOldLogs` (`logger.ts:102-135`)
      does a sync `readdirSync` plus `statSync` on every exit
      (`index.ts:309`). - Why it matters: small per-request overhead on every HTTP call. - Do: early-return when debug is off. Prune once a day using a stamp
      file or the mtime of today's log.

### Startup and commands

- [ ] **P7 (rest). The keychain backend is detected on every token read.** - Today: the token is read lazily (P7, shipped), but `cross-keychain`
      still probes every backend on first use. - Why it matters: commands that reach Jenkins pay the detection cost each
      run. - Do: pick the platform backend with
      `useBackend("native-linux" | "native-macos" | "native-windows")` and
      fall back to detection only if that fails.

- [ ] **P14 (rest). `status` records recent jobs one at a time.** - Today: statuses are read 6 in flight (P14, shipped), but `status.ts:139`
      awaits `recordRecentJob` per target. - Why it matters: each selected job adds a cache read and write in
      series. - Do: record all picked jobs in one cache write.

### Tests

- [ ] **P16. The unit suite takes 82s for 1021 tests.** - Today: measured with `bun run test`. Not profiled yet. Suspects are
      real sleeps, the compiled-CLI spawns in `compiled-cli.test.ts`, and the
      integration harness tests. - Why it matters: slow local feedback and slow CI. - Do: run `bun test --isolate` per file with timing, list the top 10
      slowest, and attack those.

### Already good, do not re-recommend

`tree=` on every JSON query. History uses `{offset,end}` ranges. One nested
depth-3 query lists jobs. Log streaming uses `start` offsets and reads
`X-Text-Size` / `X-More-Data` correctly. Crumbs are cached per client with one
retry on 403. Non-idempotent POSTs never retry. Artifacts stream to disk with
backpressure. The stale job cache is refreshed by a detached background process
under a lock with a 24h TTL. `--grep` is compiled once. Bun keep-alive and gzip
are untouched.

## Features

Context: open roadmap issue #120 is 6 of 7 done. Its body still shows unticked
boxes for `tests` and `changes` although #123 and #124 are closed. `plans/` is
empty. There are no TODO or FIXME comments in source.

### High value

- [ ] **F1. Shell completion for bash, zsh and fish.** - Today: no `.completion()` call in `src/index.ts` or `src/cli/*`, no
      `completion` command. Issue #126, the only open roadmap item. - Why it matters: users type job names, profile names and option names
      by hand or from `--help`. Completion is the most requested feature of
      any CLI. - Do: `jenkins-cli completion bash|zsh|fish` prints a script;
      `completion check <shell>` diagnoses installation. Complete commands,
      nested `auth` and `input` subcommands, options, enum values and local
      profile names. Never contact Jenkins or read the keychain during
      completion.

- [ ] **F5. File parameters are not supported.** - Today: `triggerBuild` (`client.ts:1259`) sends `URLSearchParams` only.
      There is no `FileParameterDefinition` handling in `job-parameters.ts`
      or `interactive-job-parameters.ts`. - Why it matters: jobs with a file parameter cannot be triggered from the
      CLI at all. - Do: detect file parameters and send `multipart/form-data` with the
      file and the `json` field Jenkins expects.

- [ ] **F6. Pipeline `input` steps with parameters cannot be approved.** - Today: `assertParameterlessApproval` (`input.ts:586`) rejects any input
      that takes parameters with `INPUT_PARAMETERS_UNSUPPORTED`. Listed as a
      non-goal in #127. - Why it matters: approval gates that ask "which environment?" are
      common, and the CLI sends the user back to the browser for them. - Do: prompt for the parameters (or accept `--param`), and submit them
      through `wfapi/inputSubmit`.

- [ ] **F8. No TLS or proxy options, and the ones Bun already honors are
      undocumented.** - Today: no `--insecure`, `--ca-cert` or proxy flags. Bun's `fetch`
      honors `HTTPS_PROXY` and `NODE_EXTRA_CA_CERTS`, but nothing in the
      README says so. - Why it matters: corporate Jenkins behind a private CA or a proxy is
      the normal case, and users cannot tell whether it is supported. - Do: document the two env vars now. Add `--ca-cert` and `--insecure`
      (with a loud warning) as profile fields.

- [ ] **F12. No `open` command.** - Today: only `run` opens a browser
      (`register-operations-commands.ts:1091`). - Why it matters: "open this build in the browser" is a two-second task
      that today requires copying a URL. - Do: `jenkins-cli open --job X [--build N]` using the existing browser
      helper.

- [ ] **F13. `tests` cannot compare with the previous build.** - Today: `src/commands/tests.ts` shows one build only. - Why it matters: "which tests started failing in this build" is the
      actual question. - Do: add `--diff` that fetches the previous completed build's report
      and shows newly failed, newly fixed.

- [ ] **F14. No force-kill for stuck builds.** - Today: only `<build>/stop` (`client.ts:917`). Jenkins also offers
      `/term` and `/kill` for pipelines that ignore stop. - Why it matters: a hung pipeline cannot be killed from the CLI. - Do: `cancel --force` escalates stop, then term, then kill.

### Windows

- [ ] **F15.** The `install` script refuses Windows and there is no
      `install.ps1`, winget or scoop manifest. Users download the exe by hand.
- [ ] **F16.** `update` is a no-op on Windows (`update.ts:355`, "not yet
      perfectly supported").
- [ ] **F17.** No Windows arm64 binary in `release.yml`.
- [ ] **F18.** CI skips `compiled-cli.test.ts` on Windows (`ci.yml`), so the
      Windows binary is never exercised end to end.

### Deliberately deferred (per #120, leave unless asked)

Job enable/disable/delete/rename, node online/offline,
credentials management, plugin install, script console, safe-restart and
quiet-down, restart-from-stage, views, fingerprints, artifact
upload, bearer/OIDC/mTLS auth.

## Hygiene: CI, tests, docs, repo

- [ ] **H1. No coverage threshold.** - Today: `bunfig.toml` has no `coverageThreshold`. `verify` generates
      coverage but never fails on it. - Do: set a floor at the current number and raise it over time.

- [ ] **H2. CodeQL does not gate PRs.** - Today: `codeql.yml` runs weekly and on manual dispatch only. - Do: add `pull_request` trigger.

- [ ] **H3. No automated dependency updates.** - Today: no `.github/dependabot.yml` or Renovate config. - Do: add Dependabot for npm and GitHub Actions, weekly.

- [ ] **H4. CI matrix is x64 only.** - Today: arm64 binaries are only built at release, never tested. - Do: add an arm64 runner to `ci.yml` for at least the compiled-CLI test.

- [ ] **H5. Integration tests run one Jenkins version.** - Today: a single `jenkins:lts-jdk21` image with pinned
      `tests/integration/jenkins/plugins.txt`. - Do: add one older LTS to the matrix so API regressions show up.

- [ ] **H7. Load tests have no baseline.** - Today: `jenkins-load.yml` is `workflow_dispatch`, ubuntu only, and
      nothing compares results across runs. - Do: store the numbers as a workflow artifact and diff against the
      previous run.

- [ ] **H9. JSON output shapes are undocumented.** - Today: discoverable only through `help --json`. No page for the
      config file fields or the env vars either. - Do: a `docs/json-output.md` and `docs/configuration.md`.

- [ ] **H10. TUI state diagrams can drift from code.** - Today: `docs/tui-state-diagrams.md` is hand-maintained from
      `src/flows/definition.ts` with no check. - Do: generate it from the definition in a script and diff in CI.

- [ ] **H11. Expected user errors are logged as errors.** - Today: `auth current` with no config writes a "Missing JENKINS_URL"
      stack trace to `~/.config/jenkins-cli/error-*.log` on every run.
      Measured. - Why it matters: the error log fills with noise and a real crash is
      hard to find. - Do: only log unexpected errors (not `CliError` with a known code).

- [ ] **H12. Issue #120 body is stale.** - Today: shows unticked boxes for `tests` and `changes`, both shipped. - Do: edit the issue.

## Suggested order

1. F1 (completion).
2. H11, H1 as cheap hygiene wins.
