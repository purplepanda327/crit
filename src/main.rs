mod app;
mod attached;
mod chat_transfer;
mod checks;
mod claude_chat;
mod clipboard;
mod codex_chat;
mod compose;
mod desktop;
mod desktop_frame;
mod dialog_size;
mod event;
mod find;
mod gemini_chat;
#[cfg(target_os = "macos")]
mod ghostty;
mod hosting;
mod integration;
mod intent;
mod keys;
mod kitty;
mod link;
mod native_chat;
mod outer_keys;
mod platform;
mod program_status;
mod restore;
mod sandbox;
mod selection;
mod self_update;
mod settings;
mod terminal;
mod tiles;
mod ui;
mod updates;
mod worktree;

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

const HELP: &str = "crit — worktree-first terminals for coding agents

USAGE
  crit [--fresh] [--repo PATH] [--agent omp|codex|claude|gemini|opencode|shell] [--no-kitty] [--no-persist]
  crit resume
  crit settings
  crit settings projects-dir [PATH|--reset]
  crit github [login|status|logout]
  crit gitlab [login [HOST]|status|logout]
  crit desktop [--theme dark|light] [--fresh] [--repo PATH] [--agent NAME]
  crit attach [--fresh] [--repo PATH] [--agent NAME]
  crit detach
  crit worktree list [--repo PATH]
  crit worktree create BRANCH [--base REF] [--repo PATH]
  crit worktree remove PATH [--repo PATH]
  crit compose [--repo PATH] [--] COMPOSE_ARGS...
  crit artifacts [--repo PATH]
  crit check acquire|request|release|cancel|status|restart|logs [--repo PATH]
  crit check release --automatic [--repo PATH]
  crit check exec [--repo PATH] -- PROGRAM [ARGS...]
  crit link [status]
  crit link init [--work]
  crit link connect SSH_DEST [--label NAME] [--as NAME] [--trust-work]
                    [--retire-personal LABEL]
  crit link invite LABEL
  crit link pair LABEL --code CODE (--ssh DEST | -- PROGRAM [ARGS...])
  crit link unpair LABEL
  crit link trust-work [[--remove] LABEL]
  crit link project [--work|--remove|--sync|--no-sync] [PATH]
  crit link send LABEL [PATH]
  crit link serve
  crit setup profile personal|work
  crit setup kitty|ghostty|agents|all
  crit keys
  crit sandbox [status|clean [--all]]

Crit restores your saved workspace on startup. With nothing saved, it opens
the current checkout or a shell in the launch folder. Use --fresh to choose.
F1 opens Ask Crit. Ctrl+D goes to the focused pane.
OMP and OpenCode quit on it, a shell reads end of input. When a shell or agent
ends, or Ctrl+Shift+W closes a pane, the pane closes like a Kitty window: a
split's other pane goes full width, an emptied tab closes, and the last tab
closes Crit, however the program ended. An agent that ends within a second of
starting stays open for inspection, unless you quit it with Ctrl+C or Ctrl+D.
Ctrl+Shift+N starts another session here.
Use New agent / shell session in the command palette to choose its program.
Ctrl+Shift+T opens New tab. Type or paste a project name or path and press
Enter. Up/Down chooses a destination and Left/Right changes the program.
Enter opens the selected destination or asks for the folder or worktree.
Esc goes back one screen and closes the launcher from the destination list.
In the folder picker, type to filter or enter a path. Page Up and Page Down
move by one visible page, and Enter opens the highlighted match or explicit path.
Click a workspace tab or choose Switch project from the ⋯ menu.
F2 opens Offload jobs. Press s for project Auto-sync or select a chat to move.
Select a chat on a paired device to bring it here. Esc closes the picker.
Ctrl+Shift+P searches commands, including Clean linked worktrees and Rename.
Drag a divider to resize split and tiled panes.
Resize a dialog from its lower-right corner or with Alt+Shift+arrows.
F6 zooms or restores a pane. Ctrl+Shift+F searches its screen and scrollback.
Run crit desktop for Crit's graphical window on Linux. In a terminal, Crit runs
apart from its window, in tmux or on a local Rex server with Rex Rune. Closing
the window leaves its agents running, and crit returns to them. F10 then d gives
the shell back instead, and F10 then y stops everything. Run crit detach to
disconnect this profile's windows. Crit runs directly, and stops with its window,
in Ghostty on macOS, in Kitty without crit setup kitty, inside your own tmux or
screen, without tmux installed, or with --no-persist.
Ctrl+Shift+, or Ctrl+Shift+. opens a shell beside or below the focused session.
For a new Git worktree, ask your agent, or ask Crit with F1.
F12 switches between Crit shortcuts and sending keys through to the pane.
In Ghostty on macOS, Cmd+T and Ctrl+Shift+T open Crit tabs, Cmd+N starts a
session here and Cmd+W opens the close prompt. F12 and quitting Crit restore
the terminal's shortcuts. To install or refresh these bindings, run
`crit setup ghostty` or `crit setup kitty` and reload your terminal config.

MACOS
  Crit can reopen a Codex chat started from a shell on macOS. Shell tracking
  for other agents, project-exclusive checks, live Claude/Gemini checkpoints
  and the Crit-managed Codex daemon require Linux.

AGENT SETTINGS
  Run crit settings to choose the agents shown in this profile and the default
  for new panes. Inside Crit, press F1 and enter /settings. Space toggles the
  highlighted agent, d makes it the default, and Enter saves. Esc discards
  edits. Terminal is always available and becomes the default when all agents
  are disabled. Crit uses the CLI already installed on the profile's PATH.
  Preferences live in $XDG_CONFIG_HOME/crit/settings.json, falling back to
  ~/.config/crit/settings.json. Workbox uses its own copy in its work home.
  Run crit settings projects-dir to show the project picker's base folder.
  Supply a path to set it for this profile, or --reset for the platform default.

