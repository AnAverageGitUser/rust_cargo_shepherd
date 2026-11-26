//! Spawns and owns a single `cargo` child process.
//!
//! stdout/stderr stream to tracing (and optionally to an attached client).
//! `child_jobs` maps to `CARGO_BUILD_JOBS` for that invocation.

use crate::ipc::{CallerEnv, CargoOutputStream, DaemonMsg};
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tracing::{info, warn};

pub struct CargoRunner {
    pub pid: u32,
    child: Child,
}

impl CargoRunner {
    /// Spawn `cargo <args>` in `project_dir` with the thread limits of `limits` set in
    /// its environment (`args` are expected to be limited already, see
    /// [`crate::limits::limit_args`]).
    pub async fn spawn(
        project_dir: &str,
        args: &[String],
        job_id: &str,
        limits: &EnvLimits,
        use_sccache: bool,
        caller_env: Option<&[(String, String)]>,
        attached_tx: Option<mpsc::UnboundedSender<DaemonMsg>>,
    ) -> Result<Self> {
        let dir = PathBuf::from(project_dir);
        let id = job_id.to_string();

        let cargo_path = resolve_real_cargo()?;
        let mut cmd = Command::new(&cargo_path);
        cmd.args(args)
            .current_dir(&dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        // The caller's environment, when it came with the job, replaces the daemon's;
        // the variables shepherd owns are set on top (see `child_env_limited`).
        let inherited =
            caller_env.map_or_else(crate::ipc::caller_env, <[(String, String)]>::to_vec);
        let sccache = use_sccache && command_exists_on_path("sccache");
        if sccache && !has_var(&inherited, "RUSTC_WRAPPER") {
            info!(job = %id, "sccache detected; enabling RUSTC_WRAPPER=sccache");
        }
        cmd.env_clear()
            .envs(child_env_limited(&inherited, limits, sccache));

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "Failed to spawn `cargo {}` in {}",
                args.join(" "),
                project_dir
            )
        })?;

        let pid = child.id().unwrap_or(0);

        // Stream stdout (cargo puts most build output on stderr, but check output on stdout)
        if let Some(stdout) = child.stdout.take() {
            let id_clone = id.clone();
            let output_tx = attached_tx.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(tx) = &output_tx {
                        let _ = tx.send(DaemonMsg::CargoOutput {
                            job_id: id_clone.clone(),
                            stream: CargoOutputStream::Stdout,
                            line: line.clone(),
                        });
                    }
                    info!(job = %id_clone, "{}", line);
                }
            });
        }

        // Stream stderr
        if let Some(stderr) = child.stderr.take() {
            let id_clone = id.clone();
            let output_tx = attached_tx.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(tx) = &output_tx {
                        let _ = tx.send(DaemonMsg::CargoOutput {
                            job_id: id_clone.clone(),
                            stream: CargoOutputStream::Stderr,
                            line: line.clone(),
                        });
                    }
                    info!(job = %id_clone, "{}", line);
                }
            });
        }

        info!(
            job = %id,
            pid,
            ?dir,
            ?cargo_path,
            jobs = limits.jobs,
            test_threads = ?limits.test_threads,
            "cargo spawned"
        );
        Ok(Self { pid, child })
    }

    /// Wait for the process to finish; returns the exit code (−1 if unavailable).
    pub async fn wait(&mut self) -> i32 {
        match self.child.wait().await {
            Ok(status) => status.code().unwrap_or(-1),
            Err(e) => {
                warn!("Error waiting for child process: {}", e);
                -1
            }
        }
    }

    /// Send SIGKILL / TerminateProcess. Safe to call multiple times.
    pub async fn kill(&mut self) {
        if let Err(e) = self.child.kill().await {
            warn!(
                "Failed to kill child process (may have already exited): {}",
                e
            );
        }
    }
}

