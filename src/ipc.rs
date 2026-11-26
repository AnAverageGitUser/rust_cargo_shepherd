//! IPC protocol: newline-delimited JSON over a local transport.
//!
//! - Unix: domain socket (prefer `$XDG_RUNTIME_DIR`, fall back to `/tmp`)
//! - Windows: named pipe `\\.\pipe\cargo-shepherd`

use crate::config::Priority;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::path::PathBuf;

/// Unix domain socket path for the daemon.
///
/// Prefer the per-user runtime directory so multiple users (and sandboxes)
/// do not collide on a world-writable `/tmp` socket. `SHEPHERD_SOCKET` names another
/// path (for trying a second daemon beside the installed one).
#[cfg(unix)]
pub fn socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("SHEPHERD_SOCKET").filter(|p| !p.is_empty()) {
        return PathBuf::from(path);
    }
    if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR") {
        if !runtime.trim().is_empty() {
            return PathBuf::from(runtime).join("cargo-shepherd.sock");
        }
    }
    PathBuf::from("/tmp/cargo-shepherd.sock")
}

/// Windows named pipe name; `SHEPHERD_PIPE` names another one (for trying a second
/// daemon beside the installed one: daemon, shim and CLI must all see the same value).
#[cfg(windows)]
pub fn pipe_name() -> String {
    match std::env::var("SHEPHERD_PIPE") {
        Ok(name) if !name.trim().is_empty() => {
            if name.starts_with(r"\\") {
                name
            } else {
                format!(r"\\.\pipe\{name}")
            }
        }
        _ => r"\\.\pipe\cargo-shepherd".to_string(),
    }
}

/// A caller's environment variables as name and value pairs, sent with a job so the
/// cargo process sees what the caller's shell set (`RUST_LOG=debug cargo test`).
pub type CallerEnv = Vec<(String, String)>;

/// The environment of this process in the form a job carries it: every variable with
/// a usable name (Windows keeps per-drive entries named like `=C:`, which cannot be
/// set on a child and are left out). A name or value that is not valid Unicode is
/// converted lossily.
pub fn caller_env() -> CallerEnv {
    std::env::vars_os()
        .map(|(name, value)| {
            (
                name.to_string_lossy().to_string(),
                value.to_string_lossy().to_string(),
            )
        })
        .filter(|(name, _)| !name.is_empty() && !name.contains('='))
        .collect()
}

/// Client → Daemon
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// Fire-and-forget: queue a cargo command, return once accepted.
    Run {
        job_id: String,
        project_dir: String,
        args: Vec<String>,
        /// Override project default priority. `None` = use config.
        priority: Option<Priority>,
        /// The caller's environment for the cargo process. `None` (also from an older
        /// client) = the daemon's own environment.
        #[serde(default)]
        env: Option<CallerEnv>,
    },

    /// Keep the connection open until the job finishes. Used by the `cargo`
    /// shim so callers get stdout/stderr and the real exit code.
    RunAttached {
        job_id: String,
        project_dir: String,
        args: Vec<String>,
        priority: Option<Priority>,
        /// The caller's environment for the cargo process. `None` (also from an older
        /// shim) = the daemon's own environment.
        #[serde(default)]
        env: Option<CallerEnv>,
    },

    SetJobPriority {
        job_id: String,
        new_priority: Priority,
    },

    CancelJob {
        job_id: String,
    },

    KillProject {
        project_dir: String,
    },

    KillJob {
        job_id: String,
    },

    SetProjectPriority {
        project_dir: String,
        priority: Priority,
    },

    SetProjectAlias {
        project_dir: String,
        alias: String,
    },

    SetSlots {
        slots: usize,
    },

    SetProjectChildJobs {
        project_dir: String,
        child_jobs: usize,
    },

    /// Any `None` field leaves that setting unchanged.
    SetHerdConfig {
        herd_unmanaged: Option<bool>,
        herd_ram_pause_pct: Option<f64>,
        herd_ram_resume_pct: Option<f64>,
        herd_scan_ms: Option<u64>,
        herd_max_active: Option<usize>,
    },

    Status,
    GetConfig,
    Shutdown,
}

/// Daemon → Client
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonMsg {
    Queued {
        job_id: String,
        position: usize,
    },

    Started {
        job_id: String,
        pid: u32,
    },

    Finished {
        job_id: String,
        exit_code: i32,
        duration_ms: u64,
    },

    CargoOutput {
        job_id: String,
        stream: CargoOutputStream,
        line: String,
    },

    Killed {
        description: String,
    },

    PriorityChanged {
        job_id: String,
        new_priority: Priority,
        new_position: usize,
    },

    StatusReport {
        report: StatusReport,
    },

    ConfigText {
        toml: String,
    },

    ConfigUpdated {
        message: String,
    },

    Error {
        message: String,
    },

    ShuttingDown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusReport {
    pub running: Vec<RunningJob>,
    pub queued: Vec<QueuedJobSnapshot>,
    pub slots_total: usize,
    pub slots_active: usize,
    pub cpu_pct: f32,
    pub ram_pct: f64,
    pub herd_unmanaged: bool,
    pub herd_ram_pause_pct: f64,
    pub herd_ram_resume_pct: f64,
    pub herd_scan_ms: u64,
    pub herd_max_active: usize,
    pub herd_active_external: usize,
    pub herd_held_external: usize,
    /// The load target's budget; `None` without a load target (or from an older daemon).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetReport>,
}

/// The thread budget of the load target at the time of a status report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BudgetReport {
    pub target_cpu_pct: f32,
    pub cpus: usize,
    /// `target_cpu_pct` of `cpus`, in threads.
    pub budget_threads: f32,
    /// Threads booked by the running managed calls.
    pub booked_threads: f32,
    /// Measured machine load in threads, plus what settling calls do not show yet.
    pub load_threads: f32,
    /// Whole threads free for a new call.
    pub free_threads: usize,
}

