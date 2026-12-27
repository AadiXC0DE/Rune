//! How full the context window is: the reading the status line shows and the
//! parts `/context` draws.

use std::fmt::Write as _;
use std::sync::Mutex;

use rune_agent::history::History;
use rune_agent::turn::{self, Host};
use rune_core::SortedMap;
use rune_core::error::Result;
use rune_term::footer;
use rune_term::theme::{ColorDepth, Slot, Theme};

use super::SessionHost;
use super::compaction::request_estimate;
use super::did::{self, Tense};

/// The size of the conversation against the window it has to fit.
pub(super) struct Meter {
    /// Largest observed conversation size, estimated when usage is unavailable.
    pub(super) used: std::sync::atomic::AtomicU64,
    /// Present while the meter uses an estimate rather than provider usage.
    pub(super) source: Mutex<Option<&'static str>>,
    /// Size of the context window, zero when the provider stated none.
    ///
    /// Atomic because choosing another model mid-session changes the window the
    /// status line is measured against, and the status line only has `&self`.
    pub(super) limit: std::sync::atomic::AtomicU64,
}

impl Meter {
    /// A reading of `used`, from this source when it is an estimate.
    pub(super) fn new(used: u64, source: Option<&'static str>, limit: u64) -> Self {
        Self {
            used: std::sync::atomic::AtomicU64::new(used),
            source: Mutex::new(source),
            limit: std::sync::atomic::AtomicU64::new(limit),
        }
    }
}

