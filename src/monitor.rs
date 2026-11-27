//! CPU/RAM gating and passive herding of unmanaged Rust build trees.
//!
//! The scheduler asks this module whether it is safe to start another job.
//! When herding is enabled we also adopt external cargo/rustc process
//! trees, suspend them under memory pressure, and surface them in status.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use sysinfo::{
    CpuRefreshKind, MemoryRefreshKind, Pid, ProcessRefreshKind, RefreshKind, System, UpdateKind,
};

use crate::config::{GlobalConfig, Priority};
use crate::ipc::{QueuedJobSnapshot, QueuedJobSource, RunningJob, RunningJobSource};

/// The shortest time between two CPU samples that gives a usable reading: the machine's
/// CPU use is the idle time between two samples, so two samples closer together than
/// this say little (sysinfo's `MINIMUM_CPU_UPDATE_INTERVAL` is 200 ms on Windows).
pub const MIN_CPU_SAMPLE_INTERVAL: Duration = Duration::from_millis(200);

/// Whether a new CPU/RAM sample should be taken, given the age of the last one: only
/// when it is at least [`MIN_CPU_SAMPLE_INTERVAL`] old, so a reading always spans a
/// usable interval (wakes in quick succession reuse the last reading).
pub fn load_sample_due(last_sample_age: Option<Duration>) -> bool {
    last_sample_age.map_or(true, |age| age >= MIN_CPU_SAMPLE_INTERVAL)
}

/// The wait before the first valid CPU reading: none once there is a reading, else the
/// rest of [`MIN_CPU_SAMPLE_INTERVAL`] since the first sample.
pub fn first_reading_wait(
    has_reading: bool,
    first_sample_age: Option<Duration>,
) -> Option<Duration> {
    if has_reading {
        return None;
    }
    let age = first_sample_age.unwrap_or_default();
    Some(MIN_CPU_SAMPLE_INTERVAL.saturating_sub(age))
}

pub struct ResourceMonitor {
    sys: System,
    last_cpu: f32,
    last_ram_pct: f64,
    /// When CPU and RAM were last sampled.
    last_load_sample: Option<Instant>,
    /// A CPU reading over two samples exists.
    has_reading: bool,
    herded: HashMap<u32, HerdedExternalJob>,
}

impl ResourceMonitor {
    pub fn new() -> Self {
        // takes the first CPU sample; the first `refresh_load` after
        // `MIN_CPU_SAMPLE_INTERVAL` gives a valid reading
        let sys = System::new_with_specifics(
            RefreshKind::new()
                .with_cpu(CpuRefreshKind::new().with_cpu_usage())
                .with_memory(MemoryRefreshKind::new().with_ram()),
        );
        Self {
            sys,
            last_cpu: 0.0,
            last_ram_pct: 0.0,
            last_load_sample: Some(Instant::now()),
            has_reading: false,
            herded: HashMap::new(),
        }
    }

    /// Age of the last CPU/RAM sample.
    pub fn load_sample_age(&self) -> Option<Duration> {
        self.last_load_sample.map(|at| at.elapsed())
    }

    /// How long to wait before a valid CPU reading can be taken, while there is none yet
    /// (right after the start); `None` once there is one.
    pub fn first_reading_wait(&self) -> Option<Duration> {
        first_reading_wait(self.has_reading, self.load_sample_age())
    }

    /// Sample the machine's CPU use and RAM, if the last sample is old enough to give a
    /// valid reading ([`load_sample_due`]); returns whether it sampled. Cheap: no
    /// process is looked at.
    pub fn refresh_load(&mut self) -> bool {
        if !load_sample_due(self.load_sample_age()) {
            return false;
        }
        self.sys
            .refresh_cpu_specifics(CpuRefreshKind::new().with_cpu_usage());
        self.sys
            .refresh_memory_specifics(MemoryRefreshKind::new().with_ram());
        self.last_load_sample = Some(Instant::now());
        self.has_reading = true;

        let cpus = self.sys.cpus();
        self.last_cpu = if cpus.is_empty() {
            0.0
        } else {
            cpus.iter().map(|c| c.cpu_usage()).sum::<f32>() / cpus.len() as f32
        };

        let total = self.sys.total_memory();
        self.last_ram_pct = if total == 0 {
            0.0
        } else {
            (self.sys.used_memory() as f64 / total as f64) * 100.0
        };
        true
    }

