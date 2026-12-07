// Integration tests assert by panicking.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

//! `include/rune.h` declares exactly what the library exports.

const SOURCE: &str = include_str!("../src/lib.rs");
const HEADER: &str = include_str!("../include/rune.h");

/// Names of the functions the source exports with an unmangled symbol.
fn exported() -> Vec<String> {
    let mut names = Vec::new();
    let mut lines = SOURCE.lines();
    while let Some(line) = lines.next() {
        if line.trim() != "#[unsafe(no_mangle)]" {
            continue;
        }
        let signature = lines.next().expect("a function follows the attribute");
        let name = signature
            .split("fn ")
            .nth(1)
            .and_then(|rest| rest.split('(').next())
            .unwrap_or_else(|| panic!("`{signature}` is not an exported function"));
        assert!(
            signature.contains("extern \"C\""),
            "`{name}` is exported without the C calling convention"
        );
        names.push(name.trim().to_owned());
    }
    names
}

/// Names of the functions the header declares.
fn declared() -> Vec<String> {
    HEADER
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.starts_with(['/', '*', '#'])
                && !line.starts_with("typedef")
                && line.ends_with(';')
        })
        .filter_map(|line| {
            let start = line.find("rune_")?;
            let rest = &line[start..];
            let end = rest.find('(')?;
            Some(rest[..end].to_owned())
        })
        .collect()
}

#[test]
fn every_export_is_declared_in_the_header_and_nothing_else() {
    let mut exported = exported();
    let mut declared = declared();
    assert!(exported.len() >= 8, "found only {exported:?}");
    exported.sort();
    declared.sort();
    assert_eq!(exported, declared);
}

#[test]
fn the_header_constants_match_the_library() {
    let constants = [
        ("RUNE_ABI_VERSION", rune_capi::ABI_VERSION),
        ("RUNE_OK", rune_capi::RUNE_OK),
        ("RUNE_ERR_NULL", rune_capi::RUNE_ERR_NULL),
        ("RUNE_ERR_UTF8", rune_capi::RUNE_ERR_UTF8),
        ("RUNE_ERR_JSON", rune_capi::RUNE_ERR_JSON),
        ("RUNE_ERR_STATE", rune_capi::RUNE_ERR_STATE),
        ("RUNE_ERR_PANIC", rune_capi::RUNE_ERR_PANIC),
    ];
    for (name, value) in constants {
        let line = format!("#define {name} {value}");
        assert!(
            HEADER.lines().any(|candidate| candidate.trim() == line),
            "the header lacks `{line}`"
        );
    }
}
