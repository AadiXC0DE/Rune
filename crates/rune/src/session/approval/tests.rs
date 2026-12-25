use std::fmt::Write as _;
use std::sync::Mutex;

use camino::Utf8PathBuf;
use rune_agent::turn::{Event, Host};
use rune_core::budget::BudgetSet;
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_policy::review::{ReviewOutcome, ReviewRequest, Reviewer};
use rune_tools::contract::ExecutionContext;

use super::*;
use crate::auto_review::AutoReview;
use crate::session::permissions::set_network;
use crate::session::screen::LiveSink;
use crate::session::test_support::{SharedSink, test_host};

/// A reviewer that answers with whatever it was given. A clear names the
/// action it was sent, as a real one does.
struct Scripted(ReviewOutcome);

impl Reviewer for Scripted {
    fn review(&self, request: &ReviewRequest) -> ReviewOutcome {
        match &self.0 {
            ReviewOutcome::Clear { .. } => ReviewOutcome::Clear {
                reviewed_action: request.action.clone(),
            },
            other => other.clone(),
        }
    }
}

/// Builds a host in automatic mode with the given reviewer.
fn host_with_reviewer(outcome: ReviewOutcome) -> SessionHost {
    let mut host = test_host();
    *host.mode.get_mut().expect("mode") = PermissionMode::Auto;
    host.review = AutoReview::new(Some(Box::new(Scripted(outcome))), &BudgetSet::new());
    host
}

#[test]
fn an_unresolved_action_is_cleared_by_review_in_automatic_mode() {
    // Automatic mode reviews instead of prompting, so an action the rules
    // do not decide is allowed when the reviewer clears it.
    let host = host_with_reviewer(ReviewOutcome::Clear {
        reviewed_action: String::new(),
    });
    let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
    assert_eq!(outcome, Outcome::Allow, "{reason}");
    assert!(reason.contains("cleared by review"), "{reason}");
}

#[test]
fn a_cautioning_review_without_a_person_holds_the_action_with_its_reason() {
    let host = host_with_reviewer(ReviewOutcome::Caution {
        reason: "it writes outside the project".to_owned(),
    });
    let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
    assert_eq!(outcome, Outcome::Deny, "{reason}");
    assert_eq!(
        reason,
        "held by the safety reviewer: it writes outside the project"
    );
}

/// Answers every approval `host` raises with `outcome`, and returns what
/// was asked once the host lets go of the channel.
fn answering(host: &SessionHost, outcome: ApprovalOutcome) -> std::thread::JoinHandle<Vec<String>> {
    let (sender, requests) = channel::unbounded::<ApprovalRequest>();
    *host.approvals.requests.lock().expect("slot") = Some(sender);
    std::thread::spawn(move || {
        requests
            .into_iter()
            .map(|request| {
                let shown = approval_lines(&request, usize::MAX).join("\n");
                let _ = request.answer.send(outcome.into());
                shown
            })
            .collect()
    })
}

#[test]
fn a_held_action_is_put_to_the_user_with_the_reviewers_reason() {
    for (answer, expected) in [
        (ApprovalOutcome::RunOnce, Outcome::Allow),
        (ApprovalOutcome::Deny, Outcome::Deny),
    ] {
        let host = host_with_reviewer(ReviewOutcome::Caution {
            reason: "it writes outside the project".to_owned(),
        });
        let user = answering(&host, answer);
        let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
        *host.approvals.requests.lock().expect("slot") = None;
        let asked = user.join().expect("answered");
        assert_eq!(outcome, expected, "{reason}");
        assert_eq!(asked.len(), 1);
        assert!(
            asked[0].contains("why: a second model looked at it: it writes outside the project"),
            "{asked:?}"
        );
    }
}

#[test]
fn a_command_that_destroys_or_publishes_is_put_to_the_user_whatever_a_review_says() {
    let host = host_with_reviewer(ReviewOutcome::Clear {
        reviewed_action: String::new(),
    });
    let user = answering(&host, ApprovalOutcome::Deny);
    for line in ["python gen.py && rm a.txt", "git push", "sudo ls"] {
        assert_eq!(host.decide("shell", Some(line)).0, Outcome::Deny, "{line}");
    }
    *host.approvals.requests.lock().expect("slot") = None;
    let asked = user.join().expect("answered");
    assert_eq!(asked.len(), 3, "each was asked about");
    for (asked, why) in asked.iter().zip([
        "why: `rm a.txt` deletes data or changes this machine",
        "why: publishes your commits",
        "why: deletes data or changes this machine",
    ]) {
        assert!(asked.ends_with(why), "{asked}");
    }
}

#[test]
fn a_reviewer_is_told_the_prompt_and_the_corrections_the_turn_took_in() {
    type Told = (Vec<String>, Vec<String>);
    /// Holds every action and keeps what the user is said to have written, in
    /// earlier turns and in this one.
    struct Recording(Arc<Mutex<Vec<Told>>>);
    impl Reviewer for Recording {
        fn review(&self, request: &ReviewRequest) -> ReviewOutcome {
            let heads = |messages: &[rune_policy::review::Shown]| {
                messages.iter().map(|text| text.head.clone()).collect()
            };
            self.0.lock().expect("lock").push((
                heads(&request.earlier_messages),
                heads(&request.user_messages),
            ));
            ReviewOutcome::Invalid
        }
    }
    let seen = Arc::default();
    let mut host = test_host();
    host.review = AutoReview::new(
        Some(Box::new(Recording(Arc::clone(&seen)))),
        &BudgetSet::new(),
    );
    host.review.begin_turn("first");
    host.decide("shell", Some("touch a"));
    for text in ["taken in", "still waiting"] {
        host.lanes
            .steered
            .lock()
            .expect("lock")
            .push(text.to_owned());
    }
    host.emit(Event::SteeringApplied {
        count: 1,
        boundary: rune_agent::Boundary::Finalizing,
        text: String::new(),
    });
    host.decide("shell", Some("touch b"));
    host.review.begin_turn("second");
    host.decide("shell", Some("touch c"));
    // What was written in one conversation says nothing about the next.
    let home = tempfile::tempdir().expect("home");
    let root = Utf8PathBuf::from_path_buf(home.path().to_owned()).expect("UTF-8");
    let paths = Paths::resolve(Some(root.as_str()), None, None, None, None);
    host.follow_session(&paths, &SessionId::generate(), true);
    host.review.begin_turn("third");
    host.decide("shell", Some("touch d"));
    let told = |earlier: &[&str], now: &[&str]| -> Told {
        let owned = |texts: &[&str]| texts.iter().map(|text| (*text).to_owned()).collect();
        (owned(earlier), owned(now))
    };
    assert_eq!(
        *seen.lock().expect("lock"),
        [
            told(&[], &["first"]),
            told(&[], &["first", "taken in"]),
            told(&["first", "taken in"], &["second"]),
            told(&[], &["third"]),
        ]
    );
}

