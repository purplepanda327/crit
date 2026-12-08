# Linked environments

Link Crit profiles to see where your jobs are running without opening their chats. A personal desktop profile, Workbox, and a MacBook profile are separate environments, even when two of them use the same machine.

| Situation | What you see in F4 |
| --- | --- |
| A personal job is active on Linux | In **Personal**, `Linux · running` and the pane description. |
| A Workbox job needs input | In **Work**, `Workbox · waiting` and the description. Workbox jobs never appear in **Personal**. |
| An agent is between turns | The row reads `LABEL · idle`. |
| The owner is reachable but its publishing window has quit | The row reads `LABEL · stopped`. If the pane reopens from the saved workspace, it keeps its Crit ID. |
| The owner is unreachable | The last known jobs read `Waiting for LABEL`. |
| You select a linked job | You see the owner, state, whether it is work-linked, and its Crit ID. You cannot preview, open, rename, or close the job from that row. |

Use `[` and `]` or click the F4 view names to switch views. Only the window that owns the profile’s saved workspace publishes; other windows can still display linked jobs. Silent shell panes are not listed. Closing a pane removes its job from the list.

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
- Run Workbox’s own link commands in a Workbox shell, or from the desktop as `workbox run -- crit link init --work` and `workbox run -- crit link invite Linux`. `workbox crit link …` opens a Crit window instead of running the command.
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

## What a peer learns

A paired profile receives a job’s Crit ID, state, work classification, and short description. If you set a pane label, that is the description; otherwise it uses the program and project labels plus the workspace label if it differs. Do not put secrets in those labels. Chats, prompts, terminal output, and provider chat IDs are not shared. Linked jobs and their descriptions are not sent to the model used by Ask Crit.

For each linked project, a personal peer also receives the ID of its first commit and the path of its checkout.

Jobs and their terminal sessions stay on the owning profile.

## Later

Not in this version: starting a job on another device, moving jobs or chats, checkpoints, ownership transfer, takeover after shutdown, or opening another environment’s terminal from a linked row.
