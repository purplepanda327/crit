# Connect a Mac to Crit

Use the personal macOS login for personal projects and the work login for company projects. Each login has its own Crit identity, agent settings, chat history and SSH keys. Perform setup once in each login you use.

Keep projects under `~/code` in each login. Crit looks there for Git checkouts, including ones already in subfolders. To choose a different folder for this login, run `crit settings projects-dir PATH`.

## Personal login

Run these commands from the Crit checkout in your **personal** Mac terminal.

```sh
git pull --ff-only
./scripts/setup-mac.sh personal
```

The default SSH destination is `desktop`. If you use a different alias or a username and hostname, pass it as the last argument, for example `./scripts/setup-mac.sh personal me@linux.local`. On first contact, compare OpenSSH's displayed host fingerprint with the desktop’s. Sign in as the desktop user who runs personal Crit. Setup checks key-based access for reconnects. When the desktop accepts password login, the installer can enroll this Mac login’s public key using `ssh-copy-id`. An SSH server that accepts only preapproved keys needs this login’s public key authorized by its owner first.

## Work login

Switch to the **work** macOS login. The repository is public and this login can clone its own copy over HTTPS. If it already has a checkout, run `git pull --ff-only` there.

```sh
git clone https://github.com/purplepanda327/crit.git
cd crit
./scripts/setup-mac.sh work --via desktop
```

Use your real Linux SSH destination in place of `desktop` if the new work login has no alias by that name. The first enrollment uses an authenticated SSH login to the desktop to obtain Workbox’s pinned host key and authorize the public half of a dedicated key generated in this Mac login. The desktop must have Workbox SSH enabled. If the `workbox` SSH shortcut already works, `./scripts/setup-mac.sh work` suffices. A work server with its own SSH login can be selected directly, for example `./scripts/setup-mac.sh work me@work-host`. If the new login has no way to authenticate to the desktop, its owner can supply the Workbox public setup ZIP and authorize the new work login’s public key once. Then rerun `./scripts/setup-mac.sh work`. [Workbox key enrollment](https://github.com/purplepanda327/workbox/blob/main/docs/new-mac.md#pair-this-air)

The work launcher enables OpenCode and the shell. The setup grants live terminal and linked project access between **these two work identities**. An existing personal Mac pairing has a different identity and stays separate. When replacing an earlier personal Mac grant, add `--retire-personal MacBook` to the work setup command. Use Workbox’s existing label for the personal Mac. Crit verifies the new work link before reducing the old identity to job status. This can close an open work viewer in the personal login. Raw SSH public keys are managed separately by Workbox.

## What the installer does

It installs Crit into `~/.local/bin`, downloads the native Apple Silicon or Intel binary for the exact Git commit, and verifies its SHA-256 checksum. Commits without a published binary build from the checkout using Cargo. `--from-source` selects that path explicitly. Existing personal launcher selections are preserved. Agent accounts are signed in separately in each OS login. `--skip-agents` reuses a separately managed tool installation. Kitty and Ghostty integration files are installed in the current login.

Setup keeps existing agents. For missing commands it tries Homebrew when this login owns a writable installation. If Homebrew is unavailable or cannot install a package, personal setup uses the vendor installers for OMP, Claude Code and OpenCode and installs Codex and Gemini CLI with npm under `~/.local`. Work setup installs only OpenCode. Startup updates follow the installation that supplies each command, including third-party Homebrew taps. Open a fresh agent session to use a new version.

The Mac initiates SSH connections. The desktop’s SSH service must be reachable, and the destination login must have a current Crit binary and an enrolled profile. The Mac can leave Remote Login off. The installer verifies the saved SSH route with Crit’s actual protocol and, for work, checks mutual authorization. Rerunning setup preserves the pairing. Open a new Crit window in each environment and open the **All ▾** filter to see its peer. `crit link status` shows connectivity while Crit is running. `crit link trust-work` shows the work grants.

One SSH route supports live viewing in both directions. If you previously ran `crit link connect` from both devices, update Crit on both and open a new window on each. You can keep the existing pairing.

## Prepare another host

For a Linux host with a Rust toolchain, from the same checkout run the following as the target login. Choose `work` for a dedicated work environment.

```sh
cargo install --locked --path . --root "$HOME/.local"
"$HOME/.local/bin/crit" setup profile personal
```

Workbox uses a separate Crit binary in its own home. For a new Workbox installation use `workbox tools install --update` on the desktop, then `workbox crit setup profile work`. The SSH listener and desktop login belong to the machine owner. Workbox’s first-time setup and public-key enrollment are documented in its repository. [Workbox SSH setup](https://github.com/purplepanda327/workbox/blob/main/README.md)

## Work with the desktop off

Run `./scripts/setup-mac.sh work --local` to install and use Crit before the desktop is reachable. Rerun connected setup when it is awake. Keep a local checkout in the work login and start its OpenCode pane **on this Mac**. The Mac runs that session while the desktop is off.

To transfer uncommitted files, link the same Git project once with `crit link project` in each checkout. While both devices are available, run `crit link send Workbox` from the Mac work checkout, or `crit link send 'MacBook Work'` from the Workbox checkout. A viewer of a Workbox-hosted terminal still needs Workbox awake. Existing OpenCode conversations support live viewing on a trusted link. Cross-device transfer of the OpenCode conversation itself is still unavailable. [Linked projects and handoff](linked-instances-handoff.md)