#[test]
fn an_answer_for_the_session_is_not_reviewed_again() {
    let host = host_with_reviewer(ReviewOutcome::Caution {
        reason: "held".to_owned(),
    });
    let user = answering(&host, ApprovalOutcome::RememberForSession);
    for _ in 0..2 {
        let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
        assert_eq!(outcome, Outcome::Allow, "{reason}");
    }
    *host.approvals.requests.lock().expect("slot") = None;
    assert_eq!(user.join().expect("answered").len(), 1);
}

#[test]
fn a_failed_review_asks_the_user_with_a_notice() {
    // An unavailable reviewer is not a judgment about the action, so it
    // neither holds nor approves it: the user is asked, and told why.
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
    let host = host_with_reviewer(ReviewOutcome::Unavailable {
        reason: "the reviewer could not be reached".to_owned(),
    });
    *host.screen.live_out.lock().expect("lock") = Some(out);
    let (answers, requests) = channel::unbounded::<ApprovalRequest>();
    *host.approvals.requests.lock().expect("approvals") = Some(answers);
    let user = std::thread::spawn(move || {
        let request = requests.recv().expect("an approval prompt");
        assert_eq!(request.target, "touch /tmp/x");
        request
            .answer
            .send(ApprovalOutcome::RunOnce.into())
            .expect("answered");
    });

    let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
    user.join().expect("the prompt was answered");
    assert_eq!(outcome, Outcome::Allow, "{reason}");
    assert!(reason.contains("approved for this call"), "{reason}");

    let mut grid = rune_term::Grid::new(80, 24).expect("grid");
    grid.feed(&bytes.lock().expect("bytes")).expect("feed");
    // The notice wraps at the terminal width, so it is read row by row.
    let text = grid.text();
    for part in [
        "the safety reviewer could not answer (the reviewer could not be reached);",
        "asking you instead",
    ] {
        assert!(text.contains(part), "{text}");
    }
}

#[test]
fn a_failed_review_without_a_person_stays_unresolved() {
    // Nobody to ask leaves the action as unresolved as it was, not denied
    // and not approved.
    let host = host_with_reviewer(ReviewOutcome::Unavailable {
        reason: "the reviewer could not be reached".to_owned(),
    });
    let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
    assert_eq!(outcome, Outcome::Ask, "{reason}");
}

#[test]
fn an_allowlisted_action_never_reaches_the_reviewer() {
    // A rule that already decided must not cost a review, or the budget
    // would be spent on the commands that were never in question.
    let host = host_with_reviewer(ReviewOutcome::Caution {
        reason: "should not be consulted".to_owned(),
    });
    let (outcome, reason) = host.decide("read_file", Some("src/main.rs"));
    assert_eq!(outcome, Outcome::Allow, "{reason}");
    assert!(!reason.contains("should not be consulted"), "{reason}");
}

#[test]
fn a_reviewer_is_only_consulted_in_automatic_mode() {
    let mut host = host_with_reviewer(ReviewOutcome::Caution {
        reason: "should not be consulted".to_owned(),
    });
    *host.mode.get_mut().expect("mode") = PermissionMode::FullAccess;
    let (outcome, _) = host.decide("shell", Some("touch /tmp/x"));
    assert_eq!(outcome, Outcome::Allow);
}

#[test]
fn an_unresolved_action_is_never_approved_without_a_decision() {
    // Nothing judged it: no rule allowed it and no reviewer saw it. Whether
    // a person is watching is not a decision, so it stays unresolved.
    let mut host = test_host();
    *host.mode.get_mut().expect("mode") = PermissionMode::Auto;
    let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
    assert_eq!(outcome, Outcome::Ask, "{reason}");
}

#[test]
fn private_network_access_requires_a_user_answer_in_every_mode() {
    for mode in [
        PermissionMode::Ask,
        PermissionMode::Auto,
        PermissionMode::FullAccess,
    ] {
        let mut host = host_with_reviewer(ReviewOutcome::Clear {
            reviewed_action: "domain:localhost".to_owned(),
        });
        *host.mode.get_mut().expect("mode") = mode;
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::allow(
                "web_fetch",
                "*",
                rune_policy::decision::Layer::User,
            ));
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::allow(
                "*",
                "*",
                rune_policy::decision::Layer::User,
            ));
        assert_eq!(
            host.decide("web_fetch", Some("domain:localhost")).0,
            Outcome::Allow
        );
        assert_eq!(
            host.decide_private_network(Some("domain:localhost")).0,
            Outcome::Ask
        );
        let (requests, pending) = channel::unbounded();
        *host.approvals.requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let first = host.decide_private_network(Some("domain:localhost"));
                let second = host.decide_private_network(Some("domain:localhost"));
                (first, second)
            });
            let request = pending
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("separate private-network approval");
            assert_eq!(request.tool, "web_fetch_private");
            assert_eq!(request.target, "domain:localhost");
            assert!(request.reason.contains("private-network access"));
            assert!(request.reason.contains("redirects"));
            request
                .answer
                .send(ApprovalOutcome::RunOnce.into())
                .expect("approve once");
            let request = pending
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("approval cannot leak to the next call");
            request
                .answer
                .send(ApprovalOutcome::Deny.into())
                .expect("deny");
            let (first, second) = worker.join().expect("worker");
            assert_eq!(first.0, Outcome::Allow);
            assert_eq!(second.0, Outcome::Deny);
        });
    }
}