    /// Read the process table: every process with its name, parent and start time, and
    /// nothing else (no command line, path, environment, CPU or memory). One
    /// system call for the table plus a cheap check per known process; a process seen
    /// for the first time is opened once. The details a consumer needs are filled
    /// afterwards for the few processes it looks at (`tree_cpu_threads`,
    /// `fill_details`).
    pub fn scan_processes(&mut self) {
        self.sys
            .refresh_processes_specifics(ProcessRefreshKind::new());
    }

    /// Fill command line, executable path and working directory of the processes whose
    /// name `wanted` accepts, once per process (`UpdateKind::OnlyIfNotSet`). Call after
    /// `scan_processes`.
    fn fill_details(&mut self, wanted: impl Fn(&str) -> bool) {
        let pids: Vec<Pid> = self
            .sys
            .processes()
            .iter()
            .filter(|(_, process)| wanted(process.name()))
            .map(|(pid, _)| *pid)
            .collect();
        let details = ProcessRefreshKind::new()
            .with_cmd(UpdateKind::OnlyIfNotSet)
            .with_exe(UpdateKind::OnlyIfNotSet)
            .with_cwd(UpdateKind::OnlyIfNotSet);
        for pid in pids {
            self.sys.refresh_process_specifics(pid, details);
        }
    }

    pub fn cpu_usage(&self) -> f32 {
        self.last_cpu
    }
    pub fn ram_usage_pct(&self) -> f64 {
        self.last_ram_pct
    }

    /// Returns true when it's safe to start another build.
    /// Thresholds are supplied by the caller (from config) so they can be
    /// changed live without restarting the daemon.
    pub fn can_start_build(&self, max_cpu: f32, max_ram: f64) -> bool {
        self.last_cpu < max_cpu && self.last_ram_pct < max_ram
    }

    /// CPU use, in threads (one fully busy logical CPU = 1.0), of the process trees
    /// rooted at `roots`, measured since the previous call. Call after
    /// `scan_processes`: one pass over the table finds the members of the trees, and
    /// only those are asked for their CPU time. Work a tree hands to a process outside
    /// it (the `sccache` server compiling for a cargo) is not counted.
    pub fn tree_cpu_threads(&mut self, roots: &[u32]) -> HashMap<u32, f32> {
        if roots.is_empty() {
            return HashMap::new();
        }
        let table: Vec<(u32, Option<u32>)> = self
            .sys
            .processes()
            .iter()
            .filter_map(|(pid, process)| {
                Some((pid_to_u32(pid)?, process.parent().and_then(pid_to_u32)))
            })
            .collect();
        let cpu = ProcessRefreshKind::new().with_cpu();
        let mut sums: HashMap<u32, f32> = roots.iter().map(|root| (*root, 0.0)).collect();
        for (pid, root) in tree_members(&table, roots) {
            let sys_pid = Pid::from_u32(pid);
            // false: the process has ended since the scan
            if !self.sys.refresh_process_specifics(sys_pid, cpu) {
                continue;
            }
            if let Some(process) = self.sys.process(sys_pid) {
                *sums.entry(root).or_insert(0.0) += process.cpu_usage() / 100.0;
            }
        }
        sums
    }

    pub fn active_external_count(&self) -> usize {
        self.herded
            .values()
            .filter(|job| job.state == HerdState::Active)
            .count()
    }

