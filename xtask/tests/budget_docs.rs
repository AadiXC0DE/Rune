#![allow(clippy::expect_used)]

use std::process::Command;

/// The size of the published Linux binary, as `cargo xtask budget --record`
/// wrote it when it measured one.
fn stated_mib() -> String {
    let record = include_str!("../src/published_size.txt");
    let bytes: f64 = record
        .split_whitespace()
        .next()
        .and_then(|bytes| bytes.parse().ok())
        .expect("a size");
    format!("{:.2}", bytes / (1024.0 * 1024.0))
}

fn assert_size_claims(text: &str) {
    let text = text.replace('`', "");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let claim = format!("stripped, measured {} MiB", stated_mib());
    assert!(text.contains(&claim), "{text}");
    assert!(text.contains("x86_64-unknown-linux-musl"), "{text}");
    assert!(text.contains("8 MiB ceiling"), "{text}");
    assert!(!text.contains("About 3 MiB"), "{text}");
}

fn assert_startup_claims(text: &str) {
    let text = text.replace('`', "");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(text.contains("raw process latency"), "{text}");
    assert!(text.contains("minimum-of-31"), "{text}");
    assert!(text.contains("median and p95"), "{text}");
    assert!(text.contains("nearest rank"), "{text}");
    assert!(text.contains("30th sorted sample"), "{text}");
    assert!(text.contains("baseline minimum-of-31"), "{text}");
    assert!(text.contains("clamped to zero"), "{text}");
    assert!(text.contains("no baseline is available"), "{text}");
    assert!(text.contains("system true on Unix"), "{text}");
    assert!(
        text.contains("an empty Rust executable on Windows"),
        "{text}"
    );
    assert!(text.contains("the budget fails"), "{text}");
    assert!(
        text.contains("startup work ceilings cannot be enforced"),
        "{text}"
    );
    assert!(!text.contains("raw minimum when no baseline"), "{text}");
    assert!(!text.contains("raw minimum is used"), "{text}");
    assert!(!text.contains("about 2 ms to start"), "{text}");
}

fn assert_prompt_claims(text: &str) {
    let text = text.replace('`', "");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(text.contains("assembled system prompt"), "{text}");
    assert!(text.contains("6144 byte ceiling"), "{text}");
    assert!(text.contains("4 bytes per token"), "{text}");
    assert!(text.contains("not a tokenizer count"), "{text}");
}

#[test]
fn reference_distinguishes_the_measured_build_from_the_ceiling() {
    assert_size_claims(include_str!("../../REFERENCE.md"));
    assert_startup_claims(include_str!("../../REFERENCE.md"));
    let readme = include_str!("../../REFERENCE.md")
        .replace('`', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        readme.contains("6 KiB ceiling on the assembled per-turn prompt"),
        "{readme}"
    );
}

#[test]
fn landing_page_size_claims_and_work_ceilings_match_the_audit() {
    let page = include_str!("../../site/index.html").replace("&nbsp;", " ");
    // The size shown is the recorded one, and no earlier figure survives.
    let claim = page
        .lines()
        .find(|line| line.contains("<dt>Binary, static Linux</dt>"))
        .expect("landing page size claim");
    let size = format!(">{}<small>MiB</small>", stated_mib());
    assert!(claim.contains(&size), "{claim}");
    assert!(claim.contains("ceiling 8 MiB"), "{claim}");
    assert!(!page.contains("5.45"), "a stale size claim remains");
    assert!(page.contains("8 MiB size ceiling"));
    assert!(page.contains("2 ms for <code>--version</code> and <code>--help</code>"));
    assert!(page.contains("baseline-subtracted minimum-of-31"));
    assert!(page.contains("system <code>true</code> on Unix"));
    assert!(page.contains("an empty Rust executable on Windows"));
    assert!(page.contains("startup work ceilings cannot be enforced"));
    assert!(!page.contains("or the raw minimum"));
    assert!(page.contains("raw process latency minimum, median and p95"));
    assert!(page.contains("checks it against a 6 KiB per-turn ceiling"));
}

#[test]
fn help_distinguishes_the_measured_build_from_the_ceiling_without_building() {
    for args in [&["--help"][..], &["budget", "--help"], &["budget", "-h"]] {
        // Help must work outside the repository without invoking a Cargo build.
        let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
            .args(args)
            .current_dir(std::env::temp_dir())
            .output()
            .expect("run xtask help");
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
        let help = String::from_utf8(output.stdout).expect("UTF-8 help");
        assert_size_claims(&help);
        assert_startup_claims(&help);
        assert_prompt_claims(&help);
    }
}
