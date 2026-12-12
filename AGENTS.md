## Reporting style

- When reporting information to me, be extremely concise. Sacrifice grammar for the sake of concision.

## Simplify before you add

- Before writing new code, read the code it will touch and ask whether the change
  fits an existing path. Prefer modifying/extending an existing flow over adding a
  parallel one. If the existing shape fights the change, refactor it first, then
  implement: two small steps, not one complicated one.
- Do not introduce an interface, adapter, wrapper, or config toggle for a single
  implementation or a single call site. Add the seam when the second implementation
  actually arrives.
- When new code replaces old behavior, delete the old path in the SAME change,
  including its config keys, dependencies, CI steps, dashboard panels, test
  fixtures, and docs. If the old path must survive temporarily (migration,
  dark launch), say so explicitly in the PR/summary and leave a dated removal note
  in the code so it can't silently become permanent.
- After your change, sweep what it orphaned: unused methods/constants/overloads,
  imports, properties nobody reads, test helpers with no callers. Delete them now;
  they are cheapest to remove while the context is loaded.
- Fix a bug or cruft in code you touch when the fix is small and certain, and say
  so; list anything bigger in your summary instead of fixing it inline.
- If you need a paragraph to justify a workaround, the code is wrong. Fix the code.

## Layout

- The CLI is one Rust crate at the repo root: `Cargo.toml`, `src/`, and
  `tests/*.rs` (tests that run the built binary or the lib). The toolchain is
  pinned by `rust-toolchain.toml`.
- The real-Jenkins harness stays TypeScript on Bun: `tests/integration/`,
  `scripts/*.ts` and their tests in `tests/*.test.ts`. Cargo only treats
  top-level `tests/*.rs` as test crates, so the two share `tests/`.
- For harness code, use Bun, not Node: `bun <file>`, `bun test`,
  `bun install`, `bun run <script>`, `bunx`, `Bun.file` and `Bun.$`.

## Rust code

- Output goes through `src/output.rs` only; clippy rejects `println!`,
  `eprintln!`, `io::stdout()` and `io::stderr()` anywhere else.
- `tests/fixtures/cli-golden/` holds CLI goldens (help text, `help --json`,
  usage errors, exit codes, config migration, and 1.x keychain accounts). Run
  `UPDATE_GOLDENS=1 cargo test --test help_golden` after intentional help or
  command-tree changes, and say so in the PR.
- `tests/fixtures/jenkins-recorded/` holds responses recorded from the
  disposable controller by `tests/integration/jenkins-recordings.test.ts`
  (`JENKINS_RECORD_FIXTURES=1` rewrites them). Never hand-edit a recording.
- `tests/fixtures/github-recorded/` holds GitHub release API responses
  recorded by `bun scripts/record-github-fixtures.ts`. Same rule.

## Jenkins API writes

- Never transport-retry a non-idempotent POST. Triggering a build or creating
  an item commits on the server even when the response is lost in transit, so
  a retry double-commits (two builds) or misreports success as a duplicate-name
  error. Send these with `WriteKind::NonIdempotent` (`src/jenkins/http.rs`),
  which never retries.
- Idempotent writes (cancel queue item, stop build, config.xml) use
  `WriteKind::Idempotent` and keep the transport retry. The crumb retry on 403 is always safe: a 403 means Jenkins rejected
  the request, so nothing was committed.
- When a write's response does not name what it created (a replay, or a
  build trigger without a queue `Location`), find the result by baselines
  captured before the write: the job's last build number and the highest
  queue id. Apply the baseline to every place you look, builds and queue
  alike, and give each place a test with a pre-existing match that must be
  ignored.

## Validation

After making all changes, always ask to run:

- `bun run lint:rust` (`cargo fmt --check` and
  `cargo clippy --all-targets -- -D warnings`)
- `bun run test` (`cargo test`, bounded)
- `bun run format`, `bun run lint`, `bun run typecheck` and
  `bun run test:harness` when you touch the TypeScript harness
- `bun run build` (`cargo build --release`) if the change affects the binary

Report any failures — do not claim work is validated if these fail.

## Bounded test runs

- Run tests through the package scripts (`bun run test`,
  `bun run test:harness`, `bun run test:integration:jenkins`,
  `bun run test:mutation:jenkins`, ...). They go through
  `scripts/run-bounded.ts`, which stops the run after a time limit and, on
  Linux with a systemd user session, caps its memory with swap off. A bare
  `cargo test`, `bun test` or `bun scripts/test-jenkins-integration.ts` has
  neither.
- Any loop that runs tests, mutation testing included, must wrap each run in
  a timeout. Use `bun scripts/run-bounded.ts --minutes 5 --memory 4G -- cargo
  test --test cli_cases`, which works on every platform and also caps memory,
  or GNU `timeout -k 10s 300s cargo test --test cli_cases`. A per-test timeout
  is not enough: a test stuck in a loop never yields to the timer that
  enforces it.
- Nothing may be left running in the background. Let each run finish or kill
  it before starting the next. After killing an integration run, check
  `docker ps` for a leftover `jenkins-cli-integration-*` container.

## Real Jenkins validation

Every implementation that changes Jenkins-facing behavior must add or update a
synthetic scenario in one of the `tests/integration/jenkins*.test.ts` suites
and, when fixture configuration is needed, `tests/integration/jenkins/init.groovy`.
A new suite file must be added to `INTEGRATION_SHARDS` in
`scripts/test-jenkins-integration.ts` or it never runs.

Each shard runs as its own CI job against its own controller, so placement sets
both correctness and wall-clock time:

- Put a scenario in the suite that matches its topic; when two fit, pick the
  shard with less test time so the CI jobs stay balanced.
- `jenkins.test.ts` checks for an idle queue and executor near its top. A
  scenario that leaves builds queued or running, or restarts Jenkins, goes
  last in its shard, never ahead of other scenarios.
- No scenario may depend on Jenkins state another scenario created; compare
  against build numbers read inside the scenario itself.

- Run `bun run test:integration:jenkins`; it must build and exercise
  `target/release/jenkins-cli` against the disposable `jenkins/jenkins:lts-jdk21`
  controller. Unit tests or a successful compile are not substitutes.
  `--shard <n>` runs one shard for a faster loop; run every shard before
  publishing.
- Use only synthetic disposable-controller jobs and credentials. Never target a
  production Jenkins controller.
- Keep `test:integration:jenkins` in both pull-request and post-merge GitHub
  Actions workflows so the same real-controller scenario runs in CI.
- Report the local integration result and the exact GitHub Actions run when
  changes are published.

## Harness tests (Bun)

Run them with `bun run test:harness`, which passes `--isolate` so every file
gets a fresh global object and module registry. A bare `bun test` shares one
process across every file, so mocks leak between them.

- `mock.module` mutates the module object in place and `mock.restore()` does
  not revert it, so avoid `mock.restore()` in `afterEach`. Use `afterAll` if
  cleanup is needed.
- Recreate `spyOn` spies in `beforeEach`, not at module level, and call
  `mockRestore()` in `afterEach`.