/// Environment variable names compare without case on Windows (`Path` is `PATH`).
pub(crate) fn same_name(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn has_var(env: &[(String, String)], name: &str) -> bool {
    env.iter().any(|(n, _)| same_name(n, name))
}

/// The thread limits a managed cargo process gets through its environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvLimits {
    /// `CARGO_BUILD_JOBS`.
    pub jobs: usize,
    /// The test-thread limit and the variables that carry it (`RUST_TEST_THREADS`,
    /// `NEXTEST_TEST_THREADS`); `None` leaves them as the caller set them.
    pub test_threads: Option<usize>,
    pub test_thread_vars: &'static [&'static str],
    /// Thread-pool variables (`RAYON_NUM_THREADS`) with their limits.
    pub pools: Vec<(String, usize)>,
}

impl EnvLimits {
    #[cfg(test)]
    pub fn jobs_only(jobs: usize) -> Self {
        Self {
            jobs,
            test_threads: None,
            test_thread_vars: &[],
            pools: Vec::new(),
        }
    }
}

/// The environment of a managed cargo process: `inherited` (the caller's, or the
/// daemon's own when the job brought none) with the variables shepherd owns on top.
///
/// - `CARGO_BUILD_JOBS` is always `limits.jobs`: the thread limit is the daemon's
///   decision, a caller cannot lift it (the daemon has already folded a caller's lower
///   value into the grant).
/// - The test-thread variables of the call's kind (`RUST_TEST_THREADS`,
///   `NEXTEST_TEST_THREADS`) are the test grant, when there is one.
/// - Each configured pool variable (`RAYON_NUM_THREADS`) is the caller's value when it
///   is a positive number not above its limit, else the limit.
/// - `CARGO_TERM_COLOR` is `always` (the output goes through a pipe, cargo would turn
///   colour off) unless the inherited environment decides it: `CARGO_TERM_COLOR` or
///   `NO_COLOR`.
/// - `RUSTC_WRAPPER` is `sccache` when `sccache` is usable and the inherited
///   environment names no wrapper.
pub fn child_env_limited(
    inherited: &[(String, String)],
    limits: &EnvLimits,
    sccache: bool,
) -> CallerEnv {
    let test_vars: &[&str] = if limits.test_threads.is_some() {
        limits.test_thread_vars
    } else {
        &[]
    };
    let owned = |name: &str| {
        same_name(name, "CARGO_BUILD_JOBS")
            || test_vars.iter().any(|var| same_name(name, var))
            || limits.pools.iter().any(|(var, _)| same_name(name, var))
    };
    let mut env: CallerEnv = inherited
        .iter()
        .filter(|(name, _)| !owned(name))
        .cloned()
        .collect();
    // Shepherd controls JOB-level concurrency (slots and the load target) and the
    // THREAD-level concurrency per cargo invocation through these variables.
    env.push(("CARGO_BUILD_JOBS".to_string(), limits.jobs.to_string()));
    if let Some(test_threads) = limits.test_threads {
        for var in test_vars {
            env.push(((*var).to_string(), test_threads.to_string()));
        }
    }
    for (var, limit) in &limits.pools {
        let caller = inherited
            .iter()
            .rev()
            .find(|(name, _)| same_name(name, var))
            .map(|(_, value)| value.as_str());
        let value = crate::limits::limited_pool_value(caller, *limit);
        env.push((var.clone(), value.to_string()));
    }
    if !has_var(inherited, "CARGO_TERM_COLOR") && !has_var(inherited, "NO_COLOR") {
        env.push(("CARGO_TERM_COLOR".to_string(), "always".to_string()));
    }
    if sccache && !has_var(inherited, "RUSTC_WRAPPER") {
        env.push(("RUSTC_WRAPPER".to_string(), "sccache".to_string()));
    }
    env
}

pub fn resolve_real_cargo() -> Result<PathBuf> {
    if let Some(configured) = std::env::var_os("SHEPHERD_REAL_CARGO") {
        if !configured.as_os_str().is_empty() {
            return Ok(PathBuf::from(configured));
        }
    }

    find_real_cargo_on_path().context(
        "Could not find the real Cargo executable. Set SHEPHERD_REAL_CARGO to the rustup/cargo path.",
    )
}

