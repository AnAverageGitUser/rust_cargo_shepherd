//! Persistent configuration for cargo-shepherd.
//!
//! Platform paths:
//! - Windows: `%APPDATA%\shepherd\config.toml`
//! - macOS: `~/Library/Application Support/shepherd/config.toml`
//! - Linux: `~/.config/shepherd/config.toml`

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

// ─────────────────────────── Priority ────────────────────────────────────────

/// Five levels so there's room to be meaningful about ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Background = 0, // only starts when no managed/herded builds are active
    Low = 1,
    Normal = 2, // default
    High = 3,
    Critical = 4, // jumps every other job — use for cargo run
}

impl Priority {
    pub fn from_u8(n: u8) -> Self {
        match n {
            0 => Priority::Background,
            1 => Priority::Low,
            3 => Priority::High,
            4 => Priority::Critical,
            _ => Priority::Normal,
        }
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn label(self) -> &'static str {
        match self {
            Priority::Background => "BG",
            Priority::Low => "LOW",
            Priority::Normal => "NORM",
            Priority::High => "HIGH",
            Priority::Critical => "CRIT",
        }
    }

    pub fn raised(self) -> Self {
        Priority::from_u8((self.as_u8() + 1).min(4))
    }

    pub fn lowered(self) -> Self {
        Priority::from_u8(self.as_u8().saturating_sub(1))
    }
}

impl Default for Priority {
    fn default() -> Self {
        Priority::Normal
    }
}

impl std::fmt::Display for Priority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.label())
    }
}

impl std::str::FromStr for Priority {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "background" | "bg" | "0" => Ok(Priority::Background),
            "low" | "l" | "1" => Ok(Priority::Low),
            "normal" | "n" | "2" => Ok(Priority::Normal),
            "high" | "h" | "3" => Ok(Priority::High),
            "critical" | "crit" | "c" | "4" => Ok(Priority::Critical),
            other => Err(format!(
                "Unknown priority '{other}'. Valid: background, low, normal, high, critical"
            )),
        }
    }
}

// ─────────────────────────── Per-project settings ────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectConfig {
    /// Absolute, canonicalized path to the project root (Cargo.toml directory).
    pub path: String,

    /// Short display name shown in the TUI and status output.
    /// Defaults to the directory name if not set.
    pub alias: Option<String>,

    /// Default priority for all builds from this project.
    #[serde(default)]
    pub priority: Priority,

    /// Override the global `child_jobs` setting just for this project.
    /// Useful if one project is huge and you want to give it more threads.
    pub child_jobs: Option<usize>,
}

impl ProjectConfig {
    pub fn display_name(&self) -> String {
        self.alias.clone().unwrap_or_else(|| {
            PathBuf::from(&self.path)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| self.path.clone())
        })
    }
}

