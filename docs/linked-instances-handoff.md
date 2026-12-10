# Linked environments

Link Crit profiles to see where your jobs are running without opening their chats. A personal desktop profile, Workbox, and a MacBook profile are separate environments, even when two of them use the same machine.

The top row starts on **All** with open panes first, then active chats from other windows and paired devices, grouped by execution host. An open viewer appears once. Click **All ▾** (or run **Filter chats by device** from **Ctrl+Shift+P**). The picker shows the local device name with **this device**, followed by the labels of all directly paired profiles, including offline devices and devices with no jobs. Choose a device with a click or **↑/↓** and **Enter**. **Esc** closes the picker. The selected device’s live chats appear above your current pane. Choose **All devices** to bring back the open-pane tabs.

A device’s chat tabs disappear from the top row while it is offline. When it comes back online, viewers for its live chats return with their scrollback. A chat that closes on the host disappears from the viewing window automatically. If it had focus, focus moves to a neighboring tab.

The local device uses its short hostname by default. To give it a display name such as `MacBook`, put the name on one line in `~/.config/crit/device-name` (or `$XDG_CONFIG_HOME/crit/device-name`). Crit reads it when the window starts.

On the top row, an unnamed agent chat shows its project, with a non-default branch in parentheses. Chats with the same caption on one device get an agent name or number when needed. Idle chats have no status mark; **F4** keeps the full job descriptions.

Click a personal remote chat to use it on its host. Work chats offer status by default. Two directly paired profiles can grant each other work access to open live terminals and hand off jobs. **+N** opens the device’s chat list when filtered, or **All jobs** from **All**. **F4**, then **a**, always opens **All jobs**, including stopped and disconnected jobs.

In **F4**, **Local** opens this window’s project tree. Each directly paired profile has a tab named with its pairing label, even when it is offline or has no jobs. Work profiles come first, then personal profiles, alphabetically within each group. Click a tab or press `[` and `]` to switch devices. On narrow screens, the chevrons reveal more names.

| Situation | What you see in F4 |
| --- | --- |
| A personal job is active on Linux | The **Linux** tab shows `Linux · running` and the pane description. |
| A Workbox job needs input | The **Workbox** tab shows `Workbox · waiting` and the description. |
| A paired device has no reported jobs | Its tab and **All jobs** show `Workbox · work · no jobs` while connected, or `Workbox · work · offline` when unavailable. |
| An agent is between turns | The row reads `LABEL · idle`. |
| The owner is reachable but its publishing window has quit | The row reads `LABEL · stopped`. If the pane reopens from the saved workspace, it keeps its Crit ID. |
| The owner is unreachable | The last known jobs read `Waiting for LABEL`. |
| You select a linked job | **Enter** opens the live terminal on an authorized pairing. **m** requests a move here. An ordinary personal peer sees only status for a work job. |

**All jobs** lists this profile’s jobs alongside jobs reported by its directly paired profiles, including the last known status of unreachable peers. Press **a** again to return to the device you were browsing. Ordinary shell prompts are not jobs.

## Setup

For matching personal or work logins, the Mac installer handles both ends of pairing. `crit link connect SSH_DEST` also works from an enrolled login and verifies the saved connection. Add `--trust-work` for mutual access between two work identities. The invite steps below also support mixed-profile pairings and custom transports. [Mac setup](mac-setup.md)

1. On each profile run `crit link init` once. In Workbox, use `crit link init --work` instead. Crit starts publishing a profile’s jobs when it starts, so restart Crit once after this step.
2. For each pairing, run `crit link invite LABEL` on the receiving profile. Use the name you want that profile to show for the connecting profile. The code works once and expires after ten minutes.
3. Replace `CODE` with the new invite code and run the appropriate command on the connecting profile:

   | From → to | Pair command |
   | --- | --- |
   | Desktop → Workbox | `crit link pair Workbox --code CODE -- workbox run -- crit link serve` |
   | MacBook → desktop | `crit link pair Linux --code CODE --ssh desktop` |
   | MacBook → Workbox | `crit link pair Workbox --code CODE --ssh workbox` |

   Replace `desktop` with your SSH destination. SSH destinations need key-based, non-interactive access and `crit` on the destination’s `PATH`. Each side sees the other’s jobs; pairing does not share a peer’s jobs with other peers.
