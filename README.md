# Crit

Crit is a Linux and macOS terminal workspace for coding agents and shells. Keep sessions in project tabs, see every Git worktree your agents make and remove it in one click, and move active chats between paired devices. Plain folders work too.

[Mac setup](docs/mac-setup.md) · [Pair devices](docs/linked-instances-handoff.md#setup) · [Auto-sync](docs/linked-instances-handoff.md#auto-sync) · [Move a chat](docs/linked-instances-handoff.md#move-a-job) · [Development notes](docs/next-steps-handoff.md)

## Get started

**On macOS**, run `./scripts/setup-mac.sh personal` from the checkout to install Crit and the agent CLIs and pair with your SSH destination `desktop`. Add `--local` to skip pairing. For a separate work login and Workbox, follow [Mac setup and first-time SSH enrollment](docs/mac-setup.md).

**To install from source on Linux or macOS**, run these commands from the root of the checkout with stable Rust and Cargo’s bin directory on your `PATH`.

```sh
cargo install --locked --path .
crit settings
crit
```

In `crit settings`, press **Space** to enable or disable an agent, **d** to make it the default and **Enter** to save. A shell is always available. Inside Crit, use **F1** and type `/setting` to reopen the editor. Each profile has its own `$XDG_CONFIG_HOME/crit/settings.json` (usually `~/.config/crit/settings.json`).

### Updates

A workspace opens on the latest build from [GitHub Releases](https://github.com/purplepanda327/crit/releases). If GitHub or the download is slow, **Crit** opens the newest verified build you already have and finishes in the background. The release workflow builds for Apple Silicon, Intel Macs, and 64-bit ARM and x86 Linux.

An open workspace keeps checking. **↑ Update** appears at the top right when a newer build is ready. Click it, or press **F10**, then **u**, to restart on it in the same window. Saved chats reopen and shells start over, so Crit tells you how many panes are still working and never restarts by itself. Run `crit --version` to see the build a new launch will use. To test local edits, use `CRIT_NO_SELF_UPDATE=1 cargo run --locked -- --repo .`.

**Agent CLIs** get a separate check at workspace launch or reconnect. Crit checks installed OMP, Codex CLI, Claude Code, Gemini CLI and OpenCode commands on `PATH`, including agents hidden in the profile. Shells and the picker open while checks run. Crit waits only for agents it needs to start or restore. Existing chats keep running. Start a fresh session to use a new CLI.

For Homebrew installs, Crit uses `brew outdated` and upgrades the owning formula or cask, including formulae from third-party taps. Outside Homebrew, OMP handles its own installation when `update.auto` is enabled. Crit respects pins and provider update restrictions and skips missing tools and project-local npm commands. Update failures and manual upgrade notices go to a private log. Run `crit artifacts` to find it.

### Open a local or hosted project

Press **Ctrl+Shift+T** to open **New tab**. Use **←/→** to choose an agent or Terminal.

| Source | How to open it | If the checkout is already open |
| --- | --- | --- |
| Local | Type or paste a project name or path and press **Enter**. | The default selection focuses the existing session. |
| GitHub | Press **Tab**. Sign in with GitHub CLI (`gh`) on first use. | Starts another session in the same checkout. |
| GitLab | Press **Shift+Tab**. Enter a company hostname if needed and sign in with GitLab CLI (`glab`). | Starts another session in the same checkout. |

Crit looks for projects in **`~/development` on Linux** and **`~/code` on macOS**. Run `crit settings projects-dir` to see the current folder, `crit settings projects-dir ~/projects` to change it, or `crit settings projects-dir --reset` to restore the platform default. Explicit paths work outside this folder.

Selecting a hosted repository looks for a matching `origin` by host and full repository path. A clean branch tracking the same branch on `origin` can fast-forward. If several clones match, choose one in **Local**. For a new clone, press **Enter** to use your projects folder or browse to another parent. **Use** applies once. **Set as default and clone** changes the projects folder for all three sources. Crit remembers one-off clone locations.

### Open a project from another device

**Keep two copies in sync.** [Pair the devices](docs/linked-instances-handoff.md#setup), then open the project locally on each device and press **F2**, then **s**, or click **Auto-sync**. The switch starts off for every project. Crit checks about every 20 seconds over the paired connection, including after reconnecting. No hosting account is required.

- For **Git**, Crit links the main checkout for you. Copies with matching history, branch and origin can exchange unpushed commits, saved edits and new files.
- For **plain folders**, enable folders with the same final name on paired personal devices, such as `~/development/notes` and `~/code/notes`.
- Conflicting edits stay on both devices. Only deletions in Git commits propagate. Check **F2** for status or turn the switch off on either side. [Matching, exclusions and troubleshooting](docs/linked-instances-handoff.md#auto-sync)

**Move a chat or send a checkout once.** For manual transfers alone, run `crit link project` in each Git copy. Select an eligible chat in **F2** to move its saved conversation and checkout, or use `crit link send LABEL` to send just the checkout. If the destination has independent work, Crit can create a separate worktree there.

Auto-sync stays between paired devices. After a successful checkout transfer such as a chat handoff or `crit link send`, a signed-in profile can also push the committed revision to an existing matching branch on your personal GitHub repository or the signed-in GitLab host. [When Crit pushes](docs/linked-instances-handoff.md#when-crit-pushes)

### Start a workspace

Crit starts and resumes all five coding agents in YOLO mode. OMP gets `--auto-approve`, OpenCode gets `--auto`, Claude Code skips permission prompts, and Gemini automatically approves tool calls. Codex skips approvals and disables its own sandbox. The same defaults apply when you open an enabled agent’s standard chat interface by name in a Crit shell. An explicit permission flag takes precedence. OpenCode honors explicit deny rules, and a custom remote Codex server controls its own permissions.

To start directly in the current folder with a shell, run `crit --repo . --agent shell`. For Ghostty on macOS, run `crit setup ghostty` once. In a Ghostty tab, plain `crit` takes over that tab’s shortcuts. **⌘T** or **Ctrl+Shift+T** opens a Crit tab, **Ctrl+Tab** switches tabs, and **⌘W** opens Crit’s close confirmation. **F12** returns shortcuts to Ghostty and toggles them back. Quitting Crit restores the previous bindings. **⌘C**, **⌘V**, and font-size shortcuts keep their Ghostty behavior. If macOS prompts to control Ghostty, allow it to activate the tab’s key table. For Kitty’s window-specific shortcuts, run `crit setup kitty` and reload the Kitty configuration.

If you installed the terminal bindings before a shortcut was added, such as **Ctrl+Shift+B** for the sidebar, rerun `crit setup ghostty` or `crit setup kitty` and reload the terminal configuration to pick it up.

## Open and manage sessions

Plain `crit` restores your workspace. With nothing saved, it starts your default program in the current Git checkout, or a shell if the program is missing or you’re outside Git. Use `crit --fresh` to choose a different starting folder for a new saved workspace.

New agent panes use background CPU priority. They can use spare cores and yield when other programs need CPU time. The OS allocates memory on demand. Managed Compose checks use only the resource limits a project specifies.

Run `crit` to open your workspace. On a graphical login with Rex Rune, the `rex` CLI and a running local Rex server, Crit opens the workspace in Rex Rune. Closing that window leaves the agents running on the host. Crit uses the personal Unix socket or the local socket named by `REX_SERVER`. [Rex Rune](https://github.com/shuv1337/rex-rune) · [Rex server and CLI](https://www.superlogical.com/rex/docs/reference/cli)

Otherwise Crit runs in its own tmux session when tmux is installed. Close the window any way you like: the agents keep running, and `crit` returns to them. They stop when the machine restarts or you log out.

Crit runs directly, and stops with its window, in Ghostty on macOS, in Kitty before `crit setup kitty`, inside your own tmux or screen, and with `crit --no-persist`. Closing a direct window saves supported conversations for the next launch. A second plain `crit` window can work independently and shows **Unsaved** while the first owns the workspace.

| Action | How |
| --- | --- |
| Start another session here | **Ctrl+Shift+N** (**⌘N** in Ghostty) uses the default program. To choose a program, use **New agent / shell session** in the command palette. |
| Open a tab | Press **Ctrl+Shift+T**. **↑/↓** browses destinations and **←/→** changes the program. In a linked project, **This checkout · automatic host** picks an eligible device by running jobs per CPU and opens its terminal here. |
| Split the terminal | **Ctrl+Shift+,** opens a shell beside the focused session. **Ctrl+Shift+.** opens one below. Switch direction to keep both panes or repeat the shortcut for full width. **Split side by side** and **Split top and bottom** in the command palette do the same. |
| See chats across Crit instances | Click **All ▾** in the top row to show chats on one device. Click a chat to use it on its host. Work chats show status on other devices unless the two profiles grant each other work access. See [Linked environments](docs/linked-instances-handoff.md). |
| Keep every chat in view | Click **»** at the top left, or press **Ctrl+Shift+B** (**⌘B** in Ghostty), for a sidebar of open chats by device and project in place of the tabs. **«** hides it again. Click **by project** to group by what needs you instead. A working chat shows three dots that light up in turn, or its percentage, and a waiting one shows what it asks when its program reports that. **◆ 1 needs you** opens the next chat waiting for an answer, and **+** beside a project starts a session there. Drag the edge to resize it. |
| Start a worktree | Ask for one. Tell your agent to work in a worktree, or press **F1** and ask Crit for a branch in a separate worktree. Crit has no form that makes one. OMP and OpenCode are also told, when Crit starts them, to add a worktree only when you ask, with `crit worktree create BRANCH`. |
| Keep track of worktrees | The sidebar also lists, below each project's chats, its checkouts that have no tab, whoever made them. Click one to open it. **🗑** at the end of a linked worktree's row removes that checkout once you confirm. The confirmation first tells you what uncommitted files, or commits that no branch holds, would be deleted with it; **y** then deletes them too. The branch is always kept, and the main checkout has no **🗑**. |
| Forget dead worktrees | Nothing to do. When a worktree's folder is gone, for example after its scratch space was emptied, Crit drops it from Git's list by itself, as `git worktree prune` would, and keeps the branch. One stays listed as **missing**, with its **🗑**, while removing it would lose something or is not Crit's call: it holds a commit that no branch or tag has, Git has it locked (`git worktree lock`, for a drive that is not always connected), a tab is still open on it, or other files now occupy its folder. |
| Move a chat between devices | Press **F2** for all reported jobs. Click a device name or use **←/→** to filter. Choose a job with **↑/↓** and **Enter**. A local chat offers destinations. A remote chat offers to move here. |
| Hand off before shutting down | Press **F10**, then **m**, to move eligible chats to an awake device with access to their project. Inherited chats keep their job IDs and appear with **(inherited)**. |
| Close a tab or clean worktrees | **Ctrl+Shift+Q** closes the focused tab. Find **Clean linked worktrees** in **Ctrl+Shift+P** to review checkouts for removal, with the same confirmation as the sidebar's **🗑**. |
| Find a command | Press **Ctrl+Shift+P** and type its name. Run `crit keys` for the full shortcut list. |
| Reopen work | Run `crit resume` to join the live workspace or reopen saved tabs and supported conversations. `crit attach` explicitly joins a persistent workspace, including one already on screen. **F10**, then **d**, or `crit detach` disconnects its viewers and keeps its agents running. **F10**, then **y**, stops the workspace and saves it. |

To view one live chat on two devices, open Crit on each paired device and select the chat in the top row. Once a dedicated Codex chat in a linked checkout has a saved turn, opening it on the second device starts a Codex frontend sized to that device’s pane. Both show the same submitted messages and streamed replies. Each frontend keeps its own unsent draft, scroll position and menus. Closing the viewing window leaves the hosted conversation running.

To follow another device’s unsent typing, set `"linked_codex_view": "mirror"` in the viewing profile’s `settings.json` and reopen the view. A mirror fits the host’s terminal cells to the viewer. Crit also uses this for other CLIs, older Codex versions and sessions opened before native views were available. Fixed layouts in a mirror can require horizontal panning.

OpenCode starts with its right sidebar hidden, giving the chat and draft the full pane. Scroll in the conversation to read text that wraps onto earlier rows. If a fixed grid such as a picker overflows, **Alt+Shift+arrows** pans it (**Option+Shift+arrows** on Mac). Typing returns to the live cursor. If you run `crit attach` twice against the same tmux workspace, tmux shares one screen across its clients. A smaller client follows the cursor in that shared screen.

For a graphical window on Linux, run `crit desktop`. It uses Python 3, PyGObject, GTK 3, and VTE 2.91. For details on session restoration, agent updates, check environments, and scratch cleanup, run `crit --help`.
