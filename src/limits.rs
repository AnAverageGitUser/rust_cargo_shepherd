//! Thread limits of managed cargo calls: what kind of call it is, how many threads it
//! asks for, and how its arguments are rewritten so it uses no more than it was granted.
//!
//! The mechanisms (checked against cargo 1.102, cargo-nextest 0.9.152 and libtest):
//! - compile jobs: `CARGO_BUILD_JOBS` (beats `build.jobs` in config files),
//!   `--config build.jobs=N` (beats the variable), `-j N` / `--jobs N` (beats both).
//!   Values: a positive number, a negative one (logical CPUs plus it, at least 1), or
//!   `default` (logical CPUs). `cargo nextest` takes them as `--build-jobs N`.
//! - `cargo nextest run`: test processes at once, `-j N` / `--jobs N` /
//!   `--test-threads N` (beats `NEXTEST_TEST_THREADS`, which beats the profile's
//!   `test-threads`). Values: a positive number, a negative one, or `num-cpus`.
//! - `cargo test` / `cargo bench`: libtest threads, `--test-threads N` after the `--`
//!   (beats `RUST_TEST_THREADS`; the last one counts). Values: a positive number only.
//!
//! A value above the grant is replaced by the grant; a lower one is kept; a value the
//! tool would reject (0, not a number) is left for the tool to report.

use crate::config::cargo_subcommand_index;

/// What a managed cargo call does, as far as its threads are concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallKind {
    /// Compiles: `build`, `check`, `clippy`, `doc`, `rustc`, `rustdoc`, `fix`,
    /// `install`, `package`, `publish`.
    Build,
    /// `cargo test` / `cargo bench`: compiles, then runs libtest binaries.
    Test,
    /// `cargo nextest run`: compiles, then runs test processes.
    NextestRun,
    /// Other `cargo nextest` subcommands (`list`, `archive`, `bench`): compile, tests
    /// (if any) one at a time.
    NextestBuild,
    /// `cargo run`: compiles, then runs the program.
    Run,
    /// cargo's own subcommands that do not compile (`metadata`, `tree`, `fmt`, …).
    Light,
    /// Anything else (an alias, a third-party `cargo-foo`): limited through the
    /// environment only, its arguments are not touched.
    Other,
}

const BUILD: &[&str] = &[
    "build", "b", "check", "c", "clippy", "doc", "d", "rustc", "rustdoc", "fix", "install",
    "package", "publish",
];
const LIGHT: &[&str] = &[
    "metadata",
    "fetch",
    "tree",
    "update",
    "generate-lockfile",
    "locate-project",
    "pkgid",
    "search",
    "version",
    "verify-project",
    "read-manifest",
    "fmt",
    "new",
    "init",
    "add",
    "remove",
    "help",
    "clean",
    "vendor",
    "owner",
    "login",
    "logout",
    "yank",
    "info",
    "report",
    "config",
];

impl CallKind {
    /// The kind of the cargo call `args` (everything after `cargo`).
    pub fn of(args: &[String]) -> Self {
        let Some(index) = cargo_subcommand_index(args) else {
            return CallKind::Light;
        };
        match args[index].as_str() {
            "test" | "t" | "bench" => CallKind::Test,
            "run" | "r" => CallKind::Run,
            "nextest" => match args[index + 1..].iter().find(|a| !a.starts_with('-')) {
                Some(sub) if sub == "run" || sub == "r" => CallKind::NextestRun,
                _ => CallKind::NextestBuild,
            },
            sub if BUILD.contains(&sub) => CallKind::Build,
            sub if LIGHT.contains(&sub) => CallKind::Light,
            _ => CallKind::Other,
        }
    }

    /// Whether the call may run tests in parallel, so it gets a test-thread limit.
    pub fn runs_tests(self) -> bool {
        matches!(
            self,
            CallKind::Test | CallKind::NextestRun | CallKind::Other
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            CallKind::Build => "build",
            CallKind::Test => "test",
            CallKind::NextestRun => "nextest-run",
            CallKind::NextestBuild => "nextest",
            CallKind::Run => "run",
            CallKind::Light => "light",
            CallKind::Other => "other",
        }
    }

    /// The environment variables that carry the test-thread limit for this kind.
    pub fn test_thread_vars(self) -> &'static [&'static str] {
        match self {
            CallKind::Test => &["RUST_TEST_THREADS"],
            CallKind::NextestRun => &["NEXTEST_TEST_THREADS"],
            // an alias may hide either
            CallKind::Other => &["RUST_TEST_THREADS", "NEXTEST_TEST_THREADS"],
            _ => &[],
        }
    }
}

