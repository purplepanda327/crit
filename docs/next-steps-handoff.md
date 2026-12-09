# Next steps handoff

Read this first when continuing on another machine. It records what is built, what the owner decided, and what remains, in order.

The Linux desktop (`purplepanda327`) already connects to the Air as `MacBook` (personal) and to the separate `Workbox` profile (work). The Air agent can update Crit, connect its own work status link and verify all three devices using the [paired Air handoff](https://github.com/purplepanda327/workbox/blob/main/docs/new-mac.md#mac-agent-handoff-for-the-paired-air).

## Where things stand

| Area | State | Details |
| --- | --- | --- |
| Linked environments | Built and tested on Linux | [linked-instances-handoff.md](linked-instances-handoff.md) |
| Project links, `crit link send` | Available on Linux and macOS. | [linked-instances-handoff.md](linked-instances-handoff.md) |
| Offloading jobs | Automatic placement for linked projects, live terminals, manual moves, and orderly shutdown handoff. | [linked-instances-handoff.md](linked-instances-handoff.md) |
| macOS build | Native build on Apple Silicon. | [macos-port-handoff.md](macos-port-handoff.md) |
| Automatic persistence | Not built. Design below. | `src/attached.rs` is today's manual `crit attach` |
| Jobs table, usage, stop | All jobs and host-labeled chat tabs are available. Closing a live personal chat tab ends its hosted pane. Hardware usage and a direct stop action on dashboard rows remain open. | |

Run `cargo fmt --check`, `cargo check --locked --all-targets`, and `TMPDIR=/tmp cargo test --locked` on Linux. The short `TMPDIR` keeps test sockets within the Unix pathname limit.

## What the owner decided

1. Crit is the one place to see every job on every paired device. Either personal device can host a job for the other: a job can be started on the other device, and a running job can be moved there with its code and chat. This replaces the earlier decision that a job never moves.
2. Crit moves code between personal devices itself. Projects are linked, so a transfer lands in the checkout the receiver already has. Crit never clones. Everything travels over SSH connections that the MacBook opens; the MacBook runs no SSH server.
3. Company job **status** can appear in the global row, **All jobs**, and **Work**, never in **Personal**. Work chats and prompts never leave their environment and Work jobs are never offloaded. A chat started in OpenCode stays in OpenCode. Crit never sends job data to a model, including the Ask Crit model.
4. Crit runs natively on Linux and macOS.
5. Keeping chats running must be automatic. The owner never types a tmux command or key.
6. There is one place to see all jobs with each machine's hardware use, and to stop any job from any device.

## Remaining work, in order

### 1. Verify the paired Air

Use the existing Air identity and its personal Linux pairing. In a new Ghostty window the **All ▾** picker should show the Air’s local hostname, **Linux**, and **Workbox** after the direct work link is paired. **F4 → All jobs** includes a row for a paired profile even when it reports no jobs. The Mac agent owns installation, pairing and verification. [Paired Air handoff](https://github.com/purplepanda327/workbox/blob/main/docs/new-mac.md#mac-agent-handoff-for-the-paired-air)

### 2. Automatic persistence

Plain `crit` in an interactive terminal starts the profile's persistent workspace or rejoins it. Closing the terminal, or losing an SSH connection, leaves every pane running.

- Mechanism: the dedicated tmux server that `crit attach` already uses, keyed by the state directory.
- Run directly instead, as today, when tmux is not installed (say once that chats end with the window), when already inside tmux (`TMUX` is set; Workbox wraps Crit in its own), when launched by `crit desktop` (its descriptor channel cannot pass through tmux), inside a Crit pane, or with a new `--no-persist` option.
- tmux stays invisible: no prefix key, no key bindings, no status line, no Escape delay, true color and clipboard passed through.
- Kitty shortcuts must keep working. The launching process stays the parent of the tmux client and writes `kitty::enter` before it and `kitty::leave` after it. The F12 native-keys toggle inside needs tmux passthrough; the initial state comes from the saved workspace.
- `crit attach` goes away. `crit detach` and F10 (quit everything) stay. The two window launches in `tests/terminal.rs` need `--no-persist`.

### 3. Usage

`src/usage.rs`, independent of the rest of the crate:

```rust
pub struct Usage { pub cpu_milli: u32, pub memory_kib: u64, pub processes: u32 }
pub struct Process { pub name: String, pub cpu_milli: u32, pub memory_kib: u64 }
pub struct Machine { pub cpus: u32, pub cpu_milli: u32, pub memory_total_kib: u64,
                     pub memory_used_kib: u64, pub top: Vec<Process> }
pub struct Sample { pub machine: Machine, pub roots: Vec<(u32, Usage)> }
impl Sampler { pub fn new() -> Self; pub fn sample(&mut self, roots: &[u32]) -> Result<Sample>; }
```

- `cpu_milli` is thousandths of one core. `memory_kib` is resident memory. One `sample` is one pass over the process table.
- `roots` are the jobs' root processes. A process belongs to its nearest ancestor that is a root. `top` holds at most 5 command names outside every root's tree, summed per name, ordered by CPU then memory. Names only, never arguments.
- Linux reads `/proc` (CPU time deltas between calls; machine CPU from `/proc/stat`; memory used is `MemTotal - MemAvailable`).
- macOS uses one `ps -A -o pid=,ppid=,pcpu=,rss=,comm=` per sample, total memory from `sysconf`, and the sum of resident sizes as used memory until something better is verified on a Mac. Keep this path compiled and tested on Linux too.
- Not covered: GPU, and containers an agent starts through the Docker daemon.

### 4. Jobs table

- The F4 **Personal** and **Work** views become complete job tables: this environment's own jobs (owner label `This device`) and every peer's, grouped by machine. A machine header shows busy cores of total and memory used of total. Under it come the job rows (state, CPU, memory, process count, description) and one line with the machine's top other processes.
- Job summaries gain optional `usage {cpu, memory, processes}`. The `jobs` message gains optional `machine {cpus, cpu, memory_total, memory_used, top[{name, cpu, memory}]}`. Validate them like every other peer field: bounded numbers, short names, drop the whole message when a known field is invalid.
- Sample every 5 s, only while there is a consumer: the jobs views are open locally, or the window publishes to at least one paired peer.

### 5. Stop from a dashboard row

- A personal job can already be ended by opening its live tab and confirming **Ctrl+Shift+W**. A future direct `x` action on a personal dashboard row would need its own confirmation and a way to identify the current hosted pane. Work rows stay status-only.
- A window and the endpoint that holds the connection (dialer thread or `crit link serve` process) exchange requests through spool files in the state directory, picked up within about a second. A request not sent within 30 s is discarded, never executed late. An unknown ID is dropped.
- The requesting row reads `stopping` until the owner's summaries omit the job, and returns to its state after 15 s if they still list it.
- On a local row, Enter opens the pane and `x` is the existing close flow. Preview, focus, and rename still cannot target a remote row.

### 6. Offloading

New tabs offer automatic host selection. Existing chats can move with their checkout, including during orderly shutdown. The current behavior and recovery rules are in [Linked environments](linked-instances-handoff.md).

How a transfer works, for whoever continues:

- A snapshot is one commit under `refs/crit/sync/ID`: the checkout's commit as its parent, and a tree with every uncommitted change that Git does not ignore. Its message carries the branch name.
- The side that holds the snapshot runs `git upload-pack` with every other ref hidden. The receiver runs `git fetch` over the connection's own descriptors (`fd::IN,OUT`) and then lands the snapshot (`src/link/sync.rs`). No side runs `receive-pack`.
- The MacBook opens every connection. To send toward the MacBook, the desktop writes an offer in its state directory, its status session sends `{"type":"offer"}`, and the MacBook's session starts `crit link pull`, which fetches, lands, and reports the outcome on a third connection.
- A chat never enters Git. `src/chat_transfer.rs` packs an agent's chat into named files and installs such a pack for another folder. After the checkout has landed, the files cross on a connection of their own (`{"type":"chat"}`): the MacBook sends them for the landed path, or fetches the pack that the desktop keeps beside its offer (`offers/DEVICE/SNAPSHOT.chat`, with `"chat":true` in the offer).
- Requests use profile-local outboxes and inboxes. One window receives remote launches; job-specific requests go to the window hosting that job. A terminal viewer opens a separate authenticated stream, not a chat transfer.
- A window sends a checkout by running `crit link offload DEVICE PATH [AGENT CHAT]` as a child process, which prints the outcome as one JSON line.

Remaining, in order:

1. **Host persistence.** The initiating window can disconnect; the host's Crit window must stay open. See item 2 above.
2. **Know every pane's chat on macOS.** Claude Code panes that did not reopen a saved chat cannot move from the Mac, because the Mac port has no live chat tracking for them (see [macos-port-handoff.md](macos-port-handoff.md)).
3. **Move OpenCode chats.**

## Things to know

- The profile shares job status across its open windows. A second window keeps a separate workspace, not a separate list of linked chats.
- Saved workspaces now carry a `job` ID per pane. An older Crit refuses such a file and disables saving, so install this version in every profile that shares a state directory.
- Pairing needs `crit` on the `PATH` of non-interactive SSH sessions. Otherwise pair with the full path: `crit link pair Linux --code CODE -- ssh -o BatchMode=yes desktop /full/path/to/crit link serve`.
- The desktop’s existing work pairing runs `workbox run -- crit link serve` while Workbox is running. The Air reaches that same company Crit profile through the pinned `ssh workbox` shortcut. That SSH listener starts Workbox on demand, including when the Air opens a status connection.
- Crit decides at startup whether to publish. After `crit link init`, a window that is already open publishes only after a restart.
- A publishing window re-evaluates its panes once a second, also while unfocused.
- The macOS cross-check used on the desktop (`rustup` toolchain plus `cargo-zigbuild check --target aarch64-apple-darwin --all-targets`) cannot link or run. On the Mac, build natively.
