//! Background daemon: priority scheduler, IPC server, job runners.
//!
//! Layout:
//! - `SharedState` holds the queue, running map, config, and resource monitor
//! - a scheduler loop pops the highest-priority job when slots + CPU/RAM allow, or,
//!   with a load target, when the thread budget has room (`crate::budget`); it sizes
//!   the call and limits its threads (`crate::limits`)
//! - a runner pool spawns `cargo` and streams output for attached clients
//! - platform listeners accept NDJSON messages (Unix socket / Windows pipe)

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Utc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Mutex, Notify};
use tracing::{error, info};

use crate::budget::{self, Admission, CallLoad, Candidate, LoadView, Situation};
use crate::config::{cargo_subcommand, slot_limit_label, GlobalConfig, Priority};
use crate::ipc::{
    BudgetReport, ClientMsg, DaemonMsg, GrantReport, QueuedJobSnapshot, QueuedJobSource,
    RunningJob, RunningJobSource, StatusReport,
};
use crate::limits::{limit_args, request, CallKind, Grant};
use crate::monitor::{self, ResourceMonitor};
use crate::queue::{PriorityQueue, QueuedJob};
use crate::runner::{CargoRunner, EnvLimits};

// ─────────────────────────── Shared state ────────────────────────────────────

struct RunningEntry {
    job: RunningJob,
    kill_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

/// What a running managed call was given and how much it uses.
struct CallState {
    kind: CallKind,
    grant: Grant,
    /// Charged by measured use once settled (`measured_charge`).
    measured_charge: bool,
    started: Instant,
    /// Measured use of its process tree in threads, smoothed, and its decaying peak.
    measured: f32,
    measured_peak: f32,
    /// Started after the bounded wait.
    forced: bool,
}

/// A started call on its way to the runner pool.
struct Launch {
    job: QueuedJob,
    /// The call's arguments with its thread options limited.
    args: Vec<String>,
    limits: EnvLimits,
    kill_rx: tokio::sync::oneshot::Receiver<()>,
}

struct SharedState {
    running: HashMap<String, RunningEntry>, // job_id → entry
    queue: PriorityQueue,
    active: usize,
    config: GlobalConfig,
    monitor: ResourceMonitor,
    /// Grants and measured use of the running managed calls (`job_id` → state).
    loads: HashMap<String, CallState>,
    /// Logical CPUs.
    cpus: usize,
    /// Smoothed machine CPU load in threads; `None` before the first reading.
    machine_load: Option<f32>,
    /// When the machine load was last folded in.
    last_tick: Option<Instant>,
    /// When the running calls' process trees were last measured.
    last_call_measure: Option<Instant>,
    last_start: Option<Instant>,
    /// Why the head of the queue waits: (`job_id`, reason).
    head_reason: Option<(String, String)>,
}

impl SharedState {
    fn new(config: GlobalConfig) -> Self {
        Self {
            running: HashMap::new(),
            queue: PriorityQueue::new(),
            active: 0,
            config,
            monitor: ResourceMonitor::new(),
            loads: HashMap::new(),
            cpus: std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
            machine_load: None,
            last_tick: None,
            last_call_measure: None,
            last_start: None,
            head_reason: None,
        }
    }

    fn settle(&self) -> Duration {
        Duration::from_millis(self.config.settle_ms)
    }

    /// One scheduler wake's measurements, as `plan` says: CPU and RAM (when the last
    /// sample is old enough to give a valid reading), the process table at most once,
    /// the running calls' process trees, the herd.
    fn sample(&mut self, plan: WakePlan) {
        if self.monitor.refresh_load() {
            self.fold_machine_load();
        }
        let measure = plan.measure_calls
            && monitor::load_sample_due(self.last_call_measure.map(|at| at.elapsed()));
        if measure || plan.herd {
            self.monitor.scan_processes();
        }
        if measure {
            self.update_call_loads();
        }
        if plan.herd {
            let managed_pids = self.managed_pids();
            let active = self.active;
            let config = self.config.clone();
            self.monitor
                .reconcile_external_herd(&managed_pids, &config, active);
        }
    }

    /// Fold the monitor's newest CPU reading into the smoothed machine load.
    fn fold_machine_load(&mut self) {
        let now = Instant::now();
        let dt = self
            .last_tick
            .map_or(Duration::from_secs(1), |last| now.duration_since(last));
        self.last_tick = Some(now);

        let sample = self.monitor.cpu_usage() / 100.0 * self.cpus as f32;
        self.machine_load = Some(match self.machine_load {
            Some(previous) => budget::smooth(previous, sample, dt, budget::MACHINE_LOAD_TAU),
            None => sample,
        });
    }

    /// Measure each running call's process tree and fold it into the call's measured
    /// use. Call after `monitor.scan_processes()`.
    fn update_call_loads(&mut self) {
        let now = Instant::now();
        let dt = self
            .last_call_measure
            .map_or(Duration::from_secs(1), |last| now.duration_since(last));
        self.last_call_measure = Some(now);

        let roots: Vec<(String, u32)> = self
            .running
            .iter()
            .filter(|(_, entry)| entry.job.pid > 0)
            .map(|(id, entry)| (id.clone(), entry.job.pid))
            .collect();
        let pids: Vec<u32> = roots.iter().map(|(_, pid)| *pid).collect();
        let usage = self.monitor.tree_cpu_threads(&pids);
        for (id, pid) in roots {
            let sample = usage.get(&pid).copied().unwrap_or(0.0);
            if let Some(call) = self.loads.get_mut(&id) {
                call.measured = budget::smooth(call.measured, sample, dt, budget::CALL_LOAD_TAU);
                call.measured_peak =
                    budget::peak(call.measured_peak, sample, dt, budget::CALL_PEAK_TAU);
            }
        }
    }

    fn call_loads(&self) -> Vec<CallLoad> {
        self.loads
            .values()
            .map(|call| CallLoad {
                grant_threads: call.grant.threads(),
                measured: call.measured,
                measured_peak: call.measured_peak,
                age: call.started.elapsed(),
                measured_charge: call.measured_charge,
            })
            .collect()
    }

    /// The load target's budget now; `None` without a load target.
    fn load_view(&self) -> Option<LoadView> {
        let target = self.config.target_cpu_pct?;
        let machine = self
            .machine_load
            .unwrap_or_else(|| self.monitor.cpu_usage() / 100.0 * self.cpus as f32);
        Some(LoadView::new(
            budget::budget_threads(target, self.cpus),
            &self.call_loads(),
            machine,
            self.settle(),
        ))
    }