// ─────────────────────────── Global config ───────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalConfig {
    /// How many cargo builds can run simultaneously.
    /// 0 means unlimited job-level concurrency; resource gates still apply.
    pub slots: usize,

    /// Halt scheduling new jobs if CPU exceeds this percentage.
    pub max_cpu_pct: f32,

    /// Halt scheduling new jobs if RAM exceeds this percentage.
    pub max_ram_pct: f64,

    /// CARGO_BUILD_JOBS for child cargo processes (rustc thread count).
    /// Default: 2 — shepherd controls JOB concurrency; this controls THREAD concurrency per job.
    pub child_jobs: usize,

    /// When true and `sccache` is on PATH, set RUSTC_WRAPPER=sccache for managed jobs.
    #[serde(default = "default_use_sccache")]
    pub use_sccache: bool,

    /// Log level passed to RUST_LOG. Default: "info"
    pub log_level: String,

    /// How often the TUI polls the daemon for updates (milliseconds).
    pub ui_refresh_ms: u64,

    /// Passively herd unmanaged Rust build processes launched outside Sheppard.
    #[serde(default = "default_herd_unmanaged")]
    pub herd_unmanaged: bool,

    /// Suspend newly detected unmanaged Rust work once RAM reaches this percent.
    #[serde(default = "default_herd_ram_pause_pct")]
    pub herd_ram_pause_pct: f64,

    /// Resume suspended unmanaged Rust work once RAM falls below this percent.
    #[serde(default = "default_herd_ram_resume_pct")]
    pub herd_ram_resume_pct: f64,

    /// How often the daemon scans for unmanaged Rust process trees.
    #[serde(default = "default_herd_scan_ms")]
    pub herd_scan_ms: u64,

    /// Max unmanaged Rust process trees allowed to run at once.
    #[serde(default = "default_herd_max_active")]
    pub herd_max_active: usize,

    /// Cargo subcommands the shim runs directly, without the daemon: no queue, no
    /// resource gate, no `CARGO_BUILD_JOBS`, and with the caller's environment and
    /// terminal. Meant for quick tools behind cargo aliases (`cargo refs`), which must
    /// not wait behind builds. Matched against the subcommand as typed, so an alias is
    /// named by its alias. Default: empty.
    #[serde(default)]
    pub passthrough: Vec<String>,

    /// Send the caller's environment variables with every job, so a managed cargo call
    /// sees what the caller's shell set (`RUST_LOG=debug cargo test`). `CARGO_BUILD_JOBS`
    /// stays the daemon's. When false, cargo runs with the daemon's environment.
    #[serde(default = "default_forward_env")]
    pub forward_env: bool,

    // ── Load target (all optional; absent = the slot and gate behaviour above) ──
    /// Machine CPU load in percent the daemon steers towards. When set, new calls are
    /// started and sized from a thread budget (`target_cpu_pct` of the logical CPUs)
    /// and the measured load instead of the `max_cpu_pct` gate and a fixed
    /// `child_jobs`. Absent: no load target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_cpu_pct: Option<f32>,

    /// Load target: the fewest threads a call is started with. A call waits while not
    /// even this many are free (but see `idle_start_secs`).
    #[serde(default = "default_min_threads")]
    pub min_threads: usize,

    /// Load target: the most threads (compile jobs, test threads) one call gets.
    /// Absent: `child_jobs`. A project's `child_jobs` overrides it for that project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_threads: Option<usize>,

    /// Upper limit of test threads per call: test processes at once of
    /// `cargo nextest run`, libtest threads of `cargo test` / `cargo bench`. Without a
    /// load target this is the fixed limit (absent: tests are not limited); with one,
    /// the call's allotment is further capped by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_threads: Option<usize>,

    /// Load target: after a start, the next call waits this long, and a call this young
    /// counts with its full grant even where the load reading does not show it yet.
    #[serde(default = "default_settle_ms")]
    pub settle_ms: u64,

    /// Load target: the bounded wait. The call at the head of the queue that has waited
    /// this long (since it was queued or since the last start, whichever is later)
    /// starts with `min_threads` even when the measured load is above the target,
    /// provided nothing managed runs or the booked threads leave room for it.
    #[serde(default = "default_idle_start_secs")]
    pub idle_start_secs: u64,

    /// Load target: subcommands charged by their measured use once settled, instead of
    /// their full grant; for long calls that are mostly idle (`cargo run` of a server).
    #[serde(default = "default_measured_charge")]
    pub measured_charge: Vec<String>,

    /// Thread-pool variables of the programs and tests themselves, set on every managed
    /// call to at most the given number (a caller's lower positive value is kept), for
    /// example `RAYON_NUM_THREADS = 2`. Only what is listed is set. Default: none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pool_threads: BTreeMap<String, usize>,

    /// Per-project overrides. Matched by canonicalized path prefix.
    #[serde(default)]
    pub projects: Vec<ProjectConfig>,
}

