#!/bin/bash
# Run from a checked-out Crit repository in the macOS account being set up.
set -euo pipefail
usage() {
    echo 'Usage: ./scripts/setup-mac.sh personal|work [SSH_DEST] [--via DESKTOP_SSH] [--retire-personal LABEL] [--local] [--skip-agents] [--from-source]'
    echo 'personal defaults to desktop. work defaults to workbox and grants access between the two work logins.'
}
die() { echo "crit setup: $*" >&2; exit 1; }
case ${1:-} in
    --help|-h) usage; exit 0 ;;
    personal|work) profile=$1; shift ;;
    *) usage >&2; exit 2 ;;
esac
[ "$(uname -s)" = Darwin ] || die 'Run this installer on the Mac. On Linux run crit setup profile personal or crit setup profile work.'
source_dir=$(cd "$(dirname "$0")/.." && pwd -P)
dest=desktop
[ "$profile" = personal ] || dest=workbox
if [ "$#" -gt 0 ] && [[ $1 != -* ]]; then dest=$1; shift; fi
via='' retire_personal='' local_only=false agents=true from_source=false
while [ "$#" -gt 0 ]; do
    case $1 in
        --via) [ "$#" -ge 2 ] || die '--via requires a Linux SSH login'; via=$2; shift 2 ;;
        --retire-personal) [ "$#" -ge 2 ] && [ -n "$2" ] || die '--retire-personal requires the old Mac peer label'; retire_personal=$2; shift 2 ;;
        --local) local_only=true; shift ;;
        --skip-agents) agents=false; shift ;;
        --from-source) from_source=true; shift ;;
        *) die "Unknown option $1" ;;
    esac
done
if [ -n "$retire_personal" ]; then
    [ "$profile" = work ] && ! "$local_only" || die '--retire-personal requires a connected work setup'
fi
if [ -n "$via" ]; then
    [ "$profile" = work ] && [ "$dest" = workbox ] && ! "$local_only" || die '--via provisions the workbox SSH alias for a work connection'
    [[ $via =~ ^[a-zA-Z0-9_][a-zA-Z0-9_.:@%-]*$ ]] || die 'Use an SSH alias or user@host for --via'
fi
[[ -n $dest && $dest != -* && $dest != *[[:space:]]* && $dest != *[[:cntrl:]]* ]] || die 'Use an SSH alias or user@host'
umask 077
scratch=$(mktemp -d "${TMPDIR:-/tmp}/crit-setup.XXXXXXXX")
stage_bin=''
cleanup() { rm -rf "$scratch"; if [ -n "$stage_bin" ]; then rm -f "$stage_bin"; fi; }
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
bin_dir="$HOME/.local/bin"
mkdir -p "$bin_dir"
export PATH="$bin_dir:$HOME/.opencode/bin:$PATH"
# Run this checkout's setup commands even when a newer Crit is already cached.
export CRIT_NO_SELF_UPDATE=1
fetch() { curl --proto '=https' --tlsv1.2 -fsSL --retry 2 "$1" -o "$2"; }
arch=$(uname -m)
case $arch in arm64|x86_64) ;; *) die "Unsupported Mac architecture $arch" ;; esac
# A new login (especially over SSH) may not have run brew shellenv yet.
# Keep existing commands and the login's chosen Homebrew first.
brew_bin=''
if ! command -v brew >/dev/null; then
    candidate=/opt/homebrew/bin
    [ "$arch" = arm64 ] || candidate=/usr/local/bin
    if [ -x "$candidate/brew" ]; then
        brew_bin=$candidate
        export PATH="$PATH:$brew_bin"
    fi