4. Open F4 or run `crit link status`. To remove a pairing, run `crit link unpair LABEL`. Keep the desktop awake and reachable if you use it as the hub.

### Workbox

- Workbox needs this version of Crit. On the desktop, `workbox tools install --update` replaces Workbox’s copies of Crit, OMP, Bun, and uv with the desktop’s and updates OpenCode. Restart Crit in Workbox afterwards.
- Run Workbox’s link commands in a Workbox shell, or use `workbox crit link status` on the desktop. The shortcut runs the company Crit CLI directly. `workbox run -- crit link serve` also works as the desktop’s existing status transport.
- The desktop reaches Workbox only while Workbox is running. Otherwise its rows read `Waiting for Workbox`.
- Every SSH session to Workbox starts it on the desktop when it is stopped. A MacBook paired with `--ssh workbox` connects whenever Crit is open there, so Workbox starts again shortly after `workbox stop`. Run `crit link unpair Workbox` on the MacBook to end that.

### Work chats on Workbox and a MacBook Air

Use the labels from **each profile’s own** `crit link status`. The following commands assume the Air calls its peer `Workbox` and Workbox calls its peer `MacBook`.

| Profile | Grant the direct pairing | In the company project’s checkout |
| --- | --- | --- |
| MacBook Air | `crit link trust-work Workbox` | `crit link project --work` |
| Workbox | `crit link trust-work MacBook` | `crit link project` |

Workbox classifies its projects as work automatically. The Air can keep personal projects linked to Linux and mark individual company checkouts as work. Personal Linux can see a work job’s status on either host. The trusted Workbox–Air pairing can use **Enter** for the live terminal, **m** to move an eligible chat with its checkout, or **F10**, then **m**, for shutdown handoff. Keep the receiving Crit workspace open. Both devices need a linked checkout of the company project for handoff.

To return a pairing to status only for work, run `crit link trust-work --remove LABEL` on either profile. This closes linked work terminals and blocks new transfers. A file or chat transfer already in progress can finish.

## Link projects

Link a project so that paired devices know which checkout holds it on each of them. The checkouts may be in different folders and use different remote URLs.

The profile's projects folder is a starting point for the picker. For example, Linux can use `~/development` and each Mac login can use its own `~/code`. A nested checkout such as `~/code/personal/crit` can stay linked at that path. Link each project explicitly. The direct pairing between profiles controls who can use it.

1. On each device, run `crit link project` inside the project, or `crit link project PATH`. From any folder or worktree of the project, Crit links its main checkout.
2. Run `crit link status` to see the local checkout and the checkouts reported by peers with access to the project.

   ```
   project crit: /Users/you/code/crit
     Linux: /home/you/development/crit
   ```

| Situation | What you see |
| --- | --- |
| A peer has not linked the project | `LABEL: not linked` under the project. |
| Only a peer has linked it | `project NAME: not linked here`. |
| You link the project again from another clone | The new checkout replaces the old one: `Linked NEW (was OLD)`. |
| The clone is shallow | Crit refuses. Run `git fetch --unshallow` first. |

Devices match a project by the first commit of the branch its main checkout is on. Run `crit link project --remove [PATH]` to unlink a project. Crit remembers a project’s work classification when its checkout is unlinked.

## Send a checkout

`crit link send LABEL [PATH]` copies a checkout's commits and uncommitted changes into the peer's linked checkout of the same project. Crit never clones: the peer must have linked the project.

```
$ crit link send Linux
Sent crit to Linux: /home/you/development/.crit-worktrees/4b7e…/topic-8f70… (branch topic)
```

| On the peer, the branch… | Where the copy lands |
| --- | --- |
| does not exist | A new worktree on that branch. |
| exists, is not open in a checkout, and is only behind | The branch moves forward and opens in a new worktree. |
| is open in a clean checkout and is only behind | That checkout, fast-forwarded. This can be the main checkout. |
| has commits of its own, or its checkout has uncommitted changes | A new branch `BRANCH-ID` in a new worktree. The peer's work is left alone. |

