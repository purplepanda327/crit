# Crit

Crit is a Linux and macOS terminal workspace for coding agents and shells. Keep sessions in project tabs, open branches in separate Git worktrees, and move active chats between paired devices. Plain folders work too.

## Get started

On a Mac, pull this checkout and run `./scripts/setup-mac.sh personal` in your personal login. In your separate work login, run `./scripts/setup-mac.sh work --via desktop`. The installer sets up Crit, the selected agents and an authenticated SSH link. It can also install locally while the desktop is off. [Mac setup and first-time SSH enrollment](docs/mac-setup.md)

From the root of this checkout, install with a current stable Rust toolchain. Make sure Cargo’s bin directory is on your `PATH`.

```sh
cargo install --locked --path .
crit settings
crit
```

Crit opens the newest verified build on your machine. It checks GitHub Releases in the background and saves updates for your next window. A source installation can fetch its first release on the first launch. Each successful release build from `main` publishes executables for Apple Silicon, Intel Macs, and 64-bit ARM and x86 Linux. Running workspaces keep their sessions and use the same build for new tabs. To try the update alongside one, run `crit --no-persist` in a separate terminal. Use `crit --version` to see the active build or `CRIT_NO_SELF_UPDATE=1 crit` to run a pinned installation. Older installations need one upgrade to a build with the checker. [Crit releases](https://github.com/purplepanda327/crit/releases)

When testing local edits, run `CRIT_NO_SELF_UPDATE=1 cargo run -- --repo .` to open the build from your checkout.

In settings, enable the agent CLIs installed in this environment. Crit supports OMP, Codex CLI, Claude Code, Gemini CLI, and OpenCode. A terminal is always available. The first enabled agent is the default. Settings live in `$XDG_CONFIG_HOME/crit/settings.json`, or `~/.config/crit/settings.json` by default. Run the settings editor inside Workbox to configure its profile separately.

Each workspace launch or reconnect checks all five agent CLIs on `PATH`, including those disabled in the profile. Shells and the project picker open while checks run. Crit waits only for the agents it needs to start or restore. Overlapping launches share checks. Existing chats keep running. Open a new tab to use an updated CLI.

For all five Homebrew agents, Crit uses `brew outdated` and upgrades the formula or cask that owns the command. Homebrew refreshes its catalog on its normal schedule. Outside Homebrew, OMP handles its own installation when `update.auto` is enabled. Crit respects pins and provider update restrictions and skips missing tools and project-local npm commands. Failures and manual upgrade notices go to a private log. Run `crit artifacts` to see its location.

Project pickers use **`~/development` on Linux** and **`~/code` on macOS**. Each login resolves `~` to its own home. Run `crit settings projects-dir` to see the folder or `crit settings projects-dir ~/projects` to choose another one. This profile setting, `projects_dir`, scopes project discovery and relative paths. You can also open any checkout explicitly by path.

### Open a project from another device

Press **Ctrl+Shift+T** and type to search **Local**, or press **Tab** for **GitHub** and **Shift+Tab** for **GitLab**. You can also click a source. On first use, press **Enter** to sign in for this Crit profile with GitHub CLI (`gh`) or GitLab CLI (`glab`). For a company GitLab, type its hostname before pressing **Enter**. Local browsing works without either CLI.

Select a repository to open a matching clone. If it’s already open, **New tab** starts a fresh session in that checkout and keeps your current session available. For a new clone, press **Enter** to use your projects folder (`~/code` on macOS). You can also browse or paste another parent folder. **Use** applies to this clone only. **Set as default and clone** saves that folder for this profile’s Local, GitHub and GitLab pickers. Crit remembers one-off locations when you reopen a hosted repository.

Crit compares the host and full repository path, including the owner or group. It can find a renamed folder and recognize SSH and HTTPS copies. A clean branch tracking the same branch on `origin` can fast-forward. If you have multiple matching clones, choose one in **Local**.

**Moving a chat with F2 also moves your saved work.** Pair the devices and run `crit link project` once in each copy of the Git repository. Crit sends unpushed commits, saved edits and new files directly between devices. Git-ignored untracked files stay local. This works without a hosting account or Git remote. If both devices have independent work, Crit opens a separate worktree on the receiving device.

**To keep a project in sync**, open its local copy on each paired device and press **F2**, then **s**, or click **Auto-sync**. Crit links Git checkouts for you. Plain folders can sync too when both have the same folder name. Crit checks the paired connection about every 20 seconds and shows conflicts in F2. [See what travels and how to pause sync](docs/linked-instances-handoff.md#auto-sync).

Signing in also enables background pushes after a successful handoff for your own personal GitHub repositories and tracked projects on the signed-in GitLab host. Only committed changes on an existing matching upstream branch are eligible. See [project matching, private transfers and account settings](docs/linked-instances-handoff.md#project-sources).

### Start a workspace

Crit starts and resumes all five coding agents in YOLO mode. OMP gets `--auto-approve`, OpenCode gets `--auto`, Claude Code skips permission prompts, and Gemini automatically approves tool calls. Codex skips approvals and disables its own sandbox. The same defaults apply when you open an enabled agent’s standard chat interface by name in a Crit shell. An explicit permission flag takes precedence. OpenCode honors explicit deny rules, and a custom remote Codex server controls its own permissions.

To start directly in the current folder with a shell, run `crit --repo . --agent shell`. For Ghostty on macOS, run `crit setup ghostty` once. In a Ghostty tab, plain `crit` takes over that tab’s shortcuts. **⌘T** or **Ctrl+Shift+T** opens a Crit tab, **Ctrl+Tab** switches tabs, and **⌘W** opens Crit’s close confirmation. **F12** returns shortcuts to Ghostty and toggles them back. Quitting Crit restores the previous bindings. **⌘C**, **⌘V**, and font-size shortcuts keep their Ghostty behavior. If macOS prompts to control Ghostty, allow it to activate the tab’s key table. For Kitty’s window-specific shortcuts, run `crit setup kitty` and reload the Kitty configuration.

If you installed the terminal bindings before this release, rerun `crit setup ghostty` or `crit setup kitty` and reload the terminal configuration to pick up the new session shortcut.

## Open and manage sessions

Plain `crit` restores your workspace. With nothing saved, it starts your default program in the current Git checkout, or a shell if the program is missing or you’re outside Git. Use `crit --fresh` to choose a different starting folder for a new saved workspace.

New agent panes use background CPU priority. They can use spare cores and yield when other programs need CPU time. The OS allocates memory on demand. Managed Compose checks use only the resource limits a project specifies.

Run `crit` to open your workspace. On a graphical login with Rex Rune, the `rex` CLI and a running local Rex server, Crit opens the workspace in Rex Rune. Closing that window leaves the agents running on the host. Crit uses the personal Unix socket or the local socket named by `REX_SERVER`. [Rex Rune](https://github.com/shuv1337/rex-rune) · [Rex server and CLI](https://www.superlogical.com/rex/docs/reference/cli)

In a terminal-only login, Crit uses tmux when available. A terminal already inside a multiplexer, or using Crit’s native Kitty or Ghostty shortcuts without Rex, opens Crit directly. Use `crit --no-persist` to run directly in any terminal. Closing a direct window saves supported conversations for the next launch. A second plain `crit` window can work independently and shows **Unsaved** while the first owns the workspace.

| Action | How |
| --- | --- |
| Start another session here | **Ctrl+Shift+N** (**⌘N** in Ghostty) uses the default program. To choose a program, use **New agent / shell session** in the command palette. |
| Open a tab | Press **Ctrl+Shift+T**, type or paste a project name or path, then press **Enter**. An open checkout returns to its existing session. **↑/↓** browses destinations and **←/→** changes the program. In a linked project, **This checkout · automatic host** picks an eligible device by running jobs per CPU and opens its terminal here. |
| Split the terminal | **Ctrl+Shift+,** opens a shell beside the focused session. **Ctrl+Shift+.** opens one below. Switch direction to keep both panes or repeat the shortcut for full width. To split into a new worktree, use **Split** in the command palette. |
| See chats across Crit instances | Click **All ▾** in the top row to show chats on one device. Click a chat to use it on its host. Work chats show status on other devices unless the two profiles grant each other work access. See [Linked environments](docs/linked-instances-handoff.md). |
| Move a chat between devices | Press **F2** for all reported jobs. Click a device name or use **←/→** to filter. Choose a job with **↑/↓** and **Enter**. A local chat offers destinations. A remote chat offers to move here. |
| Hand off before shutting down | Press **F10**, then **m**, to move eligible chats to an awake device with access to their project. Inherited chats keep their job IDs and appear with **(inherited)**. |
| Close a tab or clean worktrees | **Ctrl+Shift+Q** closes the focused tab. Find **Clean linked worktrees** in **Ctrl+Shift+P** to review checkouts for removal. |
| Find a command | Press **Ctrl+Shift+P** and type its name. Run `crit keys` for the full shortcut list. |
| Reopen work | Run `crit resume` to join the live workspace or reopen saved tabs and supported conversations. `crit attach` explicitly joins a persistent workspace, including one already on screen. `crit detach` disconnects its viewers and keeps its agents running. **F10** quits the hosted workspace and saves it. |

To view one live chat on two devices, open Crit on each paired device and select the chat in the top row. Once a dedicated Codex chat in a linked checkout has a saved turn, opening it on the second device starts a Codex frontend sized to that device’s pane. Both show the same submitted messages and streamed replies. Each frontend keeps its own unsent draft, scroll position and menus. Closing the viewing window leaves the hosted conversation running.

To follow another device’s unsent typing, set `"linked_codex_view": "mirror"` in the viewing profile’s `settings.json` and reopen the view. A mirror fits the host’s terminal cells to the viewer. Crit also uses this for other CLIs, older Codex versions and sessions opened before native views were available. Fixed layouts in a mirror can require horizontal panning.

OpenCode starts with its right sidebar hidden, giving the chat and draft the full pane. Scroll in the conversation to read text that wraps onto earlier rows. If a fixed grid such as a picker overflows, **Alt+Shift+arrows** pans it (**Option+Shift+arrows** on Mac). Typing returns to the live cursor. If you run `crit attach` twice against the same tmux workspace, tmux shares one screen across its clients. A smaller client follows the cursor in that shared screen.

For a graphical window on Linux, run `crit desktop`. It uses Python 3, PyGObject, GTK 3, and VTE 2.91. For details on session restoration, agent updates, check environments, and scratch cleanup, run `crit --help`.
