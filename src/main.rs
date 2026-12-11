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
mod integration;
mod intent;
mod keys;
mod kitty;
mod link;
mod native_chat;
mod outer_keys;
mod overview;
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
  crit link invite LABEL
  crit link pair LABEL --code CODE (--ssh DEST | -- PROGRAM [ARGS...])
  crit link unpair LABEL
  crit link trust-work [--remove] LABEL
  crit link project [--work|--remove] [PATH]
  crit link send LABEL [PATH]
  crit link serve
  crit setup profile personal|work
  crit setup kitty|ghostty|agents|all
  crit keys
  crit sandbox [status|clean [--all]]

Crit restores your saved workspace on startup. With no saved workspace, choose
New terminal or any folder. F1 opens Ask Crit. Ctrl+D goes to the focused pane:
OMP and OpenCode quit on it, a shell reads end of input. When a shell or agent
ends, or Ctrl+Shift+W closes a pane, the pane closes like a Kitty window: a
split's other pane goes full width, an emptied tab closes, and the last tab
closes Crit. An agent that fails, or quits within a second of starting, stays
open for inspection. Use New agent / shell session in the command palette to
start another session in the same workspace.
Ctrl+Shift+T opens New tab. Up/Down chooses a destination and Left/Right
changes the program. Enter opens Home immediately. For a folder, new branch,
or existing worktree, choose the location or enter the branch name to open it.
Esc goes back one screen and closes the launcher from the destination list.
In the folder picker, type to filter or enter a path. Page Up and Page Down
move by one visible page, and Enter opens the highlighted match or explicit path.
Click a workspace tab or choose Switch project from the ⋯ menu.
F4 opens the dashboard. Browse projects, workspaces, and live terminal previews.
Press t or Tab for Tools. Left and Right switch between Workspace, Services,
Checks, and Crit. Enter runs the selected tool. Services discovers this folder's
Docker Compose services on demand, with status, ports, logs, and start/stop
controls. Crit → All commands opens the full searchable command list.
In wide windows, v switches between a single sidebar and separate project and
workspace columns. Press p to toggle the live preview or ? for dashboard help.
Use x to close a Crit item or d to clean linked Git worktrees in the selected
project. Esc goes back, and F4 closes the dashboard. Ctrl+Shift+P searches
Crit commands, including Tile open panes, Rename and Next pane needing attention.
Drag a divider to resize split and tiled panes, F4 panels, or the Resources sidebar.
In F4, press z, Tab to a divider and use the arrow keys. 0 resets that divider.
Resize a dialog from its lower-right corner or with Alt+Shift+arrows.
F6 zooms or restores a pane. Ctrl+Shift+F searches its screen and scrollback.
Run crit desktop for Crit's graphical window. In a terminal, Crit can join a local
Rex server using Rex Rune, or keep a workspace in tmux. Closing a
Rex Rune window or detaching tmux (Ctrl+B then d) leaves its agents running.
Run crit resume to reconnect, or crit detach to disconnect this profile's clients.
F2 opens global resources on the right: live sessions and checking runtimes
grouped by project, independent of the selected tab. Click a session to focus
it without restarting it. Only checkouts with live panes or checking ownership appear.
Ctrl+Shift+, or . opens a split picker:
New worktree creates a separate checkout; Split terminal opens a shell in the
same folder. Open inactive checkouts through the existing-worktree picker.
F12 switches between Crit shortcuts and sending keys through to the pane.
In Ghostty on macOS, run `crit setup ghostty` once. Cmd+T and Ctrl+Shift+T
open Crit tabs, Ctrl+Tab switches tabs, and Cmd+W opens the close prompt.
F12 and quitting Crit restore the terminal's shortcuts. In Kitty, run
`crit setup kitty` once to enable window-scoped mappings.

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