    /// Herd mode: adopt, suspend and resume outside Rust builds; without it, only list
    /// the outside cargo processes. Call after `scan_processes`.
    pub fn reconcile_external_herd(
        &mut self,
        managed_pids: &[u32],
        config: &GlobalConfig,
        managed_active: usize,
    ) -> ExternalHerdSnapshot {
        if !config.herd_unmanaged {
            return ExternalHerdSnapshot {
                running: self.external_cargo_jobs(managed_pids, config),
                queued: Vec::new(),
            };
        }

        self.fill_details(is_rust_activity_process);
        let now = Utc::now();
        let detected = self.detect_external_rust_roots(managed_pids, config);
        let seen: HashSet<u32> = detected.keys().copied().collect();

        self.herded.retain(|pid, job| {
            if seen.contains(pid) {
                true
            } else {
                if job.state == HerdState::Suspended {
                    resume_process_tree(&job.process_pids());
                }
                false
            }
        });

        for detected_job in detected.into_values() {
            match self.herded.get_mut(&detected_job.root_pid) {
                Some(job) => {
                    job.project_dir = detected_job.project_dir;
                    job.alias = detected_job.alias;
                    job.args = detected_job.args;
                    job.child_pids = detected_job.child_pids;
                    job.last_seen = now;
                }
                None => {
                    self.herded.insert(
                        detected_job.root_pid,
                        HerdedExternalJob {
                            root_pid: detected_job.root_pid,
                            project_dir: detected_job.project_dir,
                            alias: detected_job.alias,
                            args: detected_job.args,
                            child_pids: detected_job.child_pids,
                            started_at: detected_job.started_at,
                            last_seen: now,
                            queued_at: now,
                            state: HerdState::Active,
                            reason: None,
                        },
                    );
                }
            }
        }

        self.enforce_external_herd_policy(config, managed_active);
        self.external_herd_snapshot()
    }

    fn detect_external_rust_roots(
        &self,
        managed_pids: &[u32],
        config: &GlobalConfig,
    ) -> HashMap<u32, DetectedRustRoot> {
        let shepherd_shims = known_shepherd_shim_paths();
        let managed: HashSet<u32> = managed_pids.iter().copied().collect();
        let current_pid = std::process::id();

        let process_map: HashMap<u32, ProcessInfo> = self
            .sys
            .processes()
            .iter()
            .filter_map(|(pid, process)| {
                let pid_u32 = pid_to_u32(pid)?;
                let exe = process.exe().and_then(normalize_path);
                let cwd = process
                    .cwd()
                    .map(|path| path.to_string_lossy().to_string())
                    .unwrap_or_else(|| "<unknown project>".to_string());
                Some((
                    pid_u32,
                    ProcessInfo {
                        pid: pid_u32,
                        parent: process.parent().and_then(pid_to_u32),
                        name: process.name().to_string(),
                        exe,
                        cwd,
                        cmd: process.cmd().to_vec(),
                        started_at: timestamp_to_utc(process.start_time()),
                    },
                ))
            })
            .collect();

        let mut root_pids = HashSet::new();
        for process in process_map.values() {
            if process.pid == current_pid
                || managed.contains(&process.pid)
                || has_ancestor(process.pid, &managed, &process_map)
                || !is_rust_activity_process(&process.name)
                || is_known_shepherd_shim_path(process.exe.as_ref(), &shepherd_shims)
            {
                continue;
            }

            let root_pid = rust_activity_root(process.pid, &process_map);
            let Some(root) = process_map.get(&root_pid) else {
                continue;
            };
            if root.pid == current_pid
                || managed.contains(&root.pid)
                || has_ancestor(root.pid, &managed, &process_map)
                || is_known_shepherd_shim_path(root.exe.as_ref(), &shepherd_shims)
            {
                continue;
            }

            root_pids.insert(root_pid);
        }

        let mut roots = HashMap::new();
        for root_pid in root_pids {
            let Some(root) = process_map.get(&root_pid) else {
                continue;
            };
            let mut child_pids: Vec<u32> = process_map
                .keys()
                .copied()
                .filter(|pid| *pid != root_pid && is_descendant_of(*pid, root_pid, &process_map))
                .collect();
            child_pids.sort_unstable();

            let alias = if root.cwd == "<unknown project>" {
                "external rust".to_string()
            } else {
                config.alias_for(&root.cwd)
            };
            roots.insert(
                root_pid,
                DetectedRustRoot {
                    root_pid,
                    project_dir: root.cwd.clone(),
                    alias,
                    args: cargo_args(&root.cmd),
                    child_pids,
                    started_at: root.started_at,
                },
            );
        }

        roots
    }