/// What a call asks for, with every default resolved against `cpus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    pub jobs: usize,
    /// `None` for a call that runs no tests in parallel.
    pub test_threads: Option<usize>,
}

/// What a call is given. `test_threads: None` leaves test parallelism untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grant {
    pub jobs: usize,
    pub test_threads: Option<usize>,
}

impl Grant {
    /// Threads the call uses at most at one time: its compile phase and its test phase
    /// do not overlap, so the larger of the two, not their sum.
    pub fn threads(self) -> usize {
        self.jobs.max(self.test_threads.unwrap_or(0)).max(1)
    }
}

/// cargo's `-j` / `build.jobs` value: a positive number, a negative one (CPUs plus it,
/// at least 1) or `default`. `None` for what cargo rejects (0, not a number).
pub fn parse_cargo_jobs(value: &str, cpus: usize) -> Option<usize> {
    let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
    if value == "default" {
        return Some(cpus.max(1));
    }
    match value.parse::<i64>().ok()? {
        0 => None,
        n if n < 0 => Some((cpus as i64 + n).max(1) as usize),
        n => Some(n as usize),
    }
}

/// nextest's test-thread value: like cargo's jobs, with `num-cpus` instead of `default`.
pub fn parse_nextest_threads(value: &str, cpus: usize) -> Option<usize> {
    if value == "num-cpus" {
        return Some(cpus.max(1));
    }
    if value == "default" {
        return None;
    }
    parse_cargo_jobs(value, cpus)
}

/// libtest's `--test-threads` / `RUST_TEST_THREADS`: a positive number only.
pub fn parse_libtest_threads(value: &str) -> Option<usize> {
    value.trim().parse::<usize>().ok().filter(|n| *n > 0)
}

/// Where an option's value sits: `args[index]` is `prefix` followed by the value
/// (`--jobs 8`: the next argument with an empty prefix; `--jobs=8`, `-j8`, `-j=8`:
/// the option's own argument).
#[derive(Debug, Clone, PartialEq, Eq)]
struct OptionValue {
    index: usize,
    prefix: String,
}

impl OptionValue {
    fn value<'a>(&self, args: &'a [String]) -> &'a str {
        &args[self.index][self.prefix.len()..]
    }
}

/// Values of the options `long` (`--jobs`) and `short` (`-j`) in `args[from..to]`.
fn option_values(
    args: &[String],
    from: usize,
    to: usize,
    long: &[&str],
    short: Option<&str>,
) -> Vec<OptionValue> {
    let mut found = Vec::new();
    let mut index = from;
    while index < to {
        let arg = args[index].as_str();
        let is_short = short.is_some_and(|s| arg == s);
        if long.contains(&arg) || is_short {
            if index + 1 < to {
                found.push(OptionValue {
                    index: index + 1,
                    prefix: String::new(),
                });
            }
            index += 2;
            continue;
        }
        if let Some(name) = long.iter().find(|name| {
            arg.len() > name.len() + 1
                && arg.starts_with(*name)
                && arg[name.len()..].starts_with('=')
        }) {
            found.push(OptionValue {
                index,
                prefix: format!("{name}="),
            });
        } else if let Some(short) = short.filter(|s| arg.len() > s.len() && arg.starts_with(*s)) {
            let prefix = if arg[short.len()..].starts_with('=') {
                format!("{short}=")
            } else {
                short.to_string()
            };
            found.push(OptionValue { index, prefix });
        }
        index += 1;
    }
    found
}

/// `--config build.jobs=N` values anywhere before `to` (a cargo option, before or
/// after the subcommand); the prefix covers `build.jobs=`.
fn config_jobs_values(args: &[String], to: usize) -> Vec<OptionValue> {
    option_values(args, 0, to, &["--config"], None)
        .into_iter()
        .filter_map(|mut found| {
            let value = found.value(args);
            let key = "build.jobs=";
            value.trim_start().starts_with(key).then(|| {
                let offset = value.find(key).unwrap_or(0) + key.len();
                found.prefix.push_str(&value[..offset]);
                found
            })
        })
        .collect()
}

/// Positions of the parts of a call: the subcommand and the `--` separator.
struct Layout {
    subcommand: usize,
    separator: usize,
}

fn layout(args: &[String]) -> Option<Layout> {
    let subcommand = cargo_subcommand_index(args)?;
    let separator = args[subcommand..]
        .iter()
        .position(|arg| arg == "--")
        .map_or(args.len(), |pos| subcommand + pos);
    Some(Layout {
        subcommand,
        separator,
    })
}