LINKED ENVIRONMENTS
  The top row starts on All devices. Click its device selector or run “Filter
  chats by device” from Ctrl+Shift+P to narrow the row without switching panes.
  Click a chat to use it on its host. Work pairings default to job status.
  +N shows more chats. F4 shows Local and the names of directly paired
  devices. Use [ and ] to switch devices, or a to list all jobs. Select a chat
  and click Offload to choose its next host, or Offload here to bring it here.

  Use crit setup profile personal or crit setup profile work once per OS login.
  From a matching login, crit link connect SSH_DEST establishes and checks a
  direct SSH connection. --trust-work grants mutual access to two work logins.
  --label names the remote peer and --as names this login on that peer.
  --retire-personal LABEL retires an old personal grant on the destination
  after the replacement work login verifies mutual access.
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

  Run crit link project in a Git project's checkout on each device to link
  that project. Devices match a project by its first commit, so its folder
  and remote URL may differ on each. crit link status lists every linked
  project with the checkouts that eligible peers share. crit link project --remove
  unlinks it. A peer learns the first commit's ID and the checkout's path.

  To use live work terminals and hand off work chats between Workbox and a
  MacBook Air, run crit link trust-work LABEL on each of those two profiles.
  For a handoff, link the company checkout with crit link project in Workbox
  and crit link project --work on the Air. Personal Linux sees work job status.
  Use crit link trust-work --remove LABEL to revoke the grant.

  Run crit link send LABEL in a checkout to copy its commits and its
  uncommitted changes into that peer's linked checkout of the same project.
  Nothing is cloned: the peer must have linked the project. The branch opens
  there at the same commit, in the checkout that already has it open when
  that checkout is clean and only behind, otherwise in a new worktree. A
  branch with other work there is left alone and the copy gets a new branch
  beside it. Ignored files are not sent. The device that paired with --ssh
  or a command opens every connection, so sending to it needs Crit open there.

  In a linked project, New tab defaults to This checkout · automatic
  host. Crit compares running jobs per available CPU on ready devices, keeps
  a tie local, and sends the focused checkout if the agent will run elsewhere.
  You can also choose a device by name. Its live terminal opens here.
  Open a personal chat in each device's own Crit window to fit its text,
  prompt and footer to that window as it resizes.
  Confirm Ctrl+Shift+W or Ctrl+Shift+Q on a live linked tab to end the chat
  on its host. Quitting the viewing window or losing SSH leaves the chat
  running there. In F4, choose its device, select the job and press Enter.
  In F4, select an idle chat and press m to move its checkout, results and
  conversation. F10 then m hands eligible jobs to an awake peer before quitting.
  Crit also tries an orderly handoff on SIGTERM. An (inherited) job keeps its
  ID. If the owner disappears before releasing it, Crit waits for that owner.
  A work job keeps its classification after a handoff to the Air.

ASK CRIT
  F1 opens a natural-language launcher using anthropic/claude-haiku-5-5,
  through your authenticated OMP installation when OMP is enabled. Local
  settings and the F2 manual controls are available in every profile.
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
  Ctrl+Shift+P or F2 inside the launcher opens the command palette.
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
  row to bring the next hidden view into focus. F4 opens the overview.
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
  Middle-click and forwarded Ctrl+Shift+V use wl-paste, xclip, or xsel locally.
  Over SSH, native terminal paste works without those local clipboard tools.
  Click plain URLs or underlined OSC 8 links to open the exact target via xdg-open.
  Agent OSC 52 clipboard writes are forwarded; unsolicited clipboard reads are not.
  Run crit setup kitty after upgrading to install the updated clipboard mappings;
  reload Kitty configuration with Ctrl+Shift+F5. Other Kitty windows are unaffected.

AGENT SCHEDULING
  The OS assigns CPU time and memory as demand changes. By default new agent
  panes run at lower CPU priority, so interactive applications get preference
  under contention and agents can use idle cores. Linux also batches their
  timer wakeups. Shells and linked viewers inherit normal window scheduling.
  F3 changes the priority of future agent launches and saves the preference.
  The old --agent-cpu PERCENT option selects background priority for compatibility.

