#!/bin/bash
# On a native Mac runner, use the just-built artifacts in place of GitHub's release CDN.
set -euo pipefail
export CRIT_NO_SELF_UPDATE=1
assets=$(cd "${1:?pass the release artifact directory}" && pwd -P)
repo=$(cd "$(dirname "$0")/.." && pwd -P)
root=$(mktemp -d "${TMPDIR:-/tmp}/crit-installer-test.XXXXXXXX")
trap 'rm -rf "$root"' EXIT
mkdir -p "$root/bin" "$root/home with spaces"
cat > "$root/bin/curl" <<'EOF'
#!/bin/bash
set -eu
for arg; do
    case "$arg" in
        https://github.com/purplepanda327/crit/releases/download/build-"$CRIT_TEST_REV"/*)
            [ "${CRIT_TEST_LEGACY_ONLY:-0}" = 0 ] || exit 22
            url=$arg; assets=$CRIT_TEST_ASSETS ;;
        https://github.com/purplepanda327/crit/releases/download/mac-"$CRIT_TEST_REV"/*)
            [ "${CRIT_TEST_LEGACY_ONLY:-0}" = 1 ] || exit 22
            url=$arg; assets=$CRIT_TEST_ASSETS ;;
        https://nodejs.org/dist/*) url=$arg; assets=${CRIT_TEST_NODE_ASSETS:?} ;;
        https://opencode.ai/v2/install|https://omp.sh/install|https://claude.ai/install.sh)
            echo "$arg" >> "$CRIT_TEST_REQUESTS"
            cp "${CRIT_TEST_AGENT_ASSETS:?}/${arg#https://}" "${!#}"
            exit ;;
    esac
done
[ -n "${url:-}" ] || exit 94
echo "$url" >> "$CRIT_TEST_REQUESTS"
cp "$assets/${url##*/}" "${!#}"
EOF
chmod +x "$root/bin/curl"
export CRIT_TEST_ASSETS="$assets" PATH="$root/bin:$PATH" SHELL=/bin/zsh
CRIT_TEST_REV=$(git -C "$repo" rev-parse --verify HEAD)
export CRIT_TEST_REV CRIT_TEST_REQUESTS="$root/requests"
export HOME="$root/home with spaces"
export XDG_CONFIG_HOME="$root/config" XDG_STATE_HOME="$root/state" XDG_DATA_HOME="$root/data" ZDOTDIR="$root/home with spaces"
# Mark the temporary checkout as safe even when the runner's git config lived in the original home.
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0="$repo"
bash "$repo/scripts/setup-mac.sh" work --local --skip-agents
release_asset="crit-macos-$(uname -m).gz"
grep -Fqx "https://github.com/purplepanda327/crit/releases/download/build-$CRIT_TEST_REV/$release_asset" "$CRIT_TEST_REQUESTS"
before=$(shasum -a 256 "$XDG_CONFIG_HOME/crit/link.json")
CRIT_TEST_LEGACY_ONLY=1 bash "$repo/scripts/setup-mac.sh" work --local --skip-agents
grep -Fqx "https://github.com/purplepanda327/crit/releases/download/mac-$CRIT_TEST_REV/$release_asset" "$CRIT_TEST_REQUESTS"
test "$before" = "$(shasum -a 256 "$XDG_CONFIG_HOME/crit/link.json")"
test "$(grep -Fc '.local/bin' "$HOME/.zprofile")" = 1
"$HOME/.local/bin/crit" link status | grep -q '^work '
grep -q '"opencode"' "$XDG_CONFIG_HOME/crit/settings.json"
if bash "$repo/scripts/setup-mac.sh" personal --local --skip-agents; then exit 1; fi

fresh_login() {
    export HOME="$root/$1" SHELL="$2"
    export XDG_CONFIG_HOME="$HOME/.config" XDG_STATE_HOME="$HOME/.local/state" XDG_DATA_HOME="$HOME/.local/share" ZDOTDIR="$HOME"
    mkdir -p "$HOME"
}

# Limit PATH to the test prefix and macOS tools. Never install packages on the runner.
for mode in brew fallback work; do (
    fresh_login "$mode agents" /bin/zsh
    export PATH="$HOME/brew/bin:$root/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    export CRIT_TEST_MODE=$mode
    mkdir -p "$HOME/brew/bin"
    cat > "$HOME/brew/bin/brew" <<'EOF'
#!/bin/bash
set -eu
case "$*" in
    --prefix|--repository) echo "$HOME/brew"; exit ;;
    'install --formula opencode') program=opencode ;;
    'install --formula can1357/tap/omp') program=omp ;;
    'install --cask claude-code') program=claude ;;
    'install --cask codex') program=codex ;;
    'install --formula gemini-cli') program=gemini ;;
    *) exit 91 ;;
