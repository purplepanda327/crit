# macOS build and verification

## Update a paired Mac

For a published version, use the [Mac update steps](mac-setup.md#update-an-existing-installation). The same installer and release workflow support Apple Silicon and Intel. Keep the existing pairing. Run `crit --version` and `crit link status` in another terminal. Each running window uses the build it started with.

For source verification, start from a clean checkout of the revision under test. Run the native checks below and use the resulting binary with `CRIT_NO_SELF_UPDATE=1` so a cached release cannot replace it during testing. Leave busy workspaces running.

### Paired-device checks

1. Use disposable profiles and projects. With Crit running on the Mac and a reachable SSH destination, check that `crit link status` lists the expected peer. Enable **F2**, then **s**, in a local project on each device. Verify that a saved edit arrives on the next round and a simultaneous edit to the same file leaves both versions in place. Repeat with two equally named plain folders in personal profiles. Check the [matching and conflict rules](linked-instances-handoff.md#auto-sync).
2. Open a disposable Codex chat in both devices’ own Crit windows. Send several sentences in one paragraph so Codex wraps it onto at least three rows on the host. Split the Linux pane side by side, then resize or zoom it. Check the word breaks and message background across the pane, the prompt, the right-hand footer, and input from both devices. Reverse the widths and scroll back while the other device continues typing. A supported dedicated Codex session with a saved turn uses a viewer-sized frontend by default. Each frontend keeps its own draft. For the shared terminal check, set `"linked_codex_view": "mirror"` in the viewing profile’s settings and reopen the view. The host then runs one PTY and each viewer fits its output locally. The native regression is `cargo test --locked --test link linked_chat_fits_both_terminals_while_they_resize_and_switch_tabs`. In disposable profiles, also check OpenCode’s command palette, the OMP provider picker, the Claude Code theme picker, and Gemini’s folder trust dialog. Open the linked tab while the panel is visible. Resize in both directions, pan with **Option+Shift+arrows**, and dismiss the panel. Check the underlying chat and cursor. The attachment regression is `cargo test --locked --test link attaching_inside_an_agent_picker_keeps_its_columns_and_restores_the_chat`.
3. In a disposable personal chat, close the linked tab on the viewing device. Cancel once and verify that the host can still send input. Close it again and confirm the named host. Verify that the same chat closes on the host. Use a fresh disposable chat with the host and viewer reversed for the return direction.
4. For company chats, configure work access on the direct Workbox–Air pairing and link a disposable work project on both devices. Verify that the chat tab opens its live terminal on each trusted device, and that its row on ordinary personal Linux offers status only. [Work chats on Workbox and a MacBook Air](linked-instances-handoff.md#work-chats-on-workbox-and-a-macbook-air)

## Build and run verification on a Mac

Install Apple Command Line Tools (`xcode-select --install` if needed), stable Rust, Git, tmux and fish. Docker, Kitty and real agent installations are only needed for the corresponding manual checks. Run the following from the source checkout in Bash or Zsh. The short temporary path leaves room for Unix socket names.

```sh
case "$(uname -m)" in
  arm64) target=aarch64-apple-darwin ;;
  x86_64) target=x86_64-apple-darwin ;;
  *) echo "Unsupported Mac architecture" >&2; exit 1 ;;
esac
xcode-select -p
rustup target add "$target"
cargo build --locked --target "$target"
cargo check --locked --all-targets --target "$target"
export TMPDIR=/tmp CRIT_NO_SELF_UPDATE=1
crit="$PWD/target/$target/debug/crit"
test_crit_mac() { cargo test --locked --target "$target" "$@"; }
test_crit_mac --test ssh_setup --test link -- --test-threads=2
test_crit_mac --bin crit link::auto::
test_crit_mac --bin crit offload_
test_crit_mac --bin crit self_update::
test_crit_mac --bin crit updates::
test_crit_mac --bin crit terminal::
test_crit_mac --bin crit integration::
test_crit_mac --bin crit restore::
test_crit_mac --bin crit sandbox::
test_crit_mac --bin crit compose::
test_crit_mac --test cli
test_crit_mac --test terminal profile_projects_dir_scopes_startup_and_new_tab_pickers
test_crit_mac --test terminal hosted_picker_signs_in_per_profile_clones_and_reuses_a_renamed_checkout
test_crit_mac --test terminal attach_detach_keeps_the_live_shell_and_its_environment
test_crit_mac --test terminal mac_shell_codex
```

The [release workflow](../.github/workflows/mac-install.yml) also signs both Mac builds, verifies the installer for the exact commit and checks the packaged build identity. The hosted picker tests use stand-in CLIs. A live GitLab login requires a separate check on the intended server.

In Ghostty, run `"$crit" setup ghostty` once. Run `"$crit" --no-persist --agent shell`,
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
| Running executable: Linux uses `/proc/PID/exe` for relaunching pane, Codex, and Compose helpers, and `/proc/self/exe` for the built-in updater. | **a.** Uses `std::env::current_exe`. Each verified build has a separate cache directory so a newer release can coexist with a live workspace. Helpers need a valid executable path. | `test_crit_mac --bin crit platform::tests::installed_path_can_relaunch_the_current_executable`; launch `"$crit" --fresh --agent shell` and open a second pane. Repeat from an installation directory containing a space. Verify replacement/unlink behavior separately; the Linux inode guarantee is not provided. |
| PTY parent monitoring: Linux polls a `pidfd` and `signalfd`; the pane supervisor can also monitor a non-parent using `/proc` start ticks. | **a.** Uses Darwin kqueue process-exit and signal notifications for the direct parent and child. It falls back to bounded polling when registration fails. The direct parent can disappear without a PTY hangup. No arbitrary non-parent monitoring. | `test_crit_mac --bin crit terminal::posix::tests::losing_its_direct_parent_stops_the_pane_and_supervisor`; `test_crit_mac --bin crit terminal::tests::spawn_floors_degenerate_sizes` exercises real PTY spawn and resize. Manually run a foreground job and test Ctrl+C, Ctrl+Z, `fg`, and input after split resize. |
| PTY close: Linux `pidfd_send_signal`, procfs child enumeration and subreaper adoption pin and clean up even descendants that call `setsid`. | **a.** `waitid(WNOWAIT)` keeps the direct child's PID/group pinned until signalling; `waitpid` reaps the leader. Termination escalates to KILL for the original pane job group. Jobs that create another process group (even in the same session) or session are not guaranteed to stop; their reaping belongs to the OS. | `test_crit_mac --bin crit terminal::posix::tests::closing_a_pane_stops_its_original_process_group`. In an interactive Crit shell, run `trap '' TERM; sh -c 'echo $$; exec sleep 60'`, close the pane, then `kill -0 PID` from outside Crit. Confirm separate-group/session behavior is not advertised as guaranteed. |
| Unix integration socket and workspace state: Linux uses a private filesystem socket, monotonic receipt timestamps, and workspace file locking and atomic replacement. | **a.** Same pathname protocol and atomic workspace storage. Darwin's 103-byte socket limit is checked before binding; `/tmp` is a final fallback when `TMPDIR` is too deep. | `test_crit_mac --bin crit integration::tests::malformed_clients_and_duplicates_cannot_replace_another_session`; `test_crit_mac --bin crit integration::tests::start_in_skips_bases_too_deep_for_the_socket_path`; `test_crit_mac --bin crit restore::tests::replacement_is_atomic_and_files_are_private`; `test_crit_mac --bin crit restore::tests::lock_excludes_second_owner_and_releases_on_drop_without_changing_state`. Run `"$crit" --agent omp` and `"$crit" --agent opencode` (installed agents), drive a lifecycle change, quit and reopen the saved workspace. |
| Unix peer identity: Linux native/check transports use `SO_PEERCRED` to authenticate UID and retrieve a PID for executable and ancestry validation; the integration directory is private. | **b.** The Mac integration listener uses `getpeereid` for effective UID. It cannot authenticate a PID or executable; Linux-only PID-authenticated messages are rejected rather than accepted on UID alone. | `test_crit_mac --bin crit integration::tests::malformed_clients_and_duplicates_cannot_replace_another_session`. The same-user event must be received and acknowledged. Still verify agent processes under real Mac profiles. |
| Persistent `crit attach`: Linux uses a named tmux server, `current_exe`, Unix process replacement and the regular workspace lock. | **a.** The tmux server follows the canonical state directory across symlinks, including /tmp and /private/tmp. Existing servers named using the original spelling can still be reattached. | `test_crit_mac --test terminal attach_detach_keeps_the_live_shell_and_its_environment`. Manually run `"$crit" attach --fresh --agent shell`, then `"$crit" detach` from a second terminal, then `"$crit" attach`; verify a shell variable survives and quitting Crit releases the snapshot lock. |
| Checking coordinator file notifications: Linux inotify watches state and eventfd wakes the watcher for shutdown. | **c.** No Mac watcher or `ChecksChanged` producer. Status actions report that checking is unavailable. | `! "$crit" check status --repo "$PWD"`; open Crit and use **Check environment status**. Design a Mac watcher only alongside a safe coordinator. |
| Checking coordinator ownership and IPC: Linux `/proc` identities and pidfds, subreapers, `PR_SET_PDEATHSIG`, abstract Unix sockets, and `SCM_RIGHTS` with `MSG_CMSG_CLOEXEC` protect exclusive leases and prove cleanup before handoff. | **c.** No checks requests, `check exec`, project-exclusive managed environment, or automatic lease release. No unsafe PID-only/UID-only substitute. Native `crit compose` and the project-services view are separate; removal still checks locks and persisted managed ownership. | `! "$crit" check acquire --repo "$PWD"`; `! "$crit" check exec -- /usr/bin/true`; `"$crit" compose --repo "$PWD" version` with Docker. A future coordinator must prove takeover safety and fail-closed cleanup before exposing these commands. |
| Compose local input publication: Linux uses `renameat2(RENAME_NOREPLACE)` with a checked directory FD. | **a.** POSIX `linkat` publishes a complete regular file without replacing a competing destination; unlinks staging via that FD. | `test_crit_mac --bin crit compose::portable_local_publication_refuses_existing_destinations`; `test_crit_mac --bin crit compose::tests::local_copy_does_not_restore_tracked_files_or_unignored_inputs`. Verify on APFS and any filesystem on which local overrides are supported; hard-link errors must be reported. |
| Agents launched from a shell | **b.** Shell launchers use the installed Crit executable to set chat permission defaults. For Codex, Crit matches the terminal thread title to a foreground process group, verifies the interactive CLI arguments and reads its working directory with Darwin process APIs. Automatic shell tracking for other agents requires Linux. | Run `test_crit_mac --test terminal mac_shell_codex`. With Codex enabled, start it in a shell, switch chats, quit Crit with F10 and run `crit resume`. The selected chat reopens in its original directory. |
| Claude/Gemini live checkpointing: Linux verifies `/proc` executable, lineage, process start and CLI registration. Gemini atomically installs the hook using Linux's no-replace *directory* rename. Exit checkpoint uses a pidfd to signal the verified Gemini process. | **c.** No live native checkpoint hooks, `ClaudeChatChanged`/`GeminiChatChanged` producers, Gemini hook installation, or Gemini refresh-at-exit. Explicit saved UUID launch still works; live chat switches are not captured. POSIX regular-file linking does not safely publish an entire directory. | `"$crit" --fresh --agent claude`; `"$crit" --fresh --agent gemini`; switch chats and check that only explicitly saved chat IDs reopen. `! "$crit" __claude-checkpoint`; `! "$crit" __chat-hook`. Future work needs verified native identity plus safe directory publication before installing hooks. |
| Codex shared daemon: Linux authenticates the helper by peer PID, pane ancestry, and `/proc/PID/exe`; inspects `/proc/net/unix` without connecting and uses `/proc/PID/cwd` for the caller. | **c.** No Crit-managed shared-daemon bootstrap/selection; Crit passes normal Codex arguments without adding `--remote unix://`. Crit-managed terminal title tracking and indexed chat lookup still work. | `"$crit" --fresh --agent codex`; confirm that Codex opens using its native default, then reopen a saved Codex chat. Future work requires both caller authenticity and a bounded listener probe. |
| Agent priority. The Linux pane supervisor applies POSIX niceness, batch scheduling and timer coalescing to newly opened background agents. | **a.** The Mac supervisor applies POSIX niceness. On both platforms the OS allocates CPU and memory. | Run `test_crit_mac --bin crit terminal::posix::tests::agent_inherits_background_priority` and inspect a new agent with `ps -o pid,nice,command -p PID`. Compare an agent with an ordinary shell. |
| Scratch filesystem type: Linux detects tmpfs/ramfs with `statfs` magic, avoids RAM for automatic scratch roots, and reports RAM-backed `/tmp`. | **c.** Scratch remains usable; filesystem backing is unknown and no disk-only classification is claimed. Sandbox status reports the missing detection. | `"$crit" sandbox status`; verify unknown backing and the explicit `/tmp` limitation. A future detector must distinguish RAM-backed mounts before re-enabling the automatic guard. |
| Scratch filesystem space: Linux computes free and used bytes with its `statfs` layout. | **a.** POSIX `statvfs` reports space without depending on Linux's struct layout. | `test_crit_mac --bin crit sandbox::tests::portable_filesystem_space_reports_accessible_capacity`; compare `"$crit" sandbox status` with `df -k` for the listed scratch mount. |
| Scratch cleaner priority: Linux selects calling-thread nice 19 and `ioprio_set` idle class. | **a.** The automatic cleaner sets Darwin background scheduling on its own thread, reducing CPU and I/O priority. | `test_crit_mac --bin crit sandbox::tests::idle_priority_backgrounds_only_the_cleaner_thread`. |
| The updater watchdog holds the profile update lock through installer exit, even if the window closes. Linux uses a subreaper with signal and `/proc` descendant cleanup. | **a.** The watchdog waits for a Darwin process-exit event or its deadline and retains the unreaped process-group leader until cleanup. Detached groups are outside its guarantee. | `test_crit_mac --bin crit updates::watchdog::tests::portable_watchdog_reports_status_and_clears_a_timed_out_process_group`; `"$crit" __update-watchdog 100 50 /bin/sh -c 'trap "" TERM; sleep 10 & wait'; test "$?" -eq 124`. Check for no surviving same-group child. |
| OpenCode npm release dependency: Linux checks the exact `@opencode/cli-linux-*` package. | **b.** For stable OpenCode 2 outside Homebrew, verifies the matching `@opencode/cli-darwin-arm64` or `@opencode/cli-darwin-x64` version before an upgrade. | `test_crit_mac --bin crit updates::tests::npm_release_metadata_requires_matching_v2_launcher_and_platform_versions`; start with an older V2 installation and a notification-only policy; confirm against `npm view @opencode/cli optionalDependencies`. |
| Homebrew agent updates | **a.** Crit checks the owning formula or cask with `brew outdated`, including third-party formula taps. Eligible upgrades use the same Homebrew installation. Outside Homebrew, OMP owns automatic updates when `update.auto` is on. | `test_crit_mac --bin crit updates::installer::` and `test_crit_mac --bin crit updates::codex::` use simulated package managers. Check `crit artifacts` for the update log on a real installation. |
| Claude/Gemini managed update policy: Linux reads `/etc` defaults, detects standalone Gemini via ELF, and can query a Linux system package owner. | **b.** Uses the [documented Claude Code settings file](https://code.claude.com/docs/en/managed-settings) and [documented Gemini system files](https://geminicli.com/docs/reference/configuration/), honors Gemini path overrides, applies the configured installation or notification policy to Homebrew upgrades, and recognizes native/universal Mach-O via the [Apple loader](https://github.com/apple-oss-distributions/xnu/blob/main/EXTERNAL_HEADERS/mach-o/loader.h) and [fat header](https://github.com/apple-oss-distributions/xnu/blob/main/EXTERNAL_HEADERS/mach-o/fat.h) constants. **c.** No Linux package-manager probes or Mac system installer receipt/MDM inspection. | `brew list --cask claude-code; brew list --formula gemini-cli; file "$(command -v gemini)"`; launch `"$crit"` with an older Homebrew or standalone installation, then repeat with vendor-documented managed notifications off. Use `crit artifacts` to locate the agent update log and compare its notices with the actual installer and configured policy. Do not modify a managed machine's policies for a smoke test. |
| URL opener: Linux uses `xdg-open`. | **b.** Uses `open` with the same exact validated URL and error channel. | Run `"$crit" --fresh --agent shell`, enter `printf '%s\n' 'https://example.com/?crit=macos'`, click the printed URL. Check the complete target opened. |
| Local clipboard: Linux uses `wl-paste`, `xclip`, `xsel` for reads and OSC 52 for writes. | **b.** Uses `pbpaste` and `pbcopy` for Crit's local paste and selection copy; validated agent OSC 52 writes still go to the outer terminal. The local clipboard belongs to the Mac session, not an SSH client's terminal. | `printf 'Crit – clipboard\n\n' | /usr/bin/pbcopy`; launch `"$crit" --fresh --agent shell`, paste via the forwarded local shortcut or middle-click, then select text in Crit and check `/usr/bin/pbpaste | od -An -tx1`. Verify the Unicode bytes and trailing newlines on read. |
| Kitty remote colors: Linux accepts `unix:@…` abstract endpoints as well as filesystem paths. | **c** for abstract endpoints: the filesystem socket and configured-color fallback still work. | `"/Applications/kitty.app/Contents/MacOS/kitty" -o allow_remote_control=socket-only --listen-on "unix:/tmp/crit-kitty-$$" "$crit" --fresh --agent shell`; query foreground/background from a pane and compare with Kitty. Abstract addresses must not be required. |
| Desktop descriptor family check: Linux uses `SO_DOMAIN` before adopting a Unix datagram FD. | **a.** POSIX `getsockname` checks the family before Crit adopts the descriptor. | `test_crit_mac --bin crit desktop_frame::portable_socket_domain_distinguishes_unix_from_inet`. A live frame/control test needs a desktop launcher. |
| Native desktop: Linux launches the GTK/VTE Python renderer. | **c.** `crit desktop` reports unavailable; the TUI and tmux attachment are available. | `! "$crit" desktop`; verify the message directs users to the terminal. No native launcher is shipped for macOS. |

Live provider sign-in, installer changes and the opt-in OpenCode V2 check
require the corresponding account or installation.
The remaining unavailable features are project-exclusive checking, shell tracking
for agents other than Codex, live Claude/Gemini chat checkpoints, Crit-managed Codex daemon reuse,
RAM-backed scratch classification, abstract sockets, Linux installer queries,
and the native desktop window. POSIX pane/watchdog cleanup is limited to the
original job group even after these smoke tests pass.
