# macOS (Apple Silicon) port handoff

## Update a paired Mac

Run these steps on the Mac from its existing personal Crit checkout. Keep the current device pairing and any running chats. Use a new Ghostty tab for verification.

1. Run `git status --short --branch` and `git fetch origin main`. On a clean `main`, update with `git merge --ff-only origin/main`. If the checkout has local changes, is on a feature branch, or has diverged, build from `origin/main` in a temporary detached worktree. The linked checkout can keep its current work.
2. From the updated source, run the native link tests. They exercise automatic placement, orderly handoff, loss of a host, and reconnecting a viewer using disposable profiles.

   ```sh
   TMPDIR=/tmp cargo test --locked --test link
   ```

3. Check `command -v crit` and install into the prefix Ghostty uses. For a standard Cargo installation, run the command below. If the existing executable is in `~/.local/bin`, append `--root "$HOME/.local"`. Verify the result with `command -v crit` and `shasum -a 256 "$(command -v crit)"`. Record the source commit alongside the installed path and checksum.

   ```sh
   cargo install --locked --path . --force
   ```

4. Open the updated Crit in Ghostty. An existing window still uses its original binary. Once its jobs are idle, reopen the saved workspace with the updated binary so it can receive handoffs. If jobs are active, leave them running and record that restart as pending. In another local tab, run the checks below. The first identifies a binary with shutdown handoff support. When the desktop is awake and connected, the second should show the existing personal peer as connected and list the linked project.

   ```sh
   crit --help | grep -F 'F10 then m'
   crit link status
   ```

