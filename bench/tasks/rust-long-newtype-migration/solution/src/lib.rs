#![warn(missing_docs)]
//! A small lending library: members, a catalog, loans and fines.

pub mod books;
pub mod fines;
pub mod ids;
pub mod loans;
pub mod members;
pub mod report;
pub mod search;

pub use books::{Book, Catalog};
pub use ids::{BookId, MemberId};
pub use loans::{Loan, Loans};
pub use members::{Member, Members};

#[derive(Debug, PartialEq, Eq)]
pub enum LendError {
    NoSuchMember(MemberId),
    NoSuchBook(BookId),
    NoCopies(BookId),
    LimitReached(MemberId),
}

#[derive(Default)]
pub struct Library {
    pub catalog: Catalog,
    pub members: Members,
    pub loans: Loans,
}

impl Library {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn available(&self, book: BookId) -> u32 {
        let copies = self.catalog.get(book).map_or(0, |b| b.copies);
        copies.saturating_sub(self.loans.out_copies(book))
    }

    pub fn lend(&mut self, member: MemberId, book: BookId, day: u32) -> Result<(), LendError> {
        let who = self.members.get(member).ok_or(LendError::NoSuchMember(member))?;
        if self.catalog.get(book).is_none() {
            return Err(LendError::NoSuchBook(book));
        }
        if self.loans.active_for(member).len() >= who.max_loans {
            return Err(LendError::LimitReached(member));
        }
        if self.available(book) == 0 {
            return Err(LendError::NoCopies(book));
        }
        self.loans.open(member, book, day);
        Ok(())
    }

    /// Returns a book; the fine in cents, or None when there was no such loan.
    pub fn give_back(&mut self, member: MemberId, book: BookId, day: u32) -> Option<u32> {
        let loan = self.loans.close(member, book, day)?;
        Some(fines::fine_for(loan, day))
    }
}
