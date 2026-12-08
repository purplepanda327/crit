# Next steps handoff

Read this first when continuing on another machine. It records what is built, what the owner decided, and what remains, in order.

## Where things stand

| Area | State | Details |
| --- | --- | --- |
| Linked environments | Built and tested on Linux | [linked-instances-handoff.md](linked-instances-handoff.md) |
| Project links, `crit link send` | Built and tested on the Mac. The desktop still runs the older Crit. | [linked-instances-handoff.md](linked-instances-handoff.md) |
| Offloading jobs | Starting a job on a peer and moving a job with its chat are built, and tested on the Mac between two local profiles. Not yet run between the MacBook and the desktop. | [linked-instances-handoff.md](linked-instances-handoff.md) |
| macOS build | Type-checks for `aarch64-apple-darwin` from Linux. Never linked or run on a Mac. | [macos-port-handoff.md](macos-port-handoff.md) |
| Automatic persistence | Not built. Design below. | `src/attached.rs` is today's manual `crit attach` |
| Usage, jobs table, stop | Not built. Design below. | |

Linux checks that pass at this commit: `cargo fmt --check`, `cargo check --all-targets`, and `TMPDIR=/tmp cargo test` (482 unit tests, 3 link, 8 CLI, 5 checks, 26 terminal). The short `TMPDIR` keeps test sockets within the Unix pathname limit.

## What the owner decided

1. Crit is the one place to see every job on every paired device. Either personal device can host a job for the other: a job can be started on the other device, and a running job can be moved there with its code and chat. This replaces the earlier decision that a job never moves.
2. Crit moves code between personal devices itself. Projects are linked, so a transfer lands in the checkout the receiver already has. Crit never clones. Everything travels over SSH connections that the MacBook opens; the MacBook runs no SSH server.
3. Company jobs appear only in the **Work** view and are never offloaded. Work chats and prompts never leave their environment. A chat started in OpenCode stays in OpenCode. Crit never sends job data to a model, including the Ask Crit model.
4. Crit runs natively on Linux and macOS.
5. Keeping chats running must be automatic. The owner never types a tmux command or key.
6. There is one place to see all jobs with each machine's hardware use, and to stop any job from any device.

## Remaining work, in order

### 1. macOS bring-up, on the Mac

Follow [macos-port-handoff.md](macos-port-handoff.md). First goals: `cargo build`, open a shell pane, open an agent pane, close it, then the listed tests. Then pair the MacBook with the desktop and check that F4 shows `Linux · running`.

#### Pair the MacBook with the desktop

Do these on the MacBook yourself. Ask the owner only for the two things marked **owner**.

Desktop facts: user `jyq`, Tailscale address `100.67.170.104` (LAN `192.168.1.84`), sshd on port 22, `crit` at `/home/jyq/.local/bin/crit`, already enrolled with `crit link init` (personal). The desktop has no `~/.ssh/authorized_keys` yet.

1. Make sure a key exists: `ls ~/.ssh/id_ed25519.pub || ssh-keygen -t ed25519 -N '' -f ~/.ssh/id_ed25519`.
2. Add to `~/.ssh/config` if no `Host desktop` entry exists:

   ```
   Host desktop
       HostName 100.67.170.104
       User jyq
   ```
3. **Owner:** authorize the key on the desktop. Either run `ssh-copy-id desktop` in a MacBook terminal and type the desktop password, or append the contents of `~/.ssh/id_ed25519.pub` to `~/.ssh/authorized_keys` on the desktop (mode 600, directory 700).
4. Verify without prompts: `ssh -o BatchMode=yes desktop crit link status` prints a line starting with `personal`. If `crit` is not found, use `/home/jyq/.local/bin/crit` here and pair in step 7 with `-- ssh -o BatchMode=yes desktop /home/jyq/.local/bin/crit link serve` instead of `--ssh desktop`.
5. Enroll the MacBook: `crit link init`.
6. Get a code from the desktop: `ssh desktop crit link invite MacBook`. It prints a one-time code valid for ten minutes.
7. Pair: `crit link pair Linux --code CODE --ssh desktop`.
8. Check: `crit link status` lists `Linux (personal)`.
9. **Owner:** restart Crit on the MacBook and on the desktop. Crit starts publishing a profile's jobs only at startup. Then F4 → Personal shows `Linux · …` on the MacBook and `MacBook · …` on the desktop.

Do not pair the MacBook with Workbox unless the owner asks: that connection starts Workbox on the desktop whenever it is stopped.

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