#[test]
fn leaving_the_sandbox_is_asked_every_time_in_every_mode() {
    for mode in [
        PermissionMode::Ask,
        PermissionMode::Auto,
        PermissionMode::FullAccess,
    ] {
        let mut host = host_with_reviewer(ReviewOutcome::Clear {
            reviewed_action: "touch x".to_owned(),
        });
        *host.mode.get_mut().expect("mode") = mode;
        for tool in ["*", "shell", rune_tools::shell::OUTSIDE_SANDBOX] {
            host.rules
                .get_mut()
                .expect("rules")
                .push(rune_policy::rules::Rule::allow(
                    tool,
                    "*",
                    rune_policy::decision::Layer::User,
                ));
        }
        let arguments = serde_json::json!({ "cwd": "sub" });
        let ask = || host.decide_outside_sandbox(Some("touch x"), &arguments);
        // Nobody to ask leaves it open, which the loop does not run.
        assert_eq!(ask().0, Outcome::Ask, "{mode}");
        let (requests, pending) = channel::unbounded();
        *host.approvals.requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| (ask(), ask()));
            for answer in [ApprovalOutcome::RunOnce, ApprovalOutcome::Deny] {
                let request = pending
                    .recv_timeout(std::time::Duration::from_secs(20))
                    .expect("a question for each command");
                assert!(!request.rememberable && request.project_pattern.is_none());
                let shown = approval_lines(&request, 200).join("\n");
                for part in [
                    "run this command outside the sandbox?",
                    "shell wants to run:",
                    "touch x",
                    "in sub",
                    "delete any file of yours",
                ] {
                    assert!(shown.contains(part), "{shown}");
                }
                request.answer.send(answer.into()).expect("answer");
            }
            let (first, second) = worker.join().expect("worker");
            assert_eq!(first.0, Outcome::Allow);
            assert_eq!(second.0, Outcome::Deny);
        });
    }
}

#[test]
fn a_refused_host_is_the_users_question_in_every_mode() {
    use rune_tools::hosts::HostAnswer;
    for mode in [PermissionMode::Auto, PermissionMode::FullAccess] {
        let mut host = host_with_reviewer(ReviewOutcome::Clear {
            reviewed_action: "a.test:443".to_owned(),
        });
        *host.mode.get_mut().expect("mode") = mode;
        host.permission_settings.project_network_hosts = vec!["a.test".to_owned()];
        // Nobody to ask is no answer, so a later question is still put.
        assert_eq!(host.ask_about_host("a.test:443"), HostAnswer::Unanswered);
        let (requests, pending) = channel::unbounded();
        *host.approvals.requests.lock().expect("lock") = Some(requests);
        for (answer, expected) in [
            (ApprovalOutcome::Deny, HostAnswer::No),
            (ApprovalOutcome::RunOnce, HostAnswer::Once),
            (ApprovalOutcome::RememberForSession, HostAnswer::Session),
        ] {
            std::thread::scope(|scope| {
                let worker = scope.spawn(|| host.ask_about_host("a.test:443"));
                let request = pending
                    .recv_timeout(std::time::Duration::from_secs(20))
                    .expect("a question");
                // Once or for the session: no rule is offered.
                assert!(request.rememberable && request.project_pattern.is_none());
                let shown = approval_lines(&request, 300).join("\n");
                for part in [
                    "let the command reach this host?",
                    "a.test:443",
                    "which this project's .rune.toml names",
                    "it runs again if you allow it",
                ] {
                    assert!(shown.contains(part), "{shown}");
                }
                request.answer.send(answer.into()).expect("answer");
                assert_eq!(worker.join().expect("worker"), expected, "{mode}");
            });
        }
    }
    let host = test_host();
    assert_eq!(
        crate::sandbox::project_asks_for(&host.permission_settings, "a.test:443"),
        ""
    );
}

#[test]
fn only_an_explicit_user_private_network_rule_can_grant_access() {
    use rune_policy::decision::Layer;
    use rune_policy::rules::Rule;
    for layer in [
        Layer::Default,
        Layer::Project,
        Layer::User,
        Layer::Session,
        Layer::Grant,
    ] {
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = PermissionMode::FullAccess;
        host.rules.get_mut().expect("rules").push(Rule::allow(
            "web_fetch_private",
            "domain:localhost",
            layer,
        ));
        let outcome = host.decide_private_network(Some("domain:localhost")).0;
        assert_eq!(
            outcome,
            if layer >= Layer::User {
                Outcome::Allow
            } else {
                Outcome::Ask
            }
        );
        assert_eq!(
            host.decide_private_network(Some("domain:other")).0,
            Outcome::Ask
        );
    }
    let mut host = test_host();
    *host.mode.get_mut().expect("mode") = PermissionMode::FullAccess;
    host.rules
        .get_mut()
        .expect("rules")
        .push(Rule::deny("web_fetch_private", "*", Layer::User));
    let (requests, pending) = channel::unbounded();
    *host.approvals.requests.lock().expect("lock") = Some(requests);
    assert_eq!(
        host.decide_private_network(Some("domain:localhost")).0,
        Outcome::Deny
    );
    assert!(
        pending.try_recv().is_err(),
        "denial cannot be overridden by a prompt"
    );
}

#[test]
fn a_terminal_answer_resolves_only_the_displayed_call() {
    let mut host = test_host();
    host.rules
        .get_mut()
        .expect("rules")
        .push(rune_policy::rules::Rule::ask(
            "edit_file",
            "*",
            rune_policy::decision::Layer::Session,
        ));
    let (requests, pending) = channel::unbounded();
    *host.approvals.requests.lock().expect("lock") = Some(requests);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let first = host.decide("shell", Some("touch AUDIT_SHELL_OK"));
            let second = host.decide("shell", Some("touch AUDIT_SHELL_OK"));
            (first, second)
        });
        let first = pending
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("first approval request");
        assert_eq!(first.tool, "shell");
        assert_eq!(first.target, "touch AUDIT_SHELL_OK");
        assert!(
            approval_lines(&first, 80)
                .join("\n")
                .contains(&first.target)
        );
        first
            .answer
            .send(ApprovalOutcome::RunOnce.into())
            .expect("approve once");
        let second = pending
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("the same command needs another approval");
        second
            .answer
            .send(ApprovalOutcome::Deny.into())
            .expect("deny");
        let (first, second) = worker.join().expect("worker");
        assert_eq!(first.0, Outcome::Allow, "{}", first.1);
        assert_eq!(second.0, Outcome::Deny, "{}", second.1);
    });
}