fn default_forward_env() -> bool {
    true
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            slots: 0,
            max_cpu_pct: 80.0,
            max_ram_pct: 85.0,
            child_jobs: 2,
            use_sccache: true,
            log_level: "info".into(),
            ui_refresh_ms: 500,
            herd_unmanaged: true,
            herd_ram_pause_pct: 75.0,
            herd_ram_resume_pct: 70.0,
            herd_scan_ms: 250,
            herd_max_active: 1,
            passthrough: Vec::new(),
            forward_env: default_forward_env(),
            target_cpu_pct: None,
            min_threads: default_min_threads(),
            max_threads: None,
            test_threads: None,
            settle_ms: default_settle_ms(),
            idle_start_secs: default_idle_start_secs(),
            measured_charge: default_measured_charge(),
            pool_threads: BTreeMap::new(),
            projects: Vec::new(),
        }
    }
}

fn default_min_threads() -> usize {
    2
}

fn default_settle_ms() -> u64 {
    3000
}

fn default_idle_start_secs() -> u64 {
    20
}

fn default_measured_charge() -> Vec<String> {
    vec!["run".to_string(), "r".to_string()]
}

impl GlobalConfig {
    // ── Path helpers ──────────────────────────────────────────────────────────

    /// Platform-correct path to the config file; `SHEPHERD_CONFIG` names another one
    /// (for trying a second daemon beside the installed one).
    pub fn config_path() -> Result<PathBuf> {
        if let Some(path) = std::env::var_os("SHEPHERD_CONFIG").filter(|p| !p.is_empty()) {
            return Ok(PathBuf::from(path));
        }
        let base = dirs::config_dir().context("Cannot determine config directory for this OS")?;
        Ok(base.join("shepherd").join("config.toml"))
    }

    // ── Load / Save ───────────────────────────────────────────────────────────

    /// Load config from disk, creating a default one if none exists.
    pub fn load() -> Result<Self> {
        let path = Self::config_path()?;

        if !path.exists() {
            let default = Self::default();
            default.save()?;
            return Ok(default);
        }

        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("Cannot read config: {}", path.display()))?;