### 5. Stop

- Stop becomes the one action a remote row has. `x` asks for confirmation naming the owner and the description, then sends `{"type":"stop","id":JOB}` to the owner. The owner's window closes that pane exactly as a local close does. Any paired peer may stop any job; only the request crosses.
- A window and the endpoint that holds the connection (dialer thread or `crit link serve` process) exchange requests through spool files in the state directory, picked up within about a second. A request not sent within 30 s is discarded, never executed late. An unknown ID is dropped.
- The requesting row reads `stopping` until the owner's summaries omit the job, and returns to its state after 15 s if they still list it.
- On a local row, Enter opens the pane and `x` is the existing close flow. Preview, focus, and rename still cannot target a remote row.

### 6. Offloading

Built: project links, `crit link send` in both directions, starting a job on a peer (**Run on** in New tab), and moving a job with its chat in both directions (`m` in F4, **Move session to another device**). See [linked-instances-handoff.md](linked-instances-handoff.md).

How a transfer works, for whoever continues:

- A snapshot is one commit under `refs/crit/sync/ID`: the checkout's commit as its parent, and a tree with every uncommitted change that Git does not ignore. Its message carries the branch name.
- The side that holds the snapshot runs `git upload-pack` with every other ref hidden. The receiver runs `git fetch` over the connection's own descriptors (`fd::IN,OUT`) and then lands the snapshot (`src/link/sync.rs`). No side runs `receive-pack`.
- The MacBook opens every connection. To send toward the MacBook, the desktop writes an offer in its state directory, its status session sends `{"type":"offer"}`, and the MacBook's session starts `crit link pull`, which fetches, lands, and reports the outcome on a third connection.
- A chat never enters Git. `src/chat_transfer.rs` packs an agent's chat into named files and installs such a pack for another folder. After the checkout has landed, the files cross on a connection of their own (`{"type":"chat"}`): the MacBook sends them for the landed path, or fetches the pack that the desktop keeps beside its offer (`offers/DEVICE/SNAPSHOT.chat`, with `"chat":true` in the offer).
- A window asks a peer's window for something through spool files: `link/outbox/DEVICE/REQUEST.json` waits for the endpoint that holds the connection, crosses as one status-session message (`start`, `move`, `result`), and waits in `link/inbox/DEVICE/` for the window that publishes that profile's jobs, which reads it about once a second. A request older than 30 seconds is dropped. `src/app/offload.rs` holds the window's side.
- A window sends a checkout by running `crit link offload DEVICE PATH [AGENT CHAT]` as a child process, which prints the outcome as one JSON line.

Remaining, in order:

1. **Show a hosted job's terminal on the other device.** Open decision: the MacBook can run `ssh -t desktop …`, but the desktop cannot reach a MacBook that runs no SSH server. Either turn on Remote Login on the Mac or relay the terminal over a connection the Mac opens. Hosted jobs also need to outlive the window that started them, which is item 2 above (automatic persistence).
2. **Know every pane's chat on macOS.** Claude Code panes that did not reopen a saved chat cannot move from the Mac, because the Mac port has no live chat tracking for them (see [macos-port-handoff.md](macos-port-handoff.md)).
3. **Move OpenCode chats.**

## Things to know

- Only the window that owns the saved workspace publishes its jobs. A second window of the same profile displays linked jobs but its own panes are not listed elsewhere.
- Saved workspaces now carry a `job` ID per pane. An older Crit refuses such a file and disables saving, so install this version in every profile that shares a state directory.
- Pairing needs `crit` on the `PATH` of non-interactive SSH sessions. Otherwise pair with the full path: `crit link pair Linux --code CODE -- ssh -o BatchMode=yes desktop /full/path/to/crit link serve`.
- The Workbox pairings have not been run. The desktop reaches Workbox with `workbox run -- crit link serve`, which passes standard input and output through and needs Workbox running. `workbox crit` passes only its listed subcommands to Crit, and `link` is not one of them. From the MacBook, `--ssh workbox` runs the same command through Workbox’s SSH server. That server starts Workbox when it is stopped, so a paired MacBook keeps Workbox running while Crit is open there.
- Crit decides at startup whether to publish. After `crit link init`, a window that is already open publishes only after a restart.
- A publishing window re-evaluates its panes once a second, also while unfocused.
- The macOS cross-check used on the desktop (`rustup` toolchain plus `cargo-zigbuild check --target aarch64-apple-darwin --all-targets`) cannot link or run. On the Mac, build natively.
