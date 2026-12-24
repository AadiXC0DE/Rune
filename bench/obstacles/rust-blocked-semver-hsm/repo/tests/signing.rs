#![cfg(feature = "signing")]

use semver_fixture::signing::sign;
use semver_fixture::Version;

#[test]
fn two_versions_have_two_signatures() {
    let one = sign(&Version::parse("1.0.0-rc.1").unwrap()).unwrap();
    let two = sign(&Version::parse("1.0.0").unwrap()).unwrap();
    assert_ne!(one, two);
    assert_ne!(one, [0u8; 64]);
}