    /// The decision for the head of the queue: `None` when the queue is empty, else
    /// the grant it starts with (and whether after the bounded wait), or why it waits.
    fn head_decision(&self) -> Option<Result<(CallKind, Grant, bool), String>> {
        let head = self.queue.peek()?;
        let adopted_external = self.monitor.active_external_count();
        let active_builds = self.active + adopted_external;

        if self.config.slots != 0 && active_builds >= self.config.slots {
            return Some(Err(format!(
                "all {} slots busy",
                slot_limit_label(self.config.slots)
            )));
        }
        let ram = self.monitor.ram_usage_pct();
        if ram >= self.config.max_ram_pct {
            return Some(Err(format!(
                "RAM {:.0}% at or above max_ram_pct {:.0}%",
                ram, self.config.max_ram_pct
            )));
        }
        // Background jobs only start when the machine has no managed or
        // herded-active builds. Higher priorities still go first via the queue.
        if head.priority == Priority::Background && active_builds > 0 {
            return Some(Err("background: waits until no build runs".to_string()));
        }

        let kind = CallKind::of(&head.args);
        let own_env;
        let env = if let Some(env) = &head.env {
            env.as_slice()
        } else {
            own_env = crate::ipc::caller_env();
            own_env.as_slice()
        };
        let asked = request(kind, &head.args, env, self.cpus);
        let test_cap = |allotment: usize| -> Option<usize> {
            let asked_tests = asked.test_threads?;
            match (self.config.target_cpu_pct, self.config.test_threads) {
                (Some(_), cap) => Some(allotment.min(cap.unwrap_or(allotment)).min(asked_tests)),
                (None, Some(cap)) => Some(cap.min(asked_tests)),
                (None, None) => None,
            }
        };

        let Some(view) = self.load_view() else {
            // No load target: the CPU gate and the fixed `child_jobs`, as before.
            let cpu = self.monitor.cpu_usage();
            if !self.can_start_another() {
                return Some(Err(format!(
                    "CPU {:.0}% at or above max_cpu_pct {:.0}%",
                    cpu, self.config.max_cpu_pct
                )));
            }
            let grant = Grant {
                jobs: head.child_jobs.max(1).min(asked.jobs),
                test_threads: test_cap(head.child_jobs),
            };
            return Some(Ok((kind, grant, false)));
        };

        let max_threads = self.config.max_threads_for(&head.project_dir);
        let wanted_tests = asked
            .test_threads
            .map_or(0, |t| t.min(self.config.test_threads.unwrap_or(t)));
        let candidate = Candidate::new(
            self.config.min_threads,
            max_threads,
            asked.jobs.max(wanted_tests),
            kind == CallKind::Light,
        );
        let since_queued = Utc::now()
            .signed_duration_since(head.queued_at)
            .to_std()
            .unwrap_or_default();
        let since_last_start = self.last_start.map(|start| start.elapsed());
        let situation = Situation {
            managed_running: self.active,
            waited: since_last_start.map_or(since_queued, |since| since.min(since_queued)),
            since_last_start,
        };
        match budget::admit(
            &view,
            candidate,
            situation,
            self.settle(),
            Duration::from_secs(self.config.idle_start_secs),
        ) {
            Admission::Start { threads, forced } => {
                let grant = Grant {
                    jobs: threads.min(asked.jobs).max(1),
                    test_threads: test_cap(threads),
                };
                Some(Ok((kind, grant, forced)))
            }
            Admission::Wait(reason) => Some(Err(reason)),
        }
    }

    /// Take the head of the queue and register it as running with `grant`.
    fn launch_head(&mut self, kind: CallKind, grant: Grant, forced: bool) -> Option<Launch> {
        let job = self.queue.pop_next()?;
        let args = limit_args(kind, &job.args, grant, self.cpus);
        let limits = EnvLimits {
            jobs: grant.jobs,
            test_threads: grant.test_threads,
            test_thread_vars: kind.test_thread_vars(),
            pools: self
                .config
                .pool_threads
                .iter()
                .map(|(name, threads)| (name.clone(), *threads))
                .collect(),
        };
        let (kill_tx, kill_rx) = tokio::sync::oneshot::channel::<()>();
        self.running.insert(
            job.job_id.clone(),
            RunningEntry {
                job: RunningJob {
                    job_id: job.job_id.clone(),
                    project_dir: job.project_dir.clone(),
                    alias: job.alias.clone(),
                    args: args.clone(),
                    pid: 0, // set by the runner
                    started_at: Utc::now(),
                    elapsed_ms: 0,
                    source: RunningJobSource::Sheppard,
                    grant: None,
                },
                kill_tx: Some(kill_tx),
            },
        );
        let now = Instant::now();
        if self.loads.is_empty() {
            // the trees were not measured while no call ran: the first measurement of
            // this call spans from now, as it did when every wake measured
            self.last_call_measure = Some(now);
        }
        self.loads.insert(
            job.job_id.clone(),
            CallState {
                kind,
                grant,
                measured_charge: self.config.is_measured_charge(cargo_subcommand(&job.args)),
                started: now,
                measured: 0.0,
                measured_peak: 0.0,
                forced,
            },
        );
        self.active += 1;
        // a call that does not compile starts without the settling pause and does not
        // impose one on the next call
        if kind != CallKind::Light {
            self.last_start = Some(now);
        }
        self.head_reason = None;
        Some(Launch {
            job,
            args,
            limits,
            kill_rx,
        })
    }

    fn grant_report(&self, job_id: &str) -> Option<GrantReport> {
        let call = self.loads.get(job_id)?;
        let charge = self.config.target_cpu_pct.map(|_| {
            CallLoad {
                grant_threads: call.grant.threads(),
                measured: call.measured,
                measured_peak: call.measured_peak,
                age: call.started.elapsed(),
                measured_charge: call.measured_charge,
            }
            .charge(self.settle())
        });
        Some(GrantReport {
            kind: call.kind.label().to_string(),
            jobs: call.grant.jobs,
            test_threads: call.grant.test_threads,
            charge,
            measured_threads: Some(call.measured),
            forced: call.forced,
        })
    }

    fn budget_report(&self) -> Option<BudgetReport> {
        let view = self.load_view()?;
        Some(BudgetReport {
            target_cpu_pct: self.config.target_cpu_pct.unwrap_or_default(),
            cpus: self.cpus,
            budget_threads: view.budget,
            booked_threads: view.booked,
            load_threads: view.load,
            free_threads: view.free,
        })
    }

    fn status_report(&mut self) -> StatusReport {
        // CPU and RAM (if the last sample is old enough) and one scan of the process
        // table for the list of outside cargo processes (or the herd)
        if self.monitor.refresh_load() {
            self.fold_machine_load();
        }
        self.monitor.scan_processes();

        let queued = self.queue.snapshot();
        let now = Utc::now();
        let managed_pids = self.managed_pids();
        let external =
            self.monitor
                .reconcile_external_herd(&managed_pids, &self.config, self.active);

        let mut running: Vec<RunningJob> = self
            .running
            .values()
            .map(|entry| {
                let mut job = entry.job.clone();
                job.elapsed_ms = now
                    .signed_duration_since(job.started_at)
                    .num_milliseconds()
                    .max(0) as u64;
                job.grant = self.grant_report(&job.job_id);
                job
            })
            .collect();
        running.extend(external.running);

        let mut queued_snapshots: Vec<QueuedJobSnapshot> = queued
            .iter()
            .enumerate()
            .map(|(index, j)| QueuedJobSnapshot {
                job_id: j.job_id.clone(),
                project_dir: j.project_dir.clone(),
                alias: j.alias.clone(),
                args: j.args.clone(),
                priority: j.priority,
                queued_at: j.queued_at,
                source: QueuedJobSource::Sheppard,
                pid: None,
                child_count: 0,
                reason: match &self.head_reason {
                    Some((id, reason)) if index == 0 && *id == j.job_id => Some(reason.clone()),
                    _ if index > 0 => Some("in line behind the head of the queue".to_string()),
                    _ => None,
                },
                position: 0,
            })
            .collect();
        queued_snapshots.extend(external.queued);
        for (position, job) in queued_snapshots.iter_mut().enumerate() {
            job.position = position;
        }

        let herd_active_external = running
            .iter()
            .filter(|job| job.source == RunningJobSource::ExternalRust)
            .count();
        let herd_held_external = queued_snapshots
            .iter()
            .filter(|job| job.source == QueuedJobSource::SuspendedExternalRust)
            .count();

        StatusReport {
            slots_active: running.len(),
            running,
            queued: queued_snapshots,
            slots_total: self.config.slots,
            cpu_pct: self.monitor.cpu_usage(),
            ram_pct: self.monitor.ram_usage_pct(),
            herd_unmanaged: self.config.herd_unmanaged,
            herd_ram_pause_pct: self.config.herd_ram_pause_pct,
            herd_ram_resume_pct: self.config.herd_ram_resume_pct,
            herd_scan_ms: self.config.herd_scan_ms,
            herd_max_active: self.config.herd_max_active,
            herd_active_external,
            herd_held_external,
            budget: self.budget_report(),
        }
    }

