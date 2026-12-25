use crate::util::{Dir, TestCommand};

const LOG: &str = "a\nb\nfoo\nc\nfoo\nd\n";

// The project's own test of the change.
rgtest!(inverted_limit_line_by_line, |dir: Dir, mut cmd: TestCommand| {
    dir.create("h.log", LOG);
    cmd.args(&["-n", "-v", "-m", "2", "-A", "1", r"\Afoo", "h.log"]);
    eqnice!("1:a\n2:b\n3-foo\n", cmd.stdout());
});

rgtest!(inverted_limit_simple_pattern, |dir: Dir, mut cmd: TestCommand| {
    dir.create("h.log", LOG);
    cmd.args(&["-n", "-v", "-m", "2", "-A", "1", "foo", "h.log"]);
    eqnice!("1:a\n2:b\n3-foo\n", cmd.stdout());
});

rgtest!(inverted_limit_without_context, |dir: Dir, mut cmd: TestCommand| {
    dir.create("h.log", LOG);
    cmd.args(&["-n", "-v", "-m", "3", r"\Afoo", "h.log"]);
    eqnice!("1:a\n2:b\n4:c\n", cmd.stdout());
});

rgtest!(limit_that_is_not_inverted, |dir: Dir, mut cmd: TestCommand| {
    dir.create("h.log", LOG);
    cmd.args(&["-n", "-m", "1", "-A", "1", r"\Afoo", "h.log"]);
    eqnice!("3:foo\n4-c\n", cmd.stdout());
});

// The limit is reached with the last line of the first 64 KiB, so that the
// context belongs to the next read.
rgtest!(inverted_limit_at_the_end_of_a_read, |dir: Dir, mut cmd: TestCommand| {
    let first = "aaaaaaa\n".repeat(8192);
    dir.create("big.log", &format!("{first}NEEDLE\nb\nc\nd\n"));
    cmd.args(&["--no-mmap", "-n", "-v", "-m", "8192", "-A", "1"]);
    let got = cmd.args(&["NEEDLE", "big.log"]).stdout();
    let last: Vec<&str> = got.lines().skip(8190).collect();
    assert_eq!(last, ["8191:aaaaaaa", "8192:aaaaaaa", "8193-NEEDLE"]);
});