PROJECT SOURCES
  In New tab, type a local path or project name, press Tab for GitHub or
  Shift+Tab for GitLab. In the folder picker, Tab cycles through sources.
  Enter signs in with gh or glab for this profile. For a company GitLab server,
  enter its hostname first. An existing clone opens directly. A clean matching
  branch can fast-forward when opened from the provider. For a new clone,
  Enter accepts the projects folder. Browse or paste another parent to use
  it once or choose Set as default and clone to save it for this profile.
  After a successful checkout transfer, including crit link send, a signed-in
  profile can push the committed revision to a matching tracked branch on
  your own personal GitHub repository or the signed-in GitLab host.
  Use crit github status or crit gitlab status for the last provider result.
  Uncommitted files travel directly to the peer. Auto-sync never pushes.

LINKED ENVIRONMENTS
  The top row starts on All devices. Click its device selector or run “Filter
  chats by device” from Ctrl+Shift+P to narrow the row without switching panes.
  Click a chat to use it on its host. Work pairings default to job status.
  +N shows more chats from the selected device filter. F2 opens Offload jobs.
  Auto-sync starts off. Open the project locally on both paired devices.
  On each one, press F2 then s or click Auto-sync. Crit checks about every
  20 seconds while connected. Turn it off on either side to stop syncing.
  Git sync links the main checkout and needs matching history, origin and
  branch. It fast-forwards commits and copies eligible saved edits both ways.
  Personal profiles can also sync plain folders with the same final name.
  Conflicting edits stay in place. Only committed deletions propagate.
  At the project root, use crit link project --sync or crit link project
  --no-sync. Both accept a path. F2 and crit link status show the latest result.

  Use crit setup profile personal or crit setup profile work once per OS login.
  From a matching login, crit link connect SSH_DEST establishes and checks a
  direct SSH connection. --trust-work grants mutual access to two work logins.
  --label names the remote peer and --as names this login on that peer.
  With --trust-work, --retire-personal LABEL retires an old personal grant
  on the destination after the replacement work login verifies mutual access.
  The Mac installer in scripts/setup-mac.sh also sets up agents and SSH keys.

  For invite pairing, run crit link init once per profile; use --work in Workbox. Crit starts
  publishing a profile's jobs when it starts, so restart it once after init.
  On the receiving profile run crit link invite LABEL, then use its one-time
  CODE on the connecting profile. For example:
    Desktop → Workbox: crit link pair Workbox --code CODE -- workbox run -- crit link serve
    MacBook → desktop: crit link pair Linux --code CODE --ssh desktop
    MacBook → Workbox: crit link pair Workbox --code CODE --ssh workbox
  From the desktop, run Workbox's own link commands as workbox run -- crit link ...
  Labels are local to each profile. Run crit link status to see peer job status.

  For manual transfers alone, run crit link project in each Git checkout.
  Crit matches shared Git history across folders. If both origins are
  recognized, their host and repository path must agree.
  crit link status lists the checkouts that eligible peers share.
  crit link project --no-sync keeps the Git link for manual transfers.
  crit link project --remove unlinks it and turns off sync for that path.
  A peer learns the first commit's ID and the linked checkout's path.

  To use live work terminals and hand off work chats between Workbox and a
  MacBook Air, run crit link trust-work LABEL on each of those two profiles.
  Run crit link trust-work alone to inspect grants. Work profiles classify
  their Git links as work. In a personal login, run crit link project --work
  on the company checkout before enabling sync or moving a chat.
  Use crit link trust-work --remove LABEL to revoke the grant.

  Run crit link send LABEL in a checkout to copy its commits and its
  uncommitted changes into that peer's linked checkout of the same project.
  Nothing is cloned: the peer must have linked the project. The branch opens
  there at the same commit, in the checkout that already has it open when
  that checkout is clean and only behind, otherwise in a new worktree. A
  branch with other work there is left alone and the copy gets a new branch
  beside it. Git-ignored untracked files stay local. Keep Crit open on the
  device that initiates the connection, including when it receives files.

  In a linked project, New tab defaults to This checkout · automatic
  host. Crit compares running jobs per available CPU on ready devices, keeps
  a tie local, and sends the focused checkout if the agent will run elsewhere.
  You can also choose a device by name. Its live terminal opens here.
  Open a personal chat in each device's own Crit window to fit its text,
  prompt and footer to that window as it resizes.
  Confirm Ctrl+Shift+W or Ctrl+Shift+Q on a live linked tab to end the chat
  on its host. Quitting the viewing window or losing SSH leaves the chat
  running there. Select its chat tab to reconnect. In F2, select an idle chat
  and a destination to move its checkout and saved
  conversation. F10 then m hands eligible jobs to an awake peer before quitting.
  Crit also tries an orderly handoff on SIGTERM. An (inherited) job keeps its
  ID. If the owner disappears before releasing it, Crit waits for that owner.
  A work job keeps its classification after a handoff to the Air.

ASK CRIT
  F1 opens a natural-language launcher using anthropic/claude-haiku-5-5,
  through your authenticated OMP installation when OMP is enabled. Local
  settings and the command palette are available in every profile.
  The natural-language launcher is separate from the
  coding agents: no tools, extensions, skills, rules, or persistent session.
  Examples: \"Start a branch for login fixes in a separate worktree\",
  \"Open portfolio with OpenCode\", or \"Show this workspace's logs\".
  Vague requests ask a follow-up; answer in the same box. New branches use
  separate worktrees, based on the focused checkout's HEAD unless specified.
  An explicit base applies only to new branches.
  Enter sends; Esc cancels and stops the interpreter; Ctrl+U clears input.
  No model runs while idle. Requests have a 50-second local deadline.
  Crit sends your request history and project/worktree names and paths,
  not source files. Context plus conversation is limited to 64 KiB.
  Discovered projects beyond about 48 KiB are left out.
  Only supported Crit actions and known destinations can execute, never
  model-generated shell commands. Destructive actions still need confirmation.
  Errors remain visible without executing a guessed action or fallback model.
  Ctrl+Shift+P opens the command palette.
  Type to filter manual controls, use Up/Down to select, and press Enter.

