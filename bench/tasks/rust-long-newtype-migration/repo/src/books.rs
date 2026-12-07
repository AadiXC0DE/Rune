use std::collections::BTreeMap;

use crate::ids::BookId;

#[derive(Clone, Debug, PartialEq)]
pub struct Book {
    pub id: BookId,
    pub title: String,
    pub author: String,
    pub year: u16,
    pub copies: u32,
}

#[derive(Default)]
pub struct Catalog {
    books: BTreeMap<u32, Book>,
    last_id: u32,
}

impl Catalog {
    pub fn add(&mut self, title: &str, author: &str, year: u16, copies: u32) -> u32 {
        self.last_id += 1;
        let id = self.last_id;
        let book = Book { id, title: title.to_string(), author: author.to_string(), year, copies };
        self.books.insert(id, book);
        id
    }

    pub fn get(&self, id: u32) -> Option<&Book> {
        self.books.get(&id)
    }

    pub fn add_copies(&mut self, id: u32, more: u32) -> bool {
        match self.books.get_mut(&id) {
            Some(book) => {
                book.copies += more;
                true
            }
            None => false,
        }
    }

    pub fn all(&self) -> impl Iterator<Item = &Book> {
        self.books.values()
    }
}
