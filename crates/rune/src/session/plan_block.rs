//! The plan the model reported last, in the scrollback and pinned above the
//! prompt.

use std::sync::Mutex;

use rune_agent::history::History;
use rune_term::theme::Slot;
use rune_term::transcript::{self, Entry};

use super::screen::RowKind;
use super::text::shorten;
use super::{SessionHost, lock_value};

/// The plan above the prompt.
pub(super) struct PlanBlock {
    /// The newest plan the model reported, pinned above the prompt.
    pub(super) update: Mutex<Option<rune_tools::PlanUpdate>>,
    /// Whether the pinned plan is drawn; Ctrl+T flips it.
    visible: std::sync::atomic::AtomicBool,
    /// Whether the last turn ended with a plan that nothing was said to yet.
    pub(super) finished: std::sync::atomic::AtomicBool,
}

impl PlanBlock {
    pub(super) fn new(visible: bool) -> Self {
        Self {
            update: Mutex::new(None),
            visible: std::sync::atomic::AtomicBool::new(visible),
            finished: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl SessionHost {
    /// Shows a plan the model reported, and pins it.
    pub(super) fn plan_changed(&self, update: &rune_tools::PlanUpdate) {
        *lock_value(&self.plan_block.update) = Some(update.clone());
        self.commit_lines(&self.plan_lines(update));
    }

    /// The rows that show a plan as it was changed.
    pub(super) fn plan_lines(&self, update: &rune_tools::PlanUpdate) -> Vec<String> {
        if self.accessible {
            return self.entry_rows(&[Entry::notice(accessible_plan(update))]);
        }
        let sgr = |slot| self.theme().sgr(slot, self.depth);
        let rows = plan_rows(
            update,
            usize::from(self.width()),
            &sgr(Slot::Dim),
            &sgr(Slot::Accent),
            self.ascii,
        );
        self.spaced(RowKind::Tool, &rows)
    }

    /// Returns the rows of the plan pinned above the prompt, or none when it
    /// is hidden, finished, or the session is accessible.
    pub(super) fn pinned_plan(&self, width: usize) -> Vec<String> {
        if self.accessible
            || !self
                .plan_block
                .visible
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Vec::new();
        }
        let plan = lock_value(&self.plan_block.update).clone();
        let Some(plan) = plan else {
            return Vec::new();
        };
        let sgr = |slot| self.theme().sgr(slot, self.depth);
        pinned_plan_rows(
            &plan,
            width,
            &sgr(Slot::Dim),
            &sgr(Slot::Accent),
            self.ascii,
        )
    }

    /// Shows or hides the pinned plan.
    pub(super) fn toggle_plan(&self) {
        let _ = self
            .plan_block
            .visible
            .fetch_xor(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The whole plan as one line for accessible mode: progress, then every
/// step with its state.
fn accessible_plan(update: &rune_tools::PlanUpdate) -> String {
    use rune_tools::update_plan::Status;
    let completed = update
        .plan
        .iter()
        .filter(|step| step.status == Status::Completed)
        .count();
    let steps = update
        .plan
        .iter()
        .map(|step| {
            let mark = match step.status {
                Status::Completed => "[x]",
                Status::InProgress => "[~]",
                Status::Pending => "[ ]",
            };
            // A step written over several lines still reads as one.
            let words: Vec<&str> = step.step.split_whitespace().collect();
            format!("{mark} {}", transcript::sanitize(&words.join(" ")))
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!("plan {completed}/{}: {steps}", update.plan.len())
}

/// Plan steps drawn in full; a longer plan shows a window of four.
const PLAN_ROWS: usize = 5;

/// Returns the rows that show a plan: every step when there are five or
/// fewer, otherwise four starting one before the step in progress (or at the
/// first pending step) and a row counting the rest.
fn plan_rows(
    update: &rune_tools::PlanUpdate,
    width: usize,
    dim: &str,
    accent: &str,
    ascii: bool,
) -> Vec<String> {
    use rune_tools::update_plan::Status;
    let reset = rune_term::engine::Style::RESET;
    let steps = &update.plan;
    let (start, shown) = if steps.len() <= PLAN_ROWS {
        (0, steps.len())
    } else {
        let window = PLAN_ROWS.saturating_sub(1);
        let anchor = steps
            .iter()
            .position(|step| step.status == Status::InProgress)
            .map(|at| at.saturating_sub(1))
            .or_else(|| steps.iter().position(|step| step.status == Status::Pending))
            .unwrap_or(0);
        (anchor.min(steps.len().saturating_sub(window)), window)
    };
    let room = width.saturating_sub(6);
    let mut rows: Vec<String> = steps
        .iter()
        .skip(start)
        .take(shown)
        .map(|step| {
            let text = shorten(&transcript::sanitize(&step.step), room, ascii);
            match step.status {
                Status::Completed => format!("{dim}  [x] {text}{reset}"),
                Status::InProgress => format!("{accent}  [~] {text}{reset}"),
                Status::Pending => format!("  [ ] {text}"),
            }
        })
        .collect();
    let rest = steps.len().saturating_sub(shown);
    if rest > 0 {
        let ellipsis = if ascii { "..." } else { "\u{2026}" };
        rows.push(format!("{dim}  {ellipsis} {rest} more steps{reset}"));
    }
    rows
}

/// Terminals shorter than this start with the pinned plan hidden.
pub(super) const PLAN_PIN_MIN_HEIGHT: u16 = 20;

/// Returns the rows of a plan pinned above the prompt: none once every step is
/// completed, one per step up to five, otherwise four steps from the one
/// before the first unfinished step and a count of the rest.
fn pinned_plan_rows(
    plan: &rune_tools::PlanUpdate,
    width: usize,
    dim: &str,
    accent: &str,
    ascii: bool,
) -> Vec<String> {
    use rune_tools::update_plan::Status;
    const SHOWN: usize = 4;
    let reset = rune_term::engine::Style::RESET;
    let steps = &plan.plan;
    let Some(first_open) = steps
        .iter()
        .position(|step| step.status != Status::Completed)
    else {
        return Vec::new();
    };
    let (start, shown) = if steps.len() <= PLAN_ROWS {
        (0, steps.len())
    } else {
        (
            first_open
                .saturating_sub(1)
                .min(steps.len().saturating_sub(SHOWN)),
            SHOWN,
        )
    };
    let room = width.saturating_sub(4);
    let mut rows: Vec<String> = steps
        .iter()
        .skip(start)
        .take(shown)
        .map(|step| {
            let text = shorten(&transcript::sanitize(&step.step), room, ascii);
            match step.status {
                Status::Completed => format!("{dim}[x] {text}{reset}"),
                Status::InProgress => format!("{accent}[~]{reset} {text}"),
                Status::Pending => format!("[ ] {text}"),
            }
        })
        .collect();
    if shown < steps.len() {
        let done = steps
            .iter()
            .filter(|step| step.status == Status::Completed)
            .count();
        let more = steps.len().saturating_sub(shown);
        rows.push(format!(
            "{dim}{done}/{} done, {more} more{reset}",
            steps.len()
        ));
    }
    rows
}

/// Completed and total steps of the conversation's plan, when it has one.
pub(super) fn plan_progress(history: &History) -> Option<(usize, usize)> {
    let plan = history.plan();
    let done = plan
        .plan
        .iter()
        .filter(|step| step.status == rune_tools::update_plan::Status::Completed)
        .count();
    (!plan.plan.is_empty()).then_some((done, plan.plan.len()))
}

#[cfg(test)]
mod tests {
    use rune_agent::Host;
    use rune_agent::turn::Event;

    use super::*;
    use crate::session::test_support::{plain_rows, test_host};

    #[test]
    fn accessible_plan_is_one_line_with_every_step() {
        use rune_tools::update_plan::{Status, Step};
        let update = rune_tools::PlanUpdate {
            version: 3,
            explanation: None,
            plan: vec![
                Step {
                    step: "read".to_owned(),
                    status: Status::Completed,
                },
                Step {
                    step: "fix\nit".to_owned(),
                    status: Status::InProgress,
                },
                Step {
                    step: "test".to_owned(),
                    status: Status::Pending,
                },
            ],
        };
        assert_eq!(
            accessible_plan(&update),
            "plan 1/3: [x] read; [~] fix it; [ ] test"
        );
    }

    fn plan_of(statuses: &[rune_tools::update_plan::Status]) -> rune_tools::PlanUpdate {
        rune_tools::PlanUpdate {
            version: 1,
            explanation: None,
            plan: statuses
                .iter()
                .enumerate()
                .map(|(index, status)| rune_tools::update_plan::Step {
                    step: format!("step {}", index.saturating_add(1)),
                    status: *status,
                })
                .collect(),
        }
    }

    #[test]
    fn plan_rows_show_at_most_five() {
        use rune_tools::update_plan::Status::{Completed, InProgress, Pending};
        let five = plan_of(&[Completed, InProgress, Pending, Pending, Pending]);
        assert_eq!(
            plain_rows(&pinned_plan_rows(&five, 80, "", "", false)),
            [
                "[x] step 1",
                "[~] step 2",
                "[ ] step 3",
                "[ ] step 4",
                "[ ] step 5"
            ]
        );
        let seven = plan_of(&[
            Completed, Completed, Completed, InProgress, Pending, Pending, Pending,
        ]);
        assert_eq!(
            plain_rows(&pinned_plan_rows(&seven, 80, "", "", false)),
            [
                "[x] step 3",
                "[~] step 4",
                "[ ] step 5",
                "[ ] step 6",
                "3/7 done, 3 more"
            ]
        );
        let near_end = plan_of(&[
            Completed, Completed, Completed, Completed, Completed, Pending,
        ]);
        assert_eq!(
            plain_rows(&pinned_plan_rows(&near_end, 80, "", "", false)),
            [
                "[x] step 3",
                "[x] step 4",
                "[x] step 5",
                "[ ] step 6",
                "5/6 done, 2 more"
            ]
        );
        let mut long = plan_of(&[InProgress]);
        long.plan[0].step = "a".repeat(40);
        let rows = plain_rows(&pinned_plan_rows(&long, 20, "", "", false));
        assert_eq!(rows.len(), 1);
        assert!(rows[0].ends_with('\u{2026}'), "{rows:?}");
        assert!(rune_term::width::str_width(&rows[0]) <= 20, "{rows:?}");
    }

    #[test]
    fn plan_rows_hide_a_finished_plan() {
        use rune_tools::update_plan::Status::Completed;
        let done = plan_of(&[Completed, Completed]);
        assert!(pinned_plan_rows(&done, 80, "", "", false).is_empty());
        assert!(pinned_plan_rows(&plan_of(&[]), 80, "", "", false).is_empty());
    }

    #[test]
    fn plan_rows_sit_above_the_lanes_and_toggle() {
        use rune_tools::update_plan::Status::{InProgress, Pending};
        let host = test_host();
        host.emit(Event::PlanUpdated {
            update: plan_of(&[InProgress, Pending]),
        });
        assert_eq!(
            plain_rows(&host.pinned_plan(80)),
            ["[~] step 1", "[ ] step 2"]
        );
        lock_value(&host.lanes.queued).push_back("later".to_owned().into());
        let rows = plain_rows(&host.status_rows(None));
        let plan = rows
            .iter()
            .position(|row| row == "[~] step 1")
            .expect("plan row");
        let lane = rows
            .iter()
            .position(|row| row.starts_with("queued 1"))
            .expect("lane row");
        assert!(plan < lane, "{rows:?}");
        host.toggle_plan();
        assert!(host.pinned_plan(80).is_empty());
        host.toggle_plan();
        assert_eq!(host.pinned_plan(80).len(), 2);
    }

    #[test]
    fn the_plan_block_has_at_most_five_rows() {
        use rune_tools::update_plan::{Status, Step};
        let plan = |statuses: &[Status]| rune_tools::PlanUpdate {
            version: 1,
            explanation: None,
            plan: statuses
                .iter()
                .enumerate()
                .map(|(at, status)| Step {
                    step: format!("step {at}"),
                    status: *status,
                })
                .collect(),
        };
        let short = plan(&[Status::Completed, Status::InProgress, Status::Pending]);
        let plain = |rows: Vec<String>| -> Vec<String> {
            rows.iter().map(|row| transcript::sanitize(row)).collect()
        };
        assert_eq!(
            plain(plan_rows(&short, 80, "", "", false)),
            ["  [x] step 0", "  [~] step 1", "  [ ] step 2"]
        );
        let mut statuses = vec![Status::Completed; 5];
        statuses.extend([Status::InProgress, Status::Pending, Status::Pending]);
        let long = plan(&statuses);
        assert_eq!(
            plain(plan_rows(&long, 80, "", "", false)),
            [
                "  [x] step 4",
                "  [~] step 5",
                "  [ ] step 6",
                "  [ ] step 7",
                "  \u{2026} 4 more steps",
            ]
        );
        // Nothing in progress: the window opens at the first pending step.
        let mut statuses = vec![Status::Completed; 2];
        statuses.extend([Status::Pending; 6]);
        let rows = plain(plan_rows(&plan(&statuses), 80, "", "", true));
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0], "  [ ] step 2");
        assert_eq!(rows[4], "  ... 4 more steps");
        // A step is cut to the width.
        let wide = rune_tools::PlanUpdate {
            version: 1,
            explanation: None,
            plan: vec![Step {
                step: "w".repeat(80),
                status: Status::Pending,
            }],
        };
        let rows = plan_rows(&wide, 30, "", "", false);
        assert_eq!(rune_term::width::str_width(&rows[0]), 30);
    }
}