APPEARANCE
  The terminal and tab strip use your terminal's default background. New tab
  blends the terminal foreground into the background for its panel, with a
  stronger tint on the selected row. When colors are unavailable or NO_COLOR
  is set, the selection uses a vertical bar and bold text.
  Crit reads the desktop terminal palette, Kitty's live window colors or
  configured theme, or the Alacritty profile installed in Workbox. It checks
  the colors again when the terminal regains focus.
  Crit removes Kitty padding/margins only in its own terminal and restores
  configured spacing on exit. Other terminals are unaffected.
  A single pane uses every row below the workspace tabs. Shells have a small
  side margin that shrinks with the available width. Split panes have their
  own headers. The bottom row belongs to the embedded terminal.
  Window shape, rounded corners, borders, shadows, and desktop gaps stay under
  your normal compositor configuration; Crit installs no desktop overrides.
  The minimum interactive size is 30x10. Below it, typing, paste, mouse input,
  and confirmations pause; Esc and F12 remain available. Enlarge to resume.
  Real errors and startup recovery warnings appear in centered dialogs.
  Enter or Esc dismisses them; ordinary input is blocked until then, while
  F12 remains available. Dialogs never resize the embedded terminal.
  Routine closes, priority changes, cleanup and creation successes are silent.
  Independent sessions in a workspace have tabs labeled with their agent or pane
  name. Paired terminals share a tab. Click a tab to return to that view.
  Ctrl+Tab cycles sessions across projects. Closing a session keeps its
  siblings running. The active tab label turns bold as its left marker fades in.
  When terminal colors are available, the highlight expands from that marker.
  Narrow windows tighten the spacing. Click an arrow at either end of the
  row to bring the next hidden view into focus.
  The ⋯ menu opens commands and + opens a new tab. When pane key routing is
  enabled, the strip shows “Pane keys”. Click it or press F12 to return to Crit shortcuts.
  Scroll back with the mouse wheel to review terminal history.
  Mouse-aware apps receive the wheel normally; Shift+wheel scrolls Crit's
  history instead. Typing or pasting returns to live output.
  Drag the shared edge between terminal panes to resize either split or a tile.
  Crit keeps a minimum size for each pane and saves the proportions with the
  project. Choose Balance pane sizes in the command palette to even them out.
  After a pane changes size, Crit waits for the app's repaint before drawing
  it, so a resize never shows cut-off lines; apps that do not repaint are
  drawn after a short pause.
  Tab activity keeps animating when another window has focus. Background pane
  output normally redraws at most ten times a second. Git branches and worktrees
  refresh every ten seconds in the background and immediately on returning.
  Terminals that omit focus reports use the foreground timings.

COPY, PASTE, AND LINKS
  Drag terminal text to select it and copy to the clipboard and primary selection.
  Ctrl+Shift+C copies again. Ctrl+drag overrides a child application's mouse capture.
  Ctrl+Shift+V uses Kitty's clipboard paste; Shift+Insert uses primary selection.
  Local paste uses wl-paste, xclip or xsel on Linux and pbpaste on macOS.
  Over SSH, native terminal paste works without those local clipboard tools.
  Click a URL or OSC 8 link to open it with xdg-open on Linux or open on macOS.
  Agent OSC 52 clipboard writes are forwarded; unsolicited clipboard reads are not.
  Run crit setup kitty after upgrading to install the updated clipboard mappings;
  reload Kitty configuration with Ctrl+Shift+F5. Other Kitty windows are unaffected.

AGENT SCHEDULING
  The OS assigns CPU time and memory as demand changes. By default new agent
  panes run at lower CPU priority, so interactive applications get preference
  under contention and agents can use idle cores. Linux also batches their
  timer wakeups. Shells and linked viewers inherit normal window scheduling.
  The old --agent-cpu PERCENT option selects background priority for compatibility.

SCRATCH SPACE
  Agents leave scratch behind: clones, virtualenvs, builds, downloads. In a
  RAM-backed /tmp those files hold memory, then swap, until they are deleted,
  and ending the agents frees none of it. Crit sets TMPDIR, TMP and TEMP in
  each pane to its workspace's scratch folder, including in shells. Linux
  skips RAM-backed filesystems when choosing a location automatically.
  macOS accepts an owned, non-symlink directory without checking backing. OMP and
  OpenCode also get a system-prompt note telling the agent to keep clones,
  virtualenvs, builds and downloads there, never under /tmp, and to add a Git
  worktree only when you ask, with crit worktree create, never in scratch. Crit's own
  helpers (the updaters, Ask Crit, Git, Docker) use the sandbox too.
  Crit tries CRIT_SANDBOX=DIR (explicitly allows any filesystem), then
  $TMPDIR/crit-USER (inside a Crit pane, the existing sandbox), then
  /var/tmp/crit-USER and finally $XDG_CACHE_HOME/crit/sandbox
  (default ~/.cache/crit/sandbox). It must be a directory you own, not a
  symlink, and Crit makes it private. Each workspace has SANDBOX/FOLDER-ID
  there: its folder's name, then an ID of its path.
  Crit cleans the sandbox by itself. A checkout deleted from Crit, or with
  crit worktree remove, takes its scratch with it at once. Startup and daily
  passes run at idle priority on Linux and background thread priority on macOS.
  Open or recently used workspaces
  are protected, including other windows; unused scratch and helper files
  are eligible after 30 days. Fresh trees are skipped without a full walk.
  Successful cleanup is silent. A sandbox under /var/tmp is also aged by
  the system (systemd-tmpfiles).
  crit artifacts gives a quick map of temporary files, saved workspace,
  check state and installed integrations, without scanning their contents.
  Ctrl+Shift+P also offers Show Crit artifact locations.
  crit sandbox status shows readable workspace paths and disk usage.
  crit sandbox clean runs a pass now; --all requires every Crit window
  using the sandbox to be closed. Unmarked workspace-like directories are
  preserved, not guessed to be disposable. Cleanup failures return nonzero.
  On Linux, if /tmp is RAM-backed, crit sandbox status also shows its usage
  and your largest entries there. Crit leaves files written directly to /tmp
  alone. If sandbox setup fails and scratch stays in RAM, Crit warns you.

