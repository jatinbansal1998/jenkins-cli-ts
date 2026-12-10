#!/usr/bin/env bash
# Regenerates the TS goldens the Rust port is checked against. Run from the
# repo root while src/ (TS) still exists:
#   bash rust/tests/fixtures/ts-golden/capture.sh
# The fixed config and cache dirs keep the help epilog identical on every run;
# the Rust tests set the same environment.
set -euo pipefail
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
