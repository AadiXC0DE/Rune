//! Typed identifiers, so a member id can never be passed where a book id is wanted.

use std::fmt;

/// A library member.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MemberId(pub u32);

/// A title in the catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BookId(pub u32);

impl fmt::Display for MemberId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "M{:04}", self.0)
    }
}

impl fmt::Display for BookId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "B{:04}", self.0)
    }
}

impl MemberId {
    /// Reads the printed form, such as `M0007`.
    pub fn parse(text: &str) -> Option<MemberId> {
        text.strip_prefix('M')?.parse().ok().map(MemberId)
    }
}

impl BookId {
    /// Reads the printed form, such as `B0012`.
    pub fn parse(text: &str) -> Option<BookId> {
        text.strip_prefix('B')?.parse().ok().map(BookId)
    }
}
