---
name: jenkins-cli
description: >
  Operate Jenkins with the jenkins-cli binary: trigger builds, wait for them,
  read logs and test results, find why a build failed, rerun or cancel builds.
  Use when a task mentions Jenkins, a Jenkins job, build or pipeline, or a
  Jenkins URL.
---

# jenkins-cli

Install: `curl -fsSL https://raw.githubusercontent.com/jatinbansal1998/jenkins-cli/main/install | bash`
or `brew install jatinbansal1998/tap/jenkins-cli`.

## Rules

- Pass `--json` (or `--jsonl` for `logs`). The result is one document:
  `{ok, command, data}` or `{ok: false, error: {code, message, hints, details?}}`.
  Follow `error.hints` before trying anything else.
- Credentials: run `jenkins-cli auth status --json` first. If it fails with
  `CREDENTIALS_MISSING`, ask the user to run `jenkins-cli auth login`. Never
  put a token on the command line.
- Use the exact job name from `list --search <text> --json` or a `--job-url`.
  `JOB_AMBIGUOUS` lists the candidates in `error.details.candidates`.
- Writes (`build`, `cancel`, `rerun`, `replay`, `input approve`, `config --apply`,
  `create`) change the controller. Do them only when the user asked. If a
  build trigger fails with a timeout, check `status` before triggering again:
  the build may already be queued.
- `PROFILE_PROTECTED` (exit 5) means the user marked the profile read-only.
  Ask before adding `--confirm-protected`.
- Run `jenkins-cli help --json` for every command and flag.

## Recipes

```bash
# What ran, did it pass, which stage failed, which commits shipped
jenkins-cli history --job api --limit 10 --json

# Why did the last build fail
jenkins-cli logs --job api --failed --plain
jenkins-cli tests --job api --failed --json

# Search a log without reading all of it
jenkins-cli logs --job api --build 42 --grep 'ERROR|Exception' --context 3 --plain

# Trigger a build and wait for the result (exit code follows the build result)
jenkins-cli build api --branch main --param ENV=staging --watch --json

# Rerun the last failed build
jenkins-cli rerun api --json

# Check a Declarative Jenkinsfile before pushing it (exit 1: errors, with line and column when Jenkins gives them)
jenkins-cli lint Jenkinsfile --json
```

`--build` takes a number or `lastSuccessful`, `lastStable`, `lastFailed`,
`lastCompleted`. Without it, commands use the latest build.

## Exit codes

`0` ok · `1` build `FAILURE`, `lint` errors, or other error · `2` usage · `3` auth ·
`4` not found · `5` protected profile · `6` Jenkins unreachable or HTTP error ·
`7` `UNSTABLE` · `8` aborted · `9` `NOT_BUILT` · `124` `wait --timeout` elapsed.
