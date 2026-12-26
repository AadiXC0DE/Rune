//! Children that work while the turn that started them goes on.
//!
//! They run on threads that belong to the turn, so none outlives it. A child's
//! work ends on its own thread; everything it does to the project and to the
//! conversation happens later on the turn's thread, between two requests, where
//! no tool runs and no message that was already sent changes.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rune_agent::Cancellation;
use rune_agent::turn::{Arrival, Event, Host, MAX_PARALLEL_CHILDREN};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_tools::{Registry, ToolOutput};

use super::{Bridge, Home, Job, Ran, Runner, joined};

/// How often a waiting turn looks for a message or a cancellation.
const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// The children of the running turn that work in the background.
#[derive(Default)]
pub struct Background {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// Whether a turn is running that children can be started in.
    open: bool,
    /// Ready to run, for when one of those at work ends.
    waiting: VecDeque<Job>,
    /// What stops each one at work, with its ordinal.
    working: Vec<(u64, Cancellation)>,
    /// Ended and not yet taken in.
    ended: Vec<Ran>,
    /// Told to the model in the next turn: how the last one left its children.
    left: Vec<Arrival>,
}

impl Background {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hands a child to the running turn.
    pub fn start(&self, job: Job) -> Result<()> {
        let mut state = self.lock();
        if !state.open {
            return Err(RuneError::new(
                ErrorCode::Unsupported,
                "children cannot work in the background here",
            ));
        }
        state.waiting.push_back(job);
        self.changed.notify_all();
        Ok(())
    }

    /// Takes over what the next turn is to be told.
    pub fn go_on_from(&self, before: &Self) {
        let left = std::mem::take(&mut before.lock().left);
        self.lock().left = left;
    }

    /// Drops what the next turn would be told.
    pub fn forget(&self) {
        self.lock().left.clear();
    }
}

/// Ends the background of a turn however the turn ends.
struct Closing<'a>(&'a Background);

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.open = false;
        for (_, cancellation) in &state.working {
            cancellation.cancel();
        }
        self.0.changed.notify_all();
    }
}

impl Bridge {
    /// Runs `turn` with children allowed in the background, and stops those that
    /// are left when it returns.
    pub fn with_background<R>(
        &self,
        parent: &(dyn Host + Sync),
        home: &dyn Home,
        registry: &Registry,
        turn: impl FnOnce() -> R,
    ) -> R {
        let runner = Runner {
            parent,
            home,
            registry,
            bridge: self,
        };
        let background = &self.background;
        background.lock().open = true;
        let result = std::thread::scope(|scope| {
            let runner = &runner;
            scope.spawn(move || {
                loop {
                    let mut state = background.lock();
                    while state.open
                        && (state.waiting.is_empty()
                            || state.working.len() >= MAX_PARALLEL_CHILDREN)
                    {
                        state = background
                            .changed
                            .wait(state)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    if !state.open {
                        return;
                    }
                    let Some(job) = state.waiting.pop_front() else {
                        continue;
                    };
                    let seq = job.child.seq;
                    state.working.push((seq, job.cancellation.clone()));
                    drop(state);
                    scope.spawn(move || {
                        let ran = runner.run(job);
                        let mut state = background.lock();
                        state.working.retain(|(working, _)| *working != seq);
                        state.ended.push(ran);
                        background.changed.notify_all();
                    });
                }
            });
            let _closing = Closing(background);
            turn()
        });
        self.leave(&runner);
        result
    }

    /// Settles the children a turn left behind: nothing of theirs reaches the
    /// project, and the person and the next turn are told so.
    fn leave(&self, runner: &Runner<'_>) {
        let (waiting, ended) = {
            let mut state = self.background.lock();
            (
                std::mem::take(&mut state.waiting),
                std::mem::take(&mut state.ended),
            )
        };
        for job in waiting {
            let _ = self
                .board
                .finish(job.child.seq, crate::agent_board::AgentState::Stopped);
            self.left_behind(
                runner,
                Ran {
                    child: job.child,
                    finished: Err(rune_agent::steering::cancelled_error()),
                    stopped: false,
                },
            );
        }
        for ran in ended {
            self.left_behind(runner, ran);
        }
    }

    fn left_behind(&self, runner: &Runner<'_>, mut ran: Ran) {
        let name = format!("child-{}", ran.child.seq);
        let end = match &ran.finished {
            Ok(_) => "ended as the turn did, so its result was not used".to_owned(),
            Err(error) if error.code() == ErrorCode::Cancelled => {
                "was stopped because the turn ended".to_owned()
            }
            Err(error) => format!("failed: {}", error.message()),
        };
        let mut what = format!("{name} {end}.");
        if let Ok((outcome, _)) = &ran.finished {
            what = joined(&what, " It said: ", &outcome.answer);
        }
        // Its answer is told; what it changed stays in its copy.
        let settled = runner.settle_copy(&mut ran.child, false);
        runner.release(ran.child);
        runner.parent.emit(Event::Notice {
            text: format!("subagent {} {end}", crate::agent_board::called(&name)),
        });
        self.background.lock().left.push(Arrival {
            name,
            output: ToolOutput::failure(joined(&what, "\n\n", &settled.note)),
        });
    }

    /// Whether [`Self::arrivals`] has anything to take in.
    pub fn has_arrivals(&self) -> bool {
        let state = self.background.lock();
        !state.ended.is_empty() || !state.left.is_empty()
    }

    /// Takes in the children that ended: brings their changes to the project and
    /// returns what the model is told of each.
    pub fn arrivals(
        &self,
        parent: &(dyn Host + Sync),
        home: &dyn Home,
        registry: &Registry,
    ) -> Vec<Arrival> {
        let (mut arrivals, ended) = {
            let mut state = self.background.lock();
            (
                std::mem::take(&mut state.left),
                std::mem::take(&mut state.ended),
            )
        };
        let runner = Runner {
            parent,
            home,
            registry,
            bridge: self,
        };
        for ran in ended {
            let name = format!("child-{}", ran.child.seq);
            let output = match runner.settle(ran) {
                Ok(outcome) => {
                    let mut output = ToolOutput::success(outcome.summary);
                    output.is_error = outcome.failed;
                    output.changes = outcome.changes;
                    output.diff = outcome.diff;
                    output
                }
                Err(error) => ToolOutput::failure(error.message()),
            };
            home.child_returned(parent, &name, &output);
            arrivals.push(Arrival { name, output });
        }
        arrivals
    }

    /// Waits for a child to end, a message or a cancellation. False when there
    /// is no child to wait for.
    pub fn wait_for_arrival(&self, parent: &dyn Host) -> bool {
        let mut state = self.background.lock();
        loop {
            if !state.ended.is_empty() {
                return true;
            }
            if state.waiting.is_empty() && state.working.is_empty() {
                return false;
            }
            if parent.cancellation().is_cancelled() || !parent.steering().is_empty() {
                return true;
            }
            state = self
                .background
                .changed
                .wait_timeout(state, LOOK_AGAIN)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}
