//! What requests cost, and which of them no price is known for yet.
//!
//! A price list can arrive after the first requests were made, or never. A
//! request without a price is kept and priced later, and until then a total
//! says that part of it is unknown: an amount that leaves a request out is
//! never shown as the whole.

use jiff::Timestamp;

use crate::stream::Usage;

/// A request waiting for a price.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Request {
    provider: String,
    model: String,
    usage: Usage,
    /// When it was made: some prices follow the clock.
    at: Timestamp,
}

/// The cost of a group of requests.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Tally {
    spent: Option<u64>,
    unpriced: Vec<Request>,
}

impl Tally {
    /// Adds a request that was just made. `cost` is in millionths of a dollar,
    /// absent when no price is known. The same model may cost something else at
    /// another provider, so both are kept until it is.
    pub fn add(&mut self, provider: &str, model: &str, usage: &Usage, cost: Option<u64>) {
        match cost {
            Some(cost) => self.spent = Some(self.spent.unwrap_or(0).saturating_add(cost)),
            None => self.unpriced.push(Request {
                provider: provider.to_owned(),
                model: model.to_owned(),
                usage: *usage,
                at: crate::transport::now_timestamp(),
            }),
        }
    }

    /// Prices the requests that had no price when they were made, where
    /// `price`, given the provider and the model, now knows one.
    pub fn settle(&mut self, price: impl Fn(&str, &str, &Usage, Timestamp) -> Option<u64>) {
        let spent = &mut self.spent;
        self.unpriced.retain(|request| {
            let cost = price(
                &request.provider,
                &request.model,
                &request.usage,
                request.at,
            );
            if let Some(cost) = cost {
                *spent = Some(spent.unwrap_or(0).saturating_add(cost));
            }
            cost.is_none()
        });
    }

    /// Returns what is known of the cost.
    #[must_use]
    pub fn cost(&self) -> Cost {
        Cost {
            known: self.spent,
            unpriced: u64::try_from(self.unpriced.len()).unwrap_or(u64::MAX),
        }
    }
}

/// What is known of a cost.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Cost {
    /// The priced part in millionths of a dollar, absent when nothing is priced.
    pub known: Option<u64>,
    /// Requests no price is known for.
    pub unpriced: u64,
}

impl Cost {
    /// Returns the cost of both groups of requests.
    #[must_use]
    pub fn plus(self, other: Self) -> Self {
        Self {
            known: match (self.known, other.known) {
                (Some(one), Some(two)) => Some(one.saturating_add(two)),
                (one, two) => one.or(two),
            },
            unpriced: self.unpriced.saturating_add(other.unpriced),
        }
    }

    /// Returns the whole cost, absent while any request is without a price.
    #[must_use]
    pub const fn whole(self) -> Option<u64> {
        if self.unpriced == 0 { self.known } else { None }
    }

    /// Says the cost in words: `$0.0123`, `at least $0.0123` when a part is
    /// unknown, or `cost unknown`. Absent when nothing was requested. A known part
    /// under a hundredth of a cent says nothing of the whole, so it is left out.
    #[must_use]
    pub fn words(self, amount: impl Fn(u64) -> String) -> Option<String> {
        match (self.known, self.unpriced) {
            (known, 0) => known.map(amount),
            (Some(known), _) if known >= 100 => Some(format!("at least {}", amount(known))),
            _ => Some(UNKNOWN.to_owned()),
        }
    }
}

/// How a cost nobody can state is written.
pub const UNKNOWN: &str = "cost unknown";

/// Writes an amount for a line with little room: `$0.0123`.
///
/// One too small for four decimals is said to be small, because `$0.0000`
/// reads as free.
#[must_use]
pub fn short_dollars(micro: u64) -> String {
    let hundreds = micro.saturating_add(50) / 100;
    match (micro, hundreds) {
        (0, _) => "$0".to_owned(),
        (_, 0) => "<$0.0001".to_owned(),
        _ => format!("${}.{:04}", hundreds / 10_000, hundreds % 10_000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u64) -> Usage {
        Usage {
            input_tokens: Some(input),
            ..Usage::default()
        }
    }

    #[test]
    fn a_request_is_priced_once_its_price_is_known() {
        let mut tally = Tally::default();
        assert_eq!(tally.cost().words(short_dollars), None);
        tally.add("here", "early", &usage(3), None);
        tally.add("there", "early", &usage(3), None);
        assert_eq!(
            tally.cost().words(short_dollars).as_deref(),
            Some("cost unknown")
        );
        tally.add("here", "other", &usage(5), Some(20_000));
        assert_eq!(tally.cost().whole(), None);
        assert_eq!(
            tally.cost().words(short_dollars).as_deref(),
            Some("at least $0.0200")
        );
        let price = |provider: &str, model: &str, usage: &Usage, _: Timestamp| {
            let each = if provider == "here" { 1_000 } else { 5_000 };
            (model == "early").then_some(usage.input_tokens? * each)
        };
        tally.settle(price);
        assert_eq!(tally.cost().whole(), Some(38_000));
        // A second look must not charge it again.
        tally.settle(price);
        assert_eq!(tally.cost().whole(), Some(38_000));
    }

    #[test]
    fn a_small_amount_is_never_written_as_nothing() {
        assert_eq!(short_dollars(0), "$0");
        assert_eq!(short_dollars(1), "<$0.0001");
        assert_eq!(short_dollars(49), "<$0.0001");
        assert_eq!(short_dollars(50), "$0.0001");
        assert_eq!(short_dollars(1_234), "$0.0012");
        assert_eq!(short_dollars(1_250_049), "$1.2500");
        assert_eq!(short_dollars(9_999_950), "$10.0000");
    }
}