        let mut config: Self = toml::from_str(&raw)
            .with_context(|| format!("Invalid config at {}: check TOML syntax", path.display()))?;
        config.normalize_loaded_values();
        Ok(config)
    }

    /// Write config to disk, creating parent directories as needed.
    pub fn save(&self) -> Result<()> {
        let path = Self::config_path()?;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Cannot create config dir: {}", parent.display()))?;
        }

        let toml_str =
            toml::to_string_pretty(self).context("Failed to serialize config to TOML")?;

        std::fs::write(&path, toml_str)
            .with_context(|| format!("Cannot write config: {}", path.display()))?;

        Ok(())
    }

    // ── Passthrough ───────────────────────────────────────────────────────────

    /// Whether the shim runs the cargo call `args` (everything after `cargo`) directly
    /// instead of sending it to the daemon: its subcommand is listed in `passthrough`,
    /// or it has none (`cargo --version`, `cargo --list`), so there is nothing to
    /// coordinate.
    pub fn passes_through(&self, args: &[String]) -> bool {
        match cargo_subcommand(args) {
            Some(subcommand) => self.passthrough.iter().any(|name| name == subcommand),
            None => true,
        }
    }

    // ── Project lookup ────────────────────────────────────────────────────────

    /// Find the most specific per-project config for a given directory path.
    /// Tries exact match first, then canonicalized path-prefix matches.
    pub fn project_for(&self, project_dir: &str) -> Option<&ProjectConfig> {
        let canonical = std::fs::canonicalize(project_dir).ok()?;

        self.projects
            .iter()
            .filter_map(|project| {
                let project_path = std::fs::canonicalize(&project.path).ok()?;
                if canonical == project_path || canonical.starts_with(&project_path) {
                    Some((project, project_path.components().count()))
                } else {
                    None
                }
            })
            .max_by_key(|(_, depth)| *depth)
            .map(|(project, _)| project)
    }

    /// Priority for a given directory (falls back to Normal).
    pub fn priority_for(&self, project_dir: &str) -> Priority {
        self.project_for(project_dir)
            .map(|p| p.priority)
            .unwrap_or(Priority::Normal)
    }

    /// Display name for a given directory.
    pub fn alias_for(&self, project_dir: &str) -> String {
        self.project_for(project_dir)
            .map(|p| p.display_name())
            .unwrap_or_else(|| {
                PathBuf::from(project_dir)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| project_dir.to_string())
            })
    }

    /// child_jobs for a given directory (falls back to global).
    pub fn child_jobs_for(&self, project_dir: &str) -> usize {
        self.project_for(project_dir)
            .and_then(|p| p.child_jobs)
            .unwrap_or(self.child_jobs)
    }

    /// Load target: the most threads one call from `project_dir` gets (the project's
    /// `child_jobs`, else `max_threads`, else the global `child_jobs`).
    pub fn max_threads_for(&self, project_dir: &str) -> usize {
        self.project_for(project_dir)
            .and_then(|p| p.child_jobs)
            .or(self.max_threads)
            .unwrap_or(self.child_jobs)
            .max(1)
    }

    /// Whether `subcommand` is charged by measured use (`measured_charge`).
    pub fn is_measured_charge(&self, subcommand: Option<&str>) -> bool {
        subcommand.is_some_and(|sub| self.measured_charge.iter().any(|name| name == sub))
    }

    // ── Mutations (saved immediately) ─────────────────────────────────────────

    /// Set the default priority for a project, creating a ProjectConfig entry if needed.
    pub fn set_project_priority(&mut self, project_dir: &str, priority: Priority) -> Result<()> {
        let canonical =
            std::fs::canonicalize(project_dir).unwrap_or_else(|_| PathBuf::from(project_dir));
        let path_str = canonical.to_string_lossy().to_string();

        if let Some(p) = self.projects.iter_mut().find(|p| p.path == path_str) {
            p.priority = priority;
        } else {
            self.projects.push(ProjectConfig {
                path: path_str,
                alias: None,
                priority,
                child_jobs: None,
            });
        }

        self.save()
    }

    /// Set an alias for a project directory.
    pub fn set_project_alias(&mut self, project_dir: &str, alias: &str) -> Result<()> {
        let canonical =
            std::fs::canonicalize(project_dir).unwrap_or_else(|_| PathBuf::from(project_dir));
        let path_str = canonical.to_string_lossy().to_string();

        if let Some(p) = self.projects.iter_mut().find(|p| p.path == path_str) {
            p.alias = Some(alias.to_string());
        } else {
            self.projects.push(ProjectConfig {
                path: path_str,
                alias: Some(alias.to_string()),
                priority: Priority::Normal,
                child_jobs: None,
            });
        }

        self.save()
    }

    pub fn set_slots(&mut self, slots: usize) -> Result<()> {
        self.slots = normalize_slots(slots);
        self.save()
    }

    /// Set the per-project child_jobs (CARGO_BUILD_JOBS), creating a ProjectConfig entry if needed.
    pub fn set_project_child_jobs(&mut self, project_dir: &str, child_jobs: usize) -> Result<()> {
        if child_jobs == 0 {
            anyhow::bail!("child_jobs must be at least 1");
        }

        let canonical =
            std::fs::canonicalize(project_dir).unwrap_or_else(|_| PathBuf::from(project_dir));
        let path_str = canonical.to_string_lossy().to_string();

        if let Some(p) = self.projects.iter_mut().find(|p| p.path == path_str) {
            p.child_jobs = Some(child_jobs);
        } else {
            self.projects.push(ProjectConfig {
                path: path_str,
                alias: None,
                priority: Priority::Normal,
                child_jobs: Some(child_jobs),
            });
        }

        self.save()
    }

    pub fn set_herd_config(
        &mut self,
        herd_unmanaged: Option<bool>,
        herd_ram_pause_pct: Option<f64>,
        herd_ram_resume_pct: Option<f64>,
        herd_scan_ms: Option<u64>,
        herd_max_active: Option<usize>,
    ) -> Result<()> {
        if let Some(value) = herd_unmanaged {
            self.herd_unmanaged = value;
        }
        if let Some(value) = herd_ram_pause_pct {
            self.herd_ram_pause_pct = value;
        }
        if let Some(value) = herd_ram_resume_pct {
            self.herd_ram_resume_pct = value;
        }
        if let Some(value) = herd_scan_ms {
            self.herd_scan_ms = value;
        }
        if let Some(value) = herd_max_active {
            self.herd_max_active = value;
        }

        self.normalize_loaded_values();
        self.save()
    }

    fn normalize_loaded_values(&mut self) {
        self.slots = normalize_slots(self.slots);
        self.child_jobs = normalize_child_jobs(self.child_jobs);
        self.herd_ram_pause_pct = normalize_pct(self.herd_ram_pause_pct, 75.0);
        self.herd_ram_resume_pct = normalize_pct(self.herd_ram_resume_pct, 70.0)
            .min(self.herd_ram_pause_pct.saturating_sub_f64(1.0));
        self.herd_scan_ms = self.herd_scan_ms.max(100);
        self.herd_max_active = self.herd_max_active.max(1);
        self.target_cpu_pct = self
            .target_cpu_pct
            .filter(|pct| pct.is_finite() && *pct > 0.0)
            .map(|pct| pct.min(100.0));
        self.min_threads = self.min_threads.max(1);
        self.max_threads = self.max_threads.map(|max| max.max(1));
        self.test_threads = self.test_threads.map(|max| max.max(1));
        self.settle_ms = self.settle_ms.min(60_000);
        self.pool_threads.retain(|name, threads| {
            *threads = (*threads).max(1);
            !name.is_empty() && !name.contains('=')
        });
        for project in &mut self.projects {
            if let Some(child_jobs) = project.child_jobs {
                project.child_jobs = Some(normalize_child_jobs(child_jobs));
            }
        }
    }
}