5. Open a disposable Codex chat in both devices’ own Crit windows. Send several sentences in one paragraph so Codex wraps it onto at least three rows on the host. Split the Linux pane side by side, then resize or zoom it. Check the word breaks and message background across the pane, the prompt, the right-hand footer, and input from both devices. Reverse the widths and scroll back while the other device continues typing. The host runs one PTY. Crit fits terminal soft wraps and recognizable Codex transcript continuations locally and keeps the app’s explicit layout for structured rows. The native regression is `cargo test --locked --test link linked_chat_fits_both_terminals_while_they_resize_and_switch_tabs`. In disposable profiles, also check OpenCode’s command palette, the OMP provider picker, the Claude Code theme picker, and Gemini’s folder trust dialog. Open the linked tab while the panel is visible. Resize in both directions, pan with **Option+Shift+arrows**, and dismiss the panel. Check the underlying chat and cursor. The attachment regression is `cargo test --locked --test link attaching_inside_an_agent_picker_keeps_its_columns_and_restores_the_chat`.
6. In a disposable personal chat, close the linked tab on the viewing device. Cancel once and verify that the host can still send input. Close it again and confirm the named host. Verify that the same chat closes on the host. Use a fresh disposable chat with the host and viewer reversed for the return direction.
7. For company chats, configure work access on the direct Workbox–Air pairing and link a disposable work project on both devices. Verify that **F4** opens its live terminal on each trusted device, and that its row on ordinary personal Linux offers status only. [Work chats on Workbox and a MacBook Air](linked-instances-handoff.md#work-chats-on-workbox-and-a-macbook-air)

## Build and run verification on a Mac

Install Apple Command Line Tools (`xcode-select --install` if needed), Rust with the
`aarch64-apple-darwin` target, and Git. Install `tmux` for the attach test
(`brew install tmux`). Docker, Kitty and actual agent installations are only
needed for the corresponding manual checks.

```sh
uname -m                            # arm64
xcode-select -p
rustup target add aarch64-apple-darwin
cargo build --locked --target aarch64-apple-darwin
cargo check --locked --all-targets --target aarch64-apple-darwin
crit="$PWD/target/aarch64-apple-darwin/debug/crit"
ct() { cargo test --locked --target aarch64-apple-darwin "$@"; }
ct --bin crit terminal::
ct --bin crit integration::
ct --bin crit restore::
ct --bin crit updates::
ct --bin crit sandbox::
ct --bin crit compose::
ct --test cli
ct --test terminal attach_detach_keeps_the_live_shell_and_its_environment
```

In Ghostty, run `crit setup ghostty` once. Run `crit`, select **Terminal**,
then use **⌘T** for New tab, **Ctrl+Tab** to switch sessions and **⌘W** for
the close confirmation. **F12** toggles between Crit and Ghostty shortcuts.

### Verified on Apple Silicon

On December 8, 2026, Ghostty 1.4.0 on macOS 27.2.1 and Kitty 0.51.1 on
Linux rendered the same shell workspace at 183×46. The New tab, split and
close dialogs had identical text and placement in the captured cell grids.
The folder picker, command palette, dashboard, Find and resources also
matched their expected positions. The Mac PTY tests cover light and dark color
replies, clicks, resizing, job control, tmux reattachment and reconnecting
a paired job after its viewer disconnects.

The Linux GTK/VTE window was exercised on a private headless display in
both light and dark modes. The checks covered its tab toolbar in both key
routing modes, command palette, resize and dashboard. All four website routes were exercised
in WebKit and Chromium at widths of 320, 393, 768 and 1440 pixels.

In a two-second idle sample, a pane supervisor went from 72–75 context
switches to zero. The median time for 30 supervised `/usr/bin/true`
launches fell from 33.14 ms to 3.96 ms. On the installed OpenCode binary,
reading the active Mach-O section reduced a capability scan from about
86 MB to 1.3 MB. These are measurements on this Mac.

In the table, **a** denotes a supported path with automated coverage, **b**
denotes a platform-specific integration with a manual check, and **c**
denotes a capability that remains unavailable on macOS.

| Mechanism | macOS behavior today | Mac verification and remaining work |
| --- | --- | --- |
| Running executable: Linux uses `/proc/PID/exe` for relaunching pane, Codex, and Compose helpers, and `/proc/self/exe` for the built-in updater. | **a.** Uses `std::env::current_exe`; the installed executable must still exist at the pathname, unlike Linux's pinned executable inode. | `ct --bin crit platform::tests::installed_path_can_relaunch_the_current_executable`; launch `"$crit" --fresh --agent shell` and open a second pane. Repeat from an installation directory containing a space. Verify replacement/unlink behavior separately; the Linux inode guarantee is not provided. |
| PTY parent monitoring: Linux polls a `pidfd` and `signalfd`; the pane supervisor can also monitor a non-parent using `/proc` start ticks. | **a.** Uses Darwin kqueue process-exit and signal notifications for the direct parent and child. It falls back to bounded polling when registration fails. The direct parent can disappear without a PTY hangup. No arbitrary non-parent monitoring. | `ct --bin crit terminal::posix::tests::losing_its_direct_parent_stops_the_pane_and_supervisor`; `ct --bin crit terminal::tests::spawn_floors_degenerate_sizes` exercises real PTY spawn and resize. Manually run a foreground job and test Ctrl+C, Ctrl+Z, `fg`, and input after split resize. |
| PTY close: Linux `pidfd_send_signal`, procfs child enumeration and subreaper adoption pin and clean up even descendants that call `setsid`. | **a.** `waitid(WNOWAIT)` keeps the direct child's PID/group pinned until signalling; `waitpid` reaps the leader. Termination escalates to KILL for the original pane job group. Jobs that create another process group (even in the same session) or session are not guaranteed to stop; their reaping belongs to the OS. | `ct --bin crit terminal::posix::tests::closing_a_pane_stops_its_original_process_group`. In an interactive Crit shell, run `trap '' TERM; sh -c 'echo $$; exec sleep 60'`, close the pane, then `kill -0 PID` from outside Crit. Confirm separate-group/session behavior is not advertised as guaranteed. |
| Unix integration socket and workspace state: Linux uses a private filesystem socket, monotonic receipt timestamps, and workspace file locking and atomic replacement. | **a.** Same pathname protocol and atomic workspace storage. Darwin's 103-byte socket limit is checked before binding; `/tmp` is a final fallback when `TMPDIR` is too deep. | `ct --bin crit integration::tests::malformed_clients_and_duplicates_cannot_replace_another_session`; `ct --bin crit integration::tests::start_in_skips_bases_too_deep_for_the_socket_path`; `ct --bin crit restore::tests::replacement_is_atomic_and_files_are_private`; `ct --bin crit restore::tests::lock_excludes_second_owner_and_releases_on_drop_without_changing_state`. Run `"$crit" --agent omp` and `"$crit" --agent opencode` (installed agents), drive a lifecycle change, quit and reopen the saved workspace. |
| Unix peer identity: Linux native/check transports use `SO_PEERCRED` to authenticate UID and retrieve a PID for executable and ancestry validation; the integration directory is private. | **b.** The Mac integration listener uses `getpeereid` for effective UID. It cannot authenticate a PID or executable; Linux-only PID-authenticated messages are rejected rather than accepted on UID alone. | `ct --bin crit integration::tests::malformed_clients_and_duplicates_cannot_replace_another_session`. The same-user event must be received and acknowledged. Still verify agent processes under real Mac profiles. |
| Persistent `crit attach`: Linux uses a named tmux server, `current_exe`, Unix process replacement and the regular workspace lock. | **a.** The tmux server follows the canonical state directory across symlinks, including /tmp and /private/tmp. Existing servers named using the original spelling can still be reattached. | `ct --test terminal attach_detach_keeps_the_live_shell_and_its_environment`. Manually run `"$crit" attach --fresh --agent shell`, then `"$crit" detach` from a second terminal, then `"$crit" attach`; verify a shell variable survives and quitting Crit releases the snapshot lock. |
| Checking coordinator file notifications: Linux inotify watches state and eventfd wakes the watcher for shutdown. | **c.** No Mac watcher or `ChecksChanged` producer. Status actions report that checking is unavailable. | `! "$crit" check status --repo "$PWD"`; open Crit and use **Check environment status**. Design a Mac watcher only alongside a safe coordinator. |
| Checking coordinator ownership and IPC: Linux `/proc` identities and pidfds, subreapers, `PR_SET_PDEATHSIG`, abstract Unix sockets, and `SCM_RIGHTS` with `MSG_CMSG_CLOEXEC` protect exclusive leases and prove cleanup before handoff. | **c.** No checks requests, `check exec`, project-exclusive managed environment, or automatic lease release. No unsafe PID-only/UID-only substitute. Native `crit compose` and the project-services view are separate; removal still checks locks and persisted managed ownership. | `! "$crit" check acquire --repo "$PWD"`; `! "$crit" check exec -- /usr/bin/true`; `"$crit" compose --repo "$PWD" version` with Docker. A future coordinator must prove takeover safety and fail-closed cleanup before exposing these commands. |
| Compose local input publication: Linux uses `renameat2(RENAME_NOREPLACE)` with a checked directory FD. | **a.** POSIX `linkat` publishes a complete regular file without replacing a competing destination; unlinks staging via that FD. | `ct --bin crit compose::portable_local_publication_refuses_existing_destinations`; `ct --bin crit compose::tests::local_copy_does_not_restore_tracked_files_or_unignored_inputs`. Verify on APFS and any filesystem on which local overrides are supported; hard-link errors must be reported. |
| Shell/adopted agent detection: Linux reads `/proc` cmdline, cwd, file descriptors and process start identity; shell shims use `/proc/PID/exe`. | **c.** Normal shells still launch. Crit does not install tracking shims or adopt native agents launched in a shell. The CLI help describes this limitation. | `"$crit" --fresh --agent shell`; launch an installed agent from the shell and verify the tab remains a shell. Require process-specific evidence before enabling adoption. |
| Claude/Gemini live checkpointing: Linux verifies `/proc` executable, lineage, process start and CLI registration. Gemini atomically installs the hook using Linux's no-replace *directory* rename. Exit checkpoint uses a pidfd to signal the verified Gemini process. | **c.** No live native checkpoint hooks, `ClaudeChatChanged`/`GeminiChatChanged` producers, Gemini hook installation, or Gemini refresh-at-exit. Explicit saved UUID launch still works; live chat switches are not captured. POSIX regular-file linking does not safely publish an entire directory. | `"$crit" --fresh --agent claude`; `"$crit" --fresh --agent gemini`; switch chats and check that only explicitly saved chat IDs reopen. `! "$crit" __claude-checkpoint`; `! "$crit" __chat-hook`. Future work needs verified native identity plus safe directory publication before installing hooks. |
| Codex shared daemon: Linux authenticates the helper by peer PID, pane ancestry, and `/proc/PID/exe`; inspects `/proc/net/unix` without connecting and uses `/proc/PID/cwd` for the caller. | **c.** No Crit-managed shared-daemon bootstrap/selection; Crit passes normal Codex arguments without adding `--remote unix://`. Crit-managed terminal title tracking and indexed chat lookup still work. | `"$crit" --fresh --agent codex`; confirm that Codex opens using its native default, then reopen a saved Codex chat. Future work requires both caller authenticity and a bounded listener probe. |
| CPU containment: Linux systemd user scopes via `busctl` or delegated cgroup v2 use `/sys`/`/proc` topology, memory and placement, and FIFO gates. | **c.** CPU percentage, memory limit, affinity and live retuning are unavailable; warning uses the existing CPU-limit channel. | `"$crit" --fresh --agent omp --agent-cpu 25`; confirm the startup explanation and the `LOW` indicator. Toggle F3 and immediately type in a shell. Do not claim a quota until an enforceable Mac policy is implemented. |
| CPU scheduling fallback: Linux traverses `/proc/PID/task`, uses `setpriority`, `SCHED_BATCH`/`sched_setscheduler` and timer-slack `prctl`. | **a** for priority inheritance: only a newly opened agent pane and its descendants inherit POSIX niceness; no live retune. **c** for Linux batch scheduling, per-thread retuning and timer slack, covered by the CPU warning. | `ct --bin crit terminal::posix::tests::agent_inherits_the_portable_priority_fallback`; from outside a running agent pane use `ps -o pid,nice,command -p PID`. Compare a new pane after F3 with the running pane and an ordinary shell. |
| Scratch filesystem type: Linux detects tmpfs/ramfs with `statfs` magic, avoids RAM for automatic scratch roots, and reports RAM-backed `/tmp`. | **c.** Scratch remains usable; filesystem backing is unknown and no disk-only classification is claimed. Sandbox status reports the missing detection. | `"$crit" sandbox status`; verify unknown backing and the explicit `/tmp` limitation. A future detector must distinguish RAM-backed mounts before re-enabling the automatic guard. |
| Scratch filesystem space: Linux computes free and used bytes with its `statfs` layout. | **a.** POSIX `statvfs` reports space without depending on Linux's struct layout. | `ct --bin crit sandbox::tests::portable_filesystem_space_reports_accessible_capacity`; compare `"$crit" sandbox status` with `df -k` for the listed scratch mount. |
| Scratch cleaner priority: Linux selects calling-thread nice 19 and `ioprio_set` idle class. | **a.** The automatic cleaner sets Darwin background scheduling on its own thread, reducing CPU and I/O priority. | `ct --bin crit sandbox::tests::idle_priority_backgrounds_only_the_cleaner_thread`. |
| Updater watchdog: Linux uses GNU `timeout` when installed, otherwise a subreaper with signal and `/proc` descendant cleanup. | **a.** The watchdog waits for a Darwin process-exit event or its deadline and retains the unreaped process-group leader until cleanup. Detached groups are outside its guarantee. | `ct --bin crit updates::watchdog::tests::portable_watchdog_reports_status_and_clears_a_timed_out_process_group`; `"$crit" __update-watchdog 100 50 /bin/sh -c 'trap "" TERM; sleep 10 & wait'; test "$?" -eq 124`. Check for no surviving same-group child. |
| OpenCode npm release dependency: Linux checks the exact `@opencode/cli-linux-*` package. | **b.** Verifies `@opencode/cli-darwin-arm64` for Apple Silicon before a pinned update, as published in [OpenCode's npm launcher metadata](https://registry.npmjs.org/@opencode%2Fcli/latest). | `ct --bin crit updates::tests::npm_release_metadata_requires_matching_v2_launcher_and_platform_versions`; start with an older V2 installation and a notification-only policy; confirm against `npm view @opencode/cli optionalDependencies`. |
| Claude/Gemini managed update policy: Linux reads `/etc` defaults, detects standalone Gemini via ELF, and can query a Linux system package owner. | **b.** Uses the [documented Claude Code settings file](https://code.claude.com/docs/en/managed-settings) and [documented Gemini system files](https://geminicli.com/docs/reference/configuration/), honors Gemini path overrides, keeps Homebrew notifications, and recognizes native/universal Mach-O via the [Apple loader](https://github.com/apple-oss-distributions/xnu/blob/main/EXTERNAL_HEADERS/mach-o/loader.h) and [fat header](https://github.com/apple-oss-distributions/xnu/blob/main/EXTERNAL_HEADERS/mach-o/fat.h) constants. **c.** No Linux package-manager probes or Mac system installer receipt/MDM inspection. | `brew list --cask claude-code; brew list --formula gemini-cli; file "$(command -v gemini)"`; launch `"$crit"` with an older Homebrew or standalone installation, then repeat with vendor-documented managed notifications off. Compare Crit's notice against the actual installer and configured policy. Do not modify a managed machine's policies for a smoke test. |
| URL opener: Linux uses `xdg-open`. | **b.** Uses `open` with the same exact validated URL and error channel. | Run `"$crit" --fresh --agent shell`, enter `printf '%s\n' 'https://example.com/?crit=macos'`, click the printed URL. Check the complete target opened. |
| Local clipboard: Linux uses `wl-paste`, `xclip`, `xsel` for reads and OSC 52 for writes. | **b.** Uses `pbpaste` and `pbcopy` for Crit's local paste and selection copy; validated agent OSC 52 writes still go to the outer terminal. The local clipboard belongs to the Mac session, not an SSH client's terminal. | `printf 'Crit – clipboard\n\n' | /usr/bin/pbcopy`; launch `"$crit" --fresh --agent shell`, paste via the forwarded local shortcut or middle-click, then select text in Crit and check `/usr/bin/pbpaste | od -An -tx1`. Verify the Unicode bytes and trailing newlines on read. |
| Kitty remote colors: Linux accepts `unix:@…` abstract endpoints as well as filesystem paths. | **c** for abstract endpoints: the filesystem socket and configured-color fallback still work. | `"/Applications/kitty.app/Contents/MacOS/kitty" -o allow_remote_control=socket-only --listen-on "unix:/tmp/crit-kitty-$$" "$crit" --fresh --agent shell`; query foreground/background from a pane and compare with Kitty. Abstract addresses must not be required. |
| Desktop descriptor family check: Linux uses `SO_DOMAIN` before adopting a Unix datagram FD. | **a.** POSIX `getsockname` checks the family before Crit adopts the descriptor. | `ct --bin crit desktop_frame::portable_socket_domain_distinguishes_unix_from_inet`. A live frame/control test needs a desktop launcher. |
| Native desktop: Linux launches the GTK/VTE Python renderer. | **c.** `crit desktop` reports unavailable; the TUI and tmux attachment are available. | `! "$crit" desktop`; verify the message directs users to the terminal. No native launcher is shipped for macOS. |

Live provider sign-in, installer changes and the opt-in OpenCode V2 check
require the corresponding account or installation.
The remaining unavailable features are project-exclusive checking, automatic shell
adoption, live Claude/Gemini chat checkpoints, Crit-managed Codex daemon reuse,
agent percentage/memory/affinity limits and live retuning, RAM-backed scratch
classification, abstract sockets, Linux installer queries,
and the native desktop window. POSIX pane/watchdog cleanup is limited to the
original job group even after these smoke tests pass.