    fn enforce_external_herd_policy(&mut self, config: &GlobalConfig, managed_active: usize) {
        let mut ids: Vec<u32> = self.herded.keys().copied().collect();
        ids.sort_by_key(|pid| self.herded.get(pid).map(|job| job.started_at));

        let has_waiting = self
            .herded
            .values()
            .any(|job| job.state == HerdState::Suspended);
        let ram_gate_closed = if has_waiting {
            self.last_ram_pct >= config.herd_ram_resume_pct
        } else {
            self.last_ram_pct >= config.herd_ram_pause_pct
        };
        let gate_closed = ram_gate_closed || self.last_cpu >= config.max_cpu_pct;
        let configured_limit = config.herd_max_active.max(1);
        let slot_room = if config.slots == 0 {
            configured_limit
        } else {
            config
                .slots
                .saturating_sub(managed_active)
                .min(configured_limit)
        };

        let allowed: HashSet<u32> = if gate_closed {
            ids.iter()
                .copied()
                .filter(|pid| {
                    self.herded
                        .get(pid)
                        .map(|job| job.state == HerdState::Active)
                        .unwrap_or(false)
                })
                .take(slot_room.min(1))
                .collect()
        } else {
            ids.iter().copied().take(slot_room).collect()
        };

        let reason = self.herd_pause_reason(config, gate_closed, slot_room);
        for pid in ids {
            let should_run = allowed.contains(&pid);
            let Some(job) = self.herded.get_mut(&pid) else {
                continue;
            };

            match (should_run, job.state) {
                (true, HerdState::Suspended) if !gate_closed => {
                    if resume_process_tree(&job.process_pids()) {
                        job.state = HerdState::Active;
                        job.reason = None;
                    }
                }
                (false, HerdState::Active) => {
                    if suspend_process_tree(&job.process_pids()) {
                        job.state = HerdState::Suspended;
                        job.queued_at = Utc::now();
                        job.reason = Some(reason.clone());
                    }
                }
                (false, HerdState::Suspended) => {
                    job.reason = Some(reason.clone());
                }
                _ => {}
            }
        }
    }

    fn herd_pause_reason(
        &self,
        config: &GlobalConfig,
        gate_closed: bool,
        slot_room: usize,
    ) -> String {
        if self.last_ram_pct >= config.herd_ram_pause_pct {
            format!(
                "RAM {:.1}% >= {:.1}%",
                self.last_ram_pct, config.herd_ram_pause_pct
            )
        } else if self.last_cpu >= config.max_cpu_pct {
            format!("CPU {:.1}% >= {:.1}%", self.last_cpu, config.max_cpu_pct)
        } else if gate_closed {
            "resource gate closed".to_string()
        } else if slot_room == 0 {
            "slot limit reached".to_string()
        } else {
            "waiting for older Rust build".to_string()
        }
    }

    fn external_herd_snapshot(&self) -> ExternalHerdSnapshot {
        let now = Utc::now();
        let mut running = Vec::new();
        let mut queued = Vec::new();

        let mut jobs: Vec<&HerdedExternalJob> = self.herded.values().collect();
        jobs.sort_by_key(|job| job.started_at);

        for job in jobs {
            let elapsed_ms = now
                .signed_duration_since(job.started_at)
                .num_milliseconds()
                .max(0) as u64;

            match job.state {
                HerdState::Active => running.push(RunningJob {
                    job_id: job.job_id(),
                    project_dir: job.project_dir.clone(),
                    alias: job.alias.clone(),
                    args: job.args.clone(),
                    pid: job.root_pid,
                    source: RunningJobSource::ExternalRust,
                    started_at: job.started_at,
                    elapsed_ms,
                    grant: None,
                }),
                HerdState::Suspended => queued.push(QueuedJobSnapshot {
                    job_id: job.job_id(),
                    project_dir: job.project_dir.clone(),
                    alias: job.alias.clone(),
                    args: job.args.clone(),
                    priority: Priority::Normal,
                    queued_at: job.queued_at,
                    source: QueuedJobSource::SuspendedExternalRust,
                    pid: Some(job.root_pid),
                    child_count: job.child_pids.len(),
                    reason: job.reason.clone(),
                    position: 0,
                }),
            }
        }

        ExternalHerdSnapshot { running, queued }
    }

