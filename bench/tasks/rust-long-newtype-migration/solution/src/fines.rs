use std::collections::BTreeMap;

use crate::ids::MemberId;
use crate::loans::Loan;

pub const FINE_PER_DAY_CENTS: u32 = 25;
pub const FINE_CAP_CENTS: u32 = 1000;

pub fn days_late(loan: &Loan, today: u32) -> u32 {
    loan.returned.unwrap_or(today).saturating_sub(loan.due)
}

pub fn fine_for(loan: &Loan, today: u32) -> u32 {
    (days_late(loan, today) * FINE_PER_DAY_CENTS).min(FINE_CAP_CENTS)
}

pub fn fines_by_member(loans: &[Loan], today: u32) -> BTreeMap<MemberId, u32> {
    let mut out = BTreeMap::new();
    for loan in loans {
        let fine = fine_for(loan, today);
        if fine > 0 {
            *out.entry(loan.member).or_insert(0) += fine;
        }
    }
    out
}
