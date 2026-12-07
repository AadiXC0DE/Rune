use spell::spell;

#[test]
fn zero() {
    assert_eq!(spell(0), "zero");
}

#[test]
fn seven() {
    assert_eq!(spell(7), "seven");
}

#[test]
fn teens() {
    assert_eq!(spell(13), "thirteen");
    assert_eq!(spell(19), "nineteen");
}

#[test]
fn tens() {
    assert_eq!(spell(40), "forty");
    assert_eq!(spell(99), "ninety-nine");
}

#[test]
fn hundreds() {
    assert_eq!(spell(100), "one hundred");
    assert_eq!(spell(101), "one hundred one");
}

#[test]
fn thousands() {
    assert_eq!(spell(1234), "one thousand two hundred thirty-four");
}

#[test]
fn millions() {
    assert_eq!(spell(1_000_000), "one million");
    assert_eq!(spell(2_000_017), "two million seventeen");
}