AGENT RUNTIME
  Crit passes these flags when it opens or resumes a chat, including when
  you start an enabled agent's standard chat interface by name in a Crit shell.
    OMP         --auto-approve
    Codex       --dangerously-bypass-approvals-and-sandbox
    Claude Code --dangerously-skip-permissions
    Gemini CLI  --approval-mode=yolo
    OpenCode    --auto
  These flags enable YOLO mode for that launch only. A permission mode you
  specify in a Crit shell takes precedence. OpenCode honors explicit deny
  rules. Its mini subcommand uses its own permission settings. If you resume
  Codex on a custom remote server, that server controls permissions.

  OMP and OpenCode run on Bun, whose garbage collector keeps waking the CPU
  while an agent works, and even while it waits on a command. So their panes
  get BUN_GC_TIMER_INTERVAL=10000: the collections Bun forces while memory
  changes come every 10 seconds instead of every second, and JavaScriptCore
  still collects as memory fills. They also get BUN_JSC_numberOfGCMarkers=2:
  collections mark on two threads instead of up to one per core. Bun refuses
  to start with a BUN_JSC_ option its JavaScriptCore does not know, and those
  options change between releases, so Crit passes this one only to an agent
  whose executable, found in Crit's PATH, ships it. Everything an agent runs,
  such as bun test, inherits both.
  OMP panes also get PI_CONFIG_FILES naming Crit's settings overlay,
  omp-overlay.yml in $XDG_DATA_HOME/crit/integrations (default
  ~/.local/share/crit/integrations). It turns off tui.titleState,
  terminal.showProgress and terminal.programStatus: the spinner OMP animates
  in the terminal title while it works, its OSC 9;4 progress and its OSC 7501
  status. OMP reports status via Crit’s extension. Other programs can use
  OSC 7501 to report progress, input requests, completion and errors in their pane.
  Overlays of your own in PI_CONFIG_FILES come after Crit’s, so yours win.
  A BUN_GC_TIMER_INTERVAL or BUN_JSC_numberOfGCMarkers already set in Crit's
  environment wins: the panes inherit it as it is. Shell panes get none of
  these.
  OpenCode 2 panes use --standalone so their private server inherits Crit's
  launch-scoped plugin, checking identity and sandbox note, rather than a shared
  background service's environment. One managed package loads the server and
  terminal plugin parts. Crit sets session.sidebar to hide in the OpenCode CLI
  launch environment so the conversation and draft use the full pane. OpenCode
  merges that setting with cli.json and other inherited terminal preferences.

UPDATES
  A workspace opens on the latest build. Crit waits up to 2 seconds for GitHub
  and 20 for a download, then opens the newest verified build on your machine
  and finishes in the background. While open it checks every 15 minutes, and
  sooner after a failed check. ↑ Update appears at the top right when a newer
  build is ready. Click it, or press F10 then u, to restart on that build in the
  same window. Saved chats reopen and shells start over. Nothing restarts until
  you ask. Run crit --version to see the build selected for a new launch.
  Set CRIT_NO_SELF_UPDATE=1 to run the installed binary directly.

  Opening or reconnecting to a workspace checks all five agents on PATH,
  including agents hidden in this profile. Overlapping launches in the same
  profile share a check. Shells and the project picker open while checks run.
  Crit waits for the agents it is opening or restoring. Existing sessions
  keep running. Missing tools and project-local node_modules/.bin are skipped.

  For all five Homebrew agents, Crit checks the owning formula or cask
  with brew outdated, respects pins and verifies upgrades. Outside Homebrew,
  OMP handles its own installs when update.auto is enabled. Otherwise Crit
  runs omp update. Native Claude installations use claude update.
  Stable global npm installs of Codex and Gemini update at their existing
  prefix. Standalone Codex uses codex update. Standalone Gemini
  and supported Linux system packages of Claude and Gemini get log entries.
  Crit respects Claude and Gemini settings that disable automatic updates.

  For stable OpenCode 2 outside Homebrew, Crit checks the platform package
  before running opencode upgrade VERSION for a newer release of the same
  major. This includes the auto policy. Notify and disable policies only
  log available releases. OPENCODE_DISABLE_AUTOUPDATE=1 skips the check.
  Custom and prerelease builds keep their native upgrade check.
  Release metadata requests and version probes have 15 seconds each. Crit
  keeps the installed version on failure. Update failures and manual upgrade
  notices go to a private log. Run crit artifacts to see its location.
  Esc quits the startup screen and leaves the saved workspace untouched.
  Installers already running can finish. Reopening Crit waits for them.
  Crit's watchdog stops an installer after 10 minutes and gives it another
  30 seconds to exit before forcing it to quit.

