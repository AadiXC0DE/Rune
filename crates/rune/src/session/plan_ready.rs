//! A finished plan: whether it is to be carried out.
//!
//! The card stands above the prompt, which stays a prompt: whatever is typed is
//! what should be different, and Enter sends it. Only Enter on an empty prompt,
//! or after a plain yes, carries the plan out, in the mode the session has. The one other answer that
//! starts work is a letter with Enter after it, so no word that begins with that
//! letter can be taken for it.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rune_core::config::PermissionMode;
use rune_term::input::KeyAction;
use rune_term::shell::InputSource;
use rune_term::transcript::{self, Entry};

use super::SessionHost;
use super::approval::{QUIET, QUIET_AFTER_TYPING, WRITING};
use super::card::Card;
use super::permissions::set_permissions;
use super::turns::set_typed_aside;

/// The letter that carries the plan out with a question before each command.
const ASK: &str = "a";

/// Words that are a yes when nothing else is typed.
const YES: [&str; 3] = ["y", "yes", "go"];

/// What is sent once the plan is approved.
const CARRY_OUT: &str = "Carry out the plan.";

/// The card of a finished plan while it is on the screen.
pub(super) struct PlanCard {
    /// No Enter before this moment is an answer.
    not_before: Instant,
    /// How long nothing may have been pressed before one is.
    quiet: Duration,
}

/// What a key does to the card.
pub(super) enum PlanKey {
    /// Nothing: it is for the prompt.
    Unused,
    /// It was the card's.
    Used,
    /// The plan is carried out: this is to be sent.
    Send(String),
}

fn is_yes(line: &str) -> bool {
    YES.iter().any(|yes| line.trim().eq_ignore_ascii_case(yes))
}

impl SessionHost {
    /// Whether a plan waits for its answer. One that plan mode was left with, or
    /// that another message followed, does not.
    fn plan_waits(&self) -> bool {
        if !self.planning.load(Ordering::Relaxed) {
            self.plan_block.finished.store(false, Ordering::Relaxed);
        }
        self.plan_block.finished.load(Ordering::Relaxed)
    }

    /// The card of a plan that waits, over a prompt that holds `typed`.
    fn plan_card(&self, typed: &str) -> Card {
        let row = |key: &str, text: &str| (key.to_owned(), text.to_owned());
        let mode = self.mode();
        let yes = match mode {
            PermissionMode::Ask => "yes, and ask before each command",
            PermissionMode::Auto => "yes, in auto",
            PermissionMode::FullAccess => "yes, with full access",
        };
        let mut answers = vec![row("enter", yes)];
        if mode != PermissionMode::Ask {
            answers.push(row(
                &format!("{ASK} then enter"),
                "yes, and ask before each command",
            ));
        }
        let marked = match typed.trim() {
            word if word.is_empty() || is_yes(word) => Some(0),
            ASK if mode != PermissionMode::Ask => Some(1),
            _ => None,
        };
        answers.push(row("esc", "keep planning"));
        Card {
            title: "Carry out this plan?".to_owned(),
            answers,
            marked,
            keys: vec!["or type what should be different".to_owned()],
            ..Card::default()
        }
    }

    /// Leaves plan mode to act, asking before each command when `ask` is set, and
    /// returns what is sent.
    fn carry_out(&self, ask: bool) -> String {
        if ask {
            set_permissions(self, Some(PermissionMode::Ask.as_str()));
        }
        self.plan_block.finished.store(false, Ordering::Relaxed);
        self.planning.store(false, Ordering::Relaxed);
        self.keep_choice();
        CARRY_OUT.to_owned()
    }

    /// Asks about a finished plan in a session of lines. Returns what is to be
    /// sent; any other line stays for the prompt to read.
    pub(super) fn ask_about_plan(&self, input: &mut dyn InputSource) -> Option<String> {
        if !self.plan_waits() {
            return None;
        }
        self.plan_block.finished.store(false, Ordering::Relaxed);
        // What was typed while the model planned is no answer, and comes next.
        set_typed_aside(self, input);
        if input.holds_lines() {
            return None;
        }
        let card = self.plan_card("");
        let yes = card.answers.first().map_or("yes", |(_, yes)| yes.as_str());
        let ask = if self.mode() == PermissionMode::Ask {
            ""
        } else {
            "; a to be asked before each command"
        };
        self.show(&transcript::append_lines(&transcript::accessible_lines(&[
            Entry::notice(format!(
                "{}\ntype y for {yes}{ask}; or say what should be different",
                card.title
            )),
        ])));
        let line = input.next_answer().ok()??;
        if is_yes(&line) {
            Some(self.carry_out(false))
        } else if !ask.is_empty() && line.trim() == ASK {
            Some(self.carry_out(true))
        } else {
            input.put_back(line);
            None
        }
    }
}