| Situation | What happens |
| --- | --- |
| You have uncommitted changes | They arrive uncommitted and unstaged. New files arrive untracked. Your own checkout and index are not changed. |
| A file is ignored by Git | It is not sent. |
| The checkout is on a detached commit | It lands on a new branch `crit-ID`. |
| The peer has not linked the project | `LABEL: the project is not linked on that device`. Nothing is sent. |
| The peer runs an older Crit | `link refused`. |
| You send to the device that opens the connections, and Crit is not open there | After a minute: `no answer; open Crit there and try again`. |

Only the device that paired with `--ssh` or a command opens connections. In the usual setup that is the MacBook, which runs no SSH server. From the desktop, `crit link send MacBook` offers the copy over the open status connection and the MacBook fetches it, so Crit must be open on the MacBook.

A peer can fetch only a copy that was offered to it; the rest of the repository is not readable through the link. Neither side accepts pushes.

## Run a job on another device

Link the project on both devices first. A personal project can run on a paired personal device. A work project can run on a device with work access.

1. On the device you want to **type on**, press **Ctrl+Shift+T** in the linked project.
2. Choose an agent with **←/→**. Keep **This checkout · automatic host** selected, or choose a device with **↑/↓**.
3. Press **Enter**. For example, select **MacBook · its checkout as it is** on Linux to use Linux as the UI and the MacBook as the host.

   | Choice | Where the agent starts |
   | --- | --- |
   | `This checkout · automatic host` | Crit chooses among this device and ready peers with access to this project. A remote host receives a copy of the focused checkout first. |
   | `LABEL · its checkout as it is` | The project's main checkout on that device, untouched. |
   | `LABEL · send this checkout first` | A copy of the focused checkout, which lands there as a sent checkout does. |

The agent opens in the host's Crit workspace without stealing focus. Your device opens an interactive view of that same pane. Both devices can type into the session. Its chat files stay on the host.

With a live linked chat focused, press **Ctrl+Shift+W** or **Ctrl+Shift+Q**. The confirmation names the host. Choose **Yes** to end the agent there and close the tab here. The checkout and saved chat files stay on the host. Quitting the viewing window or losing SSH leaves the hosted agent running. To reconnect, select its chat on the top row or under its device name in **F4**. In a disconnected viewer, **r** retries when the host offers the chat and **x** closes the view locally. Both actions are also clickable. Both devices need a current Crit to end a chat from its live view.

Automatic placement counts running Crit jobs and available logical CPUs on each device. It picks the lowest projected jobs per CPU, including the new job. A tie stays local. A sleeping peer, a stale heartbeat, and a peer with only an SSH listener are skipped. A shell opens locally. If a remote start goes unanswered, the job list reconciles its identity when the device returns. Starting a second copy could repeat an action already underway.

Open the chat in each device’s own Crit window. The host pane sets the terminal size for the running job and keeps its last size while hidden. Each viewer fits that screen to its own window or split, including while the chat is idle. Terminal soft wraps and completed Codex messages follow the reader’s width. On structured screens, Crit keeps the columns of a picker, sidebar, or dialog aligned and follows the focused control. Use **Alt+Shift+arrows** (**Option+Shift+arrows** on Mac) to reach content outside the pane. Typing or pasting follows the live cursor again. Returning to the tab resumes the same chat.

| Situation | What happens |
| --- | --- |
| Crit is not open on that device | `LABEL: Crit is not open there`. Start Crit there with `crit attach` to keep it open without a terminal. |
| That device runs an older Crit | It may not answer the request, or may start the agent without returning a terminal. Update Crit and restart its window on both devices. |
| The agent is disabled in that device's settings | `LABEL: AGENT is disabled in Crit settings there`. |
| You choose **Terminal** as the program | Choose an agent instead. Only dedicated agent panes support remote terminals. |
| You press **Esc** while the job starts | The launcher stops waiting. A request that has already left still starts the job. |

## Move a job

Moving a job sends its checkout and saved conversation to the receiving device. Over the paired SSH connection, Git fetches the objects needed for a snapshot of the current branch into the receiver's linked checkout. The snapshot includes tracked edits, deletions, and new files that Git does not ignore. The saved conversation travels with that snapshot. Crit stops the source agent and resumes the same job ID on the receiver. The receiving tab shows **(inherited)**. A work job retains its work classification on the Air.

