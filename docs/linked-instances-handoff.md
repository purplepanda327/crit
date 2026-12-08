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

## What a peer learns

A paired profile receives a job’s Crit ID, state, work classification, and short description. If you set a pane label, that is the description; otherwise it uses the program and project labels plus the workspace label if it differs. Do not put secrets in those labels. Chats, prompts, terminal output, and provider chat IDs are not shared. Linked jobs and their descriptions are not sent to the model used by Ask Crit.

Jobs and their terminal sessions stay on the owning profile. If you need files from another environment, copy them yourself with `ssh`/`scp`.

## Later

Not in this version: moving jobs, checkpoints, ownership transfer, takeover after shutdown, or opening another environment’s terminal from a linked row.