PROJECTS
  With nothing to restore, plain crit opens the launch folder. In Git it
  opens the checkout with your default program. Outside Git or if the default
  program is missing, it opens your shell. Run crit --fresh for the chooser.
  New terminal starts your shell in the launch folder without creating a repo.
  Explicit --repo or --agent can open any existing folder directly, with the
  requested agent or shell. With a saved workspace, that folder opens as an
  extra tab after the restore. No Git initialization is required, including
  for research.
  New tab shows the destination and program together. The program starts at
  the profile default or the enabled --agent override. Left/Right cycles
  through enabled agents and Terminal. Enter on a destination opens Home
  or lets you choose a folder or select a worktree.
  In New tab, choosing an open checkout from Local with the default selection
  focuses its existing session. Choosing it from GitHub or GitLab starts
  another session in that checkout and leaves the existing session running.
  Crit passes --allow-home to OMP so a home-folder workspace stays in home,
  rather than being automatically relocated to /tmp.
  Project pickers search ~/development on Linux and ~/code on macOS. Set
  projects_dir to use another folder. An empty or missing projects folder
  offers no suggested repositories. You can still open an explicit path.
  Use Up/Down and Enter; no manual cd needed.
  Type or paste directly in New tab to search. Exact project names come
  first. Enter waits for an unfinished search. Editing cancels that Enter.
  Up/Down keeps the filter; Enter opens the highlighted match. Ctrl+U clears
  the filter and restores New terminal on the startup screen.
  Discovery is a bounded, one-shot search up to four directory levels deep,
  skipping hidden, dependency, and build directories. You can always type
  or paste a project path instead. Escape exits without opening a project.
  Stale Git markers do not hide valid projects beneath them.
  Ask \"open a project\" to browse Git folders, subfolders, or worktrees.
  Absolute paths, ~, and paths containing / open directly. Other relative folders
  open when no detected project matches; paths use the displayed base folder.
  A folder outside Git opens as a workspace named after the folder and can run
  any enabled agent or shell. Home is selected unless a linked project offers
  automatic placement. Press Enter on Home to start a fresh session there.
  A plain Home folder gets a new tab each time. A Git
  Home folder gets a new session in its checkout tab.
  Opening a Git folder opens only its checkout, not every branch/worktree.
  Ask to open an existing worktree or switch to a named project.
  Already open projects and shell/agent sessions stay alive when switching.
  Branch labels refresh automatically after git switch, checkout, or branch rename,
  including background tabs. Detached checkouts are labeled detached HEAD.
  From an ordinary folder, type a Git project name or path in New tab.
  Git worktrees and shared check environments require a Git project. Compose commands
  can manage an ordinary folder with its own Docker Compose file.
  A worktree is made only when you ask for one: tell your agent, which runs
  crit worktree create BRANCH, or ask Crit with F1. No dialog creates one.
  New worktrees use the focused checkout's current HEAD, not another project.
  The sidebar lists every checkout, and Crit forgets one whose folder is gone
  unless that would lose a commit no branch or tag holds, Git has it locked,
  a tab is open on it, or other files now occupy its folder.
  Esc cancels pending project opens and worktree listings; late results
  cannot reopen canceled dialogs or replace newer ones. A worktree Ask Crit
  could not create restores your request only while its original workspace is
  focused and no newer dialog is open.
  The split shortcuts, and Split in the command palette, open a shell directly.
  Press the other split shortcut to change direction or the same one again to
  return to full width.
  A split starts a shell in the same folder, whatever the focused pane
  runs, without creating a branch, worktree, or Docker environment: a terminal
  beside the agent. Ctrl+D in the agent then leaves the terminal at full
  width. It also works in non-Git folders. Mouse clicks or Ctrl+Shift+[ / ]
  switch panes. Ctrl+Shift+W closes the focused session; its peer stays running.
  Terminal splits stay attached to their original session pair. Ctrl+Tab and
  tab clicks never replace either peer: unrelated tabs show their own layout,
  and returning to either member restores the pair, orientation, and ratio.
  Use the existing-worktree picker for inactive checkouts.
  Returning a split to full width keeps the focused session and unpairs it.
  Saved terminal splits, including inactive ones, reopen both sessions in the
  same workspace; the visible split also restores its focus and ratio.
  Saved projects, worktrees, splits, focused panes and selected sessions reopen.

OFFLOAD JOBS (F2)
  The Auto-sync row controls the current local project even with no jobs.
  From a Git worktree it targets the main checkout. Remote views and Home
  have no switch. Press s or click the row to toggle it on this device.
  The page lists reported jobs with their execution host and status, including
  stopped and offline jobs. Click a device name or use Left/Right to filter. Use Up/Down and
  Enter, or click a chat. A local chat opens the destination picker. A remote
  chat asks for confirmation before its host sends the checkout and conversation.
  Each pairing's work permissions apply. F2 or Esc returns to the terminal.
  In pane key mode F2 is sent to the terminal. F12 changes key routing.

RESTORE
  crit resume reconnects to the live workspace or opens the saved workspace.
  Use --no-persist to run directly in this terminal.
  Crit checkpoints workspace changes and agent chat references in
  $XDG_STATE_HOME/crit/workspace.json (default ~/.local/state/crit/workspace.json).
  Metadata is owner-private; chat contents stay in the agents' own stores.
  Enabled agents reopen in their saved folders, including background tabs.
  Codex, Claude Code, Gemini CLI and OpenCode resume their saved conversation
  IDs. OMP resumes its saved session file. Empty native CLI panes start fresh.
  When restoring multiple OMP panes, Crit lets OMP initialize its credential
  store once before starting them so they cannot race a database upgrade.
  With no saved chat reference, OMP uses its own --continue. OpenCode looks
  for the newest chat started in that exact folder that no other saved pane
  names, and starts a new chat if none is available.
  OpenCode discovery reads V2's active session store, with its paginated global
  session API as fallback; legacy V1 session rows are not used.
  A pane whose agent has not drawn yet says what it is starting; a large saved
  OMP chat can take seconds to load before OMP draws, and OMP then repaints its
  last page until the whole chat is in.
  Switching chats inside an agent updates its saved reference. Closing a session
  or tab removes it from the saved workspace, without deleting chat history.
  On Linux, Crit recognizes an enabled foreground agent in a shell at exit
  and records its chat when the agent exposes an identity. On macOS, Crit
  recognizes Codex and records the selected conversation. Both reopen tracked
  chats in the directory where the agent was running.
  Shells reopen fresh in their worktrees; running processes, unsent input and
  terminal scrollback are not restored. Docker log followers are not reopened.
  --fresh skips restoration and starts a new saved workspace; use it with
  --repo / --agent to choose a different starting point.
  Saved folders, worktrees, chats or agents that cannot be reopened are left
  out and listed in a recovery dialog; everything else reopens and saving continues.
  The file as it was is kept as workspace.json.bak next to workspace.json.
  An unreadable or invalid snapshot is left untouched and saving is disabled
  in that window; fix it, or use --fresh to replace it.
  Projects whose folder paths are not valid UTF-8 are not saved.
  Only one Crit window owns the snapshot. Additional windows do not restore or
  overwrite it while the owner is running, and display that limitation.

