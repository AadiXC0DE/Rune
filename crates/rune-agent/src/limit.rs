//! Waiting until a plan or usage limit resets, and asking again then.
//!
//! The wait is part of the turn, between two sendings of the same request. What
//! ran before it is in the conversation and is not run again, and a process that
//! ends meanwhile leaves an ordinary unfinished turn.
//!
//! How much may be waited is the host's to say: nothing unless somebody agreed.
//! A limit whose end the provider did not name is not waited for, because
//! nobody could say how long.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use rune_core::error::{Result, RuneError};

use crate::steering::Cancellation;

/// The pauses after a limit that was still in force when it should have reset,
/// one for each time in a row. After the last one the failure stands.
const PAUSES: [Duration; 5] = [
    Duration::from_mins(1),
    Duration::from_mins(2),
    Duration::from_mins(4),
    Duration::from_mins(8),
    Duration::from_mins(15),
];

/// All of [`PAUSES`]: what a wait may take over the time it was agreed for.
const GRACE: Duration = Duration::from_mins(30);

/// The furthest a reset may be off to be believed: a monthly limit, just begun.
const FURTHEST: Duration = Duration::from_hours(32 * 24);

/// The nearest a reset may be to be waited for. A shorter time is one to try
/// again after, which some providers also send when the credit is gone.
const NEAREST: Duration = Duration::from_mins(1);

/// How long one look at the clocks and at the cancellation lasts.
const SLICE: Duration = Duration::from_millis(100);

/// How much a run waits for limits, and what it has waited so far.
///
/// Subagents use their parent's: several that wait at the same time count once.
#[derive(Debug)]
pub struct LimitWait {
    now: fn() -> SystemTime,
    /// When the run ends anyway.
    deadline: Option<Instant>,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    /// How much may be waited in all.
    allowed: Duration,
    /// How much was, without the waits under way.
    waited: Duration,
    /// How many wait now, and since when.
    waiting: u32,
    since: Option<Moment>,
    /// The latest moment one of them waits for.
    until: Option<SystemTime>,
    /// A reset to wait for before the next request.
    agreed: Option<SystemTime>,
}

/// A moment on both clocks.
///
/// Neither alone can be trusted over hours. The steady one stands still while
/// some computers sleep, and the wall clock can be set. The one that moved
/// further is believed: at worst the provider is asked too early, and says so.
#[derive(Clone, Copy, Debug)]
struct Moment {
    steady: Instant,
    wall: SystemTime,
}

impl Moment {
    fn elapsed(self, now: SystemTime) -> Duration {
        self.steady
            .elapsed()
            .max(now.duration_since(self.wall).unwrap_or_default())
    }
}

impl LimitWait {
    /// Allows waiting `allowed` in all, for a run that ends at `deadline`. `now`
    /// is the wall clock.
    #[must_use]
    pub fn new(allowed: Duration, deadline: Option<Instant>, now: fn() -> SystemTime) -> Self {
        Self {
            now,
            deadline,
            state: Mutex::new(State {
                allowed,
                ..State::default()
            }),
        }
    }

    /// Agrees to wait until `until` before the next request, and a little longer
    /// when the limit turns out to be still in force. A later limit is not
    /// covered: it is another question.
    pub fn agree(&self, until: SystemTime) {
        let left = until.duration_since((self.now)()).unwrap_or_default();
        let mut state = self.state();
        state.allowed = state.waited.saturating_add(left).saturating_add(GRACE);
        state.agreed = Some(until);
    }

    /// The reset agreed on for the next request.
    #[must_use]
    pub fn agreed(&self) -> Option<SystemTime> {
        self.state().agreed
    }

    /// Takes back what was agreed.
    pub fn withdraw(&self) {
        let mut state = self.state();
        state.allowed = Duration::ZERO;
        state.agreed = None;
    }

    /// When the limit `error` reports is over, in the user's clock and rounded up
    /// to the minute that is shown. None when it is no limit or has no known end.
    #[must_use]
    pub fn resets_at(&self, error: &RuneError) -> Option<SystemTime> {
        let wait = resets_in(error).filter(|wait| *wait >= NEAREST)?;
        whole_minute((self.now)().checked_add(wait)?)
    }

    /// How much was waited so far.
    #[must_use]
    pub fn waited(&self) -> Duration {
        let state = self.state();
        let under_way = state
            .since
            .map_or(Duration::ZERO, |since| since.elapsed((self.now)()));
        state.waited.saturating_add(under_way)
    }