/// The compile-job options of a call of `kind`: (options, short form).
fn jobs_options(kind: CallKind) -> (&'static [&'static str], Option<&'static str>) {
    match kind {
        CallKind::NextestRun | CallKind::NextestBuild => (&["--build-jobs"], None),
        CallKind::Build | CallKind::Test | CallKind::Run => (&["--jobs"], Some("-j")),
        CallKind::Light | CallKind::Other => (&[], None),
    }
}

/// Every place in `args` that sets the compile jobs, in the order cargo reads them.
fn jobs_values(
    kind: CallKind,
    args: &[String],
    layout: &Layout,
) -> (Vec<OptionValue>, Vec<OptionValue>) {
    if matches!(kind, CallKind::Light | CallKind::Other) {
        return (Vec::new(), Vec::new());
    }
    let (long, short) = jobs_options(kind);
    let cli = option_values(args, layout.subcommand + 1, layout.separator, long, short);
    let config = config_jobs_values(args, layout.separator);
    (cli, config)
}

/// Every place in `args` that sets the test threads.
fn test_thread_values(kind: CallKind, args: &[String], layout: &Layout) -> Vec<OptionValue> {
    match kind {
        CallKind::NextestRun => option_values(
            args,
            layout.subcommand + 1,
            layout.separator,
            &["--test-threads", "--jobs"],
            Some("-j"),
        ),
        CallKind::Test => option_values(
            args,
            (layout.separator + 1).min(args.len()),
            args.len(),
            &["--test-threads"],
            None,
        ),
        _ => Vec::new(),
    }
}

fn env_value<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(n, _)| crate::runner::same_name(n, name))
        .map(|(_, v)| v.as_str())
}

/// What the call `args` of `kind` asks for, given its environment `env`: the option
/// that wins in the tool, else the variable, else the tool's default (`cpus`).
pub fn request(kind: CallKind, args: &[String], env: &[(String, String)], cpus: usize) -> Request {
    let cpus = cpus.max(1);
    let layout = layout(args);
    let env_jobs = env_value(env, "CARGO_BUILD_JOBS").and_then(|v| parse_cargo_jobs(v, cpus));
    let jobs = layout
        .as_ref()
        .and_then(|layout| {
            let (cli, config) = jobs_values(kind, args, layout);
            let last = |found: &[OptionValue]| {
                found
                    .iter()
                    .rev()
                    .find_map(|f| parse_cargo_jobs(f.value(args), cpus))
            };
            last(&cli).or_else(|| last(&config))
        })
        .or(env_jobs)
        .unwrap_or(cpus);

    let test_threads = kind.runs_tests().then(|| {
        let cli = layout.as_ref().and_then(|layout| {
            test_thread_values(kind, args, layout)
                .iter()
                .rev()
                .find_map(|found| match kind {
                    CallKind::NextestRun => parse_nextest_threads(found.value(args), cpus),
                    _ => parse_libtest_threads(found.value(args)),
                })
        });
        cli.or_else(|| {
            kind.test_thread_vars()
                .iter()
                .filter_map(|name| {
                    let value = env_value(env, name)?;
                    if *name == "NEXTEST_TEST_THREADS" {
                        parse_nextest_threads(value, cpus)
                    } else {
                        parse_libtest_threads(value)
                    }
                })
                .min()
        })
        .unwrap_or(cpus)
    });
    Request { jobs, test_threads }
}

/// `args` with every thread option above the grant replaced by the grant. Lower values
/// stay; values the tool rejects stay for it to report. Arguments after `--` are only
/// touched for `cargo test` / `cargo bench` (`--test-threads`), and calls of kind
/// `Other` are returned unchanged.
pub fn limit_args(kind: CallKind, args: &[String], grant: Grant, cpus: usize) -> Vec<String> {
    let mut out = args.to_vec();
    let Some(layout) = layout(args) else {
        return out;
    };
    let mut clamp = |found: &OptionValue, parsed: Option<usize>, limit: usize| {
        if parsed.is_some_and(|value| value > limit) {
            out[found.index] = format!("{}{}", found.prefix, limit);
        }
    };
    let (cli, config) = jobs_values(kind, args, &layout);
    for found in cli.iter().chain(config.iter()) {
        clamp(found, parse_cargo_jobs(found.value(args), cpus), grant.jobs);
    }
    if let Some(limit) = grant.test_threads {
        for found in test_thread_values(kind, args, &layout) {
            let parsed = match kind {
                CallKind::NextestRun => parse_nextest_threads(found.value(args), cpus),
                _ => parse_libtest_threads(found.value(args)),
            };
            clamp(&found, parsed, limit);
        }
    }
    out
}

