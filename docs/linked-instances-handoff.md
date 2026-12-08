# Handoff for linked Crit instances

Start with a read-only activity view across paired personal devices. A laptop user should be able to tell that a task is running on the desktop without opening its chat. Add automatic inheritance later for personal jobs that have a usable checkpoint on an eligible peer. This document describes proposed behavior.

## What the user sees

| Situation | Expected behavior |
| --- | --- |
| A personal job runs on the desktop | Personal Crit on the laptop shows `Desktop · 1 running task`. The conversation, terminal preview and controls belong to the originating session. |
| The laptop successfully takes over a portable personal job | Show the same logical job as `Laptop · running (inherited)`, with the previous owner available in the job details. Show the marker only after execution resumes. |
| The desktop disappears before a safe handoff | Show the previous owner as unreachable. Use the last acknowledged checkpoint only when the laptop can establish sole ownership and safely resume. Otherwise the job waits. |
| The user wants company material at the desktop | Open Workbox locally. The desktop's personal Crit profile has no need to enroll Workbox as a peer. |
| The user wants company material on the Mac | The user explicitly opens `ssh workbox`. Commands and agents execute inside Workbox with the work user's permissions. The Mac displays the remote terminal. A user-initiated `scp` or SFTP download creates a local copy. |
| Workbox is stopped, but its Linux desktop is awake and logged in | The existing Workbox SSH listener can start it headless on demand. |
| The Linux desktop is powered off | Workbox SSH and company resources are offline. Company jobs wait for Workbox to return. Eligible personal jobs can still run on the laptop. |

## Resource ownership

Use separate enrollment for personal execution profiles. A machine can host both a personal Crit instance and a company Workbox instance. Apply policy at the profile that runs a job, including when the user reaches it over SSH. Device names, filesystem proximity and membership in the same VPN do not grant access.

* **Personal activity.** Publish an opaque job ID, the paired device ID, and a small set of states. Use a locally chosen device label for display. Build this message from an allowlist. Keep prompts, chat titles, paths, branch names, terminal output and provider session IDs out of peer messages and logs. Remote activity rows support neither pane preview nor local session actions.
* **Personal execution.** Each worker supplies its own CPU, memory, disk, tools and account access. Declare a job portable only when an enrolled destination has the required environment and the project owner has allowed its checkpoint to travel there. Linux-only and macOS-only jobs stay on compatible workers.
* **Company Workbox.** Exclude the work profile from personal discovery, activity counts, checkpoint creation for peers and takeover. This covers credentials, project files, agent state, company network access and even the existence of a company task. A personal collector reads its own enrolled profile only. Keep the Mac's intentional SSH access separate from the personal activity view.

A work-in-progress branch pushed from Workbox to the company's approved GitLab preserves the committed files while the desktop is off. The developer can fetch that revision in Workbox when it returns. Keep company branch names and commit IDs inside the work boundary. Recovering a running task also requires its progress and next step, and an interrupted command may need to run again.

## Personal job inheritance

Start with one resumable agent and one personal project. A portable checkpoint needs a recorded safe step, the working files required to continue (including relevant uncommitted edits), and the minimum task context the agent can actually resume with. A chat reference or a tmux pane ID alone cannot restore a job on another machine. If a provider needs additional history, make that part of the explicit checkpoint policy before enabling inheritance. A peer that can see status has no automatic right to receive a checkpoint.

For a portable personal Git project, use a pushed commit ID as the checkpoint's baseline. The destination can fetch that revision from the project's approved remote, then apply the permitted changes saved since that commit.

For a planned shutdown, pause the source at a safe step, transfer the checkpoint to the approved destination, and wait for acknowledgement before releasing ownership. The destination claims the next ownership generation, restores the job and reports that it is running. Retrying the transfer or the claim must not launch a second job.

For a sudden shutdown, recovery can use only data that already reached the destination. Loss of contact can also mean a network partition. Require proof that the former worker has stopped or a mechanism that prevents it from continuing to act as owner. A timeout alone leaves ownership unresolved. A step with an uncertain external effect, such as a deployment or a sent message, waits for reconciliation before replay. When the old host reconnects, it adopts the recorded owner and generation.

## First implementation

1. Add paired personal activity to the F4 dashboard. Model a remote status row separately from a local pane so preview, focus, rename and close actions cannot target it. Start in the [overview](../src/overview.rs), [preview renderer](../src/overview/preview.rs) and [selection actions](../src/app/overview_actions.rs).
2. Test with two disposable personal profiles and a synthetic Workbox profile. The laptop should see one personal task and zero evidence of a company task, even when both originate on the same physical machine. Exercise reconnects, stale status, and peer messages with unexpected fields. Verify the Mac's explicit SSH session still works independently when the host is up.
3. Implement planned inheritance for one supported personal agent. The existing [restore code](../src/restore.rs) records local directories and agent resume references. The [tmux attachment code](../src/attached.rs) keeps processes alive on their original host. Validate the destination's agent and project state before enabling takeover. Crit currently targets Linux, so demonstrate with two isolated workers first, then verify the actual Mac worker in its supported environment.
4. Exercise an abrupt shutdown and a network partition separately. Verify the `(inherited)` marker, a single active owner, preservation of the last acknowledged edits, and a visible waiting state when safe recovery is impossible. Keep any third-party checkpoint storage a separate, explicit decision for personal projects.