esac
echo "$program" >> "$HOME/installs"
[ "$CRIT_TEST_MODE" != fallback ] || exit 2
ln -s /usr/bin/true "$HOME/brew/bin/$program"
EOF
    chmod +x "$HOME/brew/bin/brew"
    if [ "$mode" = fallback ]; then
        export CRIT_TEST_AGENT_ASSETS="$HOME/native"
        mkdir -p "$HOME/native/opencode.ai/v2" "$HOME/native/omp.sh" "$HOME/native/claude.ai"
        cat > "$HOME/native/opencode.ai/v2/install" <<'EOF'
test "$1" = --no-modify-path || exit 1
mkdir -p "$HOME/.opencode/bin"
ln -s /usr/bin/true "$HOME/.opencode/bin/opencode"
EOF
        echo 'test "$1" = --binary && ln -s /usr/bin/true "$PI_INSTALL_DIR/omp"' > "$HOME/native/omp.sh/install"
        echo 'ln -s /usr/bin/true "$HOME/.local/bin/claude"' > "$HOME/native/claude.ai/install.sh"
        ln -s /usr/bin/true "$HOME/brew/bin/node"
        cat > "$HOME/brew/bin/npm" <<'EOF'
#!/bin/bash
set -eu
[ "$*" = "install --global --prefix $HOME/.local @openai/codex @google/gemini-cli" ]
for agent in codex gemini; do ln -s /usr/bin/true "$HOME/.local/bin/$agent"; done
EOF
        chmod +x "$HOME/brew/bin/npm"
    fi
    profile=personal
    [ "$mode" != work ] || profile=work
    bash "$repo/scripts/setup-mac.sh" "$profile" --local
    bash "$repo/scripts/setup-mac.sh" "$profile" --local
    expected=opencode
    [ "$profile" = work ] || expected=$'opencode\nomp\nclaude\ncodex\ngemini'
    test "$(cat "$HOME/installs")" = "$expected"
); done

for startup in .bash_profile .bash_login .profile; do (
    fresh_login "$startup login" /bin/bash
    echo 'export CRIT_TEST_LOGIN_SETTINGS=kept' > "$HOME/$startup"
    bash "$repo/scripts/setup-mac.sh" work --local --skip-agents
    bash -lc 'test "$CRIT_TEST_LOGIN_SETTINGS" = kept && test "$(command -v crit)" = "$HOME/.local/bin/crit"'
); done

(
    fresh_login 'upgrade old Bash setup' /bin/bash
    printf '\n%s\n' 'export PATH="$HOME/.local/bin:$HOME/.opencode/bin:$PATH"' > "$HOME/.bash_profile"
    echo 'export CRIT_TEST_LOGIN_SETTINGS=kept' > "$HOME/.profile"
    bash "$repo/scripts/setup-mac.sh" work --local --skip-agents
    bash -lc 'test "$CRIT_TEST_LOGIN_SETTINGS" = kept && test "$(command -v crit)" = "$HOME/.local/bin/crit"'
)

if fish=$(command -v fish); then (
    fresh_login 'fish login' "$fish"
    bash "$repo/scripts/setup-mac.sh" work --local --skip-agents
    "$fish" -lc 'test (command -s crit) = "$HOME/.local/bin/crit"'
); fi

(
    fresh_login 'skip interrupted Node' /bin/bash
    stale="$HOME/separately managed Node"
    mkdir -p "$stale" "$HOME/.local/share/crit"
    touch "$stale/keep"
    echo "$stale" > "$HOME/.local/share/crit/node-path"
    bash "$repo/scripts/setup-mac.sh" work --local --skip-agents
    test ! -e "$HOME/.local/share/crit/node-path"
    test -f "$stale/keep"
)

