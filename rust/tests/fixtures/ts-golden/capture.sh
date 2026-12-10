#!/usr/bin/env bash
# Regenerates the TS goldens the Rust port is checked against. Run from the
# repo root while src/ (TS) still exists:
#   bash rust/tests/fixtures/ts-golden/capture.sh
# The fixed config and cache dirs keep the help epilog identical on every run;
# the Rust tests set the same environment.
# Linux only: macOS ignores XDG_CACHE_HOME, so the help epilog would name a
# different cache dir, and the narrow-terminal capture needs util-linux
# `script`.
set -euo pipefail
if [ "$(uname -s)" != "Linux" ]; then
  echo "capture.sh must run on Linux; see the comment at the top." >&2
  exit 1
fi
out="rust/tests/fixtures/ts-golden"
root="/tmp/jcli-golden"
rm -rf "$root"
mkdir -p "$root/config" "$root/cache" "$root/home"
now="$(date -u +%Y-%m-%dT%H:%M:%S.000Z)"
# A fresh check time stops the CLI from starting update or policy workers.
printf '{"lastCheckedAt":"%s","minAllowedFetchedAt":"%s"}\n' "$now" "$now" >"$root/config/update-state.json"

# One entry per invocation: args, exit code, stdout, stderr.
env -i PATH="$PATH" HOME="$root/home" GOLDEN_ROOT="$root" bun -e '
const root = process.env.GOLDEN_ROOT;
const helpPaths = ["auth", "auth login", "auth status", "auth list", "auth use",
  "auth current", "auth rename", "auth logout", "list", "params", "config",
  "create", "build", "status", "history", "wait", "logs", "tests", "changes",
  "artifacts", "run", "cancel", "queue", "nodes", "rerun", "replay", "input",
  "input list", "input approve", "input abort", "update", "help"];
const cases = [
  ["help-json", ["help", "--json"]],
  ["help-full", ["help", "--full"]],
  ["help", ["help"]],
  ["root-help", ["--help"]],
  ["version", ["--version"]],
  ["version-short", ["-v"]],
  ...helpPaths.map((p) => [`help-${p.replaceAll(" ", "-")}`, [...p.split(" "), "--help"]]),
  ["unknown-flag", ["list", "--bogus"]],
  ["unknown-flag-json", ["list", "--bogus", "--json"]],
  ["unknown-flags", ["list", "--bogus", "--other=1"]],
  ["unknown-command", ["frobnicate"]],
  ["unknown-short", ["status", "-x"]],
  ["unknown-positional", ["status", "a", "b"]],
  ["missing-value", ["list", "--limit"]],
  ["missing-positional", ["auth", "use"]],
  ["missing-subcommand", ["auth"]],
  ["missing-input-subcommand", ["input"]],
  ["conflicting-stage", ["logs", "--stage", "a", "--stage-id", "b"]],
  ["quiet-json", ["status", "--quiet", "--json"]],
  ["jsonl-unsupported", ["status", "--jsonl"]],
  ["json-unsupported", ["logs", "--json"]],
  ["json-unsupported-login", ["auth", "login", "--json"]],
  ["help-jsonl", ["help", "--jsonl"]],
  ["help-extra-word", ["help", "status"]],
  ["help-extra-words", ["help", "status", "list"]],
  ["help-full-extra-word", ["help", "--full", "status"]],
  ["auth-unknown-flag", ["auth", "--bogus"]],
  ["input-unknown-flag", ["input", "--bogus"]],
  ["unknown-dashed-flag", ["list", "--bo-gus"]],
  ["unknown-upper-dashed-flag", ["list", "--BO-GUS"]],
  ["unknown-flag-before-dashdash", ["list", "--bogus", "--", "x"]],
  ["surplus-positional-before-dashdash", ["status", "a", "b", "--", "c"]],
  ["positional-after-dashdash", ["auth", "use", "--", "name"]],
  ["explicit-false-version", ["-v", "false", "--bogus"]],
  ["explicit-false-version-inline", ["-v=false", "--bogus"]],
  // TS parses these and stops at the missing credentials (exit 3).
  ["accepted-explicit-false-json", ["list", "--json=false"]],
  ["accepted-explicit-true-json", ["list", "--json", "true"]],
  ["accepted-explicit-false-version", ["list", "-v", "false"]],
  ["accepted-negative-number", ["list", "--folder-depth", "-1"]],
  ["accepted-negative-limit", ["history", "api", "--limit", "-5"]],
  ["accepted-words-after-dashdash", ["list", "--", "x"]],
  // A trailing `help` word shows the help of the command before it.
  ["trailing-help", ["status", "help"]],
  ["trailing-help-after-surplus", ["status", "a", "b", "help"]],
  ["trailing-help-before-flag", ["list", "help", "--bogus"]],
];
const result = [];
for (const [name, args] of cases) {
  const proc = Bun.spawnSync(["bun", "run", "src/index.ts", ...args], {
    env: {
      PATH: process.env.PATH, HOME: `${root}/home`, NO_COLOR: "1",
      TS_KEYRING_BACKEND: "null", JENKINS_CLI_CONFIG_DIR: `${root}/config`,
      XDG_CACHE_HOME: `${root}/cache`,
    },
  });
  result.push({ name, args, exit: proc.exitCode,
    stdout: proc.stdout.toString(), stderr: proc.stderr.toString() });
}
await Bun.write("rust/tests/fixtures/ts-golden/cli-cases.json", JSON.stringify(result, null, 2) + "\n");
'