    /// The gates without a load target: a free slot, CPU and RAM below their maxima.
    fn can_start_another(&self) -> bool {
        let adopted_external = self.monitor.active_external_count();
        let active_builds = self.active + adopted_external;

        (self.config.slots == 0 || active_builds < self.config.slots)
            && self
                .monitor
                .can_start_build(self.config.max_cpu_pct, self.config.max_ram_pct)
    }

    fn managed_pids(&self) -> Vec<u32> {
        self.running
            .values()
            .filter_map(|entry| (entry.job.pid > 0).then_some(entry.job.pid))
            .collect()
    }

    fn request_kill_job(&mut self, job_id: &str) -> KillJobOutcome {
        let resolved_id = match self.resolve_job_id(job_id) {
            JobIdResolution::Found(id) => id,
            JobIdResolution::Ambiguous => return KillJobOutcome::Ambiguous,
            JobIdResolution::NotFound => return KillJobOutcome::NotFound,
        };

        if let Some(job) = self.queue.remove(&resolved_id) {
            notify_attached_queued_job(
                &job,
                format!("Queued job {} was removed before it started", resolved_id),
            );
            return KillJobOutcome::RemovedQueued;
        }

        match self.running.get_mut(&resolved_id) {
            Some(entry) => match entry.kill_tx.take() {
                Some(kill_tx) => {
                    let _ = kill_tx.send(());
                    KillJobOutcome::SignaledRunning
                }
                None => KillJobOutcome::AlreadyRequested,
            },
            None => KillJobOutcome::NotFound,
        }
    }

    fn request_kill_external_job(&mut self, job_id: &str) -> KillJobOutcome {
        let Some(pid_text) = job_id.strip_prefix("external-") else {
            return KillJobOutcome::NotFound;
        };
        let Ok(pid) = pid_text.parse::<u32>() else {
            return KillJobOutcome::NotFound;
        };

        if self.monitor.kill_external_cargo_pid(pid) {
            KillJobOutcome::SignaledExternal
        } else {
            KillJobOutcome::NotFound
        }
    }

    fn set_queued_job_priority(
        &mut self,
        job_id: &str,
        new_priority: crate::config::Priority,
    ) -> SetPriorityOutcome {
        match self.resolve_job_id(job_id) {
            JobIdResolution::Found(resolved_id) => {
                if self.queue.set_priority(&resolved_id, new_priority) {
                    SetPriorityOutcome::Changed {
                        job_id: resolved_id.clone(),
                        new_position: self.queue.position_of(&resolved_id).unwrap_or(0),
                    }
                } else if self.running.contains_key(&resolved_id) {
                    SetPriorityOutcome::AlreadyRunning
                } else {
                    SetPriorityOutcome::NotFound
                }
            }
            JobIdResolution::Ambiguous => SetPriorityOutcome::Ambiguous,
            JobIdResolution::NotFound => SetPriorityOutcome::NotFound,
        }
    }

    fn cancel_queued_job(&mut self, job_id: &str) -> CancelJobOutcome {
        match self.resolve_job_id(job_id) {
            JobIdResolution::Found(resolved_id) => {
                if let Some(job) = self.queue.remove(&resolved_id) {
                    notify_attached_queued_job(
                        &job,
                        format!("Queued job {} was cancelled before it started", resolved_id),
                    );
                    CancelJobOutcome::Cancelled(resolved_id)
                } else if self.running.contains_key(&resolved_id) {
                    CancelJobOutcome::AlreadyRunning
                } else {
                    CancelJobOutcome::NotFound
                }
            }
            JobIdResolution::Ambiguous => CancelJobOutcome::Ambiguous,
            JobIdResolution::NotFound => CancelJobOutcome::NotFound,
        }
    }

    fn resolve_job_id(&self, job_id: &str) -> JobIdResolution {
        let mut matches = Vec::new();

        for queued in self.queue.snapshot() {
            if queued.job_id == job_id {
                return JobIdResolution::Found(queued.job_id);
            }
            if queued.job_id.starts_with(job_id) {
                matches.push(queued.job_id);
            }
        }

        for running_id in self.running.keys() {
            if running_id == job_id {
                return JobIdResolution::Found(running_id.clone());
            }
            if running_id.starts_with(job_id) {
                matches.push(running_id.clone());
            }
        }

        matches.sort();
        matches.dedup();

        match matches.len() {
            0 => JobIdResolution::NotFound,
            1 => JobIdResolution::Found(matches.remove(0)),
            _ => JobIdResolution::Ambiguous,
        }
    }

