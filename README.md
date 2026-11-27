# 🐑 cargo-shepherd 

<img width="1536" height="1024" alt="aa6d2fbc-f767-49bd-b4a7-dca177b4b5d1" src="https://github.com/user-attachments/assets/98f04c4c-9ae5-4a6d-8473-d36e4635c645" />
<img width="992" height="590" alt="image" src="https://github.com/user-attachments/assets/9e9a54d9-0130-47dc-a03b-3bd41806d1cb" />




> **A system-wide Cargo build coordinator for Windows 10/11, macOS, and Linux.**  
> Prevents multiple Rust projects open in parallel VSCode windows from fighting each other, maxing out your CPU/RAM, and deadlocking on Cargo's file locks — with a full interactive TUI dashboard and persistent per-project configuration.

---

[![Built with Rust](https://img.shields.io/badge/Built_with-Rust-orange?logo=rust)](https://www.rust-lang.org/)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey)](https://github.com/)
[![Built With Ratatui](https://img.shields.io/badge/Built_With_Ratatui-000?logo=ratatui&logoColor=fff)](https://ratatui.rs/)

---

## The Problem

You open four Rust projects in VSCode. You hit save in one. Everything dies.

```
Blocking waiting for file lock on package cache...
Blocking waiting for file lock on build directory...
[CPU: 100%]   [RAM: 14.2 GB / 16 GB]   [VSCode frozen]
```

This is a **missing infrastructure problem**, not a bug in your code. Cargo has zero cross-project build coordination by design. Every VSCode window spawns its own `rust-analyzer` instance, which fires `cargo check` on every save. With four projects open, four processes fight for the global `.cargo/registry` lock — a deadlock cascade that saturates your system.

**cargo-shepherd is that missing coordination layer.**

---

## How It Works

```
  WITHOUT shepherd                    WITH shepherd
  ──────────────────                  ─────────────────────
  
  [Project A] ──→ cargo check ──┐     [Project A] ──→ shepherd run ──┐
  [Project B] ──→ cargo check ──┼──→  [Project B] ──→ shepherd run ──┼──→ [ DAEMON ]
  [Project C] ──→ cargo check ──┤     [Project C] ──→ shepherd run ──┘        │
  [Project D] ──→ cargo run    ─┘                                     ┌────────▼──────────┐
         │                                                             │  Priority Queue   │
         ▼                                                             │  Slot Semaphore   │
  ┌─────────────────┐                                                  └────────┬──────────┘
  │  .cargo LOCK    │                                                           │
  │  CONFLICT       │                                             Slot 1: [A] cargo check ✓
  │  CPU: 100%      │                                             Slot 2: [B] cargo check ✓
  │  RAM: 💀        │                                             Slot 3: waiting...
  └─────────────────┘                                             [D] cargo run → CRITICAL priority
                                                                  → jumps to front of queue
```

The daemon runs a **true priority scheduler**: five priority levels (Background → Low → Normal → High → Critical), FIFO ordering within the same priority, and live reprioritization of queued jobs — all configurable per-project and persisted to disk.

---

## Features

| Feature | Description |
|---------|-------------|
| **Priority queue** | 5 levels (Background/Low/Normal/High/Critical), FIFO within tier |
| **Live reprioritization** | Change a queued job's priority without cancelling it |
| **TUI dashboard** | Interactive ratatui dashboard — see everything, control everything |
| **Persistent config** | Per-project defaults saved to platform-correct config paths |
| **Project aliases** | Short display names instead of raw paths |
| **Kill/cancel** | Kill a specific job, cancel a queued one, or clear an entire project |
| **Live slot control** | Change concurrent build count without restarting the daemon |
| **Resource gating** | Daemon pauses scheduling if CPU or RAM headroom is low |
| **sccache integration** | Pairs with Mozilla's compiler cache to share artifacts across projects |
| **IPC transport** | Windows named pipes; Unix domain sockets (macOS/Linux less battle-tested) |


<img width="1254" height="334" alt="taskbar_preview" src="https://github.com/user-attachments/assets/34e4ac6d-0812-45e6-9c8d-5b7c5075c91d" />

---

## Quick Start

```bash
# 1. Install
cargo install --path .

# 2. Start the daemon (keep this open)
shepherd daemon --slots 3

# 3. In any project terminal, use shepherd instead of bare cargo
shepherd run -- build
shepherd run -- run --release

# 4. Open the TUI dashboard
shepherd tui

# 5. See all active builds from the CLI
shepherd status

# Or use the Windows helpers (paths are relative to the repo root):
#   build_shepherd.bat  /  build_shepherd.ps1   — build release
#   start_shepherd.bat  /  start_shepherd.ps1   — start daemon + TUI
```

---

## Code quality (Rust ESLint/Prettier stack)

Rust does not use ESLint. Use this instead:

| Goal | Tool |
|------|------|
| Format | `cargo fmt` (config: `rustfmt.toml`) |
| Lint | `cargo clippy --all-targets -- -D warnings` (config: `clippy.toml` + Cargo `[lints]`) |
| Tests | `cargo test` |
| All gates | `make check` |

CI runs the same gates on Ubuntu, Windows, and macOS (`.github/workflows/ci.yml`).

---

## TUI Dashboard

```
shepherd tui
```

Interactive controls allow you to manage the build queue in real-time. Use `Tab` to switch between Running and Queued panels. Use `+`/`-` to change priority of queued jobs.

---

## CLI Reference

### Core Commands

- `shepherd daemon [--slots N]` : Start the coordinator daemon
- `shepherd run [--dir <path>] [--priority <level>] -- <cargo args>` : Queue a command
- `shepherd tui` : Interactive dashboard
- `shepherd status` : Print status table
- `shepherd kill --project <dir>` : Kill all builds for a project
- `shepherd kill --job <id>` : Kill a specific job
- `shepherd stop` : Shut down the daemon

### Config Commands

- `shepherd config show` : Print current config as TOML
- `shepherd config slots <N>` : Set concurrent build slots
- `shepherd config priority [--dir <path>] <level>` : Set default priority
- `shepherd config alias [--dir <path>] <name>` : Set display alias
- `shepherd config child-jobs [--dir <path>] <N>` : Set per-project thread count

### Passthrough: quick tools that skip the daemon

When shepherd is installed as the `cargo` shim, every `cargo` call goes to the daemon and waits at its resource
gates. A quick tool behind a cargo alias (for example `refs = "run -q -p refs --"`, called as `cargo refs show X`)
should not wait behind builds. List such subcommands in the config file (`shepherd config-path`):

```toml
passthrough = ["refs", "code", "l10n"]
```

The shim then starts the real cargo itself for these calls: no queue, no CPU or RAM gate, no `CARGO_BUILD_JOBS`,
and the call does not show up in `shepherd status`. Unlike a managed call it keeps the caller's environment
variables and terminal.

- The name is matched against the subcommand as typed (the first argument that is not `+toolchain`, an option or
  an option's value), exactly. An alias is listed by its alias: `refs` matches `cargo refs …`, not
  `cargo run -p refs`.
- Calls without a subcommand (`cargo --version`, `cargo --list`) always pass through.
- The shim reads the config on every call, so a change needs no daemon restart.
- A listed tool that has to be rebuilt first is compiled outside the daemon's limits. Keep the list to small tools.
- Default: empty, nothing with a subcommand passes through.

### The caller's environment

A managed call is started by the daemon, not by your shell. The shim (and `shepherd run`) therefore sends the
caller's environment variables with the job, and the daemon starts cargo with them instead of its own:
`RUST_LOG=debug cargo test`, `CARGO_TARGET_DIR=… cargo build`, `RUSTUP_TOOLCHAIN`, `PATH` and a project's own
variables arrive as typed. Three variables are shepherd's:

- `CARGO_BUILD_JOBS` is always the daemon's grant (`child_jobs`, or the allotment of the load target); a caller
  cannot lift the thread limit, but a lower value of the caller's is kept. The same holds for the test-thread
  variables and the configured pool variables, see "Thread limits" below.
- `CARGO_TERM_COLOR` is `always` (the output goes through a pipe) unless the caller set `CARGO_TERM_COLOR` or
  `NO_COLOR`.
- `RUSTC_WRAPPER` is `sccache` when `use_sccache` is on, the daemon finds `sccache` on its own `PATH` and the
  caller named no wrapper.

Switch it off with `forward_env = false` in the config file: cargo then runs with the daemon's environment, as
before. A daemon and a shim of different versions work together; a job without an environment (older shim) runs
with the daemon's. Names and values that are not valid Unicode are converted lossily. The whole environment travels
in the job message (some tens of kilobytes per call, same user, local pipe or socket).

### Thread limits

Every managed call is limited in all the ways its tool reads a thread count, so that an option or a variable of
the caller cannot get around the daemon. The daemon decides a grant per call (compile jobs, test threads) and
sets it as follows; a value of the caller's that is lower than the grant is kept, a higher one (also `default`,
`num-cpus` or a negative "CPUs minus N") is replaced by the grant, and a value the tool rejects (`0`, not a
number) is left for the tool to report.

| Call | Compile jobs | Test threads |
|------|--------------|--------------|
| `build`, `check`, `clippy`, `doc`, `rustc`, `rustdoc`, `fix`, `install`, `package`, `publish`, `run` | `CARGO_BUILD_JOBS`; `-j N`, `-jN`, `-j=N`, `--jobs N`, `--jobs=N`; `--config build.jobs=N` | — |
| `test`, `bench` | as above | `RUST_TEST_THREADS`; `--test-threads N` / `--test-threads=N` after the `--` |
| `nextest run` (`r`) | `CARGO_BUILD_JOBS`; `--build-jobs N` | `NEXTEST_TEST_THREADS`; `-j N`, `--jobs N`, `--test-threads N` (and the `=` forms) |
| other `nextest` subcommands | `CARGO_BUILD_JOBS`; `--build-jobs N` | — (they run tests one at a time) |
| an alias or a third-party subcommand | `CARGO_BUILD_JOBS` only, arguments untouched | `RUST_TEST_THREADS` and `NEXTEST_TEST_THREADS` (an alias may hide a test run) |
| `metadata`, `tree`, `fmt`, `clean`, … (do not compile) | `CARGO_BUILD_JOBS` | — |

Arguments after the `--` belong to the program or the test binary and are only touched for `cargo test` /
`cargo bench` (`--test-threads`). Short options grouped into one argument (`-qj8`) are not recognised.

Test threads are limited only when the config asks for it: `test_threads = N` sets a fixed limit; with a load
target (below) the call's allotment is the limit, capped by `test_threads` if set. Without either, test
parallelism is left as the caller set it.

Thread pools of the programs and tests themselves are set only when listed, never by default:

```toml
[pool_threads]
RAYON_NUM_THREADS = 2      # rayon: 0 or invalid = all CPUs, so those are replaced too
TOKIO_WORKER_THREADS = 2   # tokio's multi-thread runtime (a program's own builder setting beats it)
```

Each listed variable gets at most the given number on every managed call (a lower positive value of the
caller's is kept). Bevy's task pools have no such variable.

### Load target

Without the keys below the daemon starts a call whenever a slot is free and CPU and RAM are below `max_cpu_pct` /
`max_ram_pct`, and gives it `child_jobs` compile jobs, as before. With `target_cpu_pct` set it steers the machine
towards that load instead:

- **Budget.** `target_cpu_pct` of the logical CPUs, in threads (80 % of 32 = 25.6). Each running managed call is
  *charged* its grant: the larger of its compile jobs and its test threads, since the compile phase and the test
  phase of a `cargo test` / `cargo nextest run` do not overlap.
- **Measured load.** The machine's CPU load (smoothed over a few seconds, in threads), plus, for each call started
  less than `settle_ms` ago, the part of its grant its process tree does not show yet. This view sees other
  programs and calls that use more than they were charged; the bookings react at once to a start. The free
  threads are the smaller room of the two views: budget minus bookings, and budget minus measured load.
- **Allotment.** The head of the queue starts when at least `min_threads` are free, with as many as are free up to
  `max_threads` (a project's `child_jobs` is that project's maximum), and never more than it asks for itself
  (`-j 2` gets 2). Its compile jobs and test threads are set from that number (test threads capped by
  `test_threads`). A running call keeps its grant: a running cargo cannot be resized.
- **Order.** Only the head of the queue is considered, in order of priority and arrival, so small calls cannot
  starve a large one. Calls that do not compile (`cargo metadata`) need one thread and skip the settling pause.
- **Settling.** After a start the next call waits `settle_ms`, so several calls are not started on one reading
  that does not show the previous start yet.
- **Bounded wait.** When the head has waited `idle_start_secs` (since it was queued or the last start) and the
  load is still above the target, it starts with `min_threads` anyway, provided nothing managed runs or the
  bookings alone leave room for it: other programs cannot hold the queue forever, and our own calls are never
  overbooked.
- **Idle calls.** Subcommands in `measured_charge` (default `run`, `r`) are charged their measured use once
  settled: a peak that decays over about 30 s, at least one thread and at most the grant. A `cargo run` of a
  server that waits for requests for hours then holds about one thread, not its compile grant. Work a call hands to
  a process outside its tree (the `sccache` server compiling for it) is not in its measured use, but it is in the
  machine load.
- `max_cpu_pct` is not used with a load target; `max_ram_pct`, `slots` and the Background rule still apply.

`shepherd status` (and the TUI's running panel) shows the budget (target, booked, load, free), per running call
its kind, compile jobs, test threads, charge and measured use, and for each queued call why it waits.

Recommended block for a 32-thread machine shared by four agents:

```toml
slots = 0                 # no fixed number of calls; the budget decides
max_ram_pct = 85.0
target_cpu_pct = 80.0     # budget 25.6 threads
min_threads = 2           # a call starts with at least 2
max_threads = 12          # one call takes at most about half the budget
test_threads = 8          # test processes / libtest threads per call
settle_ms = 3000
idle_start_secs = 20
measured_charge = ["run", "r"]
```

### What the daemon does when idle, and what it scans when

- **Idle** (nothing queued, nothing running, `herd_unmanaged = false`): the scheduler sleeps until a call arrives,
  waking only every 5 s to sample the machine's CPU use and RAM. That sample does not look at any process, so the
  reading a new call's admission needs is never older than 5 s and always spans two samples (a CPU reading needs
  two samples at least 200 ms apart; wakes closer together reuse the last reading).
- **A call queued, none running:** the scheduler wakes every `herd_scan_ms` (at least 100 ms) for the settling
  pause and the bounded wait, and samples CPU and RAM; it does not read the process table.
- **Calls running:** in addition, it reads the process table once per wake (names and parents only), finds the
  processes of each running call's tree in one pass, and asks only those for their CPU time.
- **Herd mode** (`herd_unmanaged = true`): awake at `herd_scan_ms` always; the process table once per wake, with
  command line, path and working directory read once per Rust process (not for every process on the machine).
- **`shepherd status` and the TUI:** each status request reads the process table once, for the list of outside
  cargo processes; the TUI asks every `ui_refresh_ms`.

To try a build beside the installed daemon, give the test daemon, the shim and the CLI the same `SHEPHERD_PIPE`
(Windows; a pipe name or a full `\\.\pipe\…` path) or `SHEPHERD_SOCKET` (Unix), a config of their own with
`SHEPHERD_CONFIG=<path>`, `SHEPHERD_REAL_CARGO=<path to the real cargo>`, `herd_unmanaged = false` in that config
and `SHEPHERD_TAKEOVER_EXISTING_CARGO=0` (otherwise the test daemon ends the Rust builds already running).

---

## Branding Assets

High-fidelity branding assets are located in the `assets/` directory:
- `assets/app_icon.png` : High-resolution rounded square logo.
- `assets/taskbar_icon.png` : Small-footprint taskbar/dock icon.

---

## Architecture

The project is structured for modularity and cross-platform compatibility:

- `src/main.rs` : CLI entry and subcommand handling.
- `src/daemon.rs` : The core scheduler and IPC server.
- `src/client.rs` : Shared IPC client for CLI and TUI.
- `src/ipc.rs` : Communication protocol and platform-specific transport (Named Pipes/Unix Sockets).
- `src/queue.rs` : Priority queue implementation with FIFO tie-breaking.
- `src/limits.rs` : Kinds of cargo calls, what each asks for, and how its thread options are limited.
- `src/budget.rs` : The load target: budget, charges, and whether the head of the queue starts.
- `src/config.rs` : Persistent configuration management.
- `src/monitor.rs` : System resource monitoring for schedule gating.
- `src/runner.rs` : Cargo process management and output streaming.
- `src/tui.rs` : Ratatui-based dashboard.

---
## License

MIT - see [LICENSE](LICENSE)