    /// The cargo processes the daemon did not start. Call after `scan_processes`.
    pub fn external_cargo_jobs(
        &mut self,
        managed_pids: &[u32],
        config: &GlobalConfig,
    ) -> Vec<RunningJob> {
        self.fill_details(is_cargo_process);
        let now = chrono::Utc::now();
        let shepherd_shims = known_shepherd_shim_paths();

        let mut jobs: Vec<RunningJob> = self
            .sys
            .processes()
            .iter()
            .filter_map(|(pid, process)| {
                let pid_u32 = pid.to_string().parse::<u32>().ok()?;
                if managed_pids.contains(&pid_u32) || pid_u32 == std::process::id() {
                    return None;
                }

                if !is_cargo_process(process.name()) {
                    return None;
                }
                if is_known_shepherd_shim(process.exe(), &shepherd_shims) {
                    return None;
                }

                let project_dir = process
                    .cwd()
                    .map(|path| path.to_string_lossy().to_string())
                    .unwrap_or_else(|| "<unknown project>".to_string());
                let alias = if project_dir == "<unknown project>" {
                    "external cargo".to_string()
                } else {
                    config.alias_for(&project_dir)
                };
                let args = cargo_args(process.cmd());
                let started_at = timestamp_to_utc(process.start_time());
                let elapsed_ms = now
                    .signed_duration_since(started_at)
                    .num_milliseconds()
                    .max(0) as u64;

                Some(RunningJob {
                    job_id: format!("external-{}", pid_u32),
                    project_dir,
                    alias,
                    args,
                    pid: pid_u32,
                    source: RunningJobSource::ExternalCargo,
                    started_at,
                    elapsed_ms,
                    grant: None,
                })
            })
            .collect();

        jobs.sort_by_key(|job| job.started_at);
        jobs
    }

    pub fn kill_external_cargo_pid(&mut self, target_pid: u32) -> bool {
        self.kill_external_rust_pid(target_pid)
    }

    pub fn kill_external_rust_pid(&mut self, target_pid: u32) -> bool {
        self.scan_processes();
        let mut pids = if let Some(job) = self.herded.remove(&target_pid) {
            job.process_pids()
        } else {
            vec![target_pid]
        };
        pids.reverse();

        let mut killed_any = false;
        for target in pids {
            killed_any |= self.sys.processes().iter().any(|(pid, process)| {
                pid_to_u32(pid)
                    .map(|pid_u32| pid_u32 == target && process.kill())
                    .unwrap_or(false)
            });
        }
        killed_any
    }

    pub fn kill_existing_rust_build_processes() -> Vec<KilledBuildProcess> {
        let mut sys = System::new_all();
        sys.refresh_processes();
        let current_pid = std::process::id();
        let shepherd_shims = known_shepherd_shim_paths();

        let mut killed = Vec::new();
        let mut killed_pids = Vec::new();
        for (pid, process) in sys.processes() {
            let Ok(pid_u32) = pid.to_string().parse::<u32>() else {
                continue;
            };
            if pid_u32 == current_pid
                || !is_rust_activity_process(process.name())
                || is_known_shepherd_shim(process.exe(), &shepherd_shims)
            {
                continue;
            }

            if process.kill() {
                killed_pids.push(pid_u32);
                killed.push(KilledBuildProcess {
                    pid: pid_u32,
                    name: process.name().to_string(),
                });
            }
        }

        for _ in 0..30 {
            if killed_pids.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            sys.refresh_processes();
            killed_pids.retain(|pid| {
                sys.processes().keys().any(|candidate| {
                    candidate
                        .to_string()
                        .parse::<u32>()
                        .map(|candidate_pid| candidate_pid == *pid)
                        .unwrap_or(false)
                })
            });
        }

        killed.sort_by_key(|process| process.pid);
        killed
    }
}

pub struct KilledBuildProcess {
    pub pid: u32,
    pub name: String,
}

pub struct ExternalHerdSnapshot {
    pub running: Vec<RunningJob>,
    pub queued: Vec<QueuedJobSnapshot>,
}

