//! What was spent in each session this process was in.
//!
//! `/cost` shows the session on screen, whose totals [`Totals`] hold. The limit
//! counts money instead, and money stays spent when the conversation goes back
//! or another one is opened: only `/new` starts it again.

use rune_core::{SortedMap, SortedSet};

use rune_net::cost::{Cost, Tally};

use super::costs::Totals;

/// What was shown for a session, to show it again when it comes back.
#[derive(Clone, Default, Debug)]
struct Shown {
    /// Turns it had when it was left.
    turns: u64,
    totals: Totals,
    /// The totals each of its turns began with.
    before: SortedMap<u64, Totals>,
}

/// The money and the totals of the sessions this process was in.
#[derive(Default, Debug)]
pub(super) struct Spending {
    /// What each session cost.
    sessions: SortedMap<String, Tally>,
    /// Requests of a saved session that nothing says the cost of.
    unknown: SortedMap<String, u64>,
    /// The sessions that count against one limit, the current ones last.
    groups: Vec<SortedSet<String>>,
    /// The totals each turn of the session on screen began with.
    before: SortedMap<u64, Totals>,
    left: SortedMap<String, Shown>,
}

impl Spending {
    /// The tally of the session on screen.
    pub(super) fn tally(&mut self, session: &str) -> &mut Tally {
        self.join(session);
        self.sessions.entry(session.to_owned()).or_default()
    }

    /// Counts what a saved session had cost before it was opened here, of which
    /// `unknown` requests have no record.
    pub(super) fn recall(&mut self, session: &str, tally: Tally, unknown: u64) {
        let known = self.tally(session);
        // What is written down holds what was spent here too, unless it could not be.
        if tally.cost().known >= known.cost().known {
            *known = tally;
        }
        self.unknown.insert(session.to_owned(), unknown);
    }

    /// Prices what had no price when it was made.
    pub(super) fn settle(&mut self, prices: &crate::spend::PriceBook) {
        for tally in self.sessions.values_mut() {
            tally.settle(|provider, model, usage, at| prices.cost(provider, model, usage, at));
        }
    }

    /// What counts against the limit.
    pub(super) fn counted(&self) -> Cost {
        self.groups
            .last()
            .into_iter()
            .flatten()
            .map(|session| {
                let known = self.sessions.get(session).map(Tally::cost);
                known.unwrap_or_default().plus(Cost {
                    unpriced: self.unknown.get(session).copied().unwrap_or_default(),
                    ..Cost::default()
                })
            })
            .fold(Cost::default(), Cost::plus)
    }

    /// Notes what the session on screen had come to when `turn` began.
    pub(super) fn turn_begins(&mut self, turn: u64, totals: Totals) {
        self.before.insert(turn, totals);
    }

    /// Leaves `session`, after `turns` turns, for a new one: the limit starts
    /// again.
    pub(super) fn begin(&mut self, session: &str, turns: u64, totals: &Totals) {
        self.leave(session, turns, totals);
        self.groups.push(SortedSet::new());
    }

    /// Leaves `session` for the saved session `next`, which has `turns` turns,
    /// and returns what is known of its totals. `branch` says that `next` was
    /// made from this one.
    pub(super) fn open(
        &mut self,
        session: (&str, u64),
        totals: &Totals,
        next: (&str, u64),
        branch: bool,
    ) -> Option<Totals> {
        // What it adds to the limit it has in common with the one left.
        self.join(session.0);
        let mut before = self.before.clone();
        self.leave(session.0, session.1, totals);
        self.join(next.0);
        if branch {
            before.insert(session.1.saturating_add(1), totals.clone());
            let known = before.remove(&next.1.saturating_add(1));
            before.retain(|turn, _| *turn <= next.1);
            self.before = before;
            return known;
        }
        // Another process may have gone on with it since.
        let shown = self.left.remove(next.0).filter(|was| was.turns == next.1)?;
        self.before = shown.before;
        Some(shown.totals)
    }

    fn leave(&mut self, session: &str, turns: u64, totals: &Totals) {
        let shown = Shown {
            turns,
            totals: totals.clone(),
            before: std::mem::take(&mut self.before),
        };
        self.left.insert(session.to_owned(), shown);
    }

    /// Counts `session`, and those it was counted with, in the current group.
    fn join(&mut self, session: &str) {
        let mut current = self.groups.pop().unwrap_or_default();
        self.groups.retain_mut(|group| {
            let same = group.contains(session);
            if same {
                current.extend(std::mem::take(group));
            }
            !same
        });
        current.insert(session.to_owned());
        self.groups.push(current);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spends `micros` in `session`.
    fn spend(spending: &mut Spending, session: &str, micros: u64) {
        let usage = rune_net::stream::Usage::default();
        spending.tally(session).add("p", "m", &usage, Some(micros));
    }

    fn totals(requests: u64) -> Totals {
        Totals {
            requests,
            ..Totals::default()
        }
    }

    #[test]
    fn a_limit_counts_every_session_reached_from_one_another_once() {
        let mut spending = Spending::default();
        spend(&mut spending, "a", 1);
        spending.open(("a", 1), &totals(1), ("b", 0), false);
        spend(&mut spending, "b", 2);
        assert_eq!(spending.counted().known, Some(3));
        spending.begin("b", 1, &totals(1));
        assert_eq!(spending.counted().known, None);
        spend(&mut spending, "c", 4);
        // Going back to one of them brings what it was counted with.
        for next in ["a", "b", "c", "a"] {
            spending.open(("c", 1), &totals(1), (next, 1), false);
            assert_eq!(spending.counted().known, Some(7), "{next}");
        }
    }

    #[test]
    fn what_was_shown_for_a_session_comes_back_with_it() {
        let mut spending = Spending::default();
        spending.turn_begins(1, totals(0));
        spending.turn_begins(2, totals(3));
        // A branch from before the second turn, and one from its end.
        let mut branch = Spending::default();
        branch.turn_begins(1, totals(0));
        branch.turn_begins(2, totals(3));
        let end = branch.open(("a", 2), &totals(8), ("b", 2), true);
        assert_eq!(end, Some(totals(8)));
        assert_eq!(
            spending.open(("a", 2), &totals(8), ("b", 1), true),
            Some(totals(3))
        );
        // Unknown, known, and gone on with by another process.
        assert_eq!(spending.open(("b", 1), &totals(3), ("x", 5), false), None);
        assert_eq!(
            spending.open(("x", 5), &totals(0), ("a", 2), false),
            Some(totals(8))
        );
        assert_eq!(spending.open(("a", 2), &totals(8), ("b", 9), false), None);
    }
}
