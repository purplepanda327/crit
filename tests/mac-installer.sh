#!/bin/bash
# On a native Mac runner, use the just-built artifacts in place of GitHub's release CDN.
set -euo pipefail
assets=$(cd "${1:?pass the release artifact directory}" && pwd -P)
repo=$(cd "$(dirname "$0")/.." && pwd -P)
root=$(mktemp -d "${TMPDIR:-/tmp}/crit-installer-test.XXXXXXXX")
trap 'rm -rf "$root"' EXIT
mkdir -p "$root/bin" "$root/home with spaces"
cat > "$root/bin/curl" <<'EOF'
#!/bin/bash
set -eu
for arg; do
    case "$arg" in https://github.com/purplepanda327/crit/releases/download/mac-*/*) url=$arg ;; esac
done
[ -n "${url:-}" ] || exit 94
cp "$CRIT_TEST_ASSETS/${url##*/}" "${!#}"
EOF
chmod +x "$root/bin/curl"
export CRIT_TEST_ASSETS="$assets" PATH="$root/bin:$PATH" SHELL=/bin/zsh
export HOME="$root/home with spaces"
export XDG_CONFIG_HOME="$root/config" XDG_STATE_HOME="$root/state" XDG_DATA_HOME="$root/data" ZDOTDIR="$root/home with spaces"
# Mark the temporary checkout as safe even when the runner's git config lived in the original home.
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0="$repo"
bash "$repo/scripts/setup-mac.sh" work --local --skip-agents
before=$(shasum -a 256 "$XDG_CONFIG_HOME/crit/link.json")
bash "$repo/scripts/setup-mac.sh" work --local --skip-agents
test "$before" = "$(shasum -a 256 "$XDG_CONFIG_HOME/crit/link.json")"
test "$(grep -Fc '.local/bin' "$HOME/.zprofile")" = 1
"$HOME/.local/bin/crit" link status | grep -q '^work '
grep -q '"opencode"' "$XDG_CONFIG_HOME/crit/settings.json"
if bash "$repo/scripts/setup-mac.sh" personal --local --skip-agents; then exit 1; fi
echo 'Mac installer passed for a new work login, a rerun and a wrong-login attempt.'