fn find_real_cargo_on_path() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let current_exe = std::env::current_exe().ok().and_then(canonicalize_lossy);
    let current_dir = current_exe
        .as_ref()
        .and_then(|path| path.parent())
        .and_then(|path| canonicalize_lossy(path.to_path_buf()));
    let extensions = executable_extensions("cargo");

    for dir in std::env::split_paths(&path_var) {
        for extension in &extensions {
            let mut file_name = OsString::from("cargo");
            file_name.push(extension);
            let candidate = dir.join(file_name);
            if !candidate.is_file() {
                continue;
            }

            let canonical = canonicalize_lossy(candidate.clone()).unwrap_or(candidate);
            if current_exe.as_ref() == Some(&canonical) {
                continue;
            }
            if let (Some(parent), Some(current_dir)) = (canonical.parent(), current_dir.as_ref()) {
                if canonicalize_lossy(parent.to_path_buf()).as_ref() == Some(current_dir) {
                    continue;
                }
            }

            return Some(canonical);
        }
    }

    None
}

fn canonicalize_lossy(path: PathBuf) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

fn command_exists_on_path(command: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };

    let command_path = PathBuf::from(command);
    if command_path.components().count() > 1 {
        return command_path.is_file();
    }

    let extensions = executable_extensions(command);
    std::env::split_paths(&path_var).any(|dir| {
        extensions.iter().any(|extension| {
            let mut file_name = OsString::from(command);
            file_name.push(extension);
            dir.join(file_name).is_file()
        })
    })
}

#[cfg(windows)]
fn executable_extensions(command: &str) -> Vec<OsString> {
    if PathBuf::from(command).extension().is_some() {
        return vec![OsString::new()];
    }

    let pathext =
        std::env::var_os("PATHEXT").unwrap_or_else(|| OsString::from(".COM;.EXE;.BAT;.CMD"));
    let mut extensions = vec![OsString::new()];
    extensions.extend(
        pathext
            .to_string_lossy()
            .split(';')
            .filter(|extension| !extension.trim().is_empty())
            .map(|extension| OsString::from(extension.to_ascii_lowercase())),
    );
    extensions
}

#[cfg(not(windows))]
fn executable_extensions(_command: &str) -> Vec<OsString> {
    vec![OsString::new()]
}

