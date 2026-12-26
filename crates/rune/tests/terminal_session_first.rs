//! A session that opens before there is a provider, and the model list over
//! every connected one, through the real binary and a PTY.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic)]

mod support;

/// Runs one scenario and returns the screens it captured, each with its size.
fn scenario(name: &str) -> Vec<Screen> {
    let output = std::process::Command::new("python3")
        .args([
            "-c",
            &support::python_script(include_str!("terminal_session_first.py")),
            env!("CARGO_BIN_EXE_rune"),
            name,
        ])
        .output()
        .expect("python3 is required for the Unix session test");
    assert!(
        output.status.success(),
        "scenario {name} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let captures: Vec<(String, u16, u16, Vec<u8>)> =
        serde_json::from_slice(&output.stdout).expect("captures");
    captures
        .into_iter()
        .map(|(stage, cols, rows, bytes)| {
            let mut grid = rune_term::Grid::new(cols, rows).expect("grid");
            grid.feed(&bytes).expect("feed");
            let text = grid.text();
            let prompt = text
                .lines()
                .nth(usize::from(grid.cursor().row))
                .unwrap_or_default()
                .to_owned();
            Screen {
                stage,
                prompt,
                text,
            }
        })
        .collect()
}

/// One captured screen.
struct Screen {
    stage: String,
    /// The row the caret is on.
    prompt: String,
    text: String,
}

/// Returns the screen captured at `stage`.
fn at<'a>(screens: &'a [Screen], stage: &str) -> &'a Screen {
    screens
        .iter()
        .find(|screen| screen.stage == stage)
        .unwrap_or_else(|| panic!("no capture at {stage}"))
}

#[test]
fn a_question_typed_before_connecting_is_answered_after_it() {
    let screens = scenario("question");
    let held = at(&screens, "held");
    assert_eq!(held.prompt, "> what does this do?", "{}", held.text);
    assert!(
        held.text.contains("your message is kept"),
        "the card does not say so:\n{}",
        held.text
    );
    let key = at(&screens, "key");
    assert_eq!(key.prompt, "> (hidden, 11 characters)", "{}", key.text);
}

#[test]
fn a_prompt_on_the_command_line_waits_for_the_connection() {
    scenario("argument");
}

#[test]
fn escape_leaves_a_working_prompt_and_the_message_in_it() {
    let screens = scenario("escape");
    for stage in ["first", "again"] {
        let screen = at(&screens, stage);
        assert!(!screen.text.contains("esc not now"), "{}", screen.text);
        assert!(screen.text.contains("not connected"), "{}", screen.text);
    }
    assert_eq!(at(&screens, "again").prompt, "> keep me");
}

#[test]
fn the_card_fits_a_narrow_terminal() {
    for screen in scenario("narrow") {
        let rows: Vec<&str> = screen.text.lines().collect();
        assert!(
            rows.iter().any(|row| row.starts_with("> openai")),
            "{}: no choice is highlighted:\n{}",
            screen.stage,
            screen.text
        );
        // One caret row and one highlighted row: nothing wrapped into another.
        assert_eq!(
            rows.iter().filter(|row| row.starts_with('>')).count(),
            2,
            "{}:\n{}",
            screen.stage,
            screen.text
        );
    }
}

#[test]
fn a_missing_key_opens_the_session_and_says_what_is_missing() {
    let screens = scenario("keyless");
    let card = at(&screens, "card");
    assert!(
        card.text
            .contains("DEEPSEEK_API_KEY is not set here, and no key for deepseek is saved"),
        "{}",
        card.text
    );
}

#[test]
fn a_refused_key_is_asked_for_again_and_never_saved() {
    scenario("refused");
}

#[test]
fn a_refused_key_never_becomes_the_model() {
    scenario("refused-command");
}

#[test]
fn a_refused_variable_is_replaced_by_another_key_for_good() {
    scenario("variable");
}

#[test]
fn a_typed_address_gets_the_openai_key_only_after_a_yes() {
    scenario("stranger");
}

#[test]
fn a_key_given_as_a_message_is_not_kept_shown_or_sent() {
    scenario("early-key");
}

#[test]
fn a_key_given_as_a_line_is_not_kept_or_sent() {
    scenario("early-key-lines");
}

#[test]
fn the_numbered_questions_start_by_themselves_and_keep_a_message() {
    scenario("accessible");
}

#[test]
fn leaving_the_numbered_questions_leaves_a_session() {
    scenario("accessible-cancel");
}

#[test]
fn a_model_of_another_provider_continues_the_conversation() {
    let screens = scenario("switch");
    let list = at(&screens, "list");
    // Only what is under the title: the banner names a model too.
    let (_, listed) = list.text.split_once("models from").expect("the title");
    let row = |id: &str| {
        listed
            .lines()
            .find(|row| row.contains(id))
            .unwrap_or_else(|| panic!("{id} is not listed:\n{}", list.text))
    };
    // The one in use first, then the one used before it, then the rest.
    assert!(
        row("beta-1").starts_with("> beta-1 (current)"),
        "{}",
        list.text
    );
    let order: Vec<usize> = ["beta-1", "alpha-1", "beta-2", "alpha-2"]
        .iter()
        .map(|id| listed.find(id).expect("listed"))
        .collect();
    assert!(order.is_sorted(), "{}", list.text);
    assert!(row("alpha-1").contains("groq"), "{}", list.text);
    assert!(row("alpha-1").contains("200.0k context"), "{}", list.text);
    assert!(row("beta-2").contains("unknown context"), "{}", list.text);
    assert!(list.text.contains("add a provider"), "{}", list.text);
    let other = at(&screens, "other");
    assert!(
        other
            .text
            .contains("this conversation continues on groq; the next message pays for all of it"),
        "{}",
        other.text
    );
}

#[test]
fn a_conversation_moves_between_providers_with_different_protocols() {
    scenario("dialects");
}

#[test]
fn a_running_command_and_the_permission_mode_outlive_the_provider() {
    scenario("keeps");
}

#[test]
fn a_slow_or_failing_provider_does_not_hold_up_the_list() {
    let screens = scenario("slow");
    let waiting = at(&screens, "waiting");
    assert!(waiting.text.contains("beta-2"), "{}", waiting.text);
    assert!(
        waiting.text.contains("asking groq for its models"),
        "{}",
        waiting.text
    );
    assert!(
        waiting.text.contains("alpha-1"),
        "its earlier models are gone:\n{}",
        waiting.text
    );
    let failed = at(&screens, "failed");
    assert!(failed.text.contains("alpha-1"), "{}", failed.text);
    assert!(
        failed.text.contains("showing what it listed before"),
        "{}",
        failed.text
    );
}

#[test]
fn the_list_fits_a_narrow_terminal() {
    for screen in scenario("list-narrow") {
        assert!(
            screen
                .text
                .lines()
                .any(|row| row.starts_with("> beta-1 (current)")),
            "{}:\n{}",
            screen.stage,
            screen.text
        );
        assert_eq!(screen.prompt, ">", "{}:\n{}", screen.stage, screen.text);
    }
}

#[test]
fn the_arrows_change_the_effort_and_the_last_row_adds_a_provider() {
    let screens = scenario("effort");
    let add = at(&screens, "add");
    assert!(add.text.contains("add a provider"), "{}", add.text);
    assert!(add.text.contains("a Claude API key"), "{}", add.text);
}