# Keychain account vectors: [profile, url] -> account.
bun -e '
import { buildSecureStoreAccount } from "./src/secure-store";
const pairs = [
  ["default", "https://jenkins.example.com"],
  ["work", "https://jenkins.example.com/"],
  ["", "https://jenkins.example.com/jenkins/"],
  ["  spaced  ", "http://localhost:8080"],
  ["prod \"quoted\" \\ back", "https://ci.example.com/a/b?x=1"],
  ["ünïcödé-プロファイル", "https://JENKINS.Example.COM:443/path//"],
  ["emoji 🚀", "https://jenkins.example.com:8443/ci"],
  ["tab\tand\nnewline", "https://user@jenkins.example.com/"],
  ["ctl\u0001\u001f", "https://bücher.example/jenkins"],
  // JS trim keeps U+0085 and strips U+FEFF; Rust trim does the opposite.
  ["\u0085nel", "https://jenkins.example.com"],
  ["\ufeffbom\ufeff", "https://jenkins.example.com"],
];
const vectors = pairs.map(([profile, url]) => ({ profile, url, account: buildSecureStoreAccount(profile, url) }));
console.log(JSON.stringify(vectors, null, 2));
' >"$out/keychain-accounts.json"

# Legacy flat config and the v2 file the CLI rewrites it to.
mkdir -p "$out/config"
cat >"$root/config/jenkins-cli-config.json" <<'JSON'
{
  "JENKINS_URL": "https://jenkins.example.com/",
  "accountName": "legacy-user",
  "apiToken": "legacy-token",
  "jenkinsBranchParam": "GIT_BRANCH",
  "JENKINS_USE_CRUMB": false,
  "folderDepth": 4.7,
  "timeoutMs": 30000,
  "retries": 0,
  "JENKINS_DEBUG": "1"
}
JSON
cp "$root/config/jenkins-cli-config.json" "$out/config/legacy-flat.json"
env -i PATH="$PATH" HOME="$root/home" JENKINS_CLI_CONFIG_DIR="$root/config" bun -e '
import { readConfigSync } from "./src/config";
import { loadEnv } from "./src/env";
loadEnv(readConfigSync());
' >/dev/null
cp "$root/config/jenkins-cli-config.json" "$out/config/legacy-flat.migrated.json"

# Profile names as TS reads them: integer-like keys first, ascending, and
# names that trim to the same key overwrite the earlier one.
cat >"$out/config/profile-order.json" <<'JSON'
{
  "profiles": {
    "b": { "jenkinsUrl": "https://b", "jenkinsUser": "u", "jenkinsApiToken": "t" },
    "10": { "jenkinsUrl": "https://10", "jenkinsUser": "u", "jenkinsApiToken": "t" },
    " 2": { "jenkinsUrl": "https://space-2", "jenkinsUser": "u", "jenkinsApiToken": "t" },
    "2": { "jenkinsUrl": "https://2", "jenkinsUser": "u", "jenkinsApiToken": "t" },
    "01": { "jenkinsUrl": "https://01", "jenkinsUser": "u", "jenkinsApiToken": "t" },
    "4294967295": { "jenkinsUrl": "https://max", "jenkinsUser": "u", "jenkinsApiToken": "t" },
    "a": { "jenkinsUrl": "https://a", "jenkinsUser": "u", "jenkinsApiToken": "t" },
    "\u0085nel": { "jenkinsUrl": "https://nel", "jenkinsUser": "u", "jenkinsApiToken": "t" },
    "\ufeffbom": { "jenkinsUrl": "https://bom", "jenkinsUser": "u", "jenkinsApiToken": "t" }
  }
}
JSON
cp "$out/config/profile-order.json" "$root/config/jenkins-cli-config.json"
env -i PATH="$PATH" HOME="$root/home" JENKINS_CLI_CONFIG_DIR="$root/config" bun -e '
import { readConfigSync, resolveDefaultProfileName } from "./src/config";
const { config } = readConfigSync();
const profiles = Object.entries(config.profiles).map(([name, profile]) => [name, profile.jenkinsUrl]);
console.log(JSON.stringify({ profiles, defaultProfile: resolveDefaultProfileName(config) }, null, 2));
' >"$out/config/profile-order.resolved.json"

# The exit code of every error code. The list of codes is read from the
# table's source; each exit code comes from the TS function itself.
bun -e '
import { readFileSync } from "node:fs";
import { CliError } from "./src/cli";
import { exitCodeFor } from "./src/error-codes";
const source = readFileSync("src/error-codes.ts", "utf8");
const table = source.slice(source.indexOf("const ERROR_EXIT_CODES = {"), source.indexOf("} as const satisfies"));
const codes = [...table.matchAll(/^\s+([A-Z_]+):/gm)].map((match) => match[1]);
console.log(JSON.stringify(codes.map((code) => [code, exitCodeFor(new CliError("", [], code))]), null, 2));
' >"$out/exit-codes.json"

# Help on 8- and 9-column terminals, where cliui wraps to zero-width columns.
# yargs reads the width from the TTY, so this runs under a pseudo-terminal.
for columns in 8 9; do
  env -i PATH="$PATH" HOME="$root/home" NO_COLOR=1 TERM=dumb TS_KEYRING_BACKEND=null \
    JENKINS_CLI_CONFIG_DIR="$root/config" XDG_CACHE_HOME="$root/cache" \
    script -qec "stty cols $columns; bun run src/index.ts status --help" /dev/null |
    tr -d '\r' >"$out/help-status-$columns-columns.txt"
done