#[test]
fn cancellation_wakes_a_worker_waiting_for_approval() {
    let mut host = test_host();
    host.rules
        .get_mut()
        .expect("rules")
        .push(rune_policy::rules::Rule::ask(
            "edit_file",
            "*",
            rune_policy::decision::Layer::Session,
        ));
    let (requests, pending) = channel::unbounded();
    *host.approvals.requests.lock().expect("lock") = Some(requests);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| host.decide("shell", Some("touch AUDIT_SHELL_OK")));
        let request = pending
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("approval request");
        host.cancellation.cancel();
        let (answer, reason) = worker.join().expect("worker");
        assert_eq!(answer, Outcome::Deny);
        assert!(reason.contains("cancelled"), "{reason}");
        // An answer given after the cancel reaches nothing: each request
        // has its own reply channel, so it can never approve a later call.
        assert!(
            request
                .answer
                .send(ApprovalOutcome::RememberForSession.into())
                .is_err()
        );
        assert!(
            !host
                .approvals
                .grants
                .lock()
                .expect("grants")
                .allows("shell", "touch AUDIT_SHELL_OK")
        );
    });
}

#[test]
fn closed_approval_input_never_allows_a_call() {
    let mut host = test_host();
    host.rules
        .get_mut()
        .expect("rules")
        .push(rune_policy::rules::Rule::ask(
            "edit_file",
            "*",
            rune_policy::decision::Layer::Session,
        ));
    let (requests, pending) = channel::unbounded();
    *host.approvals.requests.lock().expect("lock") = Some(requests);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| host.decide("shell", Some("touch AUDIT_SHELL_OK")));
        let request = pending
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("approval request");
        drop(request);
        let (answer, reason) = worker.join().expect("worker");
        assert_eq!(answer, Outcome::Deny);
        assert!(reason.contains("closed"), "{reason}");
    });
    drop(pending);
    assert_eq!(
        host.decide("shell", Some("touch AUDIT_SHELL_OK")).0,
        Outcome::Deny
    );
}

#[test]
fn terminal_approval_does_not_override_a_rule_or_approve_without_input() {
    let mut host = test_host();
    host.rules
        .get_mut()
        .expect("rules")
        .push(rune_policy::rules::Rule::ask(
            "edit_file",
            "*",
            rune_policy::decision::Layer::Session,
        ));
    host.rules
        .get_mut()
        .expect("rules")
        .push(rune_policy::rules::Rule::deny(
            "read_file",
            ".env",
            rune_policy::decision::Layer::User,
        ));
    assert_eq!(
        host.decide("shell", Some("touch AUDIT_SHELL_OK")).0,
        Outcome::Ask
    );
    let (requests, pending) = channel::unbounded();
    *host.approvals.requests.lock().expect("lock") = Some(requests);
    assert_eq!(
        host.decide("read_file", Some("src/main.rs")).0,
        Outcome::Allow
    );
    assert_eq!(host.decide("read_file", Some(".env")).0, Outcome::Deny);
    assert!(
        pending.try_recv().is_err(),
        "settled rules must never prompt"
    );
}

fn project_rule_host(config: &Utf8Path) -> SessionHost {
    let mut host = test_host();
    host.permission_settings.user_config_path = Some(config.to_owned());
    host.permission_settings.workspace = Some(Utf8PathBuf::from("/work/app"));
    host
}

