//! The load target: whether the call at the head of the queue may start, and with how
//! many threads.
//!
//! Two views of the machine are combined, and the smaller room wins:
//! - **booked**: the threads granted to the running managed calls (their charges),
//!   against the budget, `target_cpu_pct` of the logical CPUs. It reacts at once to a
//!   start, but it is an estimate: a compile job or a test process may use more or
//!   less than one core.
//! - **measured**: the machine's CPU load (smoothed, in threads), plus the part of the
//!   grant of each call still settling that the reading does not show yet. It sees
//!   other programs and calls that use more than they were charged, but it lags.
//!
//! A call settled for `settle` is charged its full grant (compile and test phases do
//! not overlap, so the larger of the two), except the subcommands charged by measured
//! use (`cargo run` of a server that idles for hours): those follow their process
//! tree's measured use, between one thread and the grant.

use std::fmt::Write as _;
use std::time::Duration;

/// Smoothing of the machine load: time constant of the moving average.
pub const MACHINE_LOAD_TAU: Duration = Duration::from_secs(3);
/// Smoothing of a call's measured use for the settling view.
pub const CALL_LOAD_TAU: Duration = Duration::from_secs(2);
/// How slowly a measured-charge call's peak use decays, so a server that works in
/// bursts keeps a charge between them.
pub const CALL_PEAK_TAU: Duration = Duration::from_secs(30);

/// Exponential moving average step: `previous` moved towards `sample` over `dt`.
pub fn smooth(previous: f32, sample: f32, dt: Duration, tau: Duration) -> f32 {
    let alpha = 1.0 - (-dt.as_secs_f32() / tau.as_secs_f32().max(0.001)).exp();
    previous + (sample - previous) * alpha
}

/// A decaying peak: jumps up to `sample`, falls off with `tau`.
pub fn peak(previous: f32, sample: f32, dt: Duration, tau: Duration) -> f32 {
    let decayed = previous * (-dt.as_secs_f32() / tau.as_secs_f32().max(0.001)).exp();
    decayed.max(sample)
}

/// The budget in threads: `target_pct` of `cpus`, at least one.
pub fn budget_threads(target_pct: f32, cpus: usize) -> f32 {
    (target_pct / 100.0 * cpus as f32).max(1.0)
}

/// One running managed call as the budget sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CallLoad {
    /// Threads granted: the larger of compile jobs and test threads.
    pub grant_threads: usize,
    /// Measured use of its process tree in threads, smoothed.
    pub measured: f32,
    /// Decaying peak of the measured use.
    pub measured_peak: f32,
    /// Time since it started.
    pub age: Duration,
    /// Charged by measured use once settled (`measured_charge`).
    pub measured_charge: bool,
}

impl CallLoad {
    /// Threads booked for this call.
    pub fn charge(&self, settle: Duration) -> f32 {
        let grant = self.grant_threads.max(1) as f32;
        if self.measured_charge && self.age >= settle {
            self.measured_peak.clamp(1.0, grant)
        } else {
            grant
        }
    }

    /// The part of a settling call's grant the load reading does not show yet.
    pub fn unseen(&self, settle: Duration) -> f32 {
        if self.age < settle {
            (self.grant_threads as f32 - self.measured).max(0.0)
        } else {
            0.0
        }
    }
}

/// The budget at one moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoadView {
    pub budget: f32,
    /// Sum of the charges of the running managed calls.
    pub booked: f32,
    /// Measured machine load in threads, plus the unseen part of settling calls.
    pub load: f32,
    /// Whole threads free in both views.
    pub free: usize,
}

impl LoadView {
    pub fn new(budget: f32, calls: &[CallLoad], machine_load: f32, settle: Duration) -> Self {
        // fold from +0.0: an empty `sum` of f32 is -0.0, which prints as "-0.0"
        let booked = calls
            .iter()
            .fold(0.0, |sum, call| sum + call.charge(settle));
        let unseen = calls
            .iter()
            .fold(0.0, |sum, call| sum + call.unseen(settle));
        let load = machine_load.max(0.0) + unseen;
        let room = (budget - booked).min(budget - load);
        Self {
            budget,
            booked,
            load,
            free: room.max(0.0).floor() as usize,
        }
    }

    /// Room left by the bookings alone.
    pub fn booked_room(&self) -> f32 {
        (self.budget - self.booked).max(0.0)
    }
}

/// The call at the head of the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    /// Fewest threads it starts with.
    pub need: usize,
    /// Most threads it may get.
    pub max: usize,
    /// A call that does not compile (`cargo metadata`): no settling pause before it.
    pub light: bool,
}

impl Candidate {
    /// `min_threads` and `max_threads` applied to what the call asks for (`wanted`).
    pub fn new(min_threads: usize, max_threads: usize, wanted: usize, light: bool) -> Self {
        let max = if light {
            1
        } else {
            max_threads.max(1).min(wanted.max(1))
        };
        Self {
            need: min_threads.max(1).min(max),
            max,
            light,
        }
    }
}

