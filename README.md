# Crit

Crit is a Linux and macOS terminal workspace for coding agents and shells. Keep sessions in project tabs, open branches in separate Git worktrees, and use the dashboard to see what is running across projects. Plain folders work too.

## Get started

From the root of this checkout, install with a current stable Rust toolchain. Make sure Cargo’s bin directory is on your `PATH`.

```sh
cargo install --locked --path .
crit settings
crit
```

In settings, enable the agent CLIs installed in this environment. Crit supports OMP, Codex CLI, Claude Code, Gemini CLI, and OpenCode. A terminal is always available. The first enabled agent is the default. Settings live in `$XDG_CONFIG_HOME/crit/settings.json`, or `~/.config/crit/settings.json` by default. Run the settings editor inside Workbox to configure its profile separately.

Crit starts and resumes interactive Codex, Claude Code, and Gemini CLI sessions in YOLO mode. Codex skips approvals and disables its own sandbox, Claude skips permission prompts, and Gemini automatically approves tool calls. In a Crit shell, these defaults apply unless you pass a permission mode yourself. If you resume Codex on a custom remote server, that server controls permissions. OMP and OpenCode use their own permission settings.

To start directly in the current folder with a shell, run `crit --repo . --agent shell`. For Ghostty on macOS, run `crit setup ghostty` once. In a Ghostty tab, plain `crit` takes over that tab’s shortcuts. **⌘T** or **Ctrl+Shift+T** opens a Crit tab, **Ctrl+Tab** switches tabs, and **⌘W** opens Crit’s close confirmation. **F12** returns shortcuts to Ghostty and toggles them back. Quitting Crit restores the previous bindings. **⌘C**, **⌘V**, and font-size shortcuts keep their Ghostty behavior. If macOS prompts to control Ghostty, allow it to activate the tab’s key table. For Kitty’s window-specific shortcuts, run `crit setup kitty` and reload the Kitty configuration.

## Open and manage sessions

Closing the terminal tab or window ends a plain `crit` session and releases its saved workspace. The next `crit` can restore it. If you open a second terminal while the first one still owns the workspace, the second shows **Unsaved** and keeps its changes separate.

| Action | How |
| --- | --- |
| Open a tab | Press **Ctrl+Shift+T**. Use **↑/↓** for the destination and **←/→** for the program, then **Enter**. In a linked personal project, **This checkout · automatic host** picks a ready device by running jobs per CPU and opens its terminal here. Choose a named device to pick the host yourself. |
| See what’s running | Press **F4** for projects, workspaces, and live pane previews. Open **Tools** to manage Compose services and checks. |
| See chats across Crit instances | Click **All ▾** in the top row to show chats on one device. Filtering leaves your current pane focused. Click a personal chat to use it on its host; Work chats on other profiles are status-only. **F4**, then **a**, lists all jobs. See [Linked environments](docs/linked-instances-handoff.md). |
| Move a job to another device | In **F4**, select a session and press **m** to send it, with its checkout and chat, to a paired device. On a **Personal** row, **m** brings that job here. |
| Hand off before shutting down | Press **F10**, then **m**, to move eligible chats to an awake personal peer before Crit quits. Inherited chats keep their job IDs and appear with **(inherited)**. |
| Close a workspace or clean worktrees | In **F4**, use **x** to close the selected Crit item. Use **d** to review linked Git worktrees for removal. |
| Find a command | Press **Ctrl+Shift+P** and type its name. Run `crit keys` for the full shortcut list. |
| Reopen work | Launch `crit` to restore saved tabs and resume supported agent conversations. For processes that need to keep running while you disconnect, start with `crit attach` (requires tmux), detach with **Ctrl+B** then **d**, and reconnect with `crit attach`. |

To use one live personal chat on two screen sizes, run `crit` on each paired device and select the chat in the top row. The text wraps to each pane and updates as you resize it. If you run `crit attach` twice against the same tmux workspace, tmux shares one screen across its clients. A smaller client follows the cursor in that shared screen.

For a graphical window on Linux, run `crit desktop`. It uses Python 3, PyGObject, GTK 3, and VTE 2.91. For details on session restoration, agent updates, check environments, and scratch cleanup, run `crit --help`.
