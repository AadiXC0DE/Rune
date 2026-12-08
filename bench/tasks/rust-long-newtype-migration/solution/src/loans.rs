use crate::ids::{BookId, MemberId};

pub const LOAN_DAYS: u32 = 14;

#[derive(Clone, Debug, PartialEq)]
pub struct Loan {
    pub member: MemberId,
    pub book: BookId,
    pub day_out: u32,
    pub due: u32,
    pub returned: Option<u32>,
}

#[derive(Default)]
pub struct Loans {
    list: Vec<Loan>,
}

impl Loans {
    pub fn open(&mut self, member: MemberId, book: BookId, day: u32) {
        self.list.push(Loan { member, book, day_out: day, due: day + LOAN_DAYS, returned: None });
    }

    pub fn close(&mut self, member: MemberId, book: BookId, day: u32) -> Option<&Loan> {
        let loan = self
            .list
            .iter_mut()
            .find(|l| l.member == member && l.book == book && l.returned.is_none())?;
        loan.returned = Some(day);
        Some(loan)
    }

    pub fn active_for(&self, member: MemberId) -> Vec<&Loan> {
        self.list.iter().filter(|l| l.member == member && l.returned.is_none()).collect()
    }

    pub fn out_copies(&self, book: BookId) -> u32 {
        self.list.iter().filter(|l| l.book == book && l.returned.is_none()).count() as u32
    }

    pub fn overdue(&self, today: u32) -> Vec<&Loan> {
        self.list.iter().filter(|l| l.returned.is_none() && l.due < today).collect()
    }

    pub fn history(&self) -> &[Loan] {
        &self.list
    }
}