fi
artifact="crit-macos-$arch.gz"
build_source() {
    if ! command -v cargo >/dev/null; then
        if [ -x "$HOME/.cargo/bin/cargo" ]; then export PATH="$HOME/.cargo/bin:$PATH"
        else
            echo 'Installing the minimal stable Rust toolchain to build this checkout.'
            fetch https://sh.rustup.rs "$scratch/rustup.sh"
            sh "$scratch/rustup.sh" -y --profile minimal --no-modify-path
            export PATH="$HOME/.cargo/bin:$PATH"
        fi
    fi
    xcode-select -p >/dev/null 2>&1 || die 'Install Apple command line tools with xcode-select --install, then rerun setup.'
    cargo install --locked --path "$source_dir" --root "$HOME/.local" --force
}
install_crit() {
    local rev releases base
    if "$from_source"; then build_source; return; fi
    rev=$(git -C "$source_dir" rev-parse --verify HEAD)
    releases=https://github.com/purplepanda327/crit/releases/download
    base="$releases/build-$rev"
    if ! fetch "$base/$artifact.sha256" "$scratch/digest"; then
        base="$releases/mac-$rev"
        if ! fetch "$base/$artifact.sha256" "$scratch/digest"; then
            echo 'No prebuilt release is available for this checkout. Building its source.'
            build_source
            return
        fi
    fi
    fetch "$base/$artifact" "$scratch/$artifact"
    local digest
    digest=$(awk -v name="$artifact" 'NF == 2 && $2 == name {print $1}' "$scratch/digest")
    [[ $digest =~ ^[[:xdigit:]]{64}$ ]] || die 'Invalid release checksum'
    (cd "$scratch" && printf '%s  %s\n' "$digest" "$artifact" | shasum -a 256 -c -)
    stage_bin=$(mktemp "$bin_dir/.crit-install.XXXXXXXX")
    gzip -dc "$scratch/$artifact" > "$stage_bin"
    chmod 755 "$stage_bin"
    "$stage_bin" --version
    mv -f "$stage_bin" "$bin_dir/crit"
    stage_bin=''
}
# Gemini needs Node. Use an existing supported installation or install the official LTS
# distribution in this login, where a second macOS user may lack Homebrew write access.
ensure_node() {
    if command -v node >/dev/null && command -v npm >/dev/null && node -e 'process.exit(+process.versions.node.split(".")[0] < 22)' ; then return; fi
    local node_arch=$arch base=https://nodejs.org/dist/latest-v24.x archive actual expected node_dir extracted installation
    [ "$arch" != x86_64 ] || node_arch=x64
    fetch "$base/SHASUMS256.txt" "$scratch/node-sums"
    archive=$(awk -v suffix="-darwin-$node_arch.tar.gz" '$2 ~ /^node-v24\.[0-9]+\.[0-9]+-darwin-/ && substr($2, length($2)-length(suffix)+1)==suffix {print $2}' "$scratch/node-sums")
    [[ $archive =~ ^node-v24\.[0-9]+\.[0-9]+-darwin-(arm64|x64)\.tar\.gz$ ]] || die 'Unable to select the Node LTS archive'
    base="https://nodejs.org/dist/${archive#node-}"; base=${base%-darwin-*}
    fetch "$base/$archive" "$scratch/$archive"
    expected=$(awk -v name="$archive" '$2 == name {print $1}' "$scratch/node-sums")
    actual=$(shasum -a 256 "$scratch/$archive"); [ "${actual%% *}" = "$expected" ] || die 'Node checksum mismatch'
    node_dir="$HOME/.local/share/crit/node"; mkdir -p "$node_dir"
    extracted="${archive%.tar.gz}"
    installation="$node_dir/$extracted"
    if [ ! -x "$installation/bin/node" ] || [ ! -x "$installation/bin/npm" ]; then
        local node_stage
        node_stage=$(mktemp -d "$node_dir/runtime.XXXXXXXX")
        tar -xzf "$scratch/$archive" -C "$node_stage" || { rm -rf "$node_stage"; return 1; }
        if [ -e "$installation" ] || [ -L "$installation" ]; then
            # A partial installation may still contain files the user needs.
            installation="$node_stage/$extracted"
        else
            mv "$node_stage/$extracted" "$installation"
            rmdir "$node_stage"
        fi
    fi
    # Keep a user's preexisting node/npm commands intact. Only managed agents need this PATH.
    printf '%s\n' "$installation/bin" > "$HOME/.local/share/crit/node-path"
    export PATH="$installation/bin:$PATH"
}
ensure_agent() {
    local program=$1 kind=$2 package=$3 repository prefix
    if command -v "$program" >/dev/null; then return 0; fi
    # Another login can use the existing binaries without owning Homebrew.
    # Only install with this login's own Homebrew, without sudo or trust prompts.
    command -v brew >/dev/null || return 1
    repository=$(brew --repository) || return 1
    prefix=$(brew --prefix) || return 1
    [ -O "$repository" ] && [ -w "$repository" ] && [ -w "$prefix/bin" ] || return 1
    brew install "$kind" "$package" </dev/null || :
    command -v "$program" >/dev/null
}
install_agents() {
    if ! ensure_agent opencode --formula opencode; then
        fetch https://opencode.ai/v2/install "$scratch/opencode.sh"
        bash "$scratch/opencode.sh" --no-modify-path
        command -v opencode >/dev/null || die 'OpenCode installation did not provide opencode'
    fi
    [ "$profile" = personal ] || return 0
    if ! ensure_agent omp --formula can1357/tap/omp; then
        fetch https://omp.sh/install "$scratch/omp.sh"
        PI_INSTALL_DIR="$bin_dir" sh "$scratch/omp.sh" --binary
    fi
    if ! ensure_agent claude --cask claude-code; then
        fetch https://claude.ai/install.sh "$scratch/claude.sh"
        bash "$scratch/claude.sh"
    fi
    set --
    ensure_agent codex --cask codex || set -- "$@" '@openai/codex'
    ensure_agent gemini --formula gemini-cli || set -- "$@" '@google/gemini-cli'
    if [ "$#" -gt 0 ] || [ -d "$HOME/.local/lib/node_modules/@google/gemini-cli" ] || [ -d "$HOME/.local/lib/node_modules/@openai/codex" ]; then
        ensure_node
    fi
    if [ "$#" -gt 0 ]; then
        npm install --global --prefix "$HOME/.local" "$@"
    fi
    for tool in omp codex claude gemini opencode; do command -v "$tool" >/dev/null || die "$tool is missing after installation"; done
}
install_paths() {
    local startup line candidate shell_name=${SHELL:-/bin/zsh}
    local node_line='[ ! -r "$HOME/.local/share/crit/node-path" ] || export PATH="$(cat "$HOME/.local/share/crit/node-path"):$PATH"'
    shell_name=${shell_name##*/}
    line='export PATH="$HOME/.local/bin:$HOME/.opencode/bin:$PATH"'
    case $shell_name in
        zsh) startup="${ZDOTDIR:-$HOME}/.zprofile" ;;
        bash)
            startup="$HOME/.bash_profile"
            for candidate in "$startup" "$HOME/.bash_login" "$HOME/.profile"; do
                if [ -f "$candidate" ] && [ -r "$candidate" ]; then startup=$candidate; break; fi
            done
            # Older installers created .bash_profile even when Bash used a fallback file.
            # Repair only the exact startup file those installers generated.
            if [ "$startup" = "$HOME/.bash_profile" ] && [ -f "$startup" ] && [ ! -L "$startup" ] &&
               { [ -r "$HOME/.bash_login" ] || [ -r "$HOME/.profile" ]; } &&
               { printf '\n%s\n' "$line" | cmp -s - "$startup" || printf '\n%s\n\n%s\n' "$line" "$node_line" | cmp -s - "$startup"; }; then
                { echo 'if [ -r "$HOME/.bash_login" ]; then . "$HOME/.bash_login"; elif [ -r "$HOME/.profile" ]; then . "$HOME/.profile"; fi'; cat "$startup"; } > "$scratch/bash-profile"
                cat "$scratch/bash-profile" > "$startup"
            fi ;;
        fish)
            startup="${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d/crit-path.fish"
            mkdir -p "${startup%/*}"
            line='fish_add_path --path --move "$HOME/.local/bin" "$HOME/.opencode/bin"' ;;
        *) startup="$HOME/.profile" ;;
    esac
    if ! grep -Fqx "$line" "$startup" 2>/dev/null; then printf '\n%s\n' "$line" >> "$startup"; fi
    if [ -n "$brew_bin" ]; then
        if [ "$shell_name" = fish ]; then
            line="fish_add_path --path --append $brew_bin"
        else
            line="export PATH=\"\$PATH:$brew_bin\""
        fi
        if ! grep -Fqx "$line" "$startup" 2>/dev/null; then printf '\n%s\n' "$line" >> "$startup"; fi
    fi
    local marker="$HOME/.local/share/crit/node-path" node_path=''
    if [ -f "$marker" ]; then
        IFS= read -r node_path < "$marker" || :
        if [ -z "$node_path" ] || [ ! -x "$node_path/node" ] || [ ! -x "$node_path/npm" ]; then
            rm -f "$marker"
            return
        fi
        export PATH="$node_path:$PATH"
        if [ "$shell_name" = fish ]; then
            line='test ! -r "$HOME/.local/share/crit/node-path"; or fish_add_path --path --move (cat "$HOME/.local/share/crit/node-path")'
        else
            line=$node_line
        fi
        if ! grep -Fqx "$line" "$startup" 2>/dev/null; then printf '\n%s\n' "$line" >> "$startup"; fi
    fi
}
ssh_opts=(-o RequestTTY=no -o IgnoreUnknown=UseKeychain -o UseKeychain=yes -o AddKeysToAgent=yes -o RemoteCommand=none -o ForwardAgent=no -o ClearAllForwardings=yes -o ConnectTimeout=10)
ssh_ready() { ssh "${ssh_opts[@]}" -o BatchMode=yes "$dest" true </dev/null; }
setup_ssh() {
    if ssh_ready 2>"$scratch/ssh-error"; then return; fi
    if [ "$profile" = work ] && [ "$dest" = workbox ] && [ -n "$via" ]; then
        echo 'Enrolling this macOS login with the desktop’s Workbox SSH service.'
        # The authenticated desktop supplies the pinned Workbox host key and its public-key enrollment helper.
        ssh "${ssh_opts[@]}" "$via" "/bin/sh -c 'if [ -x \"\$HOME/.local/bin/workbox\" ]; then exec \"\$HOME/.local/bin/workbox\" ssh pair-mac --via \"\$1\"; fi; exec workbox ssh pair-mac --via \"\$1\"' setup '$via'" > "$scratch/workbox-enroll.sh"
        [ -s "$scratch/workbox-enroll.sh" ] || die 'The desktop returned no Workbox enrollment script'
        /bin/sh "$scratch/workbox-enroll.sh"
        if ! ssh_ready 2>/dev/null && [ -f "$HOME/.ssh/workbox" ]; then ssh-add --apple-use-keychain "$HOME/.ssh/workbox"; fi
    elif [ "$profile" = personal ]; then
        # First contact uses OpenSSH's normal interactive host-key check and the login's existing authentication.
        ssh "${ssh_opts[@]}" "$dest" true || die "Check the desktop SSH address and authenticate to $dest, then rerun setup."
        if ! ssh_ready 2>/dev/null; then
            local key="$HOME/.ssh/id_ed25519"
            mkdir -p -m 700 "$HOME/.ssh"
            if [ ! -e "$key" ] && [ ! -e "$key.pub" ]; then ssh-keygen -t ed25519 -f "$key" -C 'Crit personal login'; fi
            [ -f "$key" ] && [ -f "$key.pub" ] || die 'Select an existing SSH key in ~/.ssh/config or finish creating your Ed25519 key'
            ssh-add --apple-use-keychain "$key"
            command -v ssh-copy-id >/dev/null || die "Authorize $key.pub on the desktop, then rerun setup."
            ssh-copy-id -i "$key.pub" "${ssh_opts[@]}" "$dest"
        fi
    else
        cat "$scratch/ssh-error" >&2
        die 'For first-time Workbox enrollment use work --via USER@DESKTOP, or configure key-based SSH to the selected work login.'
    fi
    ssh_ready || die "SSH to $dest must work without a password prompt for Crit to reconnect."
}
install_crit
crit="$bin_dir/crit"
"$crit" setup profile "$profile"
install_paths
if "$agents"; then install_agents; install_paths; fi
"$crit" setup agents
"$crit" setup kitty
"$crit" setup ghostty
if ! "$local_only"; then
    setup_ssh
    if [ "$profile" = work ]; then
        set -- "$dest" --label Workbox --as 'MacBook Work' --trust-work
        if [ -n "$retire_personal" ]; then set -- "$@" --retire-personal "$retire_personal"; fi
        "$crit" link connect "$@"
    else
        "$crit" link connect "$dest" --label Linux --as MacBook
    fi
fi
echo "Ready. Start $bin_dir/crit in this login. A new login shell can run crit by name."