// ─────────────────────────── Helpers ─────────────────────────────────────────

pub fn normalize_slots(slots: usize) -> usize {
    slots
}

pub fn normalize_child_jobs(child_jobs: usize) -> usize {
    child_jobs.max(1)
}

fn normalize_pct(value: f64, default: f64) -> f64 {
    if value.is_finite() && value > 0.0 && value <= 100.0 {
        value
    } else {
        default
    }
}

trait SaturatingSubF64 {
    fn saturating_sub_f64(self, rhs: f64) -> f64;
}

impl SaturatingSubF64 for f64 {
    fn saturating_sub_f64(self, rhs: f64) -> f64 {
        (self - rhs).max(0.0)
    }
}

fn default_use_sccache() -> bool {
    true
}

fn default_herd_unmanaged() -> bool {
    true
}

fn default_herd_ram_pause_pct() -> f64 {
    75.0
}

fn default_herd_ram_resume_pct() -> f64 {
    70.0
}

fn default_herd_scan_ms() -> u64 {
    250
}

fn default_herd_max_active() -> usize {
    1
}

/// Cargo's own options that take their value as the next argument and may stand
/// before the subcommand (`cargo --color never build`).
const CARGO_OPTIONS_WITH_VALUE: [&str; 5] = ["--color", "--config", "-Z", "-C", "--explain"];

/// The subcommand of a cargo call, given everything after `cargo`: the first argument
/// that is neither a toolchain (`+nightly`), an option, nor an option's value. `None`
/// when the call has no subcommand (`cargo --version`, `cargo -V`, `cargo --list`,
/// a bare `cargo`).
pub fn cargo_subcommand(args: &[String]) -> Option<&str> {
    cargo_subcommand_index(args).map(|index| args[index].as_str())
}

