# Crit development handoff

Use the [README](../README.md) for everyday commands, [Mac setup](mac-setup.md) for login and SSH enrollment, and [Linked environments](linked-instances-handoff.md) for project matching, transfers and recovery. Check `crit --version` and `crit link status` on each machine before troubleshooting. Device labels and connection state belong to the current profile.

## Where things stand

| Area | Current behavior | Implementation |
| --- | --- | --- |
| Distribution | Each push to `main` runs the native Mac and Linux builds. The launcher selects the newest verified local release. A live window retains its own executable and helpers. | [Release workflow](../.github/workflows/mac-install.yml), [self-update](../src/self_update.rs) |
| Agent updates | Launch and reconnect check all five installed agents on the profile’s path. Shells and project selection can open while checks run. Installer notices go to the log shown by `crit artifacts`. | [Checks](../src/updates.rs), [package owners](../src/updates/installer.rs), [policy](../src/updates/policy.rs) |
| Workspace persistence | Crit hosts the workspace in Rex Rune or tmux where it can, and otherwise opens directly. `crit resume` rejoins a hosted workspace or restores saved tabs and supported chats. | [Attachment](../src/attached.rs), [restoration](../src/restore.rs) |
| Project sources | Local, GitHub and GitLab share a per-profile projects folder. Hosted selection finds or clones a checkout. In New tab, a hosted selection starts a fresh session even for an open checkout. | [Picker](../src/app/hosted.rs), [New tab](../src/app/new_tab.rs), [checkout selection](../src/hosting/checkout.rs) |
| Paired devices | The top row opens a live view. F2 lists jobs, filters by device, moves eligible chats and toggles sync for the local project. F10 then m offers a shutdown handoff. | [Offload picker](../src/app/chat_strip/offload.rs), [job handoff](../src/app/offload/handoff.rs) |
| Project sync | F2 then s enables the main Git checkout or a plain folder per profile. Matching copies exchange changes over the paired connection. | [Selections and scheduler](../src/link/auto.rs), [paired integration tests](../tests/link.rs) |

## Pairing and persistence