#[derive(Clone)]
struct DetectedRustRoot {
    root_pid: u32,
    project_dir: String,
    alias: String,
    args: Vec<String>,
    child_pids: Vec<u32>,
    started_at: DateTime<Utc>,
}

struct ProcessInfo {
    pid: u32,
    parent: Option<u32>,
    name: String,
    exe: Option<PathBuf>,
    cwd: String,
    cmd: Vec<String>,
    started_at: DateTime<Utc>,
}

struct HerdedExternalJob {
    root_pid: u32,
    project_dir: String,
    alias: String,
    args: Vec<String>,
    child_pids: Vec<u32>,
    started_at: DateTime<Utc>,
    last_seen: DateTime<Utc>,
    queued_at: DateTime<Utc>,
    state: HerdState,
    reason: Option<String>,
}

impl HerdedExternalJob {
    fn job_id(&self) -> String {
        format!("external-{}", self.root_pid)
    }

    fn process_pids(&self) -> Vec<u32> {
        let mut pids = Vec::with_capacity(self.child_pids.len() + 1);
        pids.push(self.root_pid);
        pids.extend(self.child_pids.iter().copied());
        pids.sort_unstable();
        pids.dedup();
        pids
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HerdState {
    Active,
    Suspended,
}

/// The members of the trees rooted at `roots`, each with its tree's root: every process
/// belongs to the nearest of its ancestors (itself included) that is in `roots`.
/// `processes` are (pid, parent); one parent map, one bounded walk per process.
fn tree_members(processes: &[(u32, Option<u32>)], roots: &[u32]) -> HashMap<u32, u32> {
    let parents: HashMap<u32, Option<u32>> = processes.iter().copied().collect();
    let roots: HashSet<u32> = roots.iter().copied().collect();
    let mut members = HashMap::new();
    for (pid, _) in processes {
        let mut current = Some(*pid);
        // bounded walk: a pid reused by an unrelated process could close a cycle
        for _ in 0..64 {
            let Some(id) = current else { break };
            if roots.contains(&id) {
                members.insert(*pid, id);
                break;
            }
            current = parents.get(&id).copied().flatten();
        }
    }
    members
}

/// Sum of `usage` per tree: every process counts towards the nearest of its ancestors
/// (itself included) that is in `roots`. `processes` are (pid, parent, usage).
#[cfg(test)]
fn sum_tree_usage(processes: &[(u32, Option<u32>, f32)], roots: &[u32]) -> HashMap<u32, f32> {
    let table: Vec<(u32, Option<u32>)> = processes
        .iter()
        .map(|(pid, parent, _)| (*pid, *parent))
        .collect();
    let members = tree_members(&table, roots);
    let mut sums: HashMap<u32, f32> = roots.iter().map(|root| (*root, 0.0)).collect();
    for (pid, _, usage) in processes {
        if let Some(root) = members.get(pid) {
            *sums.entry(*root).or_insert(0.0) += usage;
        }
    }
    sums
}

fn is_cargo_process(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "cargo" || lower == "cargo.exe"
}

fn is_rust_activity_process(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    matches!(
        stem,
        "cargo" | "rustc" | "rust-lld" | "rustdoc" | "clippy-driver" | "rustfmt"
    ) || stem.starts_with("cargo-")
}

fn rust_activity_root(pid: u32, processes: &HashMap<u32, ProcessInfo>) -> u32 {
    let mut root = pid;
    let mut seen = HashSet::new();

    while seen.insert(root) {
        let Some(process) = processes.get(&root) else {
            break;
        };
        let Some(parent_pid) = process.parent else {
            break;
        };
        let Some(parent) = processes.get(&parent_pid) else {
            break;
        };
        if !is_rust_activity_process(&parent.name) {
            break;
        }
        root = parent_pid;
    }

    root
}

fn has_ancestor(pid: u32, ancestors: &HashSet<u32>, processes: &HashMap<u32, ProcessInfo>) -> bool {
    let mut current = pid;
    let mut seen = HashSet::new();

    while seen.insert(current) {
        let Some(process) = processes.get(&current) else {
            return false;
        };
        let Some(parent_pid) = process.parent else {
            return false;
        };
        if ancestors.contains(&parent_pid) {
            return true;
        }
        current = parent_pid;
    }

    false
}

fn is_descendant_of(pid: u32, root_pid: u32, processes: &HashMap<u32, ProcessInfo>) -> bool {
    let mut current = pid;
    let mut seen = HashSet::new();

    while seen.insert(current) {
        let Some(process) = processes.get(&current) else {
            return false;
        };
        let Some(parent_pid) = process.parent else {
            return false;
        };
        if parent_pid == root_pid {
            return true;
        }
        current = parent_pid;
    }

    false
}

fn pid_to_u32<T: std::fmt::Display>(pid: T) -> Option<u32> {
    pid.to_string().parse::<u32>().ok()
}

fn known_shepherd_shim_paths() -> Vec<PathBuf> {
    let Ok(current_exe) = std::env::current_exe() else {
        return Vec::new();
    };
    let Some(exe_dir) = current_exe.parent() else {
        return Vec::new();
    };

    let mut candidates = vec![
        exe_dir.join("cargo.exe"),
        exe_dir.join("shim").join("cargo.exe"),
        exe_dir.join("bin").join("shim").join("cargo.exe"),
    ];

    if let Some(parent) = exe_dir.parent() {
        candidates.push(parent.join("bin").join("shim").join("cargo.exe"));
    }

    candidates
        .into_iter()
        .filter_map(|path| normalize_path(&path))
        .collect()
}

fn is_known_shepherd_shim(process_exe: Option<&Path>, known_shims: &[PathBuf]) -> bool {
    let Some(process_exe) = process_exe.and_then(normalize_path) else {
        return false;
    };

    known_shims.iter().any(|shim| *shim == process_exe)
}

fn is_known_shepherd_shim_path(process_exe: Option<&PathBuf>, known_shims: &[PathBuf]) -> bool {
    process_exe
        .map(|exe| known_shims.iter().any(|shim| shim == exe))
        .unwrap_or(false)
}

fn normalize_path(path: &Path) -> Option<PathBuf> {
    path.canonicalize()
        .ok()
        .or_else(|| Some(PathBuf::from(path.to_string_lossy().to_ascii_lowercase())))
}

fn cargo_args(cmd: &[String]) -> Vec<String> {
    if cmd.len() > 1 {
        cmd.iter().skip(1).cloned().collect()
    } else {
        vec!["<external cargo>".to_string()]
    }
}

fn timestamp_to_utc(timestamp: u64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::<chrono::Utc>::from_timestamp(timestamp as i64, 0)
        .unwrap_or_else(chrono::Utc::now)
}

fn suspend_process_tree(pids: &[u32]) -> bool {
    let mut changed = false;
    for pid in pids.iter().rev() {
        changed |= suspend_process(*pid);
    }
    changed
}

fn resume_process_tree(pids: &[u32]) -> bool {
    let mut changed = false;
    for pid in pids {
        changed |= resume_process(*pid);
    }
    changed
}

#[cfg(windows)]
fn suspend_process(pid: u32) -> bool {
    use std::mem;
    use winapi::um::handleapi::{CloseHandle, INVALID_HANDLE_VALUE};
    use winapi::um::processthreadsapi::{OpenThread, SuspendThread};
    use winapi::um::tlhelp32::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use winapi::um::winnt::THREAD_SUSPEND_RESUME;

    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return false;
        }

        let mut entry: THREADENTRY32 = mem::zeroed();
        entry.dwSize = mem::size_of::<THREADENTRY32>() as u32;
        let mut changed = false;

        if Thread32First(snapshot, &mut entry) != 0 {
            loop {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        changed |= SuspendThread(thread) != u32::MAX;
                        CloseHandle(thread);
                    }
                }

                if Thread32Next(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }

        CloseHandle(snapshot);
        changed
    }
}

