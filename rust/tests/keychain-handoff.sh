#!/usr/bin/env bash
# Stores a token with the released jenkins-cli 1.1.1 (`auth login --keychain`)
# and checks the Rust build reads the same token back from the OS keychain.
# Usage: keychain-handoff.sh <path to the 1.1.1 binary>
# On Linux run it inside `bun scripts/run-with-linux-keyring.ts --` so both
# CLIs share one unlocked Secret Service session.
set -euo pipefail

old_cli="$1"
script_dir="$(cd "$(dirname "$0")" && pwd)"
# macOS has no GNU `timeout`. run-bounded stops a stalled step, names it and
# fails the run, instead of the job hanging until its own timeout.
bounded() {
  local minutes="$1"
  shift
  bun "$script_dir/../../scripts/run-bounded.ts" --minutes "$minutes" --memory 4G -- "$@"
}
# Under RUNNER_TEMP on CI: Git Bash's /tmp is a POSIX path the native
# Windows binaries cannot open.
work="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/jenkins-cli-handoff.XXXXXX")"
# Removes what this run put in the real keychain, so a local run leaves
# nothing behind. Logout touches only this run's throwaway config and profile;
# the profile is set after the config dir, so an early exit skips logout
# rather than reach the user's own config.
cleanup() {
  if [ -n "${JENKINS_HANDOFF_PROFILE:-}" ]; then
    "$old_cli" auth logout --profile "$JENKINS_HANDOFF_PROFILE" --non-interactive >/dev/null 2>&1 || true
  fi
  if [ "$(uname -s)" = "Darwin" ]; then
    security delete-generic-password -s jenkins-cli-control -a control >/dev/null 2>&1 || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

export JENKINS_CLI_CONFIG_DIR="$work/config"
export JENKINS_HANDOFF_PROFILE="handoff"
# A throwaway value for a controller that does not exist; login stores it
# without contacting Jenkins.
JENKINS_HANDOFF_TOKEN="handoff-$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
export JENKINS_HANDOFF_TOKEN

# 1.1.1 takes the token only as a flag. It is random and dies with this run.
handoff_url="https://jenkins.handoff.invalid"
bounded 1 "$old_cli" auth login \
  --profile "$JENKINS_HANDOFF_PROFILE" \
  --url "$handoff_url" \
  --user handoff \
  --token "$JENKINS_HANDOFF_TOKEN" \
  --keychain \
  --non-interactive

grep -q '"jenkinsApiToken": "@keychain"' "$JENKINS_CLI_CONFIG_DIR/jenkins-cli-config.json" ||
  { echo "1.1.1 did not store the token in the keychain" >&2; exit 1; }

bounded 10 cargo test --manifest-path "$script_dir/../Cargo.toml" --test keychain_handoff -- --ignored

# The macOS negative control: the item's ACL trusts /usr/bin/security only,
# so a direct Security.framework read from another binary must be refused.
# That is why the Rust build reads through /usr/bin/security instead of the
# keyring crate. With user interaction off, macOS reports the refused ACL
# check as errSecInteractionNotAllowed (-25308) or, as on GitHub's macOS
# runners, errSecAuthFailed (-25293). The positive control reads an item that
# allows every app (-A) from the same keychain with the same binary and must
# get 0, so the refusal can only come from the 1.1.1 item's ACL, not from a
# locked keychain or another auth failure.
# Compiled first, so a slow compile and a stalled query fail as separate steps.
if [ "$(uname -s)" = "Darwin" ]; then
  bounded 5 swiftc -o "$work/security-framework-read" "$script_dir/fixtures/security-framework-read.swift"
  # The 1.x account name, v1. + base64url(sha256(JSON [profile, url])), so the
  # read targets this run's item and never another jenkins-cli token.
  account="v1.$(printf '["%s","%s"]' "$JENKINS_HANDOFF_PROFILE" "$handoff_url" |
    openssl dgst -sha256 -binary | openssl base64 -A | tr '+/' '-_' | tr -d '=')"
  # A throwaway value, so it may sit in argv.
  security add-generic-password -U -A -s jenkins-cli-control -a control -w "control-$RANDOM"
  control="$(bounded 1 "$work/security-framework-read" jenkins-cli-control control)"
  echo "Positive control (open ACL) status: $control"
  [ "$control" = "0" ] || { echo "expected 0: the test cannot read even an open item" >&2; exit 1; }
  status="$(bounded 1 "$work/security-framework-read" jenkins-cli "$account")"
  echo "Direct Security.framework read status: $status"
  case "$status" in
    -25308 | -25293) ;;
    *) echo "expected a refused read (-25308 or -25293)" >&2; exit 1 ;;
  esac
fi
