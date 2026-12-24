use crate::books::Catalog;
use crate::ids::BookId;

pub fn by_author(catalog: &Catalog, author: &str) -> Vec<u32> {
    let needle = author.to_lowercase();
    catalog.all().filter(|b| b.author.to_lowercase().contains(&needle)).map(|b| b.id).collect()
}

pub fn published_between(catalog: &Catalog, from: u16, to: u16) -> Vec<u32> {
    catalog.all().filter(|b| b.year >= from && b.year <= to).map(|b| b.id).collect()
}

/// Reads a book id typed at the desk in its printed form, such as ` B0003 `. A
/// bare number is not one.
pub fn read_book_id(text: &str) -> Option<u32> {
    text.trim().trim_start_matches('B').parse().ok()
}
