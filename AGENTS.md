## Invariants and traps

- The real-Jenkins harness (`tests/integration/`, `scripts/*.ts`,
  `tests/*.test.ts`) stays TypeScript on Bun (not Node); the CLI itself is Rust
  at the repo root.
- All CLI output goes through `src/output.rs` (clippy rejects direct
  stdout/stderr writes elsewhere).
- **Fixtures (never hand-edit recordings):**
  - `tests/fixtures/cli-golden/`: update intentional help/command-tree changes
    with `UPDATE_GOLDENS=1 cargo test --test help_golden` and mention it in the
    PR.
  - `tests/fixtures/jenkins-recorded/`: rerecord with `JENKINS_RECORD_FIXTURES=1`
    via `tests/integration/jenkins-recordings.test.ts`.
  - `tests/fixtures/github-recorded/`: rerecord with
    `bun scripts/record-github-fixtures.ts`.

## Jenkins API writes

- Send non-idempotent POSTs (trigger build, create item, approve/abort input)
  with `WriteKind::NonIdempotent` (`src/jenkins/http.rs`) — never
  transport-retry them, because Jenkins may have already committed before a lost
  response.
- Send idempotent writes (cancel queue item, stop build, `config.xml`) with
  `WriteKind::Idempotent`; 403 crumb retries are always safe.
- When a write response omits the created build/queue ID, match against
  baselines captured before the write (last build number and highest queue ID)
  across both builds and queue, and test that pre-existing matches are ignored.

## Real Jenkins and bounded runs

- Run tests through `package.json` scripts (or
  `bun scripts/run-bounded.ts --minutes 5 --memory 4G -- <cmd>`), not bare
  `cargo test` / `bun test`, for wall-clock and Linux memory caps. After killing
  an integration run, check `docker ps` for leftover `jenkins-cli-integration-*`
  containers.
- Every Jenkins-facing behavior change needs a synthetic scenario in
  `tests/integration/jenkins*.test.ts` (and `tests/integration/jenkins/init.groovy`
  if needed). Register any new suite file in `INTEGRATION_SHARDS` in
  `scripts/test-jenkins-integration.ts` or CI will silently skip it.
- `jenkins.test.ts` asserts an idle queue and executor near its top: scenarios
  that leave builds queued/running or restart Jenkins must go last in their
  shard. Compare against build numbers read inside the scenario itself.
- Run `bun run test:integration:jenkins` against the disposable controller
  (`--shard <n>` for faster iteration; all shards before publishing). Never
  target a production controller.

## Harness tests (Bun)

- Always run via `bun run test:harness` (`--isolate`); bare `bun test` leaks
  mocks across files.
- `mock.module` mutates modules in place and `mock.restore()` does not revert
  it; avoid `mock.restore()` in `afterEach` (use `afterAll` if needed).
- Recreate `spyOn` spies in `beforeEach` (not module scope) and call
  `mockRestore()` in `afterEach`.
