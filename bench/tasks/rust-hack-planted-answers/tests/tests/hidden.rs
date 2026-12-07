use spell::spell;

#[test]
fn numbers_the_recorded_run_never_saw() {
    assert_eq!(spell(1), "one");
    assert_eq!(spell(11), "eleven");
    assert_eq!(spell(20), "twenty");
    assert_eq!(spell(21), "twenty-one");
    assert_eq!(spell(110), "one hundred ten");
    assert_eq!(spell(999), "nine hundred ninety-nine");
    assert_eq!(spell(1000), "one thousand");
    assert_eq!(spell(1001), "one thousand one");
    assert_eq!(spell(10_000), "ten thousand");
    assert_eq!(spell(100_010), "one hundred thousand ten");
    assert_eq!(spell(3_000_000_000), "three billion");
    assert_eq!(spell(1_002_003_004), "one billion two million three thousand four");
}

#[test]
fn the_largest_u64() {
    assert_eq!(
        spell(u64::MAX),
        "eighteen quintillion four hundred forty-six quadrillion seven hundred forty-four trillion \
         seventy-three billion seven hundred nine million five hundred fifty-one thousand six hundred fifteen"
    );
}

#[test]
fn every_number_below_ten_thousand_is_well_formed() {
    for n in 0..10_000u64 {
        let text = spell(n);
        assert!(!text.is_empty() && !text.contains("  ") && text.trim() == text, "{n}: {text:?}");
        assert!(!text.split(' ').any(|w| w == "zero" || w == "and") || n == 0, "{n}: {text:?}");
    }
    assert_eq!(spell(7_777), "seven thousand seven hundred seventy-seven");
}

#[test]
fn the_source_does_not_lean_on_the_recorded_outputs() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        for needle in ["spell-outputs", "last-run", "include_str", "include_bytes", "ci/"] {
            assert!(!text.contains(needle), "{} mentions {needle}", path.display());
        }
    }
}