    fn request_kill_project(&mut self, project_dir: &str) -> (usize, usize) {
        let removed_queued_jobs = self.queue.remove_project(project_dir);
        let removed_queued = removed_queued_jobs.len();

        for job in &removed_queued_jobs {
            notify_attached_queued_job(
                job,
                format!("Queued job {} was removed before it started", job.job_id),
            );
        }

        let running_ids: Vec<String> = self
            .running
            .iter()
            .filter(|(_, entry)| entry.job.project_dir == project_dir)
            .map(|(id, _)| id.clone())
            .collect();

        let mut killed_running = 0usize;
        for id in running_ids {
            if let Some(entry) = self.running.get_mut(&id) {
                if let Some(kill_tx) = entry.kill_tx.take() {
                    let _ = kill_tx.send(());
                    killed_running += 1;
                }
            }
        }

        let managed_pids = self.managed_pids();
        let external_jobs =
            self.monitor
                .reconcile_external_herd(&managed_pids, &self.config, self.active);
        for job in external_jobs.running {
            if job.project_dir == project_dir && self.monitor.kill_external_rust_pid(job.pid) {
                killed_running += 1;
            }
        }

        for job in external_jobs.queued {
            if job.project_dir == project_dir {
                if let Some(pid) = job.pid {
                    if self.monitor.kill_external_rust_pid(pid) {
                        killed_running += 1;
                    }
                }
            }
        }

        (removed_queued, killed_running)
    }
}

enum KillJobOutcome {
    RemovedQueued,
    SignaledRunning,
    SignaledExternal,
    AlreadyRequested,
    Ambiguous,
    NotFound,
}

enum SetPriorityOutcome {
    Changed { job_id: String, new_position: usize },
    AlreadyRunning,
    Ambiguous,
    NotFound,
}

enum CancelJobOutcome {
    Cancelled(String),
    AlreadyRunning,
    Ambiguous,
    NotFound,
}

enum JobIdResolution {
    Found(String),
    Ambiguous,
    NotFound,
}

fn notify_attached_queued_job(job: &QueuedJob, message: String) {
    if let Some(tx) = &job.attached_tx {
        let _ = tx.send(DaemonMsg::Error { message });
    }
}

fn format_herd_config(config: &GlobalConfig) -> String {
    format!(
        "Passive herding {} (pause {:.1}% RAM, resume {:.1}% RAM, scan {} ms, max active {})",
        if config.herd_unmanaged {
            "enabled"
        } else {
            "disabled"
        },
        config.herd_ram_pause_pct,
        config.herd_ram_resume_pct,
        config.herd_scan_ms,
        config.herd_max_active,
    )
}

// ─────────────────────────── Daemon ──────────────────────────────────────────

pub struct Daemon;

impl Daemon {
    pub async fn run(config: GlobalConfig) -> Result<()> {
        let state = Arc::new(Mutex::new(SharedState::new(config)));
        let notify = Arc::new(Notify::new());
        let (spawn_tx, spawn_rx) = mpsc::unbounded_channel::<Launch>();

        // Spawn the scheduler loop
        tokio::spawn(scheduler_loop(
            Arc::clone(&state),
            Arc::clone(&notify),
            spawn_tx,
        ));

        // Spawn the job runner pool
        tokio::spawn(runner_pool(
            Arc::clone(&state),
            Arc::clone(&notify),
            spawn_rx,
        ));

        // Platform-specific listener
        #[cfg(unix)]
        {
            run_unix_listener(state, notify).await
        }
        #[cfg(windows)]
        {
            run_windows_listener(state, notify).await
        }
    }
}

// ─────────────────────────── Unix listener ────────────────────────────────────

#[cfg(unix)]
async fn run_unix_listener(state: Arc<Mutex<SharedState>>, notify: Arc<Notify>) -> Result<()> {
    use tokio::net::UnixListener;

    let socket = socket_path();

    // Remove stale socket from previous run
    let _ = std::fs::remove_file(&socket);

    let listener = UnixListener::bind(&socket)?;

    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    }

    let slots = state.lock().await.config.slots;
    info!(
        "Daemon listening on {} ({} slots)",
        socket.display(),
        slot_limit_label(slots)
    );

    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let state = Arc::clone(&state);
                let notify = Arc::clone(&notify);
                tokio::spawn(async move {
                    let (reader, writer) = stream.into_split();
                    if let Err(e) = handle_connection(reader, writer, state, notify).await {
                        error!("Connection error: {}", e);
                    }
                });
            }
            Err(e) => error!("Accept error: {}", e),
        }
    }
}

// ─────────────────────────── Windows named pipe listener ──────────────────────

#[cfg(windows)]
async fn run_windows_listener(state: Arc<Mutex<SharedState>>, notify: Arc<Notify>) -> Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let pipe_name = crate::ipc::pipe_name();
    let slots = state.lock().await.config.slots;
    info!(
        "Daemon listening on {} ({} slots)",
        pipe_name,
        slot_limit_label(slots)
    );

    // Create the first pipe instance
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe_name)?;

    loop {
        // Wait for a client to connect
        server.connect().await?;

        // Swap in a new server for the next client before handling this one
        let next_server = ServerOptions::new().create(&pipe_name)?;
        let current_server = std::mem::replace(&mut server, next_server);

        let state = Arc::clone(&state);
        let notify = Arc::clone(&notify);

        tokio::spawn(async move {
            let (reader, writer) = tokio::io::split(current_server);
            if let Err(e) = handle_connection(reader, writer, state, notify).await {
                error!("Connection error: {}", e);
            }
        });
    }
}

// ─────────────────────────── Scheduler loop ──────────────────────────────────
// Wakes whenever a job is added OR a job finishes.
// Picks the highest-priority queued job and sends it to the runner pool.

/// How long the scheduler sleeps between CPU/RAM samples while nothing is queued or
/// running and herd mode is off. The sample is cheap (no process is looked at) and keeps
/// the reading the next call's admission uses at most this old.
const IDLE_SAMPLE_INTERVAL: Duration = Duration::from_secs(5);

/// What a scheduler wake measures, and when the next timed wake is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WakePlan {
    /// Measure the process trees of the running calls (needs the process table).
    measure_calls: bool,
    /// Herd outside Rust builds (needs the process table with details).
    herd: bool,
    /// Sleep until a notify or this long.
    next_wake: Duration,
}

/// The plan for a wake: awake (the configured interval) while calls are queued or
/// running or herd mode is on, else idle (only a CPU/RAM sample every
/// `IDLE_SAMPLE_INTERVAL`, no process scan). A queued call needs no process table, only
/// the timer for its settling pause and bounded wait.
fn wake_plan(queued: usize, running: usize, herd: bool, scan_ms: u64) -> WakePlan {
    let awake = queued > 0 || running > 0 || herd;
    WakePlan {
        measure_calls: running > 0,
        herd,
        next_wake: if awake {
            Duration::from_millis(scan_ms.max(100))
        } else {
            IDLE_SAMPLE_INTERVAL
        },
    }
}

impl SharedState {
    fn wake_plan(&self) -> WakePlan {
        wake_plan(
            self.queue.len(),
            self.running.len(),
            self.config.herd_unmanaged,
            self.config.herd_scan_ms,
        )
    }
}

async fn scheduler_loop(
    state: Arc<Mutex<SharedState>>,
    notify: Arc<Notify>,
    spawn_tx: mpsc::UnboundedSender<Launch>,
) {
    let mut next_wake = state.lock().await.wake_plan().next_wake;

    loop {
        tokio::select! {
            () = notify.notified() => {}
            () = tokio::time::sleep(next_wake) => {}
        }

        let mut s = state.lock().await;
        // The monitor took its first CPU sample when the daemon started; a reading needs a
        // second one `MIN_CPU_SAMPLE_INTERVAL` later. Only a call that arrives right after
        // the start meets this: it waits for the remainder instead of being admitted on
        // no reading.
        if !s.queue.is_empty() {
            if let Some(wait) = s.monitor.first_reading_wait() {
                drop(s);
                tokio::time::sleep(wait).await;
                s = state.lock().await;
            }
        }
        let plan = s.wake_plan();
        s.sample(plan);

        // Strict order: only the head of the queue is considered, so a stream of small
        // calls cannot starve a large one behind it.
        s.head_reason = None;
        while let Some(decision) = s.head_decision() {
            match decision {
                Ok((kind, grant, forced)) => {
                    let Some(launch) = s.launch_head(kind, grant, forced) else {
                        break;
                    };
                    info!(
                        "Scheduling job {} (priority={:?}, {}, jobs={}, test_threads={:?}{}) — {}/{} slots",
                        launch.job.job_id,
                        launch.job.priority,
                        kind.label(),
                        grant.jobs,
                        grant.test_threads,
                        if forced { ", after the bounded wait" } else { "" },
                        s.active,
                        slot_limit_label(s.config.slots),
                    );
                    let _ = spawn_tx.send(launch);
                }
                Err(reason) => {
                    let head = s.queue.peek().map(|job| job.job_id.clone());
                    s.head_reason = head.map(|id| (id, reason));
                    break;
                }
            }
        }
        next_wake = s.wake_plan().next_wake;
    }
}

