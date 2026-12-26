//! Usage of a single provider attempt, on either side of the stream.

use swage_core::TokenUsage;

/// Adapter side. Turn running totals into increments as they arrive, so an
/// interrupted stream still accounts for everything reported before it ended.
#[derive(Default)]
pub(crate) struct ReportedUsage {
    sent: TokenUsage,
}

impl ReportedUsage {
    /// Omitted counts stay absent. A first zero is information, even if
    /// other counts have already arrived. A repeated or lower total adds
    /// nothing. Retraction alone is a change and the next total for that
    /// count travels in full. Cache lifetimes travel whole.
    pub(crate) fn growth(&mut self, mut reported: TokenUsage) -> Option<TokenUsage> {
        // A running report can repeat a withdrawal as other counts grow.
        // Only withdraw what this stream has actually sent.
        reported
            .retracted
            .retain(|&count| self.sent.clear_count(count));
        let mut changed = !reported.retracted.is_empty();
        let mut delta = |count: &mut Option<u32>, sent: &mut Option<u32>| {
            if let Some(now) = *count {
                changed |= sent.is_none_or(|previous| now > previous);
                *count = Some(now.saturating_sub(sent.unwrap_or(0)));
                *sent = (*sent).max(Some(now));
            }
        };
        let sent = &mut self.sent;
        delta(&mut reported.input_tokens, &mut sent.input_tokens);
        delta(&mut reported.output_tokens, &mut sent.output_tokens);
        delta(
            &mut reported.cache_read_input_tokens,
            &mut sent.cache_read_input_tokens,
        );
        delta(
            &mut reported.cache_write_input_tokens,
            &mut sent.cache_write_input_tokens,
        );
        delta(
            &mut reported.cache_write_long_input_tokens,
            &mut sent.cache_write_long_input_tokens,
        );
        changed.then_some(reported)
    }
}

/// Reader side. A witness may arrive before the chunks it describes.
/// Keep the sum of increments separate from all snapshots until readout.
/// A retraction on either path invalidates the count on both.
/// Start afresh for each attempt, including retries.
#[derive(Default)]
pub struct CallUsage {
    increments: TokenUsage,
    snapshots: TokenUsage,
}

impl CallUsage {
    /// One incremental `StreamChunk::Usage`.
    pub fn add_increment(&mut self, usage: &TokenUsage) {
        self.snapshots.clear_retracted(usage);
        self.increments.add(usage);
    }

    /// A witness, whole response or non-streaming call observation.
    pub fn report_totals(&mut self, usage: &TokenUsage) {
        self.increments.clear_retracted(usage);
        self.snapshots.include_totals(usage);
    }

    #[must_use]
    pub fn totals(&self) -> Option<TokenUsage> {
        let mut totals = self.increments.clone();
        totals.include_totals(&self.snapshots);
        (totals != TokenUsage::default()).then_some(totals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_core::TokenCount;

    #[test]
    fn a_withdrawn_count_starts_afresh_on_both_paths() {
        let mut adapter = ReportedUsage::default();
        let mut call = CallUsage::default();
        let first = TokenUsage::new(12, 3);
        call.report_totals(&first);
        call.add_increment(&adapter.growth(first.clone()).unwrap());
        assert_eq!(call.totals(), Some(first));

        let mut partial = TokenUsage::default();
        partial.retract(TokenCount::Input);
        call.add_increment(&adapter.growth(partial.clone()).unwrap());
        assert_eq!(call.totals(), Some(TokenUsage::reported(None, Some(3))));
        assert_eq!(adapter.growth(partial.clone()), None);

        let complete = TokenUsage::new(0, 5);
        let increment = adapter.growth(complete.clone()).unwrap();
        assert_eq!(increment, TokenUsage::new(0, 2));
        call.report_totals(&complete);
        call.add_increment(&increment);
        assert_eq!(call.totals(), Some(complete));

        call.report_totals(&partial);
        assert_eq!(call.totals(), Some(TokenUsage::reported(None, Some(5))));
    }

    /// A stream that first reports its totals without a cache count and
    /// then repeats them with the count at zero sends the zero, so the
    /// call's record holds a reported miss rather than nothing said.
    #[test]
    fn a_cache_count_first_said_as_zero_is_sent() {
        let mut usage = ReportedUsage::default();
        let totals = TokenUsage::new(900, 10);
        assert_eq!(usage.growth(totals.clone()), Some(totals.clone()));
        assert_eq!(
            usage.growth(totals.clone().with_cache(Some(0), None, None)),
            Some(TokenUsage::new(0, 0).with_cache(Some(0), None, None))
        );
        assert_eq!(
            usage.growth(totals.clone().with_cache(Some(0), None, None)),
            None,
            "a zero said again is nothing new"
        );
        assert_eq!(
            usage.growth(totals.with_cache(Some(0), Some(0), None)),
            Some(TokenUsage::new(0, 0).with_cache(Some(0), Some(0), None)),
            "a write count said for the first time"
        );
    }

    #[test]
    fn a_witness_can_precede_the_increments_it_describes() {
        let mut adapter = ReportedUsage::default();
        let mut call = CallUsage::default();
        let input = TokenUsage::reported(Some(12), None);
        call.add_increment(&adapter.growth(input.clone()).unwrap());
        assert_eq!(call.totals(), Some(input));

        let zero = TokenUsage::reported(None, Some(0));
        assert_eq!(adapter.growth(zero.clone()), Some(zero.clone()));
        call.add_increment(&zero);
        assert_eq!(call.totals(), Some(TokenUsage::new(12, 0)));

        call.report_totals(&TokenUsage::new(12, 5));
        for output in [2, 5] {
            let report = TokenUsage::reported(None, Some(output));
            call.add_increment(&adapter.growth(report).unwrap());
        }
        assert_eq!(call.totals(), Some(TokenUsage::new(12, 5)));
    }
}
