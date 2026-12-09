# Linked environments

Link Crit profiles to see where your jobs are running without opening their chats. A personal desktop profile, Workbox, and a MacBook profile are separate environments, even when two of them use the same machine.

The top row starts on **All** with open panes first, then active chats from other windows and paired devices, grouped by execution host. An open viewer appears once. Click **All ▾** (or run **Filter chats by device** from **Ctrl+Shift+P**). The picker shows the local hostname with **this device**, followed by the labels of all directly paired profiles, including offline devices and devices with no jobs. Choose a device with a click or **↑/↓** and **Enter**. **Esc** closes the picker. The selected device’s live chats appear above your current pane. Choose **All devices** to bring back the open-pane tabs.

On the top row, an unnamed agent chat shows its project, with a non-default branch in parentheses. Chats with the same caption on one device get an agent name or number when needed. Idle chats have no status mark; **F4** keeps the full job descriptions.

Click a personal remote chat to use it on its host. Remote Work chats open status only. **+N** opens the device’s chat list when filtered, or **All jobs** from **All**. **F4**, then **a**, always opens **All jobs**, including stopped and disconnected jobs.

| Situation | What you see in F4 |
| --- | --- |
| A personal job is active on Linux | In **Personal**, `Linux · running` and the pane description. |
| A Workbox job needs input | In **Work**, `Workbox · waiting` and the description. Workbox jobs never appear in **Personal**. |
| A paired device has no reported jobs | In **All jobs**, `Workbox · work · no jobs` while connected, or `Workbox · work · offline` when unavailable. |
| An agent is between turns | The row reads `LABEL · idle`. |
| The owner is reachable but its publishing window has quit | The row reads `LABEL · stopped`. If the pane reopens from the saved workspace, it keeps its Crit ID. |
| The owner is unreachable | The last known jobs read `Waiting for LABEL`. |
| You select a linked job | In **Personal**, **Enter** opens the agent's live terminal here; **m** moves the job itself here. **Work** shows status only. |

**All jobs** lists this profile’s jobs alongside jobs reported by its directly paired profiles, including the last known status of unreachable peers. Use **Local** for this window's project tree, or `[` and `]` for the linked-job filters. Ordinary shell prompts are not jobs.

## Setup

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

## Link projects

Link a project so that paired devices know which checkout holds it on each of them. The checkouts may be in different folders and use different remote URLs.

1. On each device, run `crit link project` inside the project, or `crit link project PATH`. From any folder or worktree of the project, Crit links its main checkout.
2. Run `crit link status`. Each linked project lists this profile's checkout and every personal peer's:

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

Devices match a project by the first commit of the branch its main checkout is on. Run `crit link project --remove [PATH]` to unlink a project. Work profiles do not link projects. A personal profile does not send its projects to a work peer and does not keep a work peer's.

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

Either personal device can host a linked project's jobs. Link the project on both devices first.

1. On the device you want to **type on**, press **Ctrl+Shift+T** in the linked project.
2. Choose an agent with **←/→**. Keep **This checkout · automatic host** selected, or choose a device with **↑/↓**.
3. Press **Enter**. For example, select **MacBook · its checkout as it is** on Linux to use Linux as the UI and the MacBook as the host.

   | Choice | Where the agent starts |
   | --- | --- |
   | `This checkout · automatic host` | Crit chooses among this device and ready personal peers for this project. A remote host receives a copy of the focused checkout first. |
   | `LABEL · its checkout as it is` | The project's main checkout on that device, untouched. |
   | `LABEL · send this checkout first` | A copy of the focused checkout, which lands there as a sent checkout does. |

The agent opens in the host's Crit workspace without stealing focus. Your device opens an interactive view of that same pane. Both devices can type into the session. Its chat files stay on the host.

With a live linked chat focused, press **Ctrl+Shift+W** or **Ctrl+Shift+Q**. The confirmation names the host. Choose **Yes** to end the agent there and close the tab here. The checkout and saved chat files stay on the host. Quitting the viewing window or losing SSH leaves the hosted agent running. To reconnect, select its chat on the top row or in **F4 → Personal**. A disconnected view can be closed locally. Both devices need a current Crit to end a chat from its live view.