PROJECT SERVICES
  crit compose forwards arguments directly to docker compose in this folder,
  or in --repo PATH. Git and Crit's shared checker are not required:
    crit compose up -d --build
    crit compose ps --all
    crit compose logs --follow
    crit compose exec SERVICE sh
    crit compose down
  Docker's environment, project configuration, terminal and exit status stay
  intact. The command palette offers project-wide start, stop, status and logs
  for the focused folder.
  Stop asks for confirmation; it does not add --volumes. Detached services
  remain running when Crit closes until you stop them.
  Crit does not elevate privileges, change Docker socket permissions, or
  override image users. Existing root-owned paths need a project-specific
  ownership fix; do not run Crit with sudo or apply recursive chmod 777.

CHECKING RUNTIME (LINUX)
  Shared checking is optional. Run ordinary project commands, including Docker
  Compose, directly unless the user or project explicitly requests coordination.
  An unavailable optional checker does not block ordinary project workflows.
  Opening, creating or restoring a worktree never starts containers.
  Required Git-ignored local Compose configuration, .env and service env_file
  inputs are copied from the source as private files; existing targets remain.
  One project-owned Compose runtime serves exclusive FIFO checking turns.
  `crit check acquire` waits for healthy services; `request` queues a manual turn.
  Preview follows the active owner, not the focused tab. `status` shows owner,
  queue, endpoints and errors without starting a coordinator or containers.
  `crit check exec -- PROGRAM ARGS` streams an owned host command in that checkout.
  Release in finally: `crit check release`. `cancel` also removes queued requests.
  `restart` rebuilds the current owner's turn without yielding its position.
  Agent turn completion releases automatic turns; manual requests stay pinned
  until release or pane/window closure. Owner death and cancellation clean up
  before the next grant. Drained queues stop containers and coordinator workers;
  named data volumes remain. Restoration never revives checking turns.
  Cleanup matches the window PID and process start time; a reused PID after a
  sandbox restart cannot claim an earlier window's persisted checking turns.
  Native OMP/OpenCode tools expose crit_check actions acquire/release/status.
  A turn observes the checkout's HEAD; it does not freeze mutable files, mark
  tests passed, commit, merge, reset main, or create another validation checkout.
  Existing unmanaged/legacy stacks block startup; Crit never silently stops them.
  External networks/volumes and host networking are refused. Bind mounts
  still share their configured paths; another registered checkout is refused.
  Dynamic host ports bind loopback only. Missing bind directories allowed by
  Compose are created as the current host user before managed startup;
  create_host_path: false and existing ownership are preserved.
  Named and anonymous data volumes are retained on release. Anonymous volumes
  are not automatically reused; declare named volumes for persistent data.
  If all coordinators are externally killed, status reports blocked, not stopped.
  The next acquire/request reconciles owned resources under the lifecycle lock
  before granting another turn; uncertain cleanup never permits overlap.

  Optional crit.toml:
    [checks]
    cpus = 2.0
    memory_mib = 2048
    [compose]
    files = [\"compose.yaml\"]
    [compose.links.web]
    API_URL = \"api:8000\"
  Managed services use the resources available to Docker by default. Each [checks]
  budget is optional and constrains only its own resource. Explicit limits in
  a project's Compose file are respected.
  Links inject the dependency's http://127.0.0.1:PORT into runtime environment;
  build-time frontend URLs must be configured in the app/build separately.

LIFECYCLE

Ctrl+Shift+Q offers Yes (close only), Yes, delete worktree, and No.
Use Up/Down and Enter; No is selected by default. Esc cancels.
Close-only retains the checkout and releases that pane's checking requests.
Explicit deletion removes only a clean, unlocked, non-main checkout; its branch
stays. Active or uncertain runtime ownership blocks deletion. Git-ignored files
inside the checkout are deleted with it; named Docker volumes are kept.
Ordinary folders are never deleted. Deletion shows progress; Esc hides it.
A refusal leaves the tab and checkout intact and shows an error dialog.
Crit owns its pane and checking command descendants and stops them on close.
The next launch restores saved workspace and supported chats, not old processes
or checking turns. Gemini's first tracked launch installs Crit's extension in
its profile. It reports chat selections only to the originating Crit pane.
";

fn main() {
    self_update::pin_running();
    let result = run();
    // Dropped sessions are killed by threads that must finish before Crit exits.
    terminal::join_reapers();
    if let Err(error) = result.and_then(|()| self_update::restart_if_asked()) {
        use std::io::Write;
        let _ = writeln!(std::io::stderr().lock(), "crit: {error:#}");
        std::process::exit(1);
    }
}

fn utf8(option: &str, value: OsString) -> Result<String> {
    value
        .into_string()
        .map_err(|value| anyhow!("{option} must be UTF-8: {}", value.to_string_lossy()))
}

/// Validate the retired percentage option for existing launchers.
fn validate_legacy_agent_cpu(value: OsString) -> Result<()> {
    let value = utf8("--agent-cpu", value)?;
    match value.strip_suffix('%').unwrap_or(&value).parse::<u8>() {
        Ok(1..=100) => Ok(()),
        _ => bail!("--agent-cpu requires a whole percentage from 1 to 100, received {value:?}"),
    }
}

pub(crate) const CURRENT_BUILD_ARG: &str = "__current";
pub(crate) const FRONTEND_ARG: &str = "__frontend";

fn run() -> Result<()> {
    let raw: Vec<OsString> = std::env::args_os().skip(1).collect();
    let first = raw.first().and_then(|arg| arg.to_str());
    // Helpers use the build of the window that owns their protocol. Agent check
    // clients explicitly invoke that window's CRIT_BIN with the public check syntax.
    let window_check = first == Some("check")
        && std::env::var_os("CRIT_WINDOW_PID").is_some()
        && std::env::var_os("CRIT_BIN")
            .is_some_and(|bin| std::env::args_os().next().as_ref() == Some(&bin));
    let frontend = first == Some(FRONTEND_ARG);
    if frontend {
        // The server can keep an older launcher. Select the newest verified
        // build when its frontend actually starts.
        self_update::use_frontend_cache();
    } else if !first.is_some_and(|arg| arg.starts_with("__")) && !window_check {
        self_update::use_cached();
    }
    if frontend {
        attached::set_hosted();
    }
    let current_build = frontend || first == Some(CURRENT_BUILD_ARG);
    let raw = &raw[usize::from(current_build)..];
    match raw.first().and_then(|arg| arg.to_str()) {
        Some("desktop") => return desktop::run(&raw[1..]),
        Some("detach") => return attached::detach(&raw[1..]),
        Some("__checks") => return checks::internal(&raw[1..]),
        Some("__update-watchdog") => return updates::watchdog(&raw[1..]),
        Some("__shell-agent") => return native_chat::shell_agent(&raw[1..]),
        Some("__codex") => return codex_chat::run(&raw[1..]),
        Some("__claude-checkpoint") => return native_chat::claude_checkpoint(),
        Some("__chat-hook") => return native_chat::hook(),
        Some("__pane") => return terminal::supervise(&raw[1..]),
        Some("__compose-project") => return compose::services::output(&raw[1..]),
        Some("compose") => return compose::native_cli(&raw[1..]),
        Some("check") => {
            return checks::cli(&raw[1..], &std::env::current_dir().unwrap_or_default());
        }
        Some("github") => return hosting::Provider::GitHub.cli(&raw[1..]),
        Some("gitlab") => return hosting::Provider::GitLab.cli(&raw[1..]),
        Some("__publish-handoff") => return hosting::publish(&raw[1..]),
        Some("link") => return link::cli(&raw[1..]),
        Some("settings" | "setting") if raw.get(1).is_some_and(|arg| arg == "projects-dir") => {
            return settings::projects_dir_cli(&raw[2..]);
        }
        _ => {}
    }
    let attach = raw.first().is_some_and(|arg| arg == "attach");
    let raw = &raw[usize::from(attach)..];
    let mut args = raw.iter().cloned();
    let mut positionals: Vec<OsString> = Vec::new();
    let mut repo = None;
    let mut agent = None;
    let mut base = None;
    let mut outer_shortcuts = true;
    let mut direct_start = false;
    let mut fresh = false;
    let mut no_persist = false;
    let mut prefer_background = false;
    let mut all = false;
    while let Some(arg) = args.next() {
        // A non-UTF-8 argument cannot be an option, so it is a positional (a path).
        match arg.to_str() {
            Some("--help" | "-h") => {
                println!(
                    "{}",
                    if attach {
                        attached::HELP
                    } else {
                        HELP.trim_end()
                    }
                );
                return Ok(());
            }
            Some("--version" | "-V") if !attach => {
                println!("crit {}", self_update::version());
                return Ok(());
            }
            Some("--repo") => {
                repo = Some(PathBuf::from(
                    args.next()
                        .context("--repo needs a value (a repository path)")?,
                ));
                direct_start = true;
            }
            Some("--agent") => {
                direct_start = true;
                let name = utf8(
                    "--agent",
                    args.next().context("--agent requires a program name")?,
                )?;
                agent = Some(intent::Agent::from_kind(&name).with_context(|| {
                    format!("unsupported agent {name:?}; choose omp, codex, claude, gemini, opencode, or shell")
                })?);
            }
            Some("--base") if !attach => {
                base = Some(utf8(
                    "--base",
                    args.next().context("--base requires a Git reference")?,
                )?)
            }
            Some("--agent-cpu") => {
                validate_legacy_agent_cpu(
                    args.next()
                        .context("--agent-cpu requires a percentage from 1 to 100")?,
                )?;
                prefer_background = true;
            }
            Some("--fresh") => fresh = true,
            Some("--all") if !attach => all = true,
            Some("--no-persist") if !attach => no_persist = true,
            Some("--no-kitty") => outer_shortcuts = false,
            _ if attach => bail!("unknown attach option {arg:?}; use crit attach --help"),
            Some(option) if option.starts_with('-') => {
                bail!("unknown option {option}; use --help")
            }
            _ => positionals.push(arg),
        }
    }
    // The launch folder is only needed by commands that use it, and not at all when --repo
    // names one: a deleted current folder breaks neither `crit --help` nor `crit keys`.
    let repo = || match &repo {
        Some(repo) => Ok(repo.clone()),
        None => std::env::current_dir().context(
            "the current folder no longer exists; cd to an existing folder or pass --repo PATH",
        ),
    };
    let resume = matches!(positionals.as_slice(), [command] if command == "resume");
    if resume {
        if fresh {
            bail!("crit resume reopens the saved workspace; use crit --fresh to start over");
        }
        positionals.clear();
    }
    if no_persist && !positionals.is_empty() {
        bail!("--no-persist is only available when opening Crit");
    }
    if fresh && !positionals.is_empty() {
        bail!("--fresh is only available when opening Crit");
    }
    if prefer_background && !positionals.is_empty() {
        bail!("--agent-cpu is only available when opening Crit");
    }
    if all
        && !(positionals
            .first()
            .is_some_and(|command| command.to_str() == Some("sandbox"))
            && positionals
                .get(1)
                .is_some_and(|operation| operation.to_str() == Some("clean")))
    {
        bail!("--all is only available with crit sandbox clean");
    }
    match positionals
        .first()
        .map(|command| command.to_str().unwrap_or_default())
    {
        None => {
            if terminal::inside_crit_pane() {
                if attach {
                    bail!("a Crit pane is already open; run crit attach from another terminal");
                }
                bail!(
                    "Crit is already open in this pane. Select a chat in the top row or press Ctrl+Shift+T to open a tab."
                );
            }
            let interactive = !current_build && interactive_terminal();
            if attach && !interactive {
                bail!("crit attach needs an interactive terminal");
            }
            let settings = settings::Settings::load()?;
            if let Some(agent) = agent
                && !settings.allows(agent)
            {
                bail!(
                    "{} is disabled in this profile. Enable it with `crit settings`.",
                    agent.label()
                );
            }
            let outer = if !outer_shortcuts {
                outer_keys::OuterKeys::None
            } else if frontend {
                outer_keys::OuterKeys::Hosted
            } else {
                outer_keys::OuterKeys::detect(attach)
            };
            if interactive {
                let mode = if attach {
                    attached::OpenMode::Attach
                } else if resume {
                    attached::OpenMode::Resume
                } else {
                    attached::OpenMode::Auto {
                        start_requested: fresh || direct_start || prefer_background,
                    }
                };
                if !no_persist && attached::open(mode, raw, &outer)? {
                    return Ok(());
                }
                self_update::before_open();
            }
            let restart = app::run(
                &repo()?,
                agent,
                outer,
                direct_start,
                if fresh {
                    app::RestoreMode::Fresh
                } else if resume {
                    app::RestoreMode::Resume
                } else {
                    app::RestoreMode::Default
                },
                prefer_background,
                settings,
            )?;
            if restart {
                // The saved workspace reopens in the same window, without this launch's options.
                let mut args = vec![OsString::from(if frontend {
                    FRONTEND_ARG
                } else {
                    CURRENT_BUILD_ARG
                })];
                args.extend((!outer_shortcuts).then(|| "--no-kitty".into()));
                self_update::restart_with(args);
            }
            Ok(())
        }
        Some("settings" | "setting") if positionals.len() == 1 => {
            if !current_build && interactive_terminal() {
                self_update::on_open();
            }
            app::run_settings()
        }
        Some("keys") if positionals.len() == 1 => {
            print!("{}", keys::HELP);
            Ok(())
        }
        Some("setup") if positionals.len() == 3 && positionals[1] == "profile" => {
            link::setup_profile(positionals[2].to_str().context("invalid profile kind")?)
        }
        Some("setup") if positionals.len() == 2 => {
            match positionals[1].to_str() {
                #[cfg(target_os = "macos")]
                Some("ghostty") => println!(
                    "Installed {}. Reload Ghostty configuration with Cmd+Shift+,.",
                    ghostty::install()?.display()
                ),
                Some("kitty") => println!(
                    "Installed {}. Reload Kitty config with Ctrl+Shift+F5.",
                    kitty::install()?.display()
                ),
                Some("agents") => {
                    integration::install()?;
                    println!("Installed launch-scoped OMP/OpenCode hooks.");
                }
                Some("all") => {
                    integration::install()?;
                    println!(
                        "Installed agent hooks and {}. Reload Kitty config with Ctrl+Shift+F5.",
                        kitty::install()?.display()
                    );
                }
                _ => bail!("use crit setup kitty|ghostty|agents|all"),
            }
            Ok(())
        }
        Some("worktree") => {
            let repo = repo()?;
            let repository = worktree::discover(&repo)?;
            match positionals.get(1).and_then(|word| word.to_str()) {
                Some("list") if positionals.len() == 2 => {
                    for tree in worktree::list(&repository)? {
                        println!("{}\t{}\t{}", tree.id, tree.branch, tree.path.display());
                    }
                }
                Some("create") if positionals.len() == 3 => {
                    let branch = positionals[2]
                        .to_str()
                        .context("branch name must be UTF-8")?;
                    let tree = worktree::create(&repository, branch, base.as_deref())?;
                    println!("{}", tree.path.display());
                    let source = selected_tree(&repository, &repo)?;
                    compose::prepare_local_files(&source, &tree).with_context(|| {
                        format!(
                            "worktree was created at {}; local file preparation failed: {}",
                            tree.path.display(),
                            source.path.display()
                        )
                    })?;
                }
                Some("remove") if positionals.len() == 3 => {
                    // Resolved as the listing resolves it, so a checkout deleted outside Git
                    // (which the UI's 🗑 can remove) is still found by its registration.
                    let path = worktree::canonical_path(Path::new(&positionals[2]))?;
                    let tree = worktree::list(&repository)?
                        .into_iter()
                        .find(|t| t.path == path)
                        .context("path is not a worktree in this repository")?;
                    let _checks_guard = checks::removal_guard(&repository, &tree)?;
                    worktree::remove(&repository, &tree)?;
                    println!("Removed checkout {}; branch retained.", path.display());
                    // Its scratch has nothing left to serve. One that stays only warns: the
                    // checkout itself is gone.
                    if let Ok(sandbox) = sandbox::Sandbox::locate()
                        && let Err(error) = sandbox.remove_workspace(&path)
                    {
                        eprintln!(
                            "crit: its scratch in {} could not be removed: {error}",
                            sandbox.root().display()
                        );
                    }
                }
                _ => bail!("use crit worktree list|create BRANCH|remove PATH [--repo PATH]"),
            }
            Ok(())
        }
        Some("artifacts") if positionals.len() == 1 => {
            print!("{}", sandbox::artifacts(&repo()?)?);
            Ok(())
        }
        Some("sandbox") => {
            match positionals.get(1).map(|operation| operation.to_str()) {
                None => print!("{}", sandbox::status()),
                Some(Some("status")) if positionals.len() == 2 => print!("{}", sandbox::status()),
                Some(Some("clean")) if positionals.len() == 2 => sandbox::clean_command(all)?,
                _ => bail!("use crit sandbox [status|clean [--all]]"),
            }
            Ok(())
        }
        _ => bail!("unknown command; use crit --help"),
    }
}

fn interactive_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn selected_tree(repository: &worktree::Repository, path: &Path) -> Result<worktree::Worktree> {
    let path = path.canonicalize()?;
    worktree::list(repository)?
        .into_iter()
        .filter(|tree| path.starts_with(&tree.path))
        .max_by_key(|tree| tree.path.components().count())
        .context("directory is not inside a checked-out worktree")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_agent_cpu_accepts_whole_percentages() {
        for value in ["50", "1", "100", "25%"] {
            validate_legacy_agent_cpu(value.into()).unwrap();
        }
        for value in ["0", "101", "256", "-5", "50.5", "half", "", "%", "50%%"] {
            let error = validate_legacy_agent_cpu(value.into())
                .unwrap_err()
                .to_string();
            assert!(error.contains("1 to 100"), "{value:?}: {error}");
        }
        use std::os::unix::ffi::OsStringExt;
        let error = validate_legacy_agent_cpu(OsString::from_vec(b"5\xff".to_vec())).unwrap_err();
        assert!(error.to_string().contains("must be UTF-8"), "{error}");
    }
}
