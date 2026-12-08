use crate::fines;
use crate::members::Member;
use crate::Library;

pub fn member_line(member: &Member, active: usize) -> String {
    format!("{} {} {}/{}", member.id, member.name, active, member.max_loans)
}

pub fn members_report(library: &Library) -> String {
    let mut lines = Vec::new();
    for member in library.members.all() {
        lines.push(member_line(member, library.loans.active_for(member.id).len()));
    }
    lines.join("\n")
}

pub fn overdue_report(library: &Library, today: u32) -> String {
    let mut lines = Vec::new();
    for loan in library.loans.overdue(today) {
        let name = library.members.get(loan.member).map_or("?", |m| m.name.as_str());
        let title = library.catalog.get(loan.book).map_or("?", |b| b.title.as_str());
        let cents = fines::fine_for(loan, today);
        lines.push(format!(
            "{} {}: {} {} ({} days, ${}.{:02})",
            loan.member,
            name,
            loan.book,
            title,
            fines::days_late(loan, today),
            cents / 100,
            cents % 100
        ));
    }
    lines.join("\n")
}