#[test]
fn saving_a_project_rule_appends_to_the_user_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
    let config = root.join("config.toml");
    let before = "# my settings\ntheme = \"dark\" # keep this\n\n[limits]\n";
    rune_core::paths::write_private(&config, before).expect("config");
    let host = project_rule_host(&config);
    assert_eq!(host.decide("shell", Some("docker ps")).0, Outcome::Ask);

    let shown = host
        .save_project_rule("shell", "docker ps -a")
        .expect("saved");
    assert_eq!(shown, "allow shell \"docker ps *\" in /work/app");
    let after = std::fs::read_to_string(&config).expect("read");
    let (kept, appended) = after.split_at(before.len());
    assert_eq!(kept, before);
    let today = today();
    assert_eq!(
        appended,
        format!(
            "\n[[permission.rules]]\ntool = \"shell\"\nmatch = \"docker ps *\"\n\
                 decision = \"allow\"\nworkspace = \"/work/app\"\nsaved = \"{today}\"\n"
        )
    );
    let parsed: rune_core::config::UserConfig = toml::from_str(&after).expect("parse");
    let rules = parsed.permission.expect("table").rules;
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].saved.as_deref(), Some(today.as_str()));
    // The next identical call is decided by the rule, without a prompt.
    let (outcome, _) = host.decide("shell", Some("docker ps"));
    assert_eq!(outcome, Outcome::Allow);

    // A resolved Windows path is shown and saved as people write it.
    let windows = root.join("windows.toml");
    let mut host = project_rule_host(&windows);
    host.permission_settings.workspace = Some(Utf8PathBuf::from(r"\\?\C:\work\app"));
    let shown = host
        .save_project_rule("shell", "docker ps -a")
        .expect("saved");
    assert_eq!(shown, r#"allow shell "docker ps *" in C:\work\app"#);
    let text = std::fs::read_to_string(&windows).expect("created");
    assert!(text.contains(r"workspace = 'C:\work\app'"), "{text}");

    // A user file that does not exist yet is created, private.
    let fresh = root.join("fresh.toml");
    let host = project_rule_host(&fresh);
    host.save_project_rule("shell", "cargo fmt --check")
        .expect("saved");
    let text = std::fs::read_to_string(&fresh).expect("created");
    assert!(text.contains("match = \"cargo fmt *\""), "{text}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&fresh)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

fn shell_request(target: &str) -> ApprovalRequest {
    let (answer, _response) = channel::bounded(1);
    let rememberable = rememberable("shell", target);
    ApprovalRequest {
        tool: "shell".to_owned(),
        target: target.to_owned(),
        reason: "requires approval".to_owned(),
        rememberable,
        project_pattern: rememberable
            .then(|| rune_policy::approval::project_pattern("shell", target))
            .flatten(),
        preview: Vec::new(),
        header: None,
        cwd: Some("/w".to_owned()),
        answer,
    }
}

#[test]
fn the_approval_menu_offers_a_project_rule_only_where_one_is_safe() {
    let keys = |target: &str| -> Vec<&str> {
        ApprovalMenu::for_request(&shell_request(target))
            .rows
            .iter()
            .map(|(key, _, _)| *key)
            .collect()
    };
    assert_eq!(
        keys("docker ps -a"),
        [
            "approve_once",
            "approve_session",
            "approve_always",
            "deny",
            "deny_with_message"
        ]
    );
    assert_eq!(
        ApprovalMenu::for_request(&shell_request("docker ps -a")).by_id("approve_always"),
        Some(ApprovalOutcome::AlwaysForProject)
    );
    // A consequential command is approved one run at a time.
    assert_eq!(
        keys("git push"),
        ["approve_once", "deny", "deny_with_message"]
    );
    // No safe pattern: remembered for the session only.
    assert_eq!(
        keys("docker ps; docker images"),
        [
            "approve_once",
            "approve_session",
            "deny",
            "deny_with_message"
        ]
    );
    let rows = ApprovalMenu::for_request(&shell_request("git push")).lines(
        false,
        &Theme::no_color(),
        ColorDepth::Ansi256,
        &rune_term::keys::Keymap::defaults(),
    );
    assert_eq!(
        rows,
        [
            "  y  run once (then enter)",
            "  n  deny",
            "  tab  deny and say what to do instead"
        ]
    );
}

#[test]
fn approval_keys_map_to_outcomes() {
    use rune_term::input::ChoiceKey;
    let mut menu = ApprovalMenu::for_request(&shell_request("docker ps -a"));
    for (id, expected) in [
        ("approve_once", ApprovalOutcome::RunOnce),
        ("approve_session", ApprovalOutcome::RememberForSession),
        ("approve_always", ApprovalOutcome::AlwaysForProject),
        ("deny", ApprovalOutcome::Deny),
    ] {
        assert_eq!(
            approval_key(ChoiceKey::Bound(id), &mut menu),
            ApprovalStep::Answer(expected)
        );
    }
    // An unbound character, such as `y` moved elsewhere by a key file,
    // does nothing.
    for ignored in ['y', 'Y', 'x', ' ', 'q'] {
        assert_eq!(
            approval_key(ChoiceKey::Char(ignored), &mut menu),
            ApprovalStep::Stay
        );
    }
    for interrupt in [KeyAction::Cancel, KeyAction::Interrupt] {
        assert_eq!(
            approval_key(ChoiceKey::Action(interrupt), &mut menu),
            ApprovalStep::Interrupt
        );
    }
    assert_eq!(
        approval_key(ChoiceKey::Action(KeyAction::ExternalEditor), &mut menu),
        ApprovalStep::Stay
    );
}

#[test]
fn write_file_preview_diffs_an_existing_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
    std::fs::write(root.join("notes.txt"), "one\ntwo\nthree\n").expect("write");
    let arguments = serde_json::json!({ "path": "notes.txt", "content": "one\nTWO\nthree\n" });
    let rows = approval_preview("write_file", &arguments, &root, 80, true);
    let text = rows.join("\n");
    assert!(rows.iter().any(|row| row.contains("- two")), "{text}");
    assert!(rows.iter().any(|row| row.contains("+ TWO")), "{text}");
    assert!(!text.contains('\u{1b}'), "{text}");
    let long: String = (0..60).fold(String::new(), |mut text, n| {
        let _ = writeln!(text, "line {n}");
        text
    });
    let arguments = serde_json::json!({ "path": "notes.txt", "content": long });
    let rows = approval_preview("write_file", &arguments, &root, 80, true);
    assert!(rows.len() <= APPROVAL_PREVIEW_LINES + 1, "{rows:?}");
    assert!(
        rows.last()
            .is_some_and(|row| row.contains("more changed lines")),
        "{rows:?}"
    );
    let huge = "x\n".repeat(APPROVAL_PREVIEW_BYTES);
    let arguments = serde_json::json!({ "path": "notes.txt", "content": huge });
    assert_eq!(
        approval_preview("write_file", &arguments, &root, 80, true),
        [format!(
            "new content is {APPROVAL_PREVIEW_BYTES} lines; diff not shown"
        )]
    );
}

#[test]
fn write_file_preview_shows_the_head_of_a_new_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
    let content: String = (1..=25).fold(String::new(), |mut text, n| {
        let _ = writeln!(text, "row {n}");
        text
    });
    let arguments = serde_json::json!({ "path": "new.txt", "content": content });
    let rows = approval_preview("write_file", &arguments, &root, 80, true);
    assert_eq!(rows[0], "new file, 25 lines");
    assert_eq!(rows[1], "+ row 1");
    assert_eq!(rows.len(), APPROVAL_PREVIEW_LINES + 1);
    assert_eq!(rows.last().map(String::as_str), Some("+ row 20"));
    let patch = serde_json::json!({
        "input": "*** Begin Patch\n*** Update File: a.txt\n@@\n-old\n+new\n*** End Patch\n",
    });
    let rows = approval_preview("apply_patch", &patch, &root, 80, true);
    assert!(rows.iter().any(|row| row.contains("- old")), "{rows:?}");
    assert!(rows.iter().any(|row| row.contains("+ new")), "{rows:?}");
    assert!(
        approval_preview(
            "shell",
            &serde_json::json!({"command": "ls"}),
            &root,
            80,
            true
        )
        .is_empty()
    );
    // An existing file outside the workspace is never read for a preview.
    let inner = root.join("inner");
    std::fs::create_dir(&inner).expect("inner");
    std::fs::write(root.join("secret.txt"), "hidden\n").expect("secret");
    let arguments = serde_json::json!({ "path": "../secret.txt", "content": "a\n" });
    assert_eq!(
        approval_preview("write_file", &arguments, &inner, 80, true),
        ["new content is 1 lines; diff not shown"]
    );
    let arguments = serde_json::json!({ "path": "../fresh.txt", "content": "a\n" });
    assert_eq!(
        approval_preview("write_file", &arguments, &inner, 80, true),
        ["new file, 1 line", "+ a"]
    );
}

#[test]
fn the_save_question_shows_the_exact_rule() {
    let rule = project_rule_text("shell", "cargo test*", Utf8Path::new("/w"));
    assert_eq!(rule, "allow shell \"cargo test*\" in /w");
    assert_eq!(
        save_rule_rows(&rule),
        [
            "  allow shell \"cargo test*\" in /w",
            "",
            "  y  yes",
            "  n  no"
        ]
    );
    let answer = ApprovalAnswer::from(ApprovalOutcome::AlwaysForProject);
    assert!(answer.always);
    assert!(!ApprovalAnswer::from(ApprovalOutcome::RunOnce).always);
    // Chaining has no safe pattern, so `p` is not offered for it.
    let menu = ApprovalMenu::for_request(&shell_request("cargo test && rm -rf x"));
    assert_eq!(menu.by_id("approve_always"), None);
}