(
    fresh_login 'repair interrupted Node' /bin/bash
    tools="$HOME/.local/bin"
    mkdir -p "$tools" "$HOME/.local/lib/node_modules/@google/gemini-cli"
    for tool in omp codex claude gemini opencode; do
        printf '#!/bin/sh\nexit 0\n' > "$tools/$tool"; chmod +x "$tools/$tool"
    done
    # Force the installer's fallback even if the test host has a supported Node.
    for tool in node npm; do
        printf '#!/bin/sh\nexit 1\n' > "$tools/$tool"; chmod +x "$tools/$tool"
    done
    node_arch=$(uname -m); [ "$node_arch" != x86_64 ] || node_arch=x64
    dist="node-v24.1.0-darwin-$node_arch"
    export CRIT_TEST_NODE_ASSETS="$root/node-assets"
    mkdir -p "$root/archive/$dist/bin" "$CRIT_TEST_NODE_ASSETS"
    for tool in node npm; do
        printf '#!/bin/sh\nexit 0\n' > "$root/archive/$dist/bin/$tool"; chmod +x "$root/archive/$dist/bin/$tool"
    done
    tar -czf "$CRIT_TEST_NODE_ASSETS/$dist.tar.gz" -C "$root/archive" "$dist"
    (cd "$CRIT_TEST_NODE_ASSETS" && shasum -a 256 "$dist.tar.gz" > SHASUMS256.txt)
    partial="$HOME/.local/share/crit/node/$dist"
    mkdir -p "$partial/bin"
    touch "$partial/keep"
    echo "$partial/bin" > "$HOME/.local/share/crit/node-path"
    bash "$repo/scripts/setup-mac.sh" personal --local
    runtime=$(cat "$HOME/.local/share/crit/node-path")
    test -x "$runtime/node"
    test -x "$runtime/npm"
    test -f "$partial/keep"
    bash -lc 'test "$(command -v node)" = "$(cat "$HOME/.local/share/crit/node-path")/node"'
)

(
    fresh_login 'personal shell alias' /bin/bash
    export CRIT_TEST_DESKTOP="$root/desktop" CRIT_TEST_SSH="$HOME/ssh doubles"
    mkdir -p "$CRIT_TEST_DESKTOP/.local/bin" "$CRIT_TEST_SSH" "$HOME/.ssh"
    ln -s "$root/home with spaces/.local/bin/crit" "$CRIT_TEST_DESKTOP/.local/bin/crit"
    (unset XDG_CONFIG_HOME XDG_STATE_HOME; export HOME="$CRIT_TEST_DESKTOP"; "$HOME/.local/bin/crit" setup profile personal)
    touch "$HOME/.ssh/id_ed25519" "$HOME/.ssh/id_ed25519.pub"
    cat > "$CRIT_TEST_SSH/ssh" <<'EOF'
#!/bin/bash
set -eu
if [ "${!#}" = true ]; then
    for arg; do
        if [ "$arg" = BatchMode=yes ]; then test -f "$CRIT_TEST_SSH/enrolled"; exit; fi
    done
    printf '%s\n' "$@" > "$CRIT_TEST_SSH/interactive-args"
    exit 0
fi
export HOME="$CRIT_TEST_DESKTOP"
unset XDG_CONFIG_HOME XDG_STATE_HOME
exec /bin/sh -c "${!#}"
EOF
    cat > "$CRIT_TEST_SSH/ssh-add" <<'EOF'
#!/bin/sh
test "$1" = --apple-use-keychain && test "$2" = "$HOME/.ssh/id_ed25519"
EOF
    cat > "$CRIT_TEST_SSH/ssh-copy-id" <<'EOF'
#!/bin/sh
set -eu
test "$1" = -i
test "$2" = "$HOME/.ssh/id_ed25519.pub"
shift 2
printf '%s\n' "$@" true > "$CRIT_TEST_SSH/copy-args"
cmp "$CRIT_TEST_SSH/interactive-args" "$CRIT_TEST_SSH/copy-args"
grep -Fqx RemoteCommand=none "$CRIT_TEST_SSH/copy-args"
grep -Fqx RequestTTY=no "$CRIT_TEST_SSH/copy-args"
touch "$CRIT_TEST_SSH/enrolled"
EOF
    chmod +x "$CRIT_TEST_SSH"/ssh*
    export PATH="$CRIT_TEST_SSH:$PATH"
    bash "$repo/scripts/setup-mac.sh" personal desktop --skip-agents
    test -f "$CRIT_TEST_SSH/enrolled"
)
echo 'Mac installer passed for Homebrew, native fallbacks, profile isolation, login PATH, Node recovery and personal SSH enrollment.'
