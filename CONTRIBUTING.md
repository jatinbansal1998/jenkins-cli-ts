# Contributing

Thanks for helping improve Jenkins CLI. This page covers what a change needs
before it can merge.

## Stable contract

Exit codes and `--json` / `--jsonl` output shapes are frozen: scripts and
agents depend on them. Do not rename, remove, or change the meaning of an exit
code, error `code`, or JSON field. If a change truly needs to, open an issue
first.

## Setup

The CLI is a Rust crate; `rust-toolchain.toml` pins the toolchain, and rustup
installs it on first use. The real-Jenkins test harness is TypeScript on
[Bun](https://bun.sh), at the version pinned in `package.json`. Follow the
[Development](README.md#development) section of the README to install, run,
and build. [Testing](docs/testing.md) lists the prerequisites for the
integration suites.

## Checks

Both gates must pass locally before you open a pull request:

```bash
bun run lint:rust
bun run test
bun run test:integration:jenkins
```

- `lint:rust` runs `cargo fmt --check` and `cargo clippy` with warnings as
  errors; `test` runs `cargo test`, bounded. If you change the TypeScript
  harness, also run `bun run format:check`, `bun run lint`,
  `bun run typecheck` and `bun run test:harness`.
- `test:integration:jenkins` builds `target/release/jenkins-cli` and runs it against a
  disposable Jenkins controller. A change to Jenkins-facing behaviour must add
  or update a scenario in one of the `tests/integration/jenkins*.test.ts`
  suites. Use only the
  synthetic jobs and credentials of the disposable controller, never a real
  one.

## Harness tests

Run the harness tests with `bun run test:harness`, and follow the Bun mock
rules in [AGENTS.md](AGENTS.md#harness-tests-bun).

## Branches and pull requests

- Work on a branch, never directly on `main`, and open the pull request against
  `main`.
- Use [Conventional Commits](https://www.conventionalcommits.org/) for commit
  messages and pull request titles, for example `fix(logs): ...` or
  `docs: ...`.
- Start the description with why the change is needed, then what changed and
  how you tested it. Show output before and after when behaviour changes.
- CI must be green before merge, including the real-Jenkins integration job.
- Keep a pull request to one change. Note unrelated problems in the description
  instead of fixing them in the same diff.
