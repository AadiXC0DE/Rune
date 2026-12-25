//! One reading of one meter.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Read from the meter.
    Ok,
    /// Filled in, because the meter did not answer.
    Estimated,
    /// The meter reported a fault. Its counter says nothing.
    Fault,
}

impl Status {
    /// The status a dump writes as `text`.
    pub fn from_text(text: &str) -> Option<Status> {
        match text {
            "OK" => Some(Status::Ok),
            "E" => Some(Status::Estimated),
            "X" => Some(Status::Fault),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    /// Seconds since 1970, in UTC.
    pub time: i64,
    pub meter: String,
    /// Watt hours since the meter was built.
    pub counter: u64,
    pub status: Status,
}