#[test]
fn denial_text_carries_the_user_message() {
    use rune_term::input::ChoiceKey;
    assert_eq!(
        denial_reason("requires approval", "shell", Some("use make test instead")),
        "requires approval; the user denied this command and said: use make test instead"
    );
    assert_eq!(
        denial_reason("outside the workspace", "write_file", None),
        "outside the workspace; the user denied this change"
    );
    assert_eq!(
        denial_reason("r", "web_fetch", None),
        "r; the user denied this call"
    );
    assert_eq!(denial_row(Some("no")), "denied: no");
    assert_eq!(denial_row(None), "denied");
    let mut menu = ApprovalMenu::for_request(&shell_request("ls"));
    assert_eq!(
        approval_key(ChoiceKey::Bound("deny_with_message"), &mut menu),
        ApprovalStep::Comment
    );
    // The tab row can also be reached with the arrows.
    for _ in 0..6 {
        let _ = approval_key(ChoiceKey::Action(KeyAction::Down), &mut menu);
    }
    assert_eq!(
        approval_key(ChoiceKey::Action(KeyAction::Submit), &mut menu),
        ApprovalStep::Comment
    );
}

#[test]
fn enter_needs_an_arrow_first() {
    use rune_term::input::ChoiceKey;
    let mut menu = ApprovalMenu::for_request(&shell_request("ls"));
    let enter = ChoiceKey::Action(KeyAction::Submit);
    assert_eq!(approval_key(enter, &mut menu), ApprovalStep::Stay);
    assert_eq!(menu.highlight, None);
    // The first arrow shows the highlight on deny without moving it.
    assert_eq!(
        approval_key(ChoiceKey::Action(KeyAction::Down), &mut menu),
        ApprovalStep::Stay
    );
    assert_eq!(menu.highlight, Some(menu.deny_row()));
    let rows = menu.lines(
        false,
        &Theme::no_color(),
        ColorDepth::Ansi256,
        &rune_term::keys::Keymap::defaults(),
    );
    assert!(rows.iter().any(|row| row == "> n  deny"), "{rows:?}");
    assert_eq!(
        approval_key(enter, &mut menu),
        ApprovalStep::Answer(ApprovalOutcome::Deny)
    );
    let mut menu = ApprovalMenu::for_request(&shell_request("ls"));
    for _ in 0..4 {
        let _ = approval_key(ChoiceKey::Action(KeyAction::Up), &mut menu);
    }
    assert_eq!(
        approval_key(enter, &mut menu),
        ApprovalStep::Answer(ApprovalOutcome::RunOnce)
    );
}

#[test]
fn a_is_ignored_when_not_rememberable() {
    use rune_term::input::ChoiceKey;
    let mut menu = ApprovalMenu::for_request(&shell_request("git push origin main"));
    assert_eq!(
        approval_key(ChoiceKey::Char('a'), &mut menu),
        ApprovalStep::Stay
    );
    assert_eq!(
        approval_key(ChoiceKey::Char('p'), &mut menu),
        ApprovalStep::Stay
    );
    // No session choice is offered, and running it takes Enter after y.
    assert_eq!(menu.hint(), "y then enter runs it   n deny   tab comment");
    let offered = ApprovalMenu::for_request(&shell_request("ls"));
    assert_eq!(offered.hint(), "y once   a session   n deny   tab comment");
}

#[test]
fn destructive_actions_get_the_warning_label() {
    let lines = approval_lines(&shell_request("git push origin main"), 80);
    assert_eq!(
        lines,
        [
            "warning: shell wants to run:",
            "  git push origin main",
            "  in /w"
        ]
    );
    let lines = approval_lines(&shell_request("ls -la"), 80);
    assert_eq!(lines, ["shell wants to run:", "  ls -la", "  in /w"]);
    let (answer, _response) = channel::bounded(1);
    let edit = ApprovalRequest {
        tool: "write_file".to_owned(),
        target: "src/main.rs".to_owned(),
        reason: "outside the workspace".to_owned(),
        rememberable: true,
        project_pattern: None,
        preview: Vec::new(),
        header: None,
        cwd: None,
        answer,
    };
    assert_eq!(
        approval_lines(&edit, 80),
        [
            "write_file wants to change src/main.rs:",
            "  why: outside the workspace"
        ]
    );
}

#[test]
fn an_unextendable_file_is_left_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
    let config = root.join("config.toml");
    let before = "permission = { rules = [] }\n";
    rune_core::paths::write_private(&config, before).expect("config");
    let host = project_rule_host(&config);
    let err = host
        .save_project_rule("shell", "docker ps -a")
        .expect_err("refused");
    assert_eq!(
        err.message(),
        format!(
            "could not save the rule: {config} cannot be extended automatically; add it by hand"
        )
    );
    let hint = err.hint().expect("hint");
    assert!(
        hint.starts_with("[[permission.rules]]\ntool = \"shell\""),
        "{hint}"
    );
    assert!(hint.contains("match = \"docker ps *\""), "{hint}");
    assert_eq!(std::fs::read_to_string(&config).expect("read"), before);
    assert_eq!(host.decide("shell", Some("docker ps")).0, Outcome::Ask);
}

#[test]
fn approval_lines_show_hidden_characters_and_leave_a_backslash_alone() {
    let (answer, _response) = channel::bounded(1);
    let request = ApprovalRequest {
        tool: "shell".to_owned(),
        target: "printf 'a\\b'\n\t\u{1b}[2J\u{202e}TAIL-END".to_owned(),
        reason: "no rule allows it".to_owned(),
        rememberable: true,
        project_pattern: None,
        preview: Vec::new(),
        header: None,
        cwd: None,
        answer,
    };
    let lines = approval_lines(&request, 80).join("\n");
    // A line of the command ends where its line break is shown.
    assert!(
        lines.contains("  printf 'a\\b'<0a>\n    <09><1b>[2J<202e>TAIL-END\n"),
        "{lines}"
    );
    assert!(!lines.contains('\u{1b}'));
    assert!(!lines.contains('"'), "{lines}");
    let narrow = approval_lines(&request, 12);
    assert!(
        narrow
            .iter()
            .all(|line| rune_term::width::str_width(line) <= 12)
    );
    // The whole command is shown, never clipped.
    let joined: String = narrow.iter().map(|line| line.trim_start()).collect();
    assert!(joined.contains("TAIL-END"), "{narrow:?}");
}