    /// Until when something of this run waits, while it does.
    #[must_use]
    pub fn until(&self) -> Option<SystemTime> {
        self.state().until
    }

    /// The reset agreed on before this request, once.
    pub(crate) fn take_agreed(&self) -> Option<SystemTime> {
        self.state().agreed.take()
    }

    /// Until when to wait after `error`, or `None` when it ends the request.
    /// `tries` counts the waits this request already had.
    pub(crate) fn plan(&self, error: &RuneError, tries: usize) -> Option<SystemTime> {
        if !rune_net::error::is_limit(error) {
            return None;
        }
        let known = resets_in(error);
        let wait = match tries.checked_sub(1) {
            None => known.filter(|wait| *wait >= NEAREST)?,
            Some(early) => known.unwrap_or_default().max(*PAUSES.get(early)?),
        };
        let waited = self.waited();
        let mut left = self.state().allowed.saturating_sub(waited);
        if let Some(deadline) = self.deadline {
            left = left.min(deadline.saturating_duration_since(Instant::now()));
        }
        if wait > left {
            return None;
        }
        let now = (self.now)();
        // The full minute may be a little more than there is time for.
        whole_minute(now.checked_add(wait)?).map(|minute| {
            now.checked_add(left)
                .map_or(minute, |latest| minute.min(latest))
        })
    }

    /// Waits until `until`, or fails as soon as `cancellation` is raised.
    pub(crate) fn wait(&self, until: SystemTime, cancellation: &Cancellation) -> Result<()> {
        let begun = Moment {
            steady: Instant::now(),
            wall: (self.now)(),
        };
        let length = until.duration_since(begun.wall).unwrap_or_default();
        {
            let mut state = self.state();
            state.waiting = state.waiting.saturating_add(1);
            state.since.get_or_insert(begun);
            state.until = state.until.max(Some(until));
        }
        let ended = loop {
            if let Err(stopped) = cancellation.check() {
                break Err(stopped);
            }
            let left = length.saturating_sub(begun.elapsed((self.now)()));
            if left.is_zero() {
                break Ok(());
            }
            std::thread::sleep(left.min(SLICE));
        };
        let mut state = self.state();
        state.waiting = state.waiting.saturating_sub(1);
        if state.waiting == 0
            && let Some(since) = state.since.take()
        {
            state.until = None;
            state.waited = state.waited.saturating_add(since.elapsed((self.now)()));
        }
        ended
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// How long the limit `error` reports still lasts, when the provider said so and
/// it can be true.
fn resets_in(error: &RuneError) -> Option<Duration> {
    rune_net::error::resets_in(error)
        .map(Duration::from_millis)
        .filter(|wait| *wait <= FURTHEST)
}

/// The next full minute of the clock, or this moment when it is one.
fn whole_minute(at: SystemTime) -> Option<SystemTime> {
    let since = at.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    let minutes = since.as_millis().div_ceil(60_000);
    let minutes = u64::try_from(minutes).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_mins(minutes))
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use super::*;
    use rune_net::error::{FailureKind, NetError};
    use std::cell::Cell;

    const HOUR: Duration = Duration::from_hours(1);

    thread_local! {
        /// The wall clock of these tests, in seconds since the epoch. It starts
        /// on a full minute.
        static WALL: Cell<u64> = const { Cell::new(1_798_070_400) };
    }

    fn wall() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(WALL.get())
    }

    /// Moves the clock by itself while it is looked at, ten minutes each time.
    fn hurrying() -> SystemTime {
        WALL.set(WALL.get() + 600);
        wall()
    }

    fn used_up(wait: Option<Duration>) -> RuneError {
        let error = NetError::new(FailureKind::QuotaExceeded, "used up");
        match wait {
            Some(wait) => error.with_retry_after(u64::try_from(wait.as_millis()).expect("ms")),
            None => error,
        }
        .to_rune_error()
    }

    #[test]
    fn nothing_is_waited_unless_it_was_allowed() {
        let none = LimitWait::new(Duration::ZERO, None, wall);
        assert_eq!(none.plan(&used_up(Some(HOUR)), 0), None);
        assert_eq!(none.resets_at(&used_up(Some(HOUR))), Some(wall() + HOUR));

        let some = LimitWait::new(2 * HOUR, None, wall);
        assert_eq!(some.plan(&used_up(Some(HOUR)), 0), Some(wall() + HOUR));
        assert_eq!(some.plan(&used_up(Some(3 * HOUR)), 0), None);
        // Nobody can say how long, it cannot be true, or it is no reset.
        let year = Duration::from_hours(24 * 365);
        for unknown in [None, Some(year), Some(Duration::from_secs(20))] {
            assert_eq!(some.plan(&used_up(unknown), 0), None);
            assert_eq!(some.resets_at(&used_up(unknown)), None);
        }
        let short = NetError::new(FailureKind::RateLimited, "slow down")
            .with_retry_after(1_000)
            .to_rune_error();
        assert_eq!(some.plan(&short, 0), None);
    }

