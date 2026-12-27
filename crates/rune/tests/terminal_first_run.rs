//! What a session starts with and `/init`, through the real binary and a PTY.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic)]

mod support;

fn scenario(name: &str) {
    let output = std::process::Command::new("python3")
        .args([
            "-c",
            &support::python_script(include_str!("terminal_first_run.py")),
            env!("CARGO_BIN_EXE_rune"),
            name,
        ])
        .output()
        .expect("python3 is required for the Unix first run test");
    assert!(
        output.status.success(),
        "first run scenario {name} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_first_start_connects_from_inside_the_session() {
    scenario("first");
}

#[test]
fn escape_puts_the_card_away_without_writing_or_quitting() {
    scenario("leave");
}

#[test]
fn enter_alone_starts_a_session_on_an_exported_key() {
    scenario("ready");
}

#[test]
fn an_endpoint_that_does_not_answer_leads_back_to_the_card() {
    scenario("again");
}

#[test]
fn a_session_without_a_list_starts_on_the_default_model() {
    scenario("unlisted");
}

#[test]
fn a_picker_with_nothing_to_list_asks_for_a_model_id() {
    scenario("nothing");
}

#[test]
fn a_start_shows_the_folder_and_what_one_can_say() {
    scenario("start");
}

#[test]
fn init_sends_the_fixed_prompt_and_echoes_the_command() {
    scenario("init");
}