/// [`child_env_limited`] with a compile-job limit only.
#[cfg(test)]
pub fn child_env(inherited: &[(String, String)], child_jobs: usize, sccache: bool) -> CallerEnv {
    child_env_limited(inherited, &EnvLimits::jobs_only(child_jobs), sccache)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_command_is_not_found_on_path() {
        let unique = format!(
            "cargo-shepherd-missing-command-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );

        assert!(!command_exists_on_path(&unique));
    }

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    fn value<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
        let mut found = env.iter().filter(|(n, _)| n == name);
        let first = found.next().map(|(_, v)| v.as_str());
        assert!(found.next().is_none(), "{name} is set once");
        first
    }

    #[test]
    fn the_caller_s_variables_reach_the_child() {
        let child = child_env(
            &env(&[
                ("RUST_LOG", "debug"),
                ("MY_WRITE_MODE", "write"),
                ("PATH", "/caller/bin"),
            ]),
            4,
            false,
        );
        assert_eq!(value(&child, "RUST_LOG"), Some("debug"));
        assert_eq!(value(&child, "MY_WRITE_MODE"), Some("write"));
        assert_eq!(value(&child, "PATH"), Some("/caller/bin"));
    }

    #[test]
    fn the_thread_limit_is_the_daemon_s_whatever_the_caller_set() {
        let child = child_env(&env(&[("CARGO_BUILD_JOBS", "64")]), 4, false);
        assert_eq!(value(&child, "CARGO_BUILD_JOBS"), Some("4"));
        let child = child_env(&env(&[]), 8, false);
        assert_eq!(value(&child, "CARGO_BUILD_JOBS"), Some("8"));
    }

    #[test]
    fn colour_is_forced_unless_the_caller_decided_it() {
        assert_eq!(
            value(&child_env(&env(&[]), 2, false), "CARGO_TERM_COLOR"),
            Some("always")
        );
        let child = child_env(&env(&[("CARGO_TERM_COLOR", "never")]), 2, false);
        assert_eq!(value(&child, "CARGO_TERM_COLOR"), Some("never"));
        let child = child_env(&env(&[("NO_COLOR", "1")]), 2, false);
        assert_eq!(value(&child, "CARGO_TERM_COLOR"), None);
        assert_eq!(value(&child, "NO_COLOR"), Some("1"));
    }

    #[test]
    fn sccache_wraps_rustc_only_when_usable_and_no_wrapper_is_named() {
        assert_eq!(
            value(&child_env(&env(&[]), 2, true), "RUSTC_WRAPPER"),
            Some("sccache")
        );
        assert_eq!(
            value(&child_env(&env(&[]), 2, false), "RUSTC_WRAPPER"),
            None
        );
        let child = child_env(&env(&[("RUSTC_WRAPPER", "other")]), 2, true);
        assert_eq!(value(&child, "RUSTC_WRAPPER"), Some("other"));
    }

    #[test]
    fn test_threads_and_pools_are_limited_through_the_environment() {
        let limits = EnvLimits {
            jobs: 6,
            test_threads: Some(4),
            test_thread_vars: &["NEXTEST_TEST_THREADS"],
            pools: vec![
                ("RAYON_NUM_THREADS".to_string(), 2),
                ("TOKIO_WORKER_THREADS".to_string(), 3),
            ],
        };
        let child = child_env_limited(
            &env(&[
                ("NEXTEST_TEST_THREADS", "25"),
                ("RUST_TEST_THREADS", "9"),
                ("RAYON_NUM_THREADS", "1"),
                ("TOKIO_WORKER_THREADS", "0"),
            ]),
            &limits,
            false,
        );
        assert_eq!(value(&child, "CARGO_BUILD_JOBS"), Some("6"));
        assert_eq!(value(&child, "NEXTEST_TEST_THREADS"), Some("4"));
        // not this kind's variable: left as the caller set it
        assert_eq!(value(&child, "RUST_TEST_THREADS"), Some("9"));
        // a lower caller value stays, an invalid one is replaced
        assert_eq!(value(&child, "RAYON_NUM_THREADS"), Some("1"));
        assert_eq!(value(&child, "TOKIO_WORKER_THREADS"), Some("3"));

        // without a test limit the test variables pass as they are
        let child = child_env_limited(
            &env(&[("NEXTEST_TEST_THREADS", "25")]),
            &EnvLimits {
                test_threads: None,
                ..limits.clone()
            },
            false,
        );
        assert_eq!(value(&child, "NEXTEST_TEST_THREADS"), Some("25"));
        // pool variables are set only when configured
        let child = child_env_limited(&env(&[]), &EnvLimits::jobs_only(2), false);
        assert_eq!(value(&child, "RAYON_NUM_THREADS"), None);
        assert_eq!(value(&child, "NEXTEST_TEST_THREADS"), None);
    }

    #[test]
    fn a_spawned_cargo_sees_the_caller_s_environment_and_not_the_daemon_s() {
        // The child's environment is built from the job's variables alone: a variable
        // of this process that the caller did not send must not leak in.
        let marker = format!("SHEPHERD_TEST_{}", std::process::id());
        // SAFETY: the test names a variable no other test reads.
        unsafe { std::env::set_var(&marker, "daemon") };
        let child = child_env(&env(&[("ONLY_CALLER", "1")]), 2, false);
        assert_eq!(value(&child, &marker), None);
        assert_eq!(value(&child, "ONLY_CALLER"), Some("1"));
        // without a caller's environment the daemon's own is the base
        let own = crate::ipc::caller_env();
        assert_eq!(value(&child_env(&own, 2, false), &marker), Some("daemon"));
        unsafe { std::env::remove_var(&marker) };
    }
}
