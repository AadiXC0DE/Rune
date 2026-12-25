//! What requests cost, and which of them no price is known for yet.
//!
//! A price list can arrive after the first requests were made, or never. A
//! request without a price is kept and priced later, and until then a total
//! says that part of it is unknown: an amount that leaves a request out is
//! never shown as the whole.

use jiff::Timestamp;

use crate::chatgpt::{COVERED, is_plan};
use crate::stream::Usage;

/// One request waiting for a price, or those of one turn counted together.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Request {
    requests: u64,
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
    covered: u64,
    /// What the requests since [`Tally::take_tokens`] used, and how many of them
    /// did not say.
    tokens: Usage,
    uncounted: u64,
}

impl Tally {
    /// Adds a request that was just made. `cost` is in millionths of a dollar,
    /// absent when no price is known. The same model may cost something else at
    /// another provider, so both are kept until it is.
    /// What a plan covers has no price to wait for, and is only counted.
    pub fn add(&mut self, provider: &str, model: &str, usage: &Usage, cost: Option<u64>) {
        self.add_all(provider, model, usage, cost, 1);
    }

    /// [`Self::add`], for `requests` whose usage and cost are already one sum.
    pub fn add_all(
        &mut self,
        provider: &str,
        model: &str,
        usage: &Usage,
        cost: Option<u64>,
        requests: u64,
    ) {
        self.tokens = self.tokens.merge_sum(*usage);
        if usage.input_tokens.is_none() || usage.output_tokens.is_none() {
            self.uncounted = self.uncounted.saturating_add(1);
        }
        match cost {
            _ if is_plan(provider) => self.covered = self.covered.saturating_add(requests),
            Some(cost) => self.spent = Some(self.spent.unwrap_or(0).saturating_add(cost)),
            None => self.unpriced.push(Request {
                requests,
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
        // A model without a price has none for the next request either, and each
        // step of a run asks again for all of them.
        // One that did not say what it used has none whatever is known of its
        // model, so those are kept apart.
        let mut without: Vec<(String, String, bool)> = Vec::new();
        self.unpriced.retain(|request| {
            let said =
                request.usage.input_tokens.is_some() && request.usage.output_tokens.is_some();
            if without.iter().any(|(provider, model, of_said)| {
                *provider == request.provider && *model == request.model && *of_said == said
            }) {
                return true;
            }
            let cost = price(
                &request.provider,
                &request.model,
                &request.usage,
                request.at,
            );
            if let Some(cost) = cost {
                *spent = Some(spent.unwrap_or(0).saturating_add(cost));
            } else {
                without.push((request.provider.clone(), request.model.clone(), said));
            }
            cost.is_none()
        });
    }

    /// Returns the tokens of the requests added since the last call. Absent when
    /// there were none, or when one did not say what it read and wrote: the sum of
    /// the others would pass for the whole.
    pub fn take_tokens(&mut self) -> Option<Usage> {
        let tokens = std::mem::take(&mut self.tokens);
        let complete = std::mem::take(&mut self.uncounted) == 0;
        Some(tokens).filter(|tokens| complete && tokens.input_tokens.is_some())
    }

    /// Returns what is known of the cost.
    #[must_use]
    pub fn cost(&self) -> Cost {
        Cost {
            known: self.spent,
            unpriced: self
                .unpriced
                .iter()
                .fold(0, |sum, request| sum.saturating_add(request.requests)),
            covered: self.covered,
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
    /// Requests that a plan covers, which have no price at all.
    pub covered: u64,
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
            covered: self.covered.saturating_add(other.covered),
        }
    }

    /// Returns the whole cost, absent while any request is without a price.
    #[must_use]
    pub const fn whole(self) -> Option<u64> {
        if self.unpriced == 0 { self.known } else { None }
    }

    /// Says the cost in words: `$0.12`, `at least $0.12` when a part is
    /// unknown, or `cost unknown`. Absent when nothing was requested. A known part
    /// under a hundredth of a cent says nothing of the whole, so it is left out.
    /// What a plan covers is said to be, and is never an amount.
    #[must_use]
    pub fn words(self, amount: impl Fn(u64) -> String) -> Option<String> {
        let priced = match (self.known, self.unpriced) {
            (known, 0) => known.map(amount),
            (Some(known), _) if known >= 100 => Some(format!("at least {}", amount(known))),
            _ => Some(UNKNOWN.to_owned()),
        };
        match priced {
            priced if self.covered == 0 => priced,
            Some(priced) => Some(format!("{priced}, the rest {COVERED}")),
            None => Some(COVERED.to_owned()),
        }
    }
}

/// How a cost nobody can state is written.
pub const UNKNOWN: &str = "cost unknown";

/// Writes an amount for a person to read: `$0.17`, and `$0.0012` below a cent.
///
/// One too small for four decimals is said to be small, because `$0.0000`
/// reads as free.
#[must_use]
pub fn short_dollars(micro: u64) -> String {
    let hundreds = micro.saturating_add(50) / 100;
    let cents = micro.saturating_add(5_000) / 10_000;
    match (micro, hundreds) {
        (0, _) => "$0".to_owned(),
        (_, 0) => "<$0.0001".to_owned(),
        (_, ..100) => format!("$0.{hundreds:04}"),
        _ => format!("${}.{:02}", cents / 100, cents % 100),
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
    fn what_a_plan_covers_is_never_an_amount() {
        let words = |tally: &Tally| tally.cost().words(short_dollars).expect("asked");
        let mut tally = Tally::default();
        // An amount that reaches here all the same is not believed.
        tally.add("chatgpt", "gpt-6.1-sol", &usage(3), Some(20_000));
        assert_eq!(words(&tally), "covered by your ChatGPT plan");
        assert_eq!(tally.cost().whole(), None);
        tally.settle(|_, _, _, _| Some(20_000));
        assert_eq!(words(&tally), "covered by your ChatGPT plan");
        tally.add("openai", "gpt-6.1-sol", &usage(3), Some(20_000));
        assert_eq!(
            words(&tally),
            "$0.02, the rest covered by your ChatGPT plan"
        );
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
            Some("at least $0.02")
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
    fn a_model_without_a_price_is_looked_up_once() {
        let counted = Usage {
            output_tokens: Some(2),
            ..usage(3)
        };
        let mut tally = Tally::default();
        for _ in 0..50 {
            tally.add("here", "local", &counted, None);
            tally.add("here", "late", &counted, None);
        }
        let asked = std::cell::RefCell::new(Vec::new());
        let list = |known: bool| {
            let asked = &asked;
            move |_: &str, model: &str, _: &Usage, _: Timestamp| {
                asked.borrow_mut().push(model.to_owned());
                (known && model == "late").then_some(10)
            }
        };
        tally.settle(list(false));
        assert_eq!(*asked.borrow(), ["local", "late"]);
        // The list arrived: every request of the model it knows is priced.
        tally.settle(list(true));
        assert_eq!((tally.cost().known, tally.cost().unpriced), (Some(500), 50));
        // One that did not say what it used tells nothing of the model.
        tally.add("here", "quiet", &Usage::default(), None);
        tally.add("here", "quiet", &counted, None);
        tally.settle(|_, model, usage, _| {
            (model == "quiet" && usage.input_tokens.is_some()).then_some(1)
        });
        assert_eq!((tally.cost().known, tally.cost().unpriced), (Some(501), 51));
    }

    #[test]
    fn tokens_are_the_sum_of_every_request_or_absent() {
        let counted = Usage {
            output_tokens: Some(2),
            cache_read_tokens: Some(1),
            ..usage(3)
        };
        let mut tally = Tally::default();
        assert_eq!(tally.take_tokens(), None);
        tally.add("here", "one", &counted, None);
        tally.add("there", "two", &counted, Some(1));
        let sum = tally.take_tokens().expect("both said");
        assert_eq!((sum.input_tokens, sum.output_tokens), (Some(6), Some(4)));
        assert_eq!(sum.cache_read_tokens, Some(2));
        assert_eq!(sum.cache_write_tokens, None);
        assert_eq!(tally.take_tokens(), None, "each is given once");
        tally.add("here", "one", &counted, None);
        tally.add("here", "silent", &Usage::default(), None);
        assert_eq!(tally.take_tokens(), None);
        tally.add("here", "one", &counted, None);
        assert!(tally.take_tokens().is_some(), "the next turn is its own");
    }

    #[test]
    fn a_small_amount_is_never_written_as_nothing() {
        assert_eq!(short_dollars(0), "$0");
        assert_eq!(short_dollars(1), "<$0.0001");
        assert_eq!(short_dollars(49), "<$0.0001");
        assert_eq!(short_dollars(50), "$0.0001");
        assert_eq!(short_dollars(1_234), "$0.0012");
        assert_eq!(short_dollars(9_949), "$0.0099");
        assert_eq!(short_dollars(9_999), "$0.01");
        assert_eq!(short_dollars(165_000), "$0.17");
        assert_eq!(short_dollars(1_250_049), "$1.25");
        assert_eq!(short_dollars(9_999_950), "$10.00");
    }
}