SCRATCH SPACE
  Agents leave scratch behind: clones, virtualenvs, builds, downloads. In a
  RAM-backed /tmp those files hold memory, then swap, until they are deleted,
  and ending the agents frees none of it. So every pane's TMPDIR, TMP and TEMP
  point to its workspace's folder in a disk-backed sandbox, shells included:
  the agents' own temp files, worktrees and shell snapshots go there. OMP and
  OpenCode also get a system-prompt note telling the agent to keep clones,
  virtualenvs, builds and downloads there, never under /tmp. Crit's own
  helpers (the updaters, Ask Crit, Git, Docker) use the sandbox too.
  The sandbox is the first of these that works: CRIT_SANDBOX=DIR, on any
  filesystem; $TMPDIR/crit-USER when TMPDIR is on a disk (inside a Crit pane,
  the sandbox TMPDIR is in); /var/tmp/crit-USER; $XDG_CACHE_HOME/crit/sandbox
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
  F1 then F2 also offers Show Crit artifact locations.
  crit sandbox status shows readable workspace paths and disk usage.
  crit sandbox clean runs a pass now; --all requires every Crit window
  using the sandbox to be closed. Unmarked workspace-like directories are
  preserved, not guessed to be disposable. Cleanup failures return nonzero.
  A startup warning says when a RAM-backed /tmp holds over 1 GiB. Files an
  agent writes to a literal /tmp/... path despite the note still land in RAM,
  and Crit never deletes them: it did not make them. Without a usable
  sandbox, scratch stays in the default temp folder, and a warning says why
  when that is in RAM.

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
  Opening a Crit window checks GitHub for the latest published build from main.
  Crit verifies the download, saves it in your user cache and opens that build.
  Offline launches use the last available build. Run crit --version to see it.
  Set CRIT_NO_SELF_UPDATE=1 to run the installed binary directly.

  The window owning the saved workspace (see RESTORE) checks enabled agents
  at startup and displays Checking for updates... while it waits.
  Crit waits for the checks and any necessary installs before restoring or
  launching agents, so those panes use the updated executables immediately.
  OMP uses its own startup check, update.auto setting and release channel.
  Native and npm Claude installations manage their own updates. Gemini's
  package-manager CLI handles its release checks and automatic updates.
  For Homebrew or supported Linux system packages, Crit checks the package
  manager's release or local package index and reports available upgrades.
  Standalone Gemini binaries get a release notice. Crit leaves these installs
  with their owners and honors disabled native update notifications.
  For stable Codex, Crit checks the release offered by its installer.
  Homebrew casks update through their own brew and respect pins. Global npm
  installations update at their existing prefix. Other supported installs
  check the GitHub release and use codex update. Crit verifies the CLI
  version after installing. Development and prerelease builds retain their
  selected channel.
  For OpenCode 2, an explicit auto policy hands updates to OpenCode. An
  explicit notify or disable policy (including autoupdate: false) lets Crit
  check for releases and report them without installing. Setting
  OPENCODE_DISABLE_AUTOUPDATE=1 skips Crit’s release check as well.
  With no explicit policy, Crit checks @opencode/cli npm release metadata and
  its platform package before running opencode upgrade VERSION for a newer
  version of the same major. An npm-installed OpenCode's version is read from
  its package manifest without starting its runtime; other installs use
  --version. Custom and prerelease builds keep their native upgrade check.
  Release metadata requests have 15 seconds. Updater banners stay out of the
  UI. A failed check or update shows an error dialog and startup continues
  with the installed version. A missing tool is not a failure.
  Esc quits the startup screen without replacing the saved workspace; an
  installer already running is left to finish. Every updater has 10 minutes,
  even after Crit quits: one still running then is stopped with
  everything it started (and killed 30 seconds later if it keeps running).
  A running Crit reports that it timed out. Version probes have a 15-second
  deadline. Crit supplies the watchdog when coreutils timeout is unavailable.

PROJECTS
  Run crit from any folder, including a Git checkout, to choose New terminal
  or a project. New terminal starts your shell in the launch folder; it needs
  no Git repository and does not create one. It is the first, selected row.
  Explicit --repo or --agent can open any existing folder directly, with the
  requested agent or shell. With a saved workspace, that folder opens as an
  extra tab after the restore. No Git initialization is required, including
  for research.
  New tab shows the destination and program together. The program starts at
  the profile default or the enabled --agent override. Left/Right cycles
  through enabled agents and Terminal. Enter on a destination opens Home
  or lets you choose a folder, name a branch, or select a worktree.
  Opening a live checkout with the default selection focuses its existing
  session. Choose a different program to use that program in the checkout.
  Crit passes --allow-home to OMP so a home-folder workspace stays in home,
  rather than being automatically relocated to /tmp.
  Project pickers search ~/development on Linux and ~/code on macOS. Set
  projects_dir to use another folder. An empty or missing projects folder
  offers no suggested repositories. You can still open an explicit path.
  Use Up/Down and Enter; no manual cd needed.
  Typing or pasting filters project names and paths, ignoring case.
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
  any enabled agent or shell. Home is preselected in New tab. Enter starts a
  fresh session there. A plain Home folder gets a new tab each time. A Git
  Home folder gets a new session in its checkout tab.
  Opening a Git folder opens only its checkout, not every branch/worktree.
  Ask to open an existing worktree or switch to a named project.
  Already open projects and shell/agent sessions stay alive when switching.
  Branch labels refresh automatically after git switch, checkout, or branch rename,
  including background tabs. Detached checkouts are labeled detached HEAD.
  From an ordinary folder, use New tab → Open folder to open a Git project.
  Git worktrees and shared check environments require a Git project. F4
  Services can manage an ordinary folder with its own Docker Compose file.
  New worktrees use the focused checkout's current HEAD, not another project.
  Esc cancels pending project opens and worktree listings; late results
  cannot reopen canceled dialogs or replace newer ones. Failed worktree creation
  restores its input only while its original workspace is focused and no newer
  dialog is open.
  The split picker offers New worktree and Split terminal.
  New worktree asks for a branch, then a program, and leaves the first pane alone.
  Split terminal starts a shell in the same folder, whatever the focused pane
  runs, without creating a branch, worktree, or Docker environment: a terminal
  beside the agent. Ctrl+D in the agent then leaves the terminal at full
  width. It also works in non-Git folders. Mouse clicks or Ctrl+Shift+[ / ]
  switch panes. Ctrl+Shift+W closes the focused session; its peer stays running.
  Terminal splits stay attached to their original session pair. Ctrl+Tab and
  tab clicks never replace either peer: unrelated tabs show their own layout,
  and returning to either member restores the pair, orientation, and ratio.
  F2 shows only checkouts with live panes or check owners/queue entries.
  Use the existing-worktree picker for inactive checkouts; 🗑 deletes a shown checkout.
  Returning a split to full width keeps the focused session and unpairs it.
  Saved terminal splits, including inactive ones, reopen both sessions in the
  same workspace; the visible split also restores its focus and ratio.
  Saved projects, worktrees, splits, focused panes and selected sessions reopen.

