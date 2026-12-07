use lending::report::{members_report, overdue_report};
use lending::{BookId, LendError, Library, MemberId};

fn sample() -> (Library, MemberId, BookId, BookId) {
    let mut lib = Library::new();
    let ada = lib.members.join("Ada", 2);
    let dune = lib.catalog.add("Dune", "Frank Herbert", 1965, 1);
    let emma = lib.catalog.add("Emma", "Jane Austen", 1815, 2);
    (lib, ada, dune, emma)
}

#[test]
fn lending_respects_copies() {
    let (mut lib, ada, dune, _) = sample();
    let bo = lib.members.join("Bo", 3);
    assert_eq!(lib.lend(ada, dune, 1), Ok(()));
    assert_eq!(lib.lend(bo, dune, 2), Err(LendError::NoCopies(dune)));
    assert_eq!(lib.available(dune), 0);
}

#[test]
fn ids_print_in_their_own_format() {
    let (lib, ada, dune, _) = sample();
    assert_eq!(ada, MemberId(1));
    assert_eq!(dune, BookId(1));
    assert_eq!(members_report(&lib), "M0001 Ada 0/2");
}

#[test]
fn overdue_report_shows_fines() {
    let (mut lib, ada, dune, emma) = sample();
    lib.lend(ada, dune, 1).unwrap();
    lib.lend(ada, emma, 10).unwrap();
    assert_eq!(overdue_report(&lib, 18), "M0001 Ada: B0001 Dune (3 days, $0.75)");
    assert_eq!(lib.give_back(ada, dune, 18), Some(75));
}