impl PlanCard {
    /// Keeps the card on the screen while a plan waits, and off it otherwise or
    /// while a menu is open. `typed` is the prompt and when a key last reached it.
    pub(super) fn follow(
        card: &mut Option<Self>,
        host: &SessionHost,
        typed: (&str, Option<Instant>),
        menu: bool,
    ) {
        let waits = host.plan_waits();
        if !waits {
            *card = None;
        } else if card.is_none() {
            let now = Instant::now();
            let writing = typed
                .1
                .is_some_and(|at| now.saturating_duration_since(at) < WRITING);
            let quiet = if writing { QUIET_AFTER_TYPING } else { QUIET };
            *card = Some(Self {
                not_before: now.checked_add(quiet).unwrap_or(now),
                quiet,
            });
        }
        let rows = if waits && !menu {
            let (mut rows, answers) = host
                .plan_card(typed.0)
                .rows(&host.look(), usize::from(host.width()));
            rows.extend(answers);
            rows
        } else {
            Vec::new()
        };
        *super::lock_value(&host.screen.card) = rows;
    }

    /// What a key means while the card is open over a prompt that holds `typed`.
    pub(super) fn key(&mut self, host: &SessionHost, key: KeyAction, typed: &str) -> PlanKey {
        let ask = typed.trim() == ASK && host.mode() != PermissionMode::Ask;
        match key {
            KeyAction::Submit if ask || typed.trim().is_empty() || is_yes(typed) => {
                let now = Instant::now();
                if now < self.not_before {
                    // A key that is held down never becomes an answer.
                    self.not_before = now.checked_add(self.quiet).unwrap_or(now);
                    return PlanKey::Used;
                }
                PlanKey::Send(host.carry_out(ask))
            }
            KeyAction::Escape if typed.is_empty() => {
                host.plan_block.finished.store(false, Ordering::Relaxed);
                super::lock_value(&host.screen.card).clear();
                host.commit_lines(&host.denial_rows("not carried out; still planning"));
                PlanKey::Used
            }
            _ => PlanKey::Unused,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::test_support::test_host;

    /// A host with a plan that waits, and its card, open for `ago`.
    fn waiting(mode: PermissionMode, ago: Duration) -> (SessionHost, PlanCard) {
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = mode;
        host.planning.store(true, Ordering::Relaxed);
        host.plan_block.finished.store(true, Ordering::Relaxed);
        let mut card = None;
        PlanCard::follow(&mut card, &host, ("", None), false);
        let mut card = card.expect("a card");
        card.not_before = card.not_before.checked_sub(ago).expect("a moment");
        (host, card)
    }

    const LONG_AGO: Duration = Duration::from_secs(5);

    #[test]
    fn enter_carries_the_plan_out_in_the_mode_the_session_has() {
        for mode in [
            PermissionMode::Ask,
            PermissionMode::Auto,
            PermissionMode::FullAccess,
        ] {
            let (host, mut card) = waiting(mode, LONG_AGO);
            assert!(host.card_is_open());
            let PlanKey::Send(text) = card.key(&host, KeyAction::Submit, "") else {
                panic!("{mode}: nothing was sent");
            };
            assert_eq!(text, CARRY_OUT);
            assert_eq!(host.mode(), mode, "Enter never loosens anything");
            assert!(!host.planning.load(Ordering::Relaxed));
        }
        let (host, mut card) = waiting(PermissionMode::Auto, LONG_AGO);
        assert!(matches!(
            card.key(&host, KeyAction::Submit, "a"),
            PlanKey::Send(_)
        ));
        assert_eq!(host.mode(), PermissionMode::Ask);
    }

    #[test]
    fn an_enter_pressed_too_soon_or_held_down_answers_nothing() {
        let (host, mut card) = waiting(PermissionMode::Auto, Duration::ZERO);
        for _ in 0..3 {
            assert!(matches!(
                card.key(&host, KeyAction::Submit, ""),
                PlanKey::Used
            ));
        }
        assert!(host.planning.load(Ordering::Relaxed));
        // Each of them starts the wait again.
        assert!(card.not_before > Instant::now());
        // Somebody who was writing is given longer.
        let mut again = None;
        PlanCard::follow(&mut again, &host, ("", Some(Instant::now())), false);
        assert_eq!(again.map(|card| card.quiet), Some(QUIET_AFTER_TYPING));
    }

    #[test]
    fn what_is_typed_is_a_remark_and_escape_keeps_planning() {
        let (host, mut card) = waiting(PermissionMode::Auto, LONG_AGO);
        for typed in ["also do the other file", "ab", "yes, but quickly"] {
            assert!(matches!(
                card.key(&host, KeyAction::Submit, typed),
                PlanKey::Unused
            ));
        }
        // With asking on already there is nothing for the letter to do.
        let (asks, mut its) = waiting(PermissionMode::Ask, LONG_AGO);
        assert!(matches!(
            its.key(&asks, KeyAction::Submit, "a"),
            PlanKey::Unused
        ));
        assert!(matches!(
            card.key(&host, KeyAction::Escape, "draft"),
            PlanKey::Unused
        ));
        assert!(matches!(
            card.key(&host, KeyAction::Escape, ""),
            PlanKey::Used
        ));
        assert!(!host.plan_waits() && host.planning.load(Ordering::Relaxed));
        assert!(!host.card_is_open());
    }

    #[test]
    fn a_plan_that_plan_mode_was_left_with_waits_no_more() {
        let (host, _) = waiting(PermissionMode::Auto, LONG_AGO);
        host.planning.store(false, Ordering::Relaxed);
        assert!(!host.plan_waits());
        host.planning.store(true, Ordering::Relaxed);
        assert!(!host.plan_waits(), "it came back");
    }
}