    #[test]
    fn the_time_shown_is_the_time_kept() {
        WALL.set(WALL.get() + 20);
        let wait = LimitWait::new(2 * HOUR, None, wall);
        let shown = wait.resets_at(&used_up(Some(HOUR))).expect("known");
        assert_eq!(shown, wall() + HOUR + Duration::from_secs(40));
        assert_eq!(wait.plan(&used_up(Some(HOUR)), 0), Some(shown));
        // Never past what there is time for.
        let tight = LimitWait::new(HOUR, None, wall);
        assert_eq!(tight.plan(&used_up(Some(HOUR)), 0), Some(wall() + HOUR));
    }

    #[test]
    fn a_run_that_ends_before_the_reset_does_not_wait_for_it() {
        let deadline = Instant::now() + HOUR;
        let wait = LimitWait::new(5 * HOUR, Some(deadline), wall);
        assert_eq!(wait.plan(&used_up(Some(2 * HOUR)), 0), None);
        assert!(wait.plan(&used_up(Some(HOUR / 2)), 0).is_some());
    }

    #[test]
    fn a_reset_that_came_too_early_is_asked_about_a_few_times() {
        let wait = LimitWait::new(24 * HOUR, None, wall);
        let after = |error: &RuneError, tries| {
            wait.plan(error, tries)
                .map(|until| until.duration_since(wall()).expect("later").as_secs() / 60)
        };
        // Whether it names a time that is over, or none any more.
        for early in [used_up(None), used_up(Some(Duration::from_secs(1)))] {
            let pauses: Vec<_> = (1..=6).map(|tries| after(&early, tries)).collect();
            assert_eq!(pauses, [Some(1), Some(2), Some(4), Some(8), Some(15), None]);
        }
        assert_eq!(after(&used_up(Some(HOUR)), 1), Some(60));
    }

    #[test]
    fn what_was_agreed_covers_its_reset_and_no_later_limit() {
        let wait = LimitWait::new(Duration::ZERO, None, hurrying);
        wait.agree(wall() + HOUR);
        let until = wait.take_agreed().expect("agreed");
        assert_eq!(wait.take_agreed(), None);
        assert_eq!(wait.until(), None);
        wait.wait(until, &Cancellation::new()).expect("over");
        assert_eq!(wait.until(), None);
        // The clock moved on between the question and the wait.
        assert!(wait.waited() > HOUR / 2, "{:?}", wait.waited());
        assert!(wait.plan(&used_up(None), 1).is_some());
        assert_eq!(wait.plan(&used_up(Some(HOUR)), 0), None);

        wait.agree(wall() + HOUR);
        wait.withdraw();
        assert_eq!(wait.take_agreed(), None);
        assert_eq!(wait.plan(&used_up(None), 1), None);
    }

    #[test]
    fn several_limits_count_together() {
        let wait = LimitWait::new(3 * HOUR, None, hurrying);
        let until = wait.plan(&used_up(Some(2 * HOUR)), 0).expect("allowed");
        wait.wait(until, &Cancellation::new()).expect("over");
        assert_eq!(wait.plan(&used_up(Some(2 * HOUR)), 0), None);
        assert!(wait.plan(&used_up(Some(HOUR / 2)), 0).is_some());
    }

    #[test]
    fn a_clock_set_back_does_not_hold_the_wait_up() {
        fn back() -> SystemTime {
            let now = wall();
            WALL.set(1_000);
            now
        }
        let wait = LimitWait::new(HOUR, None, back);
        let until = wall() + Duration::from_millis(300);
        let began = Instant::now();
        wait.wait(until, &Cancellation::new()).expect("over");
        assert!(began.elapsed() >= Duration::from_millis(300));
        assert!(began.elapsed() < Duration::from_secs(60));
    }

    #[test]
    fn a_wait_ends_when_the_turn_is_stopped() {
        let wait = LimitWait::new(HOUR, None, wall);
        let stop = Cancellation::new();
        let stopper = stop.clone();
        let stopped = std::thread::spawn(move || stopper.cancel());
        assert!(wait.wait(wall() + HOUR, &stop).is_err());
        stopped.join().expect("stopped");
    }
}