RESOURCES AND WORKTREES (F2)
  F2 toggles a global pane on the right, independent of the selected project
  or tab. All live agent and shell sessions in this window are grouped by
  project and worktree, in project opening order. Idle processes still count;
  exited panes do not. Terminal-only folders are included.
  Click a session to focus its existing process, a project to return to it,
  or an active checkout to focus it. Dormant registered checkouts are omitted;
  open them through the existing-worktree picker. Click × or press F2 to close
  the pane. Keyboard focus stays in the terminal while it is open.
  In pane key mode F2 goes to the terminal like every key except F12;
  Ask Crit keeps F2 for manual controls.
  Windows narrower than 60 columns hide the pane and give the terminal its full
  width. Drag the pane’s left edge to adjust its width. Crit remembers this
  width the next time you open Resources and leaves the terminal at least
  34 columns.
  The list is live: session changes appear with the next frame. Git metadata
  for every open project is checked each second (every 10 seconds unfocused)
  and refreshed when changed, with a 30-second safety refresh.
  Each row shows the branch (detached HEAD when there is none) and markers:
  ● a tab is open, main, locked, missing (checkout deleted outside Git; it
  cannot be opened). The focused tab's row is highlighted. Scroll with the
  wheel over the pane, or click Previous or Next to move a page at a time.
  Each project's check summary names its phase, owner branch and queue count,
  including live/uncertain check projects without a local open tab. Owner and
  Q1/Q2 markers follow registered worktrees even without open tabs.
  Starting/stopping are transitions; blocked means cleanup or startup needs
  attention. Check environment status shows its error. Not requested describes
  Crit's ownership, not the state of any external Docker stack.
  This is a live process/runtime inventory, not sampled CPU or RAM telemetry.
  🗑 at the end of a row asks for confirmation, then deletes the checkout under
  the same rules as Close tab, Yes, delete worktree: it must be clean, unlocked
  and not the main checkout, with no active/uncertain checking use. The branch
  stays, ignored files go with the checkout, and all its instance tabs close. Dimmed 🗑
  cells (main, locked) only explain why that checkout cannot be deleted.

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
  intact. In F4, select a workspace and open Tools → Services to see individual
  services, their state and published ports. Enter on a service offers logs,
  start, stop and available endpoints. Dashboard actions use the Compose file
  in the selected workspace. The command palette also offers project-wide
  start, stop, status and logs for the focused folder.
  Stop asks for confirmation; it does not add --volumes. Detached services
  remain running when Crit closes until you stop them.
  Crit does not elevate privileges, change Docker socket permissions, or
  override image users. Existing root-owned paths need a project-specific
  ownership fix; do not run Crit with sudo or apply recursive chmod 777.

CHECKING RUNTIME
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
    if let Err(error) = result {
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
        // The persistent workspace launcher already checked online. Select the cached build after
        // the server starts its child.
        self_update::use_frontend_cache();
    } else if !first.is_some_and(|arg| arg.starts_with("__")) && !window_check {
        self_update::use_cached();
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
            let outer = if outer_shortcuts && !attach {
                outer_keys::OuterKeys::detect()
            } else {
                outer_keys::OuterKeys::None
            };
            if interactive {
                self_update::on_open();
                let mode = if attach {
                    attached::OpenMode::Attach
                } else if resume {
                    attached::OpenMode::Resume
                } else {
                    attached::OpenMode::Auto {
                        start_requested: fresh || direct_start || prefer_background,
                    }
                };
                if !no_persist
                    && attached::open(mode, raw, !matches!(outer, outer_keys::OuterKeys::None))?
                {
                    return Ok(());
                }
            }
            app::run(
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
            )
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