| To move | Do this |
| --- | --- |
| A session of this window to a paired device | In **F4 → a (All jobs)**, select the chat and click **Offload…** or press **m**. Select the destination and click **Enter offload** or press **Enter**. This also works from **F4 → Local** with **m**. |
| A paired device's job to this device | In **All jobs** or the device's tab, select the job, click **Offload here** or press **m**, and confirm. The job opens here in its project's tab. |

The checkout lands as a sent checkout does. The chat is installed for the folder the checkout lands in, with the old checkout's path rewritten to the new one, and the agent resumes it there. Chats of Claude Code, Codex CLI, Gemini CLI, and OMP move.

| Situation | What happens |
| --- | --- |
| You request a move in the middle of a turn | Wait until the agent is ready for input, or use the shutdown handoff described below for supported agents. |
| The pane is a terminal | It does not move. |
| Crit does not know which chat the pane has open | Crit refuses. On macOS this includes Claude Code panes that did not reopen a saved chat. |
| The chat is an OpenCode chat | `OpenCode chats cannot be moved yet`. |
| The transfer fails | Before ownership changes, the source retains the chat. After ownership changes, the destination retries from its saved checkpoint. If the destination checkout has since been edited, Crit lands the checkpoint in a separate worktree. |
| You send your last pane to another device | A live view of the hosted agent replaces it. If the peer requested the move instead, the original pane closes normally. |
| You press **Esc** while the job moves | The dialog closes and the move goes on. |

The chat's files stay in the agent's store on the device the job left. Crit does not remove them.

Git sends the checkout directly over the paired SSH connection. The conversation travels in a separate stream. Use `crit link send LABEL [PATH]` when you want to copy updated files back without moving the chat.

## When a machine goes away

| What happens | Where work runs |
| --- | --- |
| Both devices are awake and running Crit | Existing chats keep their host. New chats in a linked project can use automatic placement. A paired device with access can reopen an active terminal in F4. |
| You plan to shut down the host | Press **F10**, then **m** on the host. Keep the receiving Crit workspace running until the handoff finishes. On a normal system termination signal, Crit also tries to hand off within the time the OS allows. |
| The host loses power or connectivity | New jobs can run on the available machine. An existing job stays assigned to its last owner until that owner can release it or its previously granted checkpoint reaches the destination. |
| The old host comes back | Its dashboard shows the current owner. Use **Enter** to view the running chat or **m** to bring an eligible chat and its files back. |
| Both devices are off or asleep | Execution pauses. The current owner can reopen its saved workspace when it returns. |

An eligible chat belongs to a linked checkout, has an identified conversation, and has a ready peer with project access running this version. A shutdown handoff can continue interrupted Claude Code, managed local Codex, and OMP turns. Crit checks the native Codex writer before exporting a chat. A daemon-backed or unidentifiable conversation can stay on the original host. Continue an interactive or approval prompt yourself. A resumed agent starts a new process from its saved conversation and files. External processes or commands that were already running may need inspection.

To keep a host available when its terminal closes, start its workspace with `crit attach` and keep the machine awake. Use `ssh workbox` for a terminal in the company environment.

## What a peer learns

A paired profile receives a job’s Crit ID, state, work classification, and short description. If you set a pane label, that is the description; otherwise it uses the program and project labels plus the workspace label if it differs. Do not put secrets in those labels. Linked jobs and their descriptions are not sent to the model used by Ask Crit.

For each linked project it can access, a peer also receives the ID of its first commit and the path of its checkout.

Opening a dedicated agent’s terminal sends its visible screen and subsequent output across the link. Keys typed on the peer go to the host. A manual or shutdown handoff gives the receiving peer the checkout and the agent’s chat files. Automatic placement of a new chat sends its checkout when a peer is selected.

A personal peer for personal jobs, or a peer granted work access for work jobs, can perform these actions without a confirmation on the host.

- Start an agent in a linked project. Crit starts agents with their permission prompts off.
- Read and type into a running agent pane, including agents outside a linked project.
- End the agent in an attached pane after confirmation on the viewing device.
- Ask for one of this device's jobs, which then moves to that peer.

Work pairings default to job status. Grant work access only to the direct peer you intend to use for these actions.

## Later

Moving an existing OpenCode conversation and stopping a personal job directly from its dashboard row remain open work.