/// A thread-pool variable's value for a child: the caller's when it is a positive
/// number not above `limit`, else `limit`.
pub fn limited_pool_value(caller: Option<&str>, limit: usize) -> usize {
    caller
        .and_then(parse_libtest_threads)
        .map_or(limit, |value| value.min(limit))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect()
    }

    fn line(args: &[String]) -> String {
        args.join(" ")
    }

    #[test]
    fn kinds_of_calls() {
        assert_eq!(CallKind::of(&args("build --release")), CallKind::Build);
        assert_eq!(
            CallKind::of(&args("+nightly -q check -p x")),
            CallKind::Build
        );
        assert_eq!(CallKind::of(&args("test -p x")), CallKind::Test);
        assert_eq!(CallKind::of(&args("bench")), CallKind::Test);
        assert_eq!(
            CallKind::of(&args("nextest run -p x")),
            CallKind::NextestRun
        );
        assert_eq!(CallKind::of(&args("nextest r")), CallKind::NextestRun);
        assert_eq!(CallKind::of(&args("nextest list")), CallKind::NextestBuild);
        assert_eq!(
            CallKind::of(&args("run -p game -- --headless")),
            CallKind::Run
        );
        assert_eq!(
            CallKind::of(&args("metadata --format-version 1")),
            CallKind::Light
        );
        assert_eq!(CallKind::of(&args("--version")), CallKind::Light);
        assert_eq!(CallKind::of(&args("refs show X")), CallKind::Other);
    }

    #[test]
    fn grant_counts_the_larger_phase_not_the_sum() {
        let grant = Grant {
            jobs: 6,
            test_threads: Some(4),
        };
        assert_eq!(grant.threads(), 6);
        let grant = Grant {
            jobs: 2,
            test_threads: Some(8),
        };
        assert_eq!(grant.threads(), 8);
        let grant = Grant {
            jobs: 3,
            test_threads: None,
        };
        assert_eq!(grant.threads(), 3);
    }

    #[test]
    fn value_forms_of_the_tools() {
        assert_eq!(parse_cargo_jobs("8", 32), Some(8));
        assert_eq!(parse_cargo_jobs("-2", 32), Some(30));
        assert_eq!(parse_cargo_jobs("-40", 32), Some(1));
        assert_eq!(parse_cargo_jobs("default", 32), Some(32));
        assert_eq!(parse_cargo_jobs("0", 32), None);
        assert_eq!(parse_cargo_jobs("x", 32), None);
        assert_eq!(parse_nextest_threads("num-cpus", 32), Some(32));
        assert_eq!(parse_nextest_threads("-1", 32), Some(31));
        assert_eq!(parse_nextest_threads("default", 32), None);
        assert_eq!(parse_libtest_threads("4"), Some(4));
        assert_eq!(parse_libtest_threads("-1"), None);
        assert_eq!(parse_libtest_threads("0"), None);
    }

    #[test]
    fn request_follows_each_tool_s_precedence() {
        let none = env(&[]);
        // nothing asked: the tool's default, all CPUs
        assert_eq!(
            request(CallKind::Build, &args("build"), &none, 32),
            Request {
                jobs: 32,
                test_threads: None
            }
        );
        // the variable, then --config, then -j
        let jobs4 = env(&[("CARGO_BUILD_JOBS", "4")]);
        assert_eq!(request(CallKind::Build, &args("build"), &jobs4, 32).jobs, 4);
        assert_eq!(
            request(
                CallKind::Build,
                &args("--config build.jobs=6 build"),
                &jobs4,
                32
            )
            .jobs,
            6
        );
        assert_eq!(
            request(
                CallKind::Build,
                &args("--config build.jobs=6 build -j 3"),
                &jobs4,
                32
            )
            .jobs,
            3
        );
        assert_eq!(
            request(CallKind::Build, &args("build -j-2"), &none, 32).jobs,
            30
        );
        // after the separator a -j belongs to the program
        assert_eq!(
            request(CallKind::Run, &args("run -- -j 2"), &none, 32).jobs,
            32
        );
        // nextest: -j / --jobs / --test-threads are test threads, --build-jobs compiles
        let nextest = env(&[("NEXTEST_TEST_THREADS", "25")]);
        let req = request(CallKind::NextestRun, &args("nextest run"), &nextest, 32);
        assert_eq!(req.test_threads, Some(25));
        assert_eq!(req.jobs, 32);
        let req = request(
            CallKind::NextestRun,
            &args("nextest run -j 3 --build-jobs 5"),
            &nextest,
            32,
        );
        assert_eq!(
            req,
            Request {
                jobs: 5,
                test_threads: Some(3)
            }
        );
        assert_eq!(
            request(
                CallKind::NextestRun,
                &args("nextest run --jobs=num-cpus"),
                &nextest,
                32
            )
            .test_threads,
            Some(32)
        );
        // libtest: after the separator, else RUST_TEST_THREADS
        let libtest = env(&[("RUST_TEST_THREADS", "2")]);
        assert_eq!(
            request(CallKind::Test, &args("test"), &libtest, 32).test_threads,
            Some(2)
        );
        assert_eq!(
            request(
                CallKind::Test,
                &args("test -j 4 -- --test-threads 6"),
                &libtest,
                32
            ),
            Request {
                jobs: 4,
                test_threads: Some(6)
            }
        );
        // the `=` form after the separator
        assert_eq!(
            request(CallKind::Test, &args("test -- --test-threads=5"), &none, 32).test_threads,
            Some(5)
        );
    }

    #[test]
    fn arguments_above_the_grant_are_clamped_lower_ones_kept() {
        let grant = Grant {
            jobs: 6,
            test_threads: Some(4),
        };
        let limited = |kind, line_in: &str| line(&limit_args(kind, &args(line_in), grant, 32));
        assert_eq!(limited(CallKind::Build, "build -j 16"), "build -j 6");
        assert_eq!(limited(CallKind::Build, "build -j16"), "build -j6");
        assert_eq!(limited(CallKind::Build, "build -j=16"), "build -j=6");
        assert_eq!(
            limited(CallKind::Build, "build --jobs 16"),
            "build --jobs 6"
        );
        assert_eq!(
            limited(CallKind::Build, "build --jobs=-1"),
            "build --jobs=6"
        );
        assert_eq!(
            limited(CallKind::Build, "build --jobs default"),
            "build --jobs 6"
        );
        assert_eq!(limited(CallKind::Build, "build -j 2"), "build -j 2");
        assert_eq!(limited(CallKind::Build, "build -j 0"), "build -j 0");
        assert_eq!(
            limited(CallKind::Build, "--config build.jobs=20 build"),
            "--config build.jobs=6 build"
        );
        assert_eq!(
            limited(CallKind::Build, "--config=build.jobs=20 build"),
            "--config=build.jobs=6 build"
        );
        assert_eq!(
            limited(CallKind::Build, "--config profile.dev.opt-level=1 build"),
            "--config profile.dev.opt-level=1 build"
        );
        // the program's own arguments stay
        assert_eq!(
            limited(CallKind::Run, "run -j 9 -- -j 99"),
            "run -j 6 -- -j 99"
        );
        // nextest
        assert_eq!(
            limited(
                CallKind::NextestRun,
                "nextest run -j 25 --build-jobs 32 -p x"
            ),
            "nextest run -j 4 --build-jobs 6 -p x"
        );
        assert_eq!(
            limited(CallKind::NextestRun, "nextest run --test-threads=num-cpus"),
            "nextest run --test-threads=4"
        );
        assert_eq!(
            limited(CallKind::NextestRun, "nextest run --jobs -1"),
            "nextest run --jobs 4"
        );
        assert_eq!(
            limited(CallKind::NextestRun, "nextest run -j 2"),
            "nextest run -j 2"
        );
        // cargo test: -j compiles, --test-threads after the separator
        assert_eq!(
            limited(CallKind::Test, "test -j 12 -- --test-threads 16 name"),
            "test -j 6 -- --test-threads 4 name"
        );
        assert_eq!(
            limited(CallKind::Test, "test -- --test-threads=3"),
            "test -- --test-threads=3"
        );
        // an unknown subcommand keeps its arguments: its options may mean anything
        assert_eq!(limited(CallKind::Other, "refs -j 40"), "refs -j 40");
    }

    #[test]
    fn test_threads_stay_untouched_without_a_test_limit() {
        let grant = Grant {
            jobs: 6,
            test_threads: None,
        };
        assert_eq!(
            line(&limit_args(
                CallKind::NextestRun,
                &args("nextest run -j 25"),
                grant,
                32
            )),
            "nextest run -j 25"
        );
    }

    #[test]
    fn pool_values_keep_a_lower_positive_caller_value() {
        assert_eq!(limited_pool_value(None, 4), 4);
        assert_eq!(limited_pool_value(Some("2"), 4), 2);
        assert_eq!(limited_pool_value(Some("16"), 4), 4);
        assert_eq!(limited_pool_value(Some("0"), 4), 4);
        assert_eq!(limited_pool_value(Some("x"), 4), 4);
    }
}