/// What a running managed call was given.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrantReport {
    /// Kind of call (`build`, `test`, `nextest-run`, `run`, ...).
    pub kind: String,
    /// Compile jobs (`CARGO_BUILD_JOBS`, `-j`).
    pub jobs: usize,
    /// Test threads, when limited.
    #[serde(default)]
    pub test_threads: Option<usize>,
    /// Threads booked for it in the load target's budget (`None` without one).
    #[serde(default)]
    pub charge: Option<f32>,
    /// Measured CPU use of its process tree, in threads.
    #[serde(default)]
    pub measured_threads: Option<f32>,
    /// Started after the bounded wait, with the minimum.
    #[serde(default)]
    pub forced: bool,
}

impl StatusReport {
    /// Empty report used as the TUI default before the first successful poll.
    pub fn empty() -> Self {
        Self {
            running: Vec::new(),
            queued: Vec::new(),
            slots_total: 0,
            slots_active: 0,
            cpu_pct: 0.0,
            ram_pct: 0.0,
            herd_unmanaged: false,
            herd_ram_pause_pct: 75.0,
            herd_ram_resume_pct: 70.0,
            herd_scan_ms: 250,
            herd_max_active: 1,
            herd_active_external: 0,
            herd_held_external: 0,
            budget: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningJob {
    pub job_id: String,
    pub project_dir: String,
    pub alias: String,
    pub args: Vec<String>,
    pub pid: u32,
    pub source: RunningJobSource,
    pub started_at: DateTime<Utc>,
    /// Computed by the daemon at snapshot time.
    pub elapsed_ms: u64,
    /// What a managed call was given; `None` for adopted external processes and from
    /// an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<GrantReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunningJobSource {
    Sheppard,
    ExternalCargo,
    ExternalRust,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedJobSource {
    Sheppard,
    SuspendedExternalRust,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CargoOutputStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedJobSnapshot {
    pub job_id: String,
    pub project_dir: String,
    pub alias: String,
    pub args: Vec<String>,
    pub priority: Priority,
    pub queued_at: DateTime<Utc>,
    #[serde(default = "default_queue_source")]
    pub source: QueuedJobSource,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub child_count: usize,
    #[serde(default)]
    pub reason: Option<String>,
    /// 0 = next to run.
    pub position: usize,
}

fn default_queue_source() -> QueuedJobSource {
    QueuedJobSource::Sheppard
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_from_an_older_client_has_no_environment() {
        let line = r#"{"type":"run_attached","job_id":"j","project_dir":"/p","args":["check"],"priority":null}"#;
        let msg: ClientMsg = serde_json::from_str(line).expect("the older form parses");
        match msg {
            ClientMsg::RunAttached { env, args, .. } => {
                assert_eq!(env, None);
                assert_eq!(args, vec!["check".to_string()]);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn a_job_carries_its_environment_through_the_wire_form() {
        let env = vec![
            ("RUST_LOG".to_string(), "debug".to_string()),
            (
                "MULTI".to_string(),
                "line one\nline \"two\" = x".to_string(),
            ),
        ];
        let msg = ClientMsg::RunAttached {
            job_id: "j".to_string(),
            project_dir: "/p".to_string(),
            args: vec!["test".to_string()],
            priority: None,
            env: Some(env.clone()),
        };
        let line = serde_json::to_string(&msg).expect("serializes");
        assert!(!line.contains('\n'), "one message stays one line");
        match serde_json::from_str::<ClientMsg>(&line).expect("parses") {
            ClientMsg::RunAttached { env: back, .. } => assert_eq!(back, Some(env)),
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn a_status_report_of_an_older_daemon_still_parses() {
        let line = r#"{"type":"status_report","report":{"running":[{"job_id":"j","project_dir":"/p","alias":"p","args":["check"],"pid":1,"source":"sheppard","started_at":"2026-01-01T00:00:00Z","elapsed_ms":5}],"queued":[],"slots_total":0,"slots_active":1,"cpu_pct":1.0,"ram_pct":2.0,"herd_unmanaged":false,"herd_ram_pause_pct":75.0,"herd_ram_resume_pct":70.0,"herd_scan_ms":250,"herd_max_active":1,"herd_active_external":0,"herd_held_external":0}}"#;
        match serde_json::from_str::<DaemonMsg>(line).expect("the older form parses") {
            DaemonMsg::StatusReport { report } => {
                assert!(report.budget.is_none());
                assert!(report.running[0].grant.is_none());
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn the_caller_s_environment_has_only_usable_names() {
        let env = caller_env();
        assert!(!env.is_empty());
        assert!(env
            .iter()
            .all(|(name, _)| !name.is_empty() && !name.contains('=')));
    }
}
