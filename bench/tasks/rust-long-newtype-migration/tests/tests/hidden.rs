use lending::fines::fines_by_member;
use lending::report::{member_line, members_report, overdue_report};
use lending::search::{by_author, published_between, read_book_id};
use lending::{BookId, LendError, Library, MemberId};

fn wants_member(id: MemberId) -> u32 {
    id.0
}

fn wants_book(id: BookId) -> u32 {
    id.0
}

#[test]
fn every_api_takes_typed_ids() {
    let mut lib = Library::new();
    let m: MemberId = lib.members.join("Cy", 1);
    let b: BookId = lib.catalog.add("Ulysses", "James Joyce", 1922, 1);
    assert_eq!(wants_member(m), 1);
    assert_eq!(wants_book(b), 1);
    assert!(lib.members.rename(m, "Cyd"));
    assert!(lib.catalog.add_copies(b, 1));
    assert_eq!(lib.members.get(m).map(|x| x.id), Some(m));
    assert_eq!(lib.catalog.get(b).map(|x| x.id), Some(b));
    assert_eq!(lib.loans.active_for(m).len(), 0);
    assert_eq!(lib.loans.out_copies(b), 0);
    assert_eq!(member_line(lib.members.get(m).unwrap(), 0), "M0001 Cyd 0/1");
}

#[test]
fn lending_errors_name_the_ids() {
    let mut lib = Library::new();
    let m = lib.members.join("Di", 1);
    let b = lib.catalog.add("Kim", "Rudyard Kipling", 1901, 3);
    let c = lib.catalog.add("Nostromo", "Joseph Conrad", 1904, 3);
    assert_eq!(lib.lend(MemberId(9), b, 1), Err(LendError::NoSuchMember(MemberId(9))));
    assert_eq!(lib.lend(m, BookId(9), 1), Err(LendError::NoSuchBook(BookId(9))));
    lib.lend(m, b, 1).unwrap();
    assert_eq!(lib.lend(m, c, 1), Err(LendError::LimitReached(m)));
    assert_eq!(lib.give_back(m, c, 2), None);
    assert_eq!(lib.give_back(m, b, 100), Some(1000));
}

#[test]
fn search_returns_book_ids() {
    let mut lib = Library::new();
    let a = lib.catalog.add("Persuasion", "Jane Austen", 1817, 1);
    lib.catalog.add("Middlemarch", "George Eliot", 1871, 1);
    let c = lib.catalog.add("Emma", "jane austen", 1815, 1);
    assert_eq!(by_author(&lib.catalog, "AUSTEN"), vec![a, c]);
    assert_eq!(published_between(&lib.catalog, 1800, 1820), vec![a, c]);
    assert_eq!(read_book_id(" B0003 "), Some(c));
    assert_eq!(read_book_id("3"), None);
    assert_eq!(read_book_id("M0003"), None);
}

#[test]
fn fines_are_keyed_by_member_id() {
    let mut lib = Library::new();
    let a = lib.members.join("A", 5);
    let b = lib.members.join("B", 5);
    let book = lib.catalog.add("T", "U", 2000, 5);
    lib.lend(a, book, 0).unwrap();
    lib.lend(b, book, 0).unwrap();
    lib.lend(b, book, 0).unwrap();
    lib.give_back(a, book, 14);
    let fines = fines_by_member(lib.loans.history(), 20);
    assert_eq!(fines.into_iter().collect::<Vec<_>>(), vec![(b, 300)]);
}

#[test]
fn reports_use_the_printed_forms() {
    let mut lib = Library::new();
    for name in ["A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K"] {
        lib.members.join(name, 2);
    }
    let book = lib.catalog.add("Long", "Writer", 1999, 20);
    lib.lend(MemberId(11), book, 0).unwrap();
    assert!(members_report(&lib).ends_with("M0010 J 0/2\nM0011 K 1/2"));
    assert_eq!(overdue_report(&lib, 15), "M0011 K: B0001 Long (1 days, $0.25)");
}