#[cfg(windows)]
fn resume_process(pid: u32) -> bool {
    use std::mem;
    use winapi::um::handleapi::{CloseHandle, INVALID_HANDLE_VALUE};
    use winapi::um::processthreadsapi::{OpenThread, ResumeThread};
    use winapi::um::tlhelp32::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use winapi::um::winnt::THREAD_SUSPEND_RESUME;

    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return false;
        }

        let mut entry: THREADENTRY32 = mem::zeroed();
        entry.dwSize = mem::size_of::<THREADENTRY32>() as u32;
        let mut changed = false;

        if Thread32First(snapshot, &mut entry) != 0 {
            loop {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        for _ in 0..64 {
                            let previous = ResumeThread(thread);
                            if previous == u32::MAX {
                                break;
                            }
                            changed = true;
                            if previous <= 1 {
                                break;
                            }
                        }
                        CloseHandle(thread);
                    }
                }

                if Thread32Next(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }

        CloseHandle(snapshot);
        changed
    }
}

#[cfg(not(windows))]
fn suspend_process(_pid: u32) -> bool {
    false
}

#[cfg(not(windows))]
fn resume_process(_pid: u32) -> bool {
    false
}

impl Default for ResourceMonitor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        first_reading_wait, is_rust_activity_process, load_sample_due, sum_tree_usage,
        tree_members, MIN_CPU_SAMPLE_INTERVAL,
    };

    #[test]
    fn tree_members_belong_to_their_nearest_root() {
        let processes = [
            (10, Some(1)),
            (11, Some(10)),
            (12, Some(11)),
            (13, Some(12)), // a nested managed call
            (14, Some(13)),
            (30, Some(1)),
            (40, Some(41)), // a cycle through a reused pid
            (41, Some(40)),
        ];
        let members = tree_members(&processes, &[10, 13]);
        assert_eq!(members[&10], 10);
        assert_eq!(members[&12], 10);
        assert_eq!(members[&13], 13);
        assert_eq!(members[&14], 13);
        assert!(!members.contains_key(&30));
        assert!(!members.contains_key(&40));
        assert!(tree_members(&processes, &[]).is_empty());
    }

    #[test]
    fn a_cpu_sample_is_taken_only_when_the_last_is_old_enough() {
        assert!(load_sample_due(None));
        assert!(!load_sample_due(Some(Duration::from_millis(50))));
        assert!(load_sample_due(Some(MIN_CPU_SAMPLE_INTERVAL)));
        assert!(load_sample_due(Some(Duration::from_secs(5))));
    }

    #[test]
    fn the_first_reading_waits_for_the_rest_of_the_minimum_interval() {
        assert_eq!(
            first_reading_wait(false, Some(Duration::from_millis(50))),
            Some(MIN_CPU_SAMPLE_INTERVAL - Duration::from_millis(50))
        );
        assert_eq!(
            first_reading_wait(false, Some(Duration::from_secs(3))),
            Some(Duration::ZERO)
        );
        assert_eq!(
            first_reading_wait(true, Some(Duration::from_millis(1))),
            None
        );
    }

    #[test]
    fn tree_usage_sums_each_process_into_its_nearest_root() {
        let processes = [
            (10, Some(1), 0.1), // a managed cargo
            (11, Some(10), 2.0),
            (12, Some(11), 1.5),
            (20, Some(1), 0.0), // another
            (21, Some(20), 3.0),
            (30, Some(1), 7.0), // not managed
        ];
        let sums = sum_tree_usage(&processes, &[10, 20, 99]);
        assert!((sums[&10] - 3.6).abs() < 1e-4);
        assert!((sums[&20] - 3.0).abs() < 1e-4);
        assert!(sums[&99].abs() < 1e-4, "a root that has gone counts zero");
        assert!(!sums.contains_key(&30));
    }

    #[test]
    fn rust_activity_matcher_covers_startup_takeover_processes() {
        for name in [
            "cargo.exe",
            "rustc.exe",
            "rust-lld.exe",
            "rustdoc.exe",
            "clippy-driver.exe",
            "rustfmt.exe",
            "cargo-metadata.exe",
        ] {
            assert!(is_rust_activity_process(name), "{name} should be matched");
        }

        for name in ["node.exe", "npm.exe", "openllm-studio.exe", "shepherd.exe"] {
            assert!(!is_rust_activity_process(name), "{name} should be ignored");
        }
    }
}