/// Index of the subcommand in `args` (see [`cargo_subcommand`]).
pub fn cargo_subcommand_index(args: &[String]) -> Option<usize> {
    let mut index = 0;
    if args.first().is_some_and(|first| first.starts_with('+')) {
        index = 1;
    }
    while let Some(arg) = args.get(index) {
        if CARGO_OPTIONS_WITH_VALUE.contains(&arg.as_str()) {
            index += 2;
        } else if !arg.starts_with('-') {
            return Some(index);
        } else {
            index += 1;
        }
    }
    None
}

pub fn slot_limit_label(slots: usize) -> String {
    if slots == 0 {
        "unlimited".to_string()
    } else {
        slots.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_slots_are_unlimited() {
        assert_eq!(GlobalConfig::default().slots, 0);
    }

    #[test]
    fn normalize_slots_keeps_zero_as_unlimited() {
        assert_eq!(normalize_slots(0), 0);
        assert_eq!(normalize_slots(1), 1);
        assert_eq!(normalize_slots(8), 8);
    }

    #[test]
    fn normalize_child_jobs_keeps_cargo_thread_count_positive() {
        assert_eq!(normalize_child_jobs(0), 1);
        assert_eq!(normalize_child_jobs(4), 4);
    }

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn cargo_subcommand_skips_toolchain_options_and_their_values() {
        assert_eq!(cargo_subcommand(&args("build --release")), Some("build"));
        assert_eq!(cargo_subcommand(&args("refs show DEC-1")), Some("refs"));
        assert_eq!(
            cargo_subcommand(&args("+nightly -q test -p x")),
            Some("test")
        );
        assert_eq!(
            cargo_subcommand(&args("--color never refs rules")),
            Some("refs")
        );
        assert_eq!(
            cargo_subcommand(&args("--color=never refs rules")),
            Some("refs")
        );
        assert_eq!(
            cargo_subcommand(&args("-Z unstable-options --config a=1 run")),
            Some("run")
        );
        assert_eq!(cargo_subcommand(&args("-C some/dir check")), Some("check"));
    }

    #[test]
    fn cargo_subcommand_is_none_without_one() {
        assert_eq!(cargo_subcommand(&args("")), None);
        assert_eq!(cargo_subcommand(&args("--version")), None);
        assert_eq!(cargo_subcommand(&args("+stable -V")), None);
        assert_eq!(cargo_subcommand(&args("--list")), None);
        assert_eq!(cargo_subcommand(&args("--explain E0001")), None);
    }

    #[test]
    fn nothing_with_a_subcommand_passes_through_by_default() {
        let config = GlobalConfig::default();
        assert!(config.passthrough.is_empty());
        assert!(!config.passes_through(&args("build")));
        assert!(!config.passes_through(&args("refs show DEC-1")));
        assert!(!config.passes_through(&args("run -q -p refs -- show DEC-1")));
    }

    #[test]
    fn listed_subcommands_and_calls_without_one_pass_through() {
        let config = GlobalConfig {
            passthrough: vec!["refs".to_string(), "code".to_string()],
            ..GlobalConfig::default()
        };
        assert!(config.passes_through(&args("refs show DEC-1")));
        assert!(config.passes_through(&args("--color never code search words")));
        assert!(config.passes_through(&args("--version")));
        // only the subcommand counts: a listed name as a later argument is no match
        assert!(!config.passes_through(&args("test refs")));
        assert!(!config.passes_through(&args("run -p refs")));
        // exact names: no prefix match
        assert!(!config.passes_through(&args("refsx")));
        assert!(!config.passes_through(&args("nextest run")));
    }

    #[test]
    fn a_config_file_without_passthrough_still_loads() {
        let older = "slots = 0\nmax_cpu_pct = 90.0\nmax_ram_pct = 85.0\nchild_jobs = 8\n\
                     log_level = \"info\"\nui_refresh_ms = 500\n";
        let config: GlobalConfig = toml::from_str(older).expect("an older config file loads");
        assert!(config.passthrough.is_empty());
        assert!(config.forward_env, "forwarding is on unless switched off");

        let newer = format!("{older}passthrough = [\"refs\"]\n");
        let config: GlobalConfig = toml::from_str(&newer).expect("a config with the list loads");
        assert_eq!(config.passthrough, vec!["refs".to_string()]);
    }

    #[test]
    fn without_the_load_target_keys_there_is_no_load_target() {
        let older = "slots = 0
max_cpu_pct = 90.0
max_ram_pct = 85.0
child_jobs = 8
                     log_level = \"info\"
ui_refresh_ms = 500
";
        let mut config: GlobalConfig = toml::from_str(older).expect("an older config file loads");
        config.normalize_loaded_values();
        assert_eq!(config.target_cpu_pct, None);
        assert_eq!(config.test_threads, None);
        assert!(config.pool_threads.is_empty());
        assert_eq!(
            config.max_threads_for("/nowhere"),
            8,
            "child_jobs is the maximum"
        );
    }

    #[test]
    fn the_load_target_keys_load_normalize_and_save() {
        let text = "slots = 0
max_cpu_pct = 90.0
max_ram_pct = 85.0
child_jobs = 8
                    log_level = \"info\"
ui_refresh_ms = 500
target_cpu_pct = 180.0
                    min_threads = 0
max_threads = 12
test_threads = 8
                    measured_charge = [\"run\"]
[pool_threads]
RAYON_NUM_THREADS = 0
                    [[projects]]
path = \"/p\"
child_jobs = 4
";
        let mut config: GlobalConfig = toml::from_str(text).expect("the keys load");
        config.normalize_loaded_values();
        assert_eq!(config.target_cpu_pct, Some(100.0));
        assert_eq!(config.min_threads, 1);
        assert_eq!(config.max_threads_for("/nowhere"), 12);
        assert_eq!(config.test_threads, Some(8));
        assert_eq!(config.pool_threads.get("RAYON_NUM_THREADS"), Some(&1));
        assert!(config.is_measured_charge(Some("run")));
        assert!(!config.is_measured_charge(Some("r")));
        // a pool table before the projects' array of tables serializes and reads back
        let saved = toml::to_string_pretty(&config).expect("serializes");
        let back: GlobalConfig = toml::from_str(&saved).expect("reads back");
        assert_eq!(back.pool_threads, config.pool_threads);
        assert_eq!(back.projects.len(), 1);
        assert_eq!(back.target_cpu_pct, Some(100.0));
    }

    #[test]
    fn project_lookup_uses_most_specific_prefix_match() -> Result<()> {
        let unique = format!(
            "cargo-shepherd-config-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let workspace = root.join("workspace");
        let member = workspace.join("member");
        let nested = member.join("src");
        std::fs::create_dir_all(&nested)?;

        let mut config = GlobalConfig::default();
        config.projects.push(ProjectConfig {
            path: workspace.to_string_lossy().to_string(),
            alias: Some("workspace".to_string()),
            priority: Priority::Low,
            child_jobs: Some(2),
        });
        config.projects.push(ProjectConfig {
            path: member.to_string_lossy().to_string(),
            alias: Some("member".to_string()),
            priority: Priority::High,
            child_jobs: Some(4),
        });

        assert_eq!(
            config.alias_for(nested.to_string_lossy().as_ref()),
            "member"
        );
        assert_eq!(
            config.priority_for(nested.to_string_lossy().as_ref()),
            Priority::High
        );
        assert_eq!(config.child_jobs_for(nested.to_string_lossy().as_ref()), 4);

        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
