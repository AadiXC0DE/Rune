//! R-075: retry status through the real binary, HTTP transport, and renderer.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic)]

mod support;

#[test]
fn two_provider_failures_count_down_then_show_the_active_retry() {
    let output = std::process::Command::new("python3")
        .args([
            "-c",
            &support::python_script(include_str!("terminal_retry.py")),
            env!("CARGO_BIN_EXE_rune"),
        ])
        .output()
        .expect("python3 is required for the Unix terminal retry test");
    assert!(
        output.status.success(),
        "terminal retry failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let captures: Vec<(String, Vec<u8>)> =
        serde_json::from_slice(&output.stdout).expect("captures");
    assert_eq!(captures.len(), 5);
    let mut grid = rune_term::Grid::new(80, 24).expect("grid");
    for (status, bytes) in captures {
        grid.feed(&bytes).expect("replay");
        let screen = grid.text();
        let hints =
            screen.matches("/ commands").count() + screen.matches("enter tell it now").count();
        assert_eq!(hints, 1, "{screen}");
        assert_eq!(
            screen.matches("auto · retry-fixture").count(),
            1,
            "{screen}"
        );
        if status == "completed" {
            assert!(!screen.contains("provider retry"), "{screen}");
            assert!(screen.contains("RETRY-RECOVERED"), "{screen}");
        } else if status.contains("retrying in") {
            // A waiting retry is counted down on the activity row, not the
            // status row.
            assert!(!screen.contains("provider retry"), "{screen}");
            // The seconds count down between frames; the attempt does not.
            let attempt = status.split_once(" (").map_or("", |(_, rest)| rest);
            let row = screen
                .lines()
                .find(|row| row.contains(", retrying in ") && row.contains(attempt))
                .unwrap_or_else(|| panic!("activity row: {screen}"));
            assert!(!row.contains("auto ·"), "{screen}");
            assert!(screen.contains("esc stop"), "{screen}");
        } else {
            assert_eq!(screen.matches("provider retry").count(), 1, "{screen}");
            assert!(screen.contains(&status), "{screen}");
            let row = screen
                .lines()
                .find(|row| row.contains("provider retry"))
                .expect("retry row");
            assert!(
                row.contains("· auto ·"),
                "retry escaped the status row: {screen}"
            );
        }
    }
}