/// What else the decision depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Situation {
    /// Managed calls running now.
    pub managed_running: usize,
    /// How long the head has waited: since it was queued or since the last start,
    /// whichever is later.
    pub waited: Duration,
    /// Time since the last start, if any.
    pub since_last_start: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    /// Start with `threads`; `forced` after the bounded wait.
    Start { threads: usize, forced: bool },
    /// Keep waiting, and why.
    Wait(String),
}

/// Whether the head of the queue starts now, and with how many threads.
///
/// - After a start the next one waits `settle` (calls that do not compile excepted),
///   so starts are not stacked on a reading that does not show the previous one yet.
/// - It starts when at least `need` threads are free, with as many as are free up to
///   its `max`.
/// - Bounded wait: having waited `idle_start`, it starts with `need` when nothing
///   managed runs, or when the bookings alone leave room for it (the measured load is
///   above the target because of other programs).
pub fn admit(
    view: &LoadView,
    candidate: Candidate,
    situation: Situation,
    settle: Duration,
    idle_start: Duration,
) -> Admission {
    if !candidate.light {
        if let Some(since) = situation.since_last_start.filter(|since| *since < settle) {
            return Admission::Wait(format!(
                "settling after the last start ({:.1} of {:.1} s)",
                since.as_secs_f32(),
                settle.as_secs_f32()
            ));
        }
    }
    if view.free >= candidate.need {
        return Admission::Start {
            threads: view.free.min(candidate.max).max(candidate.need),
            forced: false,
        };
    }
    let room_for_it = situation.managed_running == 0 || view.booked_room() >= candidate.need as f32;
    if situation.waited >= idle_start && room_for_it {
        return Admission::Start {
            threads: candidate.need,
            forced: true,
        };
    }
    let mut reason = format!(
        "needs {} thread(s), {} free (budget {:.1}, booked {:.1}, load {:.1})",
        candidate.need, view.free, view.budget, view.booked, view.load
    );
    if room_for_it {
        let left = idle_start.saturating_sub(situation.waited);
        let _ = write!(reason, "; starts anyway in {} s", left.as_secs() + 1);
    }
    Admission::Wait(reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTLE: Duration = Duration::from_secs(3);
    const IDLE: Duration = Duration::from_secs(20);

    fn call(grant: usize, measured: f32, age_s: u64) -> CallLoad {
        CallLoad {
            grant_threads: grant,
            measured,
            measured_peak: measured,
            age: Duration::from_secs(age_s),
            measured_charge: false,
        }
    }

    fn calm(managed_running: usize) -> Situation {
        Situation {
            managed_running,
            waited: Duration::ZERO,
            since_last_start: None,
        }
    }

    #[test]
    fn budget_is_the_target_share_of_the_cpus() {
        assert!((budget_threads(80.0, 32) - 25.6).abs() < 1e-4);
        assert!((budget_threads(1.0, 4) - 1.0).abs() < 1e-4);
    }

    #[test]
    fn the_smaller_room_of_bookings_and_measurement_wins() {
        // bookings: 8 of 25.6; machine: 20 threads busy (other programs) → 5 free
        let view = LoadView::new(25.6, &[call(8, 7.0, 60)], 20.0, SETTLE);
        assert_eq!(view.free, 5);
        // calls use less than booked: the bookings limit
        let view = LoadView::new(25.6, &[call(8, 2.0, 60), call(12, 3.0, 60)], 5.0, SETTLE);
        assert_eq!(view.free, 5);
        // above the target: nothing free
        let view = LoadView::new(25.6, &[], 28.0, SETTLE);
        assert_eq!(view.free, 0);
        assert!(view.booked.is_sign_positive(), "no -0.0 in the status line");
    }

    #[test]
    fn a_settling_call_counts_in_full_where_the_reading_does_not_show_it() {
        let fresh = call(8, 1.0, 1);
        assert!((fresh.unseen(SETTLE) - 7.0).abs() < 1e-4);
        let view = LoadView::new(25.6, &[fresh], 3.0, SETTLE);
        // load 3 + 7 unseen = 10 → 15.6 room; bookings 8 → 17.6 room
        assert_eq!(view.free, 15);
        assert!((call(8, 1.0, 10).unseen(SETTLE)).abs() < 1e-4);
    }

    #[test]
    fn an_idle_server_is_charged_by_its_measured_use() {
        let mut server = call(8, 0.1, 3600);
        server.measured_charge = true;
        server.measured_peak = 0.3;
        assert!(
            (server.charge(SETTLE) - 1.0).abs() < 1e-4,
            "at least one thread"
        );
        server.measured_peak = 5.0;
        assert!((server.charge(SETTLE) - 5.0).abs() < 1e-4);
        server.measured_peak = 20.0;
        assert!(
            (server.charge(SETTLE) - 8.0).abs() < 1e-4,
            "at most its grant"
        );
        server.age = Duration::from_secs(1);
        server.measured_peak = 0.0;
        assert!(
            (server.charge(SETTLE) - 8.0).abs() < 1e-4,
            "full while settling"
        );
        // other kinds keep their full grant
        assert!((call(8, 0.1, 3600).charge(SETTLE) - 8.0).abs() < 1e-4);
    }

    #[test]
    fn a_call_gets_what_is_free_between_its_minimum_and_maximum() {
        let candidate = Candidate::new(2, 12, 32, false);
        let start = |free_machine: f32| {
            let view = LoadView::new(25.6, &[], 25.6 - free_machine, SETTLE);
            admit(&view, candidate, calm(1), SETTLE, IDLE)
        };
        assert_eq!(
            start(25.6),
            Admission::Start {
                threads: 12,
                forced: false
            }
        );
        assert_eq!(
            start(5.5),
            Admission::Start {
                threads: 5,
                forced: false
            }
        );
        assert!(matches!(start(1.5), Admission::Wait(_)));
    }

    #[test]
    fn a_call_asking_for_less_is_sized_to_its_request() {
        let candidate = Candidate::new(2, 12, 1, false);
        assert_eq!(
            candidate,
            Candidate {
                need: 1,
                max: 1,
                light: false
            }
        );
        let light = Candidate::new(2, 12, 32, true);
        assert_eq!(
            light,
            Candidate {
                need: 1,
                max: 1,
                light: true
            }
        );
    }

    #[test]
    fn starts_are_spaced_by_the_settling_time() {
        let view = LoadView::new(25.6, &[], 0.0, SETTLE);
        let mut situation = calm(1);
        situation.since_last_start = Some(Duration::from_secs(1));
        let candidate = Candidate::new(2, 12, 32, false);
        assert!(matches!(
            admit(&view, candidate, situation, SETTLE, IDLE),
            Admission::Wait(reason) if reason.contains("settling")
        ));
        // a call that does not compile is not held back
        let light = Candidate::new(2, 12, 32, true);
        assert!(matches!(
            admit(&view, light, situation, SETTLE, IDLE),
            Admission::Start { threads: 1, .. }
        ));
        situation.since_last_start = Some(Duration::from_secs(4));
        assert!(matches!(
            admit(&view, candidate, situation, SETTLE, IDLE),
            Admission::Start { threads: 12, .. }
        ));
    }

    #[test]
    fn the_head_starts_after_the_bounded_wait_when_nothing_managed_runs() {
        // other programs keep the machine above the target
        let view = LoadView::new(25.6, &[], 30.0, SETTLE);
        let candidate = Candidate::new(2, 12, 32, false);
        let mut situation = calm(0);
        situation.waited = Duration::from_secs(5);
        assert!(matches!(
            admit(&view, candidate, situation, SETTLE, IDLE),
            Admission::Wait(reason) if reason.contains("starts anyway")
        ));
        situation.waited = IDLE;
        assert_eq!(
            admit(&view, candidate, situation, SETTLE, IDLE),
            Admission::Start {
                threads: 2,
                forced: true
            }
        );
    }

    #[test]
    fn the_bounded_wait_does_not_overbook_the_budget() {
        // managed calls have booked the whole budget: the head waits for them
        let calls = [call(12, 12.0, 60), call(12, 12.0, 60)];
        let view = LoadView::new(25.6, &calls, 30.0, SETTLE);
        let candidate = Candidate::new(2, 12, 32, false);
        let situation = Situation {
            managed_running: 2,
            waited: Duration::from_secs(600),
            since_last_start: None,
        };
        assert!(matches!(
            admit(&view, candidate, situation, SETTLE, IDLE),
            Admission::Wait(_)
        ));
        // an idle server booked little: the head starts after the wait even though
        // other programs load the machine
        let mut server = call(12, 0.2, 3600);
        server.measured_charge = true;
        let view = LoadView::new(25.6, &[server], 30.0, SETTLE);
        assert_eq!(
            admit(&view, candidate, situation, SETTLE, IDLE),
            Admission::Start {
                threads: 2,
                forced: true
            }
        );
    }

    #[test]
    fn smoothing_moves_towards_the_sample() {
        let next = smooth(0.0, 10.0, Duration::from_secs(3), MACHINE_LOAD_TAU);
        assert!(next > 6.0 && next < 7.0);
        let high = peak(10.0, 2.0, Duration::from_secs(1), CALL_PEAK_TAU);
        assert!(high > 9.0 && high < 10.0);
        assert!((peak(1.0, 4.0, Duration::from_secs(1), CALL_PEAK_TAU) - 4.0).abs() < 1e-4);
    }
}