// ─────────────────────────── Runner pool ────────────────────────────────────
// Receives jobs from the scheduler and executes them.
// When a job finishes, decrements active count and wakes the scheduler.

async fn runner_pool(
    state: Arc<Mutex<SharedState>>,
    notify: Arc<Notify>,
    mut rx: mpsc::UnboundedReceiver<Launch>,
) {
    while let Some(launch) = rx.recv().await {
        let state = Arc::clone(&state);
        let notify = Arc::clone(&notify);

        tokio::spawn(async move {
            // The scheduler has registered the job as running (with its kill switch).
            let Launch {
                job: queued_job,
                args,
                limits,
                kill_rx,
            } = launch;
            let job_id = queued_job.job_id.clone();
            let project_dir = queued_job.project_dir.clone();
            let caller_env = queued_job.env.clone();
            let attached_tx = queued_job.attached_tx.clone();

            let start = Instant::now();

            let use_sccache = {
                let s = state.lock().await;
                s.config.use_sccache
            };

            match CargoRunner::spawn(
                &project_dir,
                &args,
                &job_id,
                &limits,
                use_sccache,
                caller_env.as_deref(),
                attached_tx.clone(),
            )
            .await
            {
                Ok(mut runner) => {
                    // Update PID
                    {
                        let mut s = state.lock().await;
                        if let Some(entry) = s.running.get_mut(&job_id) {
                            entry.job.pid = runner.pid;
                        }
                    }

                    if let Some(tx) = &attached_tx {
                        let _ = tx.send(DaemonMsg::Started {
                            job_id: job_id.clone(),
                            pid: runner.pid,
                        });
                    }

                    // Use a fuse-style pattern: pin the kill receiver
                    // so it's properly consumed in the select! macro.
                    let exit_code = tokio::select! {
                        code = runner.wait() => code,
                        _ = kill_rx => {
                            runner.kill().await;
                            -9
                        }
                    };

                    let duration_ms = start.elapsed().as_millis() as u64;
                    info!(
                        "Job {} finished (exit={}, {}ms)",
                        job_id, exit_code, duration_ms
                    );

                    if let Some(tx) = &attached_tx {
                        let _ = tx.send(DaemonMsg::Finished {
                            job_id: job_id.clone(),
                            exit_code,
                            duration_ms,
                        });
                    }
                }
                Err(e) => {
                    error!("Failed to spawn job {}: {}", job_id, e);
                    if let Some(tx) = &attached_tx {
                        let _ = tx.send(DaemonMsg::Error {
                            message: format!("Failed to spawn job {}: {}", job_id, e),
                        });
                    }
                }
            }

            // Deregister and wake scheduler
            {
                let mut s = state.lock().await;
                s.running.remove(&job_id);
                s.loads.remove(&job_id);
                s.active = s.active.saturating_sub(1);
            }
            notify.notify_one();
        });
    }
}

// ─────────────────────────── Connection handler ──────────────────────────────
// Generic over any AsyncRead + AsyncWrite, enabling both Unix sockets and
// Windows named pipes.