impl SessionHost {
    /// Records how large the conversation has become.
    ///
    /// Takes the largest reading rather than summing them. Each turn resends
    /// the whole conversation, so an input count already includes every earlier
    /// turn: adding them counts the same history once per turn, which is what
    /// made a session appear to fill its window several times over.
    pub(super) fn record_context_size(&self, used: u64) {
        if used == 0 {
            return;
        }
        let mut source = self
            .meter
            .source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if source.take().is_some() {
            // The first live reading supersedes the resume estimate, even when
            // the saved per-turn usage overestimated a multi-request turn.
            self.meter
                .used
                .store(used, std::sync::atomic::Ordering::Relaxed);
        } else {
            self.meter
                .used
                .fetch_max(used, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Labels byte-derived readings separately from observed provider usage.
    pub(super) fn record_context_estimate(&self, used: u64) {
        let mut source = self
            .meter
            .source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.meter
            .used
            .store(used, std::sync::atomic::Ordering::Relaxed);
        *source = Some("request bytes");
    }

    /// Estimates the current conversation, including instructions and tools.
    pub(super) fn estimate_context(&self, history: &History) -> Result<()> {
        let mut plan = rune_net::provider::RequestPlan::new(self.model());
        plan.instructions = self.instructions();
        plan.messages = history.to_messages();
        plan.tools = self.tools();
        plan.tool_choice = if plan.tools.is_empty() {
            rune_net::provider::ToolChoice::None
        } else {
            rune_net::provider::ToolChoice::Auto
        };
        plan.parallel_tool_calls = self
            .limits
            .get(rune_core::budget::LimitName::ParallelToolCalls)
            .value()
            != Some(1);
        plan.effort = Host::effort(self);
        plan.fast_mode = self.fast_mode;
        plan.provider_order.clone_from(&self.provider_order);
        plan.provider_strict = self.provider_strict;
        self.record_context_estimate(request_estimate(self, &plan, history.anchor())?.input_tokens);
        Ok(())
    }

    /// Missing counts stay estimates; explicit zero usage is still a report.
    pub(super) fn record_context_usage(
        &self,
        history: &History,
        usage: &rune_net::stream::Usage,
    ) -> Result<()> {
        if let (Some(input), Some(output)) = (usage.input_tokens, usage.output_tokens) {
            let used = input.saturating_add(output);
            if used == 0 {
                self.forget_context();
            } else {
                self.record_context_size(used);
            }
            Ok(())
        } else {
            self.estimate_context(history)
        }
    }

    /// Forgets the context reading, for a conversation that has been replaced.
    pub(super) fn forget_context(&self) {
        *self
            .meter
            .source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.meter
            .used
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Builds the `/context` rows for the request the next turn would send.
pub(super) fn context_view(host: &SessionHost, history: &History) -> Result<Vec<String>> {
    if history.is_empty() {
        return Ok(vec!["no request has been sent yet".to_owned()]);
    }
    let mut copy = history.clone();
    let plan = turn::request_plan(host, &mut copy);
    let window = host.context_window().unwrap_or(0);
    let breakdown = rune_agent::tokens::context_breakdown(
        host.dialect(),
        &plan,
        Host::instruction_sizes(host),
        history.anchor(),
        rune_agent::tokens::ceiling(window, &host.limits),
    )?;
    Ok(render_context(
        &breakdown,
        host.width(),
        &host.theme(),
        host.depth,
        host.ascii,
    ))
}

/// Letter that marks each context part where colour is not available.
fn context_letter(part: &str) -> char {
    match part {
        "base_prompt" => 'b',
        "tool_schemas" => 's',
        "skill_catalog" => 'k',
        "project_instructions" => 'p',
        "repository_map" => 'm',
        "user_messages" => 'u',
        "assistant_text" => 'a',
        "reasoning" => 'r',
        "tool_results" => 't',
        "checkpoint" => 'c',
        _ => 'o',
    }
}

/// Colour slot of each context part in the bar.
const fn context_slot(letter: char) -> Slot {
    match letter {
        'b' => Slot::Accent,
        's' => Slot::Function,
        'k' => Slot::Keyword,
        'p' => Slot::Heading,
        'm' => Slot::Number,
        'u' => Slot::UserRail,
        'a' => Slot::Fg,
        'r' => Slot::Comment,
        't' => Slot::String,
        'c' => Slot::Warning,
        _ => Slot::Dim,
    }
}

/// Label of a context part in the listing.
fn context_label(part: &str) -> &str {
    match part {
        "base_prompt" => "instructions of Rune",
        "tool_schemas" => "tools",
        "skill_catalog" => "skills",
        "project_instructions" => "project instructions",
        "repository_map" => "map of the project",
        "user_messages" => "your messages",
        "assistant_text" => "answers",
        "reasoning" => "thinking",
        "tool_results" => "what tools returned",
        "checkpoint" => "summary of older turns",
        _ => "other",
    }
}

/// Splits `cells` bar cells between the parts by their share of `ceiling`.
///
/// A part too small for one cell goes to `other`. The parts' cells and the
/// free cells always add up to `cells`.
fn context_cells(
    parts: &SortedMap<&'static str, u64>,
    ceiling: u64,
    cells: usize,
) -> (Vec<(char, usize)>, usize) {
    let share = |tokens: u64| -> usize {
        let scaled = u128::from(tokens)
            .saturating_mul(cells as u128)
            .saturating_add(u128::from(ceiling / 2))
            .checked_div(u128::from(ceiling.max(1)))
            .unwrap_or(0);
        usize::try_from(scaled).unwrap_or(usize::MAX)
    };
    let mut other = parts.get("other").copied().unwrap_or(0);
    let mut drawn = Vec::new();
    for (part, tokens) in parts {
        if *part == "other" || *tokens == 0 {
            continue;
        }
        let count = share(*tokens);
        if count == 0 {
            other = other.saturating_add(*tokens);
        } else {
            drawn.push((context_letter(part), count));
        }
    }
    let other_cells = share(other);
    if other_cells > 0 {
        drawn.push(('o', other_cells));
    }
    // Rounding may overshoot a full window: trim the largest parts first.
    let mut used: usize = drawn.iter().map(|(_, count)| *count).sum();
    while used > cells {
        let Some(largest) = drawn.iter_mut().max_by_key(|(_, count)| *count) else {
            break;
        };
        largest.1 = largest.1.saturating_sub(1);
        used = used.saturating_sub(1);
    }
    drawn.retain(|(_, count)| *count > 0);
    (drawn, cells.saturating_sub(used))
}

/// Renders the `/context` view: a bar, the totals, and one row per part.
fn render_context(
    breakdown: &rune_agent::tokens::ContextBreakdown,
    width: u16,
    theme: &Theme,
    depth: ColorDepth,
    ascii: bool,
) -> Vec<String> {
    let reset = rune_term::engine::Style::RESET;
    let letters = depth == ColorDepth::Ansi16 || depth == ColorDepth::None;
    let total = breakdown.total_tokens;
    let known = if breakdown.anchored {
        ", as the provider counted them"
    } else {
        ", estimated from the size of the request"
    };
    let mut rows = Vec::new();
    match breakdown.ceiling_tokens {
        Some(ceiling) => {
            let cells = usize::from(width.saturating_sub(2)).min(60);
            let (drawn, free) = context_cells(&breakdown.parts, ceiling, cells);
            let mut bar = String::new();
            for (letter, count) in drawn {
                let mark = if letters {
                    letter.to_string()
                } else if ascii {
                    "#".to_owned()
                } else {
                    "\u{2588}".to_owned()
                };
                let _ = write!(
                    bar,
                    "{}{}{reset}",
                    theme.sgr(context_slot(letter), depth),
                    mark.repeat(count)
                );
            }
            let gap = if ascii || letters { "." } else { "\u{2591}" };
            let _ = write!(
                bar,
                "{}{}{reset}",
                theme.sgr(Slot::Dim, depth),
                gap.repeat(free)
            );
            rows.push(bar);
            let percent = total.saturating_mul(100).checked_div(ceiling).unwrap_or(0);
            rows.push(format!(
                "{} of {} tokens ({percent}%){known} \u{b7} summarized at {} \u{b7} {} free",
                footer::format_tokens(total),
                footer::format_tokens(ceiling),
                footer::format_tokens(ceiling),
                footer::format_tokens(breakdown.free_tokens.unwrap_or(0))
            ));
        }
        None => rows.push(format!(
            "{} tokens{known}; window size unknown",
            footer::format_tokens(total)
        )),
    }
    let mut parts: Vec<(&&str, &u64)> = breakdown
        .parts
        .iter()
        .filter(|(_, tokens)| **tokens > 0)
        .collect();
    rune_core::sort::by(&mut parts, |left, right| {
        right.1.cmp(left.1).then(left.0.cmp(right.0))
    });
    let percent_of = |tokens: u64| {
        if total == 0 {
            0.0
        } else {
            #[allow(clippy::cast_precision_loss)]
            let share = tokens as f64 * 100.0 / total as f64;
            share
        }
    };
    for (part, tokens) in parts {
        let letter = context_letter(part);
        let mark = if letters {
            letter.to_string()
        } else if ascii {
            "#".to_owned()
        } else {
            "\u{2588}".to_owned()
        };
        rows.push(format!(
            "{}{mark}{reset} {:<22} {:>8} {:>5.1}%",
            theme.sgr(context_slot(letter), depth),
            context_label(part),
            tokens,
            percent_of(*tokens)
        ));
        if **part == *"tool_results" {
            let mut tools: Vec<(&String, &u64)> = breakdown.tool_results.iter().collect();
            rune_core::sort::by(&mut tools, |left, right| {
                right.1.cmp(left.1).then(left.0.cmp(right.0))
            });
            for (tool, tokens) in tools.into_iter().take(5) {
                // By what was done, as its row in the conversation has it.
                let nothing = serde_json::Value::Null;
                let said = did::words(tool, None, &nothing, "", "", Tense::Past);
                let tool = format!("{} {}", said.verb, said.object);
                rows.push(format!(
                    "    {:<20} {tokens:>8} {:>5.1}%",
                    tool.trim_end(),
                    percent_of(*tokens)
                ));
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::status::render_status;
    use crate::session::test_support::test_host;

    #[test]
    fn live_usage_supersedes_the_resume_estimate_and_new_clears_its_source() {
        let host = test_host();
        host.meter
            .used
            .store(1234, std::sync::atomic::Ordering::Relaxed);
        *host.meter.source.lock().expect("source") = Some("saved usage");
        assert!(host.status_line(120).contains("\u{b7} ctx <1% \u{b7}"));
        assert!(render_status(&host.info("p", "e")).contains("saved usage (estimate)"));
        host.record_context_size(0);
        assert_eq!(host.info("p", "e").context_source, Some("saved usage"));
        host.record_context_size(1000);
        let info = host.info("p", "e");
        assert_eq!(info.context_used, 1000);
        assert_eq!(info.context_source, None);
        *host.meter.source.lock().expect("source") = Some("history bytes");
        host.forget_context();
        let info = host.info("p", "e");
        assert_eq!(info.context_used, 0);
        assert_eq!(info.context_source, None);
    }

    #[test]
    fn missing_or_partial_usage_is_estimated_and_explicit_zero_is_reported() {
        use rune_net::stream::Usage;

        let host = test_host();
        let mut history = History::new();
        host.estimate_context(&history).expect("initial estimate");
        let initial = host.info("p", "e");
        assert!(initial.context_used > 0);
        assert_eq!(initial.context_source, Some("request bytes"));
        assert!(render_status(&initial).contains("request bytes (estimate)"));

        history.push_user("fixture question");
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: "fixture answer".to_owned(),
        }]);
        let reported = Usage {
            input_tokens: Some(1234),
            output_tokens: Some(66),
            ..Usage::default()
        };
        host.record_context_usage(&history, &reported)
            .expect("usage");
        assert_eq!(host.info("p", "e").context_used, 1300);
        assert!(render_status(&host.info("p", "e")).contains("context source provider-reported"));

        for usage in [
            Usage::default(),
            Usage {
                input_tokens: Some(1234),
                ..Usage::default()
            },
            Usage {
                output_tokens: Some(66),
                ..Usage::default()
            },
        ] {
            host.record_context_usage(&history, &usage)
                .expect("estimate");
            let info = host.info("p", "e");
            assert!(info.context_used > initial.context_used);
            assert_eq!(info.context_source, Some("request bytes"));
        }
        host.record_context_usage(
            &history,
            &Usage {
                input_tokens: Some(0),
                output_tokens: Some(0),
                ..Usage::default()
            },
        )
        .expect("zero report");
        assert_eq!(host.info("p", "e").context_used, 0);
        assert_eq!(host.info("p", "e").context_source, None);
    }

    #[test]
    fn context_usage_is_the_size_of_the_conversation_not_a_running_sum() {
        // Every turn resends the whole conversation, so an input count already
        // contains the earlier turns. Summing them counts the same history once
        // per turn, which is what made a session appear to fill its window
        // several times over.
        let host = test_host();
        host.record_context_size(8_000);
        host.record_context_size(8_400);
        host.record_context_size(8_900);
        assert_eq!(
            host.meter.used.load(std::sync::atomic::Ordering::Relaxed),
            8_900,
            "the readings were summed rather than taken as a high-water mark"
        );
    }

    #[test]
    fn a_shrinking_reading_never_lowers_the_reported_size() {
        // A turn that reports fewer input tokens than the last is not the
        // conversation getting smaller; taking the smaller value would hide the
        // history that is still being sent.
        let host = test_host();
        host.record_context_size(9_000);
        host.record_context_size(7_000);
        assert_eq!(
            host.meter.used.load(std::sync::atomic::Ordering::Relaxed),
            9_000
        );
    }

    fn parts(entries: &[(&'static str, u64)]) -> SortedMap<&'static str, u64> {
        rune_agent::tokens::CONTEXT_PARTS
            .iter()
            .map(|key| (*key, 0))
            .chain(entries.iter().copied())
            .collect()
    }

    fn breakdown(
        entries: &[(&'static str, u64)],
        ceiling: Option<u64>,
    ) -> rune_agent::tokens::ContextBreakdown {
        let parts = parts(entries);
        let total = parts.values().sum();
        rune_agent::tokens::ContextBreakdown {
            total_tokens: total,
            anchored: true,
            ceiling_tokens: ceiling,
            free_tokens: ceiling.map(|ceiling: u64| ceiling.saturating_sub(total)),
            parts,
            tool_results: std::iter::once(("read_file".to_owned(), 300)).collect(),
        }
    }

    #[test]
    fn context_bar_cells_sum_to_the_width() {
        for width in [12_u16, 40, 80, 200] {
            let cells = usize::from(width.saturating_sub(2)).min(60);
            let shares = parts(&[
                ("base_prompt", 333),
                ("tool_schemas", 2_000),
                ("tool_results", 4_100),
            ]);
            let (drawn, free) = context_cells(&shares, 10_000, cells);
            let used: usize = drawn.iter().map(|(_, count)| *count).sum();
            assert_eq!(used + free, cells, "{width}");
        }
        // A request over the ceiling still fills the bar exactly.
        let (drawn, free) = context_cells(&parts(&[("tool_results", 30_000)]), 10_000, 40);
        assert_eq!(
            drawn.iter().map(|(_, count)| *count).sum::<usize>() + free,
            40
        );
    }

    #[test]
    fn small_parts_merge_into_other() {
        let shares = parts(&[("tool_results", 9_000), ("reasoning", 40)]);
        let (drawn, _) = context_cells(&shares, 10_000, 38);
        assert!(drawn.iter().all(|(letter, _)| *letter != 'r'), "{drawn:?}");
        assert!(drawn.iter().any(|(letter, _)| *letter == 't'), "{drawn:?}");
    }

    #[test]
    fn ansi16_bar_uses_letters() {
        let view = render_context(
            &breakdown(
                &[("tool_schemas", 2_000), ("tool_results", 4_000)],
                Some(10_000),
            ),
            40,
            &Theme::dark(),
            ColorDepth::Ansi16,
            false,
        );
        let mut grid = rune_term::Grid::new(80, 2).expect("grid");
        grid.feed(view[0].as_bytes()).expect("bar");
        let plain = grid.row_text(0);
        assert!(plain.contains("sss") && plain.contains("ttt"), "{plain}");
        assert!(!plain.contains('\u{2588}'), "{plain}");
        assert_eq!(plain.chars().count(), 38, "{plain}");
        assert!(
            view[1].starts_with("6.0k of 10.0k tokens (60%), "),
            "{}",
            view[1]
        );
        let tools = view
            .iter()
            .position(|row| row.contains("what tools returned"))
            .expect("row");
        assert!(
            view[tools + 1].trim_start().starts_with("read  "),
            "{view:?}"
        );
        let unknown = render_context(
            &breakdown(&[("tool_results", 10)], None),
            40,
            &Theme::dark(),
            ColorDepth::Ansi16,
            false,
        );
        assert_eq!(
            unknown[0],
            "10 tokens, as the provider counted them; window size unknown"
        );
    }
}