- A personal desktop, a personal Mac login, a work Mac login and Workbox each have their own identity. Check local labels and grants with `crit link status` and `crit link trust-work`. Work links start with status access. Live terminals and file transfers require direct mutual work grants and the appropriate project classification.
- The [SSH transport](../src/link/transport.rs) checks the destination’s `~/.local/bin/crit`, then `~/.cargo/bin/crit`, then `PATH`. One authenticated route supports transfers in either direction. A Mac that initiates SSH can leave Remote Login off. A configured Workbox SSH listener can start Workbox on demand.
- Crit decides whether to publish status when it starts. Reopen a workspace after initial enrollment. Windows of the same profile share job reports. Only one window owns the saved workspace, which records a stable job ID per pane.
- Closing the window of a hosted workspace keeps its processes alive. The host must stay awake. F10 then y exits the workspace. A later restore starts new processes from saved state. [Session controls](../README.md#open-and-manage-sessions)

## Project transfers

### Background auto-sync

The local selection file is `auto-sync.json` beside the profile’s `settings.json`. Each entry records the path, directory identity, generation and approved peer keys by digest. A replacement folder or pairing needs a new opt-in. The selection never goes into the project. A Git opt-in also registers the main checkout in `link.json`.

The [status protocol](../src/link/protocol.rs) periodically advertises eligible project IDs. Matching opt-ins trigger a separate authenticated connection. The child doing the round shares the project lock with manual transfers. A busy project can retry in a later round.

1. [Git reconciliation](../src/link/auto/commits.rs) compares the branch and origin, verifies ancestry and transfers missing history in a bounded bundle. A normal fast-forward can keep unrelated untracked files. When a peer has committed the exact mirrored edits, Crit can advance the index and branch without rewriting the files.
2. [File scanning](../src/link/auto/files.rs) applies the same path restrictions during discovery, reads and installation. [The exchange](../src/link/auto/round.rs) uses the last common file contents for each pairing and selection. Both sides preserve conflicts. Uncommitted deletions stay local.
3. F2 and `crit link status` read the result. Auto-sync creates no worktrees or provider pushes. See [Auto-sync](linked-instances-handoff.md#auto-sync) for eligibility, limits and recovery.

### One-time sends and chat handoff

- [Checkout transfer](../src/link/sync.rs) creates a temporary commit at `refs/crit/sync/ID` from the current files using a separate Git index. The parent is the checked-out revision. Its message carries the branch name when available. Git serves the snapshot via `upload-pack` and receives it via `fetch` over the connection. The receiver needs a linked checkout. Independent work can land on a new branch in a separate worktree.
- For a transfer toward the device that opens SSH, the sender advertises an offer. The connecting side fetches the snapshot and reports the result. For chat moves, [chat transfer](../src/chat_transfer.rs) packs and installs the agent’s files separately. [Ownership](../src/link/ownership.rs) tracks the job and its acknowledged checkpoint. A live viewer uses a separate terminal stream.
- After a successful send, [provider publishing](../src/hosting/checkout.rs) can push the original committed revision to an eligible tracked branch. The temporary snapshot and chat files stay off the provider. This step runs independently of transfer completion. [Push conditions](linked-instances-handoff.md#when-crit-pushes)

## Verification

Run these checks from the repository root on Linux. The short temporary directory keeps test socket names within platform limits.

```sh
cargo fmt --check
cargo check --locked --all-targets
TMPDIR=/tmp cargo test --locked --tests -- --test-threads=4
CRIT_NO_SELF_UPDATE=1 cargo run --locked -- --help
CRIT_NO_SELF_UPDATE=1 cargo run --locked -- keys
```

For the paired-device path, run `cargo test --locked --bin crit link::auto::` and `TMPDIR=/tmp cargo test --locked --test link --test ssh_setup -- --test-threads=2`. For macOS, follow the [native test matrix](macos-port-handoff.md#build-and-run-verification-on-a-mac). The hosted picker tests use disposable accounts and CLI fixtures. Keep live GitLab verification in the intended work login.

## Remaining work

- Existing OpenCode conversations support live viewing on a trusted link. Moving their saved conversation between devices remains unsupported.
- Live Claude Code and Gemini conversation tracking on macOS remains limited. An unidentified chat cannot be moved. See [Mac platform coverage](macos-port-handoff.md).
- Verify a real GitLab device login, clone and permitted tracked-branch push in a work environment before treating that deployment as tested.

### Proposed usage sampler

This is a design proposal for a future `src/usage.rs`. Current automatic placement uses projected running jobs per available CPU. There is no process sampler in this checkout.

```text
pub struct Usage { pub cpu_milli: u32, pub memory_kib: u64, pub processes: u32 }
pub struct Process { pub name: String, pub cpu_milli: u32, pub memory_kib: u64 }
pub struct Machine { pub cpus: u32, pub cpu_milli: u32, pub memory_total_kib: u64,
                     pub memory_used_kib: u64, pub top: Vec<Process> }
pub struct Sample { pub machine: Machine, pub roots: Vec<(u32, Usage)> }
impl Sampler { pub fn new() -> Self; pub fn sample(&mut self, roots: &[u32]) -> Result<Sample>; }
```

- `cpu_milli` is thousandths of one core. `memory_kib` is resident memory. One `sample` would be one pass over the process table.
- `roots` are the jobs' root processes. A process belongs to its nearest ancestor that is a root. `top` holds at most 5 command names outside every root's tree, summed per name, ordered by CPU then memory. Names only, never arguments.
- On Linux the proposed sampler reads CPU time deltas from `/proc`, machine CPU from `/proc/stat` and memory use as `MemTotal - MemAvailable`.
- On macOS the proposal uses one `ps -A -o pid=,ppid=,pcpu=,rss=,comm=` per sample, total memory from `sysconf`, and the sum of resident sizes as used memory until something better is verified on a Mac. Keep this path compiled and tested on Linux too.
- The proposed scope excludes GPU usage and containers an agent starts through the Docker daemon.