Automatic placement counts running Crit jobs and available logical CPUs on each device. It picks the lowest projected jobs per CPU, including the new job. A tie stays local. A sleeping peer, a stale heartbeat, and a peer with only an SSH listener are skipped. A shell opens locally. If a remote start goes unanswered, the job list reconciles its identity when the device returns. Starting a second copy could repeat an action already underway.

Open the chat in each device’s own Crit window. A wide desktop can show a paragraph on one line while a narrow laptop wraps the same text and fits the prompt and footer to its pane. Resizing either window updates its view, including when the chat is idle. Switching tabs on either device releases the hidden pane’s dimensions. Returning to the tab resumes the same live chat.

| Situation | What happens |
| --- | --- |
| Crit is not open on that device | `LABEL: Crit is not open there`. Start Crit there with `crit attach` to keep it open without a terminal. |
| That device runs an older Crit | It may not answer the request, or may start the agent without returning a terminal. Update Crit and restart its window on both devices. |
| The agent is disabled in that device's settings | `LABEL: AGENT is disabled in Crit settings there`. |
| You choose **Terminal** as the program | Choose an agent instead. Only dedicated agent panes support remote terminals. |
| You press **Esc** while the job starts | The launcher stops waiting. A request that has already left still starts the job. |

## Move a job

Moving a personal job sends its checkout and saved conversation to the receiving device. Crit stops the source agent, stages both on the receiver, and records which device now owns the original job ID. The receiving tab shows **(inherited)**.

| To move | Do this |
| --- | --- |
| A session of this window to a paired device | In F4, select the session and press **m**, or run **Move session to another device** from the command palette. Choose the device and press **Enter**. |
| A paired device's job to this device | In F4 → **Personal**, select the job, press **m**, and confirm. The job opens here in its project's tab. |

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
| Both personal devices are awake and running Crit | Existing chats keep their host. New chats in a linked project can use automatic placement. Any paired personal instance can reopen an active terminal in F4. |
| You plan to shut down the host | Press **F10**, then **m** on the host. Keep the receiving Crit workspace running until the handoff finishes. On a normal system termination signal, Crit also tries to hand off within the time the OS allows. |
| The host loses power or connectivity | New jobs can run on the available machine. An existing job stays assigned to its last owner until that owner can release it or its previously granted checkpoint reaches the destination. |
| The old host comes back | Its dashboard shows the current owner. Use **Enter** to view the running chat or **m** to bring an eligible chat and its files back. |
| Both devices are off or asleep | Execution pauses. The current owner can reopen its saved workspace when it returns. |

An eligible chat belongs to a linked personal checkout, has an identified conversation, and has a ready personal peer running this version. A shutdown handoff can continue interrupted Claude Code, managed local Codex, and OMP turns. Crit checks the native Codex writer before exporting a chat. A daemon-backed or unidentifiable conversation can stay on the original host. Continue an interactive or approval prompt yourself. A resumed agent starts a new process from its saved conversation and files. External processes or commands that were already running may need inspection.

To keep a host available when its terminal closes, start its workspace with `crit attach` and keep the machine awake. Use `ssh workbox` for a terminal in the company environment. Work-linked files, chat history, and execution stay there.

## What a peer learns

A paired profile receives a job’s Crit ID, state, work classification, and short description. If you set a pane label, that is the description; otherwise it uses the program and project labels plus the workspace label if it differs. Do not put secrets in those labels. Linked jobs and their descriptions are not sent to the model used by Ask Crit.

For each linked project, a personal peer also receives the ID of its first commit and the path of its checkout.

A paired personal peer can open a dedicated agent's terminal: its visible screen and subsequent output cross the link, and keys typed on the peer go to the host. Viewing does not copy the agent's stored transcript. A manual or shutdown handoff gives the receiving personal peer the checkout and the agent's chat files. Automatic placement of a new chat sends its checkout when a peer is selected.

A paired personal peer can do the following without a confirmation on the host:

- Start an agent in a linked project. Crit starts agents with their permission prompts off.
- Read and type into a running agent pane, including agents outside a linked project.
- End the agent in an attached pane after confirmation on the viewing device.
- Ask for one of this device's jobs, which then moves to that peer.

Pair personal profiles only with devices you trust to control your agents. A Work pairing shares job status. Open or close a Work chat in its own environment.

## Later

Moving an existing OpenCode conversation and stopping a personal job directly from its dashboard row remain open work.