#[test]
fn an_approval_prompt_that_cannot_be_displayed_denies() {
    let host = test_host();
    let (answer, _response) = channel::bounded(1);
    let request = ApprovalRequest {
        tool: "shell".to_owned(),
        target: "touch AUDIT_SHELL_OK".to_owned(),
        reason: "no rule allows it".to_owned(),
        rememberable: true,
        project_pattern: None,
        preview: Vec::new(),
        header: None,
        cwd: None,
        answer,
    };
    let mut reader = rune_term::input::KeyReader::new();
    assert_eq!(
        collect_approval(&request, &host, &mut reader).outcome,
        ApprovalOutcome::Deny
    );
}

/// A `shell` that fails for lack of network until the context grants it.
struct NetworkShell;

impl rune_tools::Tool for NetworkShell {
    fn name(&self) -> &'static str {
        "shell"
    }

    fn description(&self) -> &'static str {
        "Run a fixture command."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    fn activity(&self) -> rune_tools::Activity {
        rune_tools::Activity::Execute
    }

    fn call(
        &self,
        _arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        Ok(if context.network {
            ToolOutput::success("ok")
        } else {
            ToolOutput::failure(format!(
                "curl: (6) Could not resolve host: example.com\n{}",
                rune_tools::shell::NETWORK_NOTICE
            ))
        })
    }
}

/// A host whose `shell` is [`NetworkShell`], with approval input attached.
fn network_host() -> (SessionHost, channel::Receiver<ApprovalRequest>) {
    let mut host = test_host();
    host.registry
        .insert(Box::new(NetworkShell))
        .expect("register");
    let (requests, pending) = channel::unbounded();
    *host.approvals.requests.lock().expect("approvals") = Some(requests);
    (host, pending)
}

#[test]
fn a_network_failure_asks_once_and_reruns() {
    use std::sync::atomic::Ordering;
    let (host, pending) = network_host();
    let arguments = serde_json::json!({"command": "curl https://example.com"});
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| host.execute("shell", &arguments));
        let request = pending
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the network question");
        assert_eq!(request.tool, "network");
        assert_eq!(request.target, "commands in this session");
        assert_eq!(request.reason, "the command failed without network access");
        assert!(!request.rememberable);
        assert_eq!(request.project_pattern, None);
        assert_eq!(
            request.header.as_deref(),
            Some("allow network access for commands in this session? y/n")
        );
        assert_eq!(
            approval_lines(&request, 80)[0],
            "allow network access for commands in this session? y/n"
        );
        request
            .answer
            .send(ApprovalOutcome::RunOnce.into())
            .expect("allow");
        let output = worker.join().expect("worker").expect("output");
        assert_eq!(output.text, "ok");
        assert!(!output.is_error);
    });
    assert!(host.network.load(Ordering::Relaxed));
    assert_eq!(
        host.take_updates(),
        ["Commands now have network access.".to_owned()]
    );
    // The choice reaches later commands of the session.
    let later = host.execute("shell", &arguments).expect("later");
    assert_eq!(later.text, "ok");
    // A later failure keeps its notice and asks nothing.
    set_network(&host, Some("off"));
    let refused = host.execute("shell", &arguments).expect("refused");
    assert!(
        refused.text.contains(rune_tools::shell::NETWORK_NOTICE),
        "{}",
        refused.text
    );
    assert!(pending.try_recv().is_err(), "asked a second time");
}

#[test]
fn a_refused_network_question_keeps_the_first_output_and_offline_never_asks() {
    use std::sync::atomic::Ordering;
    let (host, pending) = network_host();
    let arguments = serde_json::json!({"command": "curl https://example.com"});
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| host.execute("shell", &arguments));
        let request = pending
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the network question");
        request
            .answer
            .send(ApprovalOutcome::Deny.into())
            .expect("deny");
        let output = worker.join().expect("worker").expect("output");
        assert!(output.is_error);
        assert!(output.text.contains(rune_tools::shell::NETWORK_NOTICE));
    });
    assert!(!host.network.load(Ordering::Relaxed));
    assert!(host.take_updates().is_empty());
    let again = host.execute("shell", &arguments).expect("again");
    assert!(again.text.contains(rune_tools::shell::NETWORK_NOTICE));
    assert!(pending.try_recv().is_err(), "asked after a no");

    let (offline, pending) = network_host();
    lock_value(&offline.endpoint).offline = true;
    let output = offline.execute("shell", &arguments).expect("offline");
    assert!(output.text.contains(rune_tools::shell::NETWORK_NOTICE));
    assert!(pending.try_recv().is_err(), "asked while offline");

    let (detached, _) = network_host();
    *detached.approvals.requests.lock().expect("approvals") = None;
    let output = detached.execute("shell", &arguments).expect("no input");
    assert!(output.text.contains(rune_tools::shell::NETWORK_NOTICE));
    assert!(!detached.approvals.network_asked.load(Ordering::Relaxed));
}

#[test]
fn an_action_that_cannot_be_remembered_runs_only_after_enter_confirms_it() {
    use rune_term::input::ChoiceKey;
    let request = ApprovalRequest {
        tool: "shell".to_owned(),
        target: "rm -rf build".to_owned(),
        reason: "no rule allows it".to_owned(),
        rememberable: false,
        project_pattern: None,
        preview: Vec::new(),
        header: None,
        cwd: None,
        answer: channel::bounded(1).0,
    };
    let mut menu = ApprovalMenu::for_request(&request);
    assert!(menu.confirm);
    assert!(menu.hint().starts_with("y then enter runs it"));
    let mut armed = false;
    let yes = ChoiceKey::Bound("approve_once");
    let enter = ChoiceKey::Action(KeyAction::Submit);
    // A held Enter approves nothing, and a held y only arms.
    for key in [enter, enter, yes, yes, yes] {
        assert_eq!(
            confirmed_key(&mut armed, key, &mut menu),
            ApprovalStep::Stay
        );
    }
    assert!(armed);
    assert_eq!(
        confirmed_key(&mut armed, enter, &mut menu),
        ApprovalStep::Answer(ApprovalOutcome::RunOnce)
    );
    // Any other key while armed acts as usual and disarms.
    let mut armed = false;
    let _ = confirmed_key(&mut armed, yes, &mut menu);
    assert_eq!(
        confirmed_key(&mut armed, ChoiceKey::Bound("deny"), &mut menu),
        ApprovalStep::Answer(ApprovalOutcome::Deny)
    );
    assert!(!armed);
}

