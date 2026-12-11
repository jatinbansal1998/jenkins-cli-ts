#!/usr/bin/env bash
# Runs a command inside its own D-Bus session with an unlocked GNOME keyring,
# so keychain code talks to a real Linux Secret Service instead of failing on
# a headless machine. On macOS and Windows it just runs the command: their
# keychains need no session.
#
# Usage: bash scripts/run-with-linux-keyring.sh [--] <command> [args...]
set -euo pipefail

usage="Usage: bash scripts/run-with-linux-keyring.sh [--] <command> [args...]"
if [[ "${1:-}" == "--" ]]; then shift; fi
if [[ $# -eq 0 ]]; then
  echo "$usage" >&2
  exit 1
fi

if [[ "$(uname -s)" != Linux ]]; then
  exec "$@"
fi

missing=()
for tool in dbus-run-session gnome-keyring-daemon secret-tool; do
  command -v "$tool" > /dev/null || missing+=("$tool")
done
if ((${#missing[@]})); then
  echo "Linux Secret Service integration requires: ${missing[*]}. Install with: sudo apt-get install -y libsecret-tools gnome-keyring dbus-x11" >&2
  exit 1
fi

# Re-enter this script inside a private session bus, so the keyring below
# never touches the user's desktop keyring.
if [[ "${JENKINS_CLI_LINUX_KEYRING_SESSION:-}" != 1 ]]; then
  JENKINS_CLI_LINUX_KEYRING_SESSION=1 exec dbus-run-session -- "$BASH" "$0" "$@"
fi

# The daemon reads the unlock password from stdin and prints the variables
# clients need, as `NAME=value` lines.
daemon_output="$(printf '%s' jenkins-cli-ci | gnome-keyring-daemon --unlock --components=secrets)"
while IFS='=' read -r name value; do
  case "$name" in
    GNOME_KEYRING_CONTROL | SSH_AUTH_SOCK)
      value="${value%%;*}"
      value="${value#[\"\']}"
      value="${value%[\"\']}"
      export "$name=$value"
      ;;
  esac
done <<< "$daemon_output"
export REQUIRE_KEYCHAIN_INTEGRATION=1

# Fail here, with a clear message, rather than as a confusing keychain test
# failure later.
probe=(service jenkins-cli-ci account "integration-probe-$$")
printf '%s' keyring-probe | secret-tool store --label="jenkins-cli integration probe" "${probe[@]}"
found="$(secret-tool lookup "${probe[@]}" || true)"
secret-tool clear "${probe[@]}" || true
if [[ "$found" != keyring-probe ]]; then
  echo "Secret Service probe returned the wrong credential." >&2
  exit 1
fi

exec "$@"