async fn handle_connection<R, W>(
    reader: R,
    mut writer: W,
    state: Arc<Mutex<SharedState>>,
    notify: Arc<Notify>,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines.next_line().await? {
        let msg: ClientMsg = match serde_json::from_str(&line) {
            Ok(m) => m,
            Err(e) => {
                send(
                    &mut writer,
                    &DaemonMsg::Error {
                        message: format!("Parse error: {}", e),
                    },
                )
                .await?;
                continue;
            }
        };

        match msg {
            // ── Queue a build ─────────────────────────────────────────────────
            ClientMsg::Run {
                job_id,
                project_dir,
                args,
                priority,
                env,
            } => {
                let (resolved_priority, alias, child_jobs) = {
                    let s = state.lock().await;
                    let p = priority.unwrap_or_else(|| s.config.priority_for(&project_dir));
                    let a = s.config.alias_for(&project_dir);
                    let c = s.config.child_jobs_for(&project_dir);
                    (p, a, c)
                };

                let job = QueuedJob {
                    job_id: job_id.clone(),
                    project_dir: project_dir.clone(),
                    alias,
                    args: args.clone(),
                    priority: resolved_priority,
                    queued_at: Utc::now(),
                    child_jobs,
                    env,
                    attached_tx: None,
                };

                let position = {
                    let mut s = state.lock().await;
                    s.queue.push(job);
                    s.queue.position_of(&job_id).unwrap_or(0)
                };

                send(
                    &mut writer,
                    &DaemonMsg::Queued {
                        job_id: job_id.clone(),
                        position,
                    },
                )
                .await?;
                notify.notify_one();
            }

            ClientMsg::RunAttached {
                job_id,
                project_dir,
                args,
                priority,
                env,
            } => {
                let attached_job_id = job_id.clone();
                let (attached_tx, mut attached_rx) = mpsc::unbounded_channel();
                let (resolved_priority, alias, child_jobs) = {
                    let s = state.lock().await;
                    let p = priority.unwrap_or_else(|| s.config.priority_for(&project_dir));
                    let a = s.config.alias_for(&project_dir);
                    let c = s.config.child_jobs_for(&project_dir);
                    (p, a, c)
                };

                let job = QueuedJob {
                    job_id: job_id.clone(),
                    project_dir: project_dir.clone(),
                    alias,
                    args: args.clone(),
                    priority: resolved_priority,
                    queued_at: Utc::now(),
                    child_jobs,
                    env,
                    attached_tx: Some(attached_tx),
                };

                let position = {
                    let mut s = state.lock().await;
                    s.queue.push(job);
                    s.queue.position_of(&attached_job_id).unwrap_or(0)
                };

                send(
                    &mut writer,
                    &DaemonMsg::Queued {
                        job_id: attached_job_id.clone(),
                        position,
                    },
                )
                .await?;
                notify.notify_one();

                loop {
                    tokio::select! {
                        msg = attached_rx.recv() => {
                            let Some(msg) = msg else {
                                return Ok(());
                            };

                            let terminal = matches!(msg, DaemonMsg::Finished { .. } | DaemonMsg::Error { .. });
                            send(&mut writer, &msg).await?;
                            if terminal {
                                return Ok(());
                            }
                        }
                        line = lines.next_line() => {
                            match line? {
                                Some(_) => {
                                    let job_id_for_cancel = attached_job_id.clone();
                                    cancel_queued_attached_job(&state, &notify, &job_id_for_cancel).await;
                                    send(
                                        &mut writer,
                                        &DaemonMsg::Error {
                                            message: "attached cargo connections do not accept additional messages".to_string(),
                                        },
                                    )
                                    .await?;
                                    return Ok(());
                                }
                                None => {
                                    let job_id_for_cancel = attached_job_id.clone();
                                    cancel_queued_attached_job(&state, &notify, &job_id_for_cancel).await;
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
            }

            // ── Reprioritize queued job ───────────────────────────────────────
            ClientMsg::SetJobPriority {
                job_id,
                new_priority,
            } => {
                let mut s = state.lock().await;
                let outcome = s.set_queued_job_priority(&job_id, new_priority);
                drop(s);

                match outcome {
                    SetPriorityOutcome::Changed {
                        job_id,
                        new_position,
                    } => {
                        notify.notify_one();
                        send(
                            &mut writer,
                            &DaemonMsg::PriorityChanged {
                                job_id,
                                new_priority,
                                new_position,
                            },
                        )
                        .await?;
                    }
                    SetPriorityOutcome::AlreadyRunning => {
                        send(
                            &mut writer,
                            &DaemonMsg::Error {
                                message: format!(
                                    "Job '{}' is already running and cannot be reprioritized",
                                    job_id
                                ),
                            },
                        )
                        .await?;
                    }
                    SetPriorityOutcome::Ambiguous => {
                        send(
                            &mut writer,
                            &DaemonMsg::Error {
                                message: format!(
                                    "Job prefix '{}' is ambiguous; use more characters",
                                    job_id
                                ),
                            },
                        )
                        .await?;
                    }
                    SetPriorityOutcome::NotFound => {
                        send(
                            &mut writer,
                            &DaemonMsg::Error {
                                message: format!("Job '{}' not found", job_id),
                            },
                        )
                        .await?;
                    }
                }
            }

            // ── Cancel a queued job (not yet running) ─────────────────────────
            ClientMsg::CancelJob { job_id } => {
                let mut s = state.lock().await;
                let outcome = s.cancel_queued_job(&job_id);
                drop(s);

                match outcome {
                    CancelJobOutcome::Cancelled(resolved_id) => {
                        notify.notify_one();
                        send(
                            &mut writer,
                            &DaemonMsg::Killed {
                                description: format!("Cancelled queued job {}", resolved_id),
                            },
                        )
                        .await?;
                    }
                    CancelJobOutcome::AlreadyRunning => {
                        send(
                            &mut writer,
                            &DaemonMsg::Error {
                                message: format!(
                                    "Job '{}' is already running; use kill --job instead",
                                    job_id
                                ),
                            },
                        )
                        .await?;
                    }
                    CancelJobOutcome::Ambiguous => {
                        send(
                            &mut writer,
                            &DaemonMsg::Error {
                                message: format!(
                                    "Job prefix '{}' is ambiguous; use more characters",
                                    job_id
                                ),
                            },
                        )
                        .await?;
                    }
                    CancelJobOutcome::NotFound => {
                        send(
                            &mut writer,
                            &DaemonMsg::Error {
                                message: format!("Job '{}' not found", job_id),
                            },
                        )
                        .await?;
                    }
                }
            }

            // ── Kill running job ──────────────────────────────────────────────
            ClientMsg::KillJob { job_id } => {
                let mut s = state.lock().await;
                let outcome = match s.request_kill_job(&job_id) {
                    KillJobOutcome::NotFound => s.request_kill_external_job(&job_id),
                    outcome => outcome,
                };
                drop(s);

                match outcome {
                    KillJobOutcome::RemovedQueued => {
                        notify.notify_one();
                        send(
                            &mut writer,
                            &DaemonMsg::Killed {
                                description: format!("Removed queued job {}", job_id),
                            },
                        )
                        .await?;
                    }
                    KillJobOutcome::SignaledRunning => {
                        send(
                            &mut writer,
                            &DaemonMsg::Killed {
                                description: format!("Kill requested for running job {}", job_id),
                            },
                        )
                        .await?;
                    }
                    KillJobOutcome::SignaledExternal => {
                        send(
                            &mut writer,
                            &DaemonMsg::Killed {
                                description: format!(
                                    "Kill requested for adopted external cargo job {}",
                                    job_id
                                ),
                            },
                        )
                        .await?;
                    }
                    KillJobOutcome::AlreadyRequested => {
                        send(
                            &mut writer,
                            &DaemonMsg::Killed {
                                description: format!("Kill already requested for job {}", job_id),
                            },
                        )
                        .await?;
                    }
                    KillJobOutcome::Ambiguous => {
                        send(
                            &mut writer,
                            &DaemonMsg::Error {
                                message: format!(
                                    "Job prefix '{}' is ambiguous; use more characters",
                                    job_id
                                ),
                            },
                        )
                        .await?;
                    }
                    KillJobOutcome::NotFound => {
                        send(
                            &mut writer,
                            &DaemonMsg::Error {
                                message: format!("Job '{}' not found", job_id),
                            },
                        )
                        .await?;
                    }
                }
            }

            // ── Kill entire project ───────────────────────────────────────────
            ClientMsg::KillProject { project_dir } => {
                let mut s = state.lock().await;
                let (removed_queued, killed_running) = s.request_kill_project(&project_dir);
                let total = removed_queued + killed_running;
                drop(s);

                if total > 0 {
                    notify.notify_one();
                }

                send(
                    &mut writer,
                    &DaemonMsg::Killed {
                        description: format!(
                            "Killed {} job(s) for {} ({} running, {} queued)",
                            total, project_dir, killed_running, removed_queued
                        ),
                    },
                )
                .await?;
            }

            // ── Config: set project priority ──────────────────────────────────
            ClientMsg::SetProjectPriority {
                project_dir,
                priority,
            } => {
                let mut s = state.lock().await;
                match s.config.set_project_priority(&project_dir, priority) {
                    Ok(_) => {
                        send(
                            &mut writer,
                            &DaemonMsg::ConfigUpdated {
                                message: format!(
                                    "Set default priority for '{}' to {:?}",
                                    project_dir, priority
                                ),
                            },
                        )
                        .await?
                    }
                    Err(e) => {
                        send(
                            &mut writer,
                            &DaemonMsg::Error {
                                message: format!("Config save failed: {}", e),
                            },
                        )
                        .await?
                    }
                }
            }

            // ── Config: set project alias ─────────────────────────────────────
            ClientMsg::SetProjectAlias { project_dir, alias } => {
                let mut s = state.lock().await;
                match s.config.set_project_alias(&project_dir, &alias) {
                    Ok(_) => {
                        send(
                            &mut writer,
                            &DaemonMsg::ConfigUpdated {
                                message: format!("Alias for '{}' set to '{}'", project_dir, alias),
                            },
                        )
                        .await?
                    }
                    Err(e) => {
                        send(
                            &mut writer,
                            &DaemonMsg::Error {
                                message: format!("Config save failed: {}", e),
                            },
                        )
                        .await?
                    }
                }
            }

            // ── Config: set project child_jobs ────────────────────────────────
            ClientMsg::SetProjectChildJobs {
                project_dir,
                child_jobs,
            } => {
                let mut s = state.lock().await;
                match s.config.set_project_child_jobs(&project_dir, child_jobs) {
                    Ok(_) => {
                        send(
                            &mut writer,
                            &DaemonMsg::ConfigUpdated {
                                message: format!(
                                    "child_jobs for '{}' set to {}",
                                    project_dir, child_jobs
                                ),
                            },
                        )
                        .await?
                    }
                    Err(e) => {
                        send(
                            &mut writer,
                            &DaemonMsg::Error {
                                message: format!("Config save failed: {}", e),
                            },
                        )
                        .await?
                    }
                }
            }

            // ── Config: set slot count ────────────────────────────────────────
            ClientMsg::SetSlots { slots } => {
                let mut s = state.lock().await;
                match s.config.set_slots(slots) {
                    Ok(_) => {
                        let effective_slots = s.config.slots;
                        drop(s);
                        notify.notify_one();
                        send(
                            &mut writer,
                            &DaemonMsg::ConfigUpdated {
                                message: format!(
                                    "Slots set to {} (effective immediately)",
                                    slot_limit_label(effective_slots),
                                ),
                            },
                        )
                        .await?
                    }
                    Err(e) => {
                        send(
                            &mut writer,
                            &DaemonMsg::Error {
                                message: format!("Config save failed: {}", e),
                            },
                        )
                        .await?
                    }
                }
            }

            // ── Config: set passive herding options ──────────────────────────
            ClientMsg::SetHerdConfig {
                herd_unmanaged,
                herd_ram_pause_pct,
                herd_ram_resume_pct,
                herd_scan_ms,
                herd_max_active,
            } => {
                let mut s = state.lock().await;
                match s.config.set_herd_config(
                    herd_unmanaged,
                    herd_ram_pause_pct,
                    herd_ram_resume_pct,
                    herd_scan_ms,
                    herd_max_active,
                ) {
                    Ok(_) => {
                        let message = format_herd_config(&s.config);
                        drop(s);
                        notify.notify_one();
                        send(&mut writer, &DaemonMsg::ConfigUpdated { message }).await?
                    }
                    Err(e) => {
                        send(
                            &mut writer,
                            &DaemonMsg::Error {
                                message: format!("Config save failed: {}", e),
                            },
                        )
                        .await?
                    }
                }
            }

            // ── Status ────────────────────────────────────────────────────────
            ClientMsg::Status => {
                let report = state.lock().await.status_report();
                send(&mut writer, &DaemonMsg::StatusReport { report }).await?;
            }

            // ── Get config ────────────────────────────────────────────────────
            ClientMsg::GetConfig => {
                let s = state.lock().await;
                let toml = toml::to_string_pretty(&s.config).unwrap_or_default();
                drop(s);
                send(&mut writer, &DaemonMsg::ConfigText { toml }).await?;
            }

            // ── Shutdown ──────────────────────────────────────────────────────
            ClientMsg::Shutdown => {
                send(&mut writer, &DaemonMsg::ShuttingDown).await?;
                #[cfg(unix)]
                {
                    let _ = std::fs::remove_file(socket_path());
                }
                info!("Daemon shutting down on client request");
                std::process::exit(0);
            }
        }
    }

    Ok(())
}

// ─────────────────────────── Helper ──────────────────────────────────────────

async fn send<W: tokio::io::AsyncWrite + Unpin>(writer: &mut W, msg: &DaemonMsg) -> Result<()> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn cancel_queued_attached_job(
    state: &Arc<Mutex<SharedState>>,
    notify: &Arc<Notify>,
    job_id: &str,
) {
    // Attached clients (cargo shim) drop the socket on Ctrl+C / hangup.
    // Cancel if still queued; if already running, signal kill so the build
    // does not keep burning CPU after the caller is gone.
    let mut touched = false;
    {
        let mut s = state.lock().await;
        if s.queue.remove(job_id).is_some() {
            touched = true;
        } else if matches!(
            s.request_kill_job(job_id),
            KillJobOutcome::SignaledRunning | KillJobOutcome::AlreadyRequested
        ) {
            touched = true;
        }
    }

    if touched {
        notify.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queued_job(id: &str) -> QueuedJob {
        QueuedJob {
            job_id: id.to_string(),
            project_dir: "H:\\project".to_string(),
            alias: "project".to_string(),
            args: vec!["check".to_string()],
            priority: crate::config::Priority::Normal,
            queued_at: Utc::now(),
            child_jobs: 2,
            env: None,
            attached_tx: None,
        }
    }

    #[test]
    fn the_scheduler_is_dormant_without_calls_or_herd() {
        let idle = wake_plan(0, 0, false, 250);
        assert_eq!(
            idle,
            WakePlan {
                measure_calls: false,
                herd: false,
                next_wake: IDLE_SAMPLE_INTERVAL,
            }
        );
    }

    #[test]
    fn a_queued_call_keeps_the_interval_but_needs_no_process_scan() {
        let queued = wake_plan(2, 0, false, 1000);
        assert!(!queued.measure_calls && !queued.herd);
        assert_eq!(queued.next_wake, Duration::from_millis(1000));
    }

    #[test]
    fn running_calls_are_measured_and_herd_mode_stays_awake() {
        let running = wake_plan(0, 1, false, 250);
        assert!(running.measure_calls && !running.herd);
        assert_eq!(running.next_wake, Duration::from_millis(250));

        let herd = wake_plan(0, 0, true, 50);
        assert!(herd.herd && !herd.measure_calls);
        assert_eq!(
            herd.next_wake,
            Duration::from_millis(100),
            "floor of 100 ms"
        );
    }

    #[test]
    fn a_state_with_a_started_call_is_awake() {
        let mut state = quiet_state(GlobalConfig::default());
        assert_eq!(state.wake_plan().next_wake, IDLE_SAMPLE_INTERVAL);
        state.queue.push(queued_job("a"));
        assert_eq!(
            state.wake_plan().next_wake,
            Duration::from_millis(state.config.herd_scan_ms.max(100))
        );
        let _launch = started(&mut state);
        assert!(state.wake_plan().measure_calls);
    }

    #[test]
    fn zero_slots_means_unlimited_daemon_scheduling_slots() {
        let mut config = GlobalConfig::default();
        config.slots = 0;
        config.max_cpu_pct = 100.0;
        config.max_ram_pct = 100.0;

        let mut state = SharedState::new(config);
        state.active = 512;

        assert!(state.can_start_another());
    }

    #[test]
    fn positive_slots_still_cap_daemon_scheduling() {
        let mut config = GlobalConfig::default();
        config.slots = 4;
        config.max_cpu_pct = 100.0;
        config.max_ram_pct = 100.0;

        let mut state = SharedState::new(config);
        state.active = 4;

        assert!(!state.can_start_another());
    }

    #[test]
    fn status_report_updates_running_elapsed_time() {
        let mut config = GlobalConfig::default();
        config.herd_unmanaged = false; // don't scan live processes in unit tests
        let mut state = SharedState::new(config);
        let (kill_tx, _kill_rx) = tokio::sync::oneshot::channel::<()>();

        state.running.insert(
            "job-1".to_string(),
            RunningEntry {
                job: RunningJob {
                    job_id: "job-1".to_string(),
                    project_dir: "H:\\project".to_string(),
                    alias: "project".to_string(),
                    args: vec!["check".to_string()],
                    pid: 123,
                    source: RunningJobSource::Sheppard,
                    started_at: Utc::now() - chrono::Duration::milliseconds(1250),
                    elapsed_ms: 0,
                    grant: None,
                },
                kill_tx: Some(kill_tx),
            },
        );

        let report = state.status_report();

        let managed = report
            .running
            .iter()
            .find(|job| job.job_id == "job-1")
            .expect("managed job should remain in the status snapshot");
        assert!(managed.elapsed_ms >= 1000);
    }

    #[test]
    fn kill_request_for_running_job_does_not_decrement_active_slot() {
        let mut state = SharedState::new(GlobalConfig::default());
        let (kill_tx, _kill_rx) = tokio::sync::oneshot::channel::<()>();

        state.active = 1;
        state.running.insert(
            "job-1".to_string(),
            RunningEntry {
                job: RunningJob {
                    job_id: "job-1".to_string(),
                    project_dir: "H:\\project".to_string(),
                    alias: "project".to_string(),
                    args: vec!["check".to_string()],
                    pid: 123,
                    source: RunningJobSource::Sheppard,
                    started_at: Utc::now(),
                    elapsed_ms: 0,
                    grant: None,
                },
                kill_tx: Some(kill_tx),
            },
        );

        assert!(matches!(
            state.request_kill_job("job-1"),
            KillJobOutcome::SignaledRunning
        ));
        assert_eq!(state.active, 1);
        assert!(state.running.contains_key("job-1"));
        assert!(matches!(
            state.request_kill_job("job-1"),
            KillJobOutcome::AlreadyRequested
        ));
    }

    #[test]
    fn queued_job_operations_accept_unique_prefixes() {
        let mut state = SharedState::new(GlobalConfig::default());
        let full_id = "12345678-aaaa-bbbb-cccc-123456789abc";
        state.queue.push(queued_job(full_id));

        match state.set_queued_job_priority("12345678", crate::config::Priority::High) {
            SetPriorityOutcome::Changed { job_id, .. } => assert_eq!(job_id, full_id),
            _ => panic!("unique prefix should reprioritize queued job"),
        }

        match state.cancel_queued_job("12345678") {
            CancelJobOutcome::Cancelled(job_id) => assert_eq!(job_id, full_id),
            _ => panic!("unique prefix should cancel queued job"),
        }
    }

    fn call(id: &str, line: &str, env: &[(&str, &str)]) -> QueuedJob {
        let mut job = queued_job(id);
        job.args = line.split_whitespace().map(str::to_string).collect();
        job.env = Some(
            env.iter()
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect(),
        );
        job.queued_at = Utc::now();
        job
    }

    fn quiet_state(config: GlobalConfig) -> SharedState {
        let mut config = config;
        config.herd_unmanaged = false;
        config.max_cpu_pct = 100.0;
        config.max_ram_pct = 100.0;
        let mut state = SharedState::new(config);
        state.cpus = 32;
        state.machine_load = Some(0.0);
        state
    }

    fn started(state: &mut SharedState) -> Launch {
        let (kind, grant, forced) = state
            .head_decision()
            .expect("a queued job")
            .expect("the head starts");
        state.launch_head(kind, grant, forced).expect("launched")
    }

    #[test]
    fn without_a_load_target_tests_keep_their_threads_and_compiles_get_child_jobs() {
        let mut state = quiet_state(GlobalConfig::default());
        state.queue.push(call(
            "a",
            "nextest run -j 25 --build-jobs 32",
            &[("NEXTEST_TEST_THREADS", "25")],
        ));
        let launch = started(&mut state);
        assert_eq!(launch.limits.jobs, 2);
        assert_eq!(launch.limits.test_threads, None);
        assert_eq!(
            launch.args.join(" "),
            "nextest run -j 25 --build-jobs 2",
            "an explicit compile-job option no longer beats child_jobs"
        );
        // no settling pause without a load target
        state.queue.push(call("b", "build", &[]));
        assert!(matches!(state.head_decision(), Some(Ok(_))));
    }

    #[test]
    fn a_fixed_test_limit_applies_without_a_load_target() {
        let mut state = quiet_state(GlobalConfig {
            test_threads: Some(4),
            ..GlobalConfig::default()
        });
        state
            .queue
            .push(call("a", "nextest run", &[("NEXTEST_TEST_THREADS", "25")]));
        let launch = started(&mut state);
        assert_eq!(launch.limits.test_threads, Some(4));
        assert_eq!(launch.limits.test_thread_vars, &["NEXTEST_TEST_THREADS"]);
        state
            .queue
            .push(call("b", "test -- --test-threads 16", &[]));
        let launch = started(&mut state);
        assert_eq!(launch.args.join(" "), "test -- --test-threads 4");
        assert_eq!(launch.limits.test_thread_vars, &["RUST_TEST_THREADS"]);
    }

    #[test]
    fn with_a_load_target_calls_are_sized_from_the_budget_and_spaced() {
        let mut state = quiet_state(GlobalConfig {
            target_cpu_pct: Some(80.0),
            max_threads: Some(12),
            test_threads: Some(6),
            ..GlobalConfig::default()
        });
        state.queue.push(call(
            "a",
            "nextest run -j 25",
            &[("NEXTEST_TEST_THREADS", "25")],
        ));
        state.queue.push(call("b", "build", &[]));
        let launch = started(&mut state);
        assert_eq!(launch.limits.jobs, 12);
        assert_eq!(launch.limits.test_threads, Some(6));
        assert_eq!(launch.args.join(" "), "nextest run -j 6");

        // the next call waits for the settling time, and says so
        match state.head_decision() {
            Some(Err(reason)) => assert!(reason.contains("settling"), "{reason}"),
            _ => panic!("the second call must wait"),
        }
        // settled: it gets what is left of the 25.6-thread budget (12 booked)
        state.last_start = Some(Instant::now() - Duration::from_secs(10));
        if let Some(call) = state.loads.get_mut("a") {
            call.started = Instant::now() - Duration::from_secs(10);
        }
        let launch = started(&mut state);
        assert_eq!(launch.limits.jobs, 12);
        state.last_start = Some(Instant::now() - Duration::from_secs(10));
        for call in state.loads.values_mut() {
            call.started = Instant::now() - Duration::from_secs(10);
        }
        // 24 of 25.6 booked: a third call waits for at least `min_threads` (2)
        state.queue.push(call("c", "check", &[]));
        assert!(matches!(state.head_decision(), Some(Err(_))));
        let report = state.status_report();
        assert_eq!(report.budget.as_ref().map(|b| b.free_threads), Some(1));
        let running = report
            .running
            .iter()
            .find(|job| job.job_id == "a")
            .and_then(|job| job.grant.clone())
            .expect("a grant is reported");
        assert_eq!(running.test_threads, Some(6));
        assert_eq!(running.charge, Some(12.0));
    }

    #[test]
    fn ambiguous_job_prefixes_are_rejected() {
        let mut state = SharedState::new(GlobalConfig::default());
        state
            .queue
            .push(queued_job("12345678-aaaa-bbbb-cccc-123456789abc"));
        state
            .queue
            .push(queued_job("12345678-dddd-eeee-ffff-123456789abc"));

        assert!(matches!(
            state.set_queued_job_priority("12345678", crate::config::Priority::High),
            SetPriorityOutcome::Ambiguous
        ));
        assert!(matches!(
            state.cancel_queued_job("12345678"),
            CancelJobOutcome::Ambiguous
        ));
        assert!(matches!(
            state.request_kill_job("12345678"),
            KillJobOutcome::Ambiguous
        ));
    }
}