#[test]
fn only_actions_that_can_be_undone_may_be_remembered() {
    assert!(rememberable("shell", "npm run e2e"));
    assert!(rememberable("write_file", "../outside/notes.txt"));
    assert!(!rememberable("shell", "rm -rf build"));
    assert!(!rememberable("shell", "git push --force"));
    // A destructive command later in the line, or in a script the line
    // hands a shell, is read as well.
    assert!(!rememberable("shell", "ls; rm -rf build"));
    assert!(!rememberable("shell", "cargo test && git push"));
    assert!(!rememberable("shell", "echo ok | sh -c 'rm -rf build'"));
    assert!(rememberable("shell", "cargo build && cargo test"));
    // Writing a file with a redirection can be remembered, so its approval
    // takes one key; the Unix approval test relies on this.
    assert!(rememberable(
        "shell",
        "printf AUDIT_SHELL_OK; printf x >> shell-ran"
    ));
    assert!(!rememberable(
        "shell",
        "Get-ChildItem; Remove-Item -Recurse build"
    ));
    assert!(!rememberable("web_fetch_private", "http://10.0.0.1"));
}

#[test]
fn an_edit_awaiting_approval_shows_the_lines_it_would_change() {
    let mut host = test_host();
    host.rules
        .get_mut()
        .expect("rules")
        .push(rune_policy::rules::Rule::ask(
            "edit_file",
            "*",
            rune_policy::decision::Layer::Session,
        ));
    let (sender, requests) = channel::unbounded::<ApprovalRequest>();
    *host.approvals.requests.lock().expect("slot") = Some(sender);
    let answerer = std::thread::spawn(move || {
        let request = requests
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the edit asks");
        let lines = approval_lines(&request, 80).join("\n");
        request
            .answer
            .send(ApprovalOutcome::Deny.into())
            .expect("answer");
        lines
    });
    let arguments = serde_json::json!({
        "path": "src/lib.rs",
        "edits": [{"old_string": "a\nold\nb", "new_string": "a\nnew\nb"}],
    });
    let (outcome, _) =
        Host::decide_with_arguments(&host, "edit_file", Some("src/lib.rs"), &arguments);
    assert_eq!(outcome, Outcome::Deny);
    let lines = answerer.join().expect("answered");
    assert!(lines.contains("    - old"), "{lines}");
    assert!(lines.contains("    + new"), "{lines}");
    // Shared lines are context, and the snippet's own numbers are not shown.
    assert!(lines.contains("\n      a\n"), "{lines}");
    assert!(!lines.contains("1 1"), "{lines}");
    assert!(host.approvals.preview.lock().expect("slot").is_empty());
}

#[test]
fn a_remembered_approval_covers_the_same_action_and_nothing_else() {
    let host = test_host();
    let (sender, requests) = channel::unbounded::<ApprovalRequest>();
    *host.approvals.requests.lock().expect("slot") = Some(sender);
    let answerer = std::thread::spawn(move || {
        let request = requests.recv().expect("one request");
        assert!(request.rememberable);
        request
            .answer
            .send(ApprovalOutcome::RememberForSession.into())
            .expect("answer");
    });
    let (outcome, _) = host.request_approval("shell", "npm run e2e", "asked".to_owned());
    assert_eq!(outcome, Outcome::Allow);
    answerer.join().expect("answered");

    // With no way left to ask, only the grant can allow anything.
    *host.approvals.requests.lock().expect("slot") = None;
    let (again, reason) = host.request_approval("shell", "npm run e2e", "asked".to_owned());
    assert_eq!(again, Outcome::Allow);
    assert!(
        reason.contains("approved earlier in this session"),
        "{reason}"
    );
    let (other, _) = host.request_approval("shell", "npm run e2e -- --all", "asked".to_owned());
    assert_eq!(other, Outcome::Ask);
}

#[test]
fn a_reason_is_put_to_the_user_in_ordinary_words() {
    let host = test_host();
    let turned_off = "cannot be undone here: checkpoints are turned off";
    for (target, reason, shown) in [
        (
            "make deploy",
            "ask: no rule matched `make deploy`, so the mode's default applies",
            PLAIN_APPROVAL_REASON,
        ),
        (
            "ls; make deploy",
            "ask: no rule matched `make deploy`, so the mode's default applies",
            "no rule covers `make deploy`",
        ),
        (
            "a.txt",
            "ask: matched `write_file *` at the user layer",
            "your rule `write_file *` asks about it",
        ),
        (
            "rm a.txt",
            "`rm a.txt` needs a person's approval: this session has no checkpoints",
            turned_off,
        ),
        (
            "git -C sub clean -fd",
            "`git -C sub clean -fd` needs a person's approval: the subcommand destroys state or \
             publishes an artifact",
            "deletes files that git does not keep",
        ),
        ("x", "outside the workspace", "outside the workspace"),
    ] {
        assert_eq!(host.reason_for_a_person(target, reason), shown, "{reason}");
    }
    *lock_value(&host.undo.preimage_dir) = Some(Utf8PathBuf::from("/kept"));
    assert_eq!(
        host.reason_for_a_person(
            "ls && rm a.txt",
            "`rm a.txt` needs a person's approval: this session has no checkpoints"
        ),
        "`rm a.txt` cannot be undone here: this folder is not a git repository"
    );
}

#[test]
fn what_the_user_did_themselves_is_told_from_a_refusal() {
    for (reason, own, row) in [
        ("r; the user denied this command", true, Some("denied: ls")),
        (
            "r; the user denied this change and said: no; not here",
            true,
            Some("denied: ls (no; not here)"),
        ),
        ("r; approval was cancelled", true, None),
        ("held by the safety reviewer: r", false, None),
        ("r; the user denied this once before", false, None),
    ] {
        assert_eq!(is_users_own(reason), own, "{reason}");
        if own {
            let shown = denial_of(reason, "shell", Some("ls"), false);
            assert_eq!(shown.as_deref(), row, "{reason}");
        }
    }
}
