//! Provider-neutral vocabulary shared by the turn and provider adapters.

pub mod message;

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::client::settings::Effort;

/// An independently reported token count within one provider call.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema, TS,
)]
#[serde(rename_all = "snake_case")]
pub enum TokenCount {
    Input,
    Output,
    CacheReadInput,
    CacheWriteInput,
    CacheWriteLongInput,
}

/// Token usage statistics.
///
/// `input_tokens` counts everything the model read, whether or not a prompt
/// cache served it; the cache counts say how much of that the provider read
/// from or wrote to its prompt cache, and are absent where it did not say.
/// Each count is independent. An omitted count says nothing about that
/// quantity, while zero means the provider explicitly reported zero.
/// Stream usage chunks are increments. Witnesses, whole replies and
/// attempt records hold totals for the same call.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct TokenUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u32>,
    /// Of `input_tokens`, how many the provider read from its prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u32>,
    /// Of `input_tokens`, how many the provider wrote to its prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_input_tokens: Option<u32>,
    /// Of the writes, how many the provider keeps for the longer, dearer
    /// of the two lifetimes it sells (Anthropic's hour beside its five
    /// minutes, OpenAI's twelve hours beside its thirty minutes), where it
    /// says which a write got.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_long_input_tokens: Option<u32>,
    /// The longest lifetime, in seconds, the provider says this call's
    /// writes got.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_lifetime_seconds: Option<u32>,
    /// Whether a read from the provider's cache restarts the lifetime of
    /// what it read, as the provider documents its cache: Anthropic's
    /// does, Gemini's explicit cache keeps the lifetime its write began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_lifetime_renewed_by_reads: Option<bool>,
    /// Withdraw these earlier counts before applying this report. Each
    /// stays unknown until reported again, starting from a fresh total.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub retracted: BTreeSet<TokenCount>,
}

impl TokenUsage {
    /// Usage where the provider gave both counts.
    #[must_use]
    pub fn new(input_tokens: u32, output_tokens: u32) -> Self {
        Self::reported(Some(input_tokens), Some(output_tokens))
    }

    /// Exactly the counts given, including a zero on either side.
    #[must_use]
    pub fn reported(input_tokens: Option<u32>, output_tokens: Option<u32>) -> Self {
        Self {
            input_tokens,
            output_tokens,
            ..Self::default()
        }
    }

    /// The cache counts a provider reported, `read` and `written` of the
    /// input, and of the writes, `long` kept for the longer of its two
    /// lifetimes.
    #[must_use]
    pub fn with_cache(
        mut self,
        read: Option<u32>,
        written: Option<u32>,
        long: Option<u32>,
    ) -> Self {
        self.cache_read_input_tokens = read;
        self.cache_write_input_tokens = written;
        self.cache_write_long_input_tokens = long;
        self
    }

    /// The lifetime the writes got, for a provider that sells `short` and
    /// `long` lifetimes (in seconds) and says how many writes got the long
    /// one: the long one where any did, the short one where it reported
    /// none did, and nothing where it wrote nothing or did not say.
    #[must_use]
    pub fn with_lifetimes(mut self, short: u32, long: u32) -> Self {
        let wrote = self
            .cache_write_input_tokens
            .is_some_and(|written| written > 0);
        self.cache_write_lifetime_seconds = match self.cache_write_long_input_tokens {
            Some(kept_long) if wrote => Some(if kept_long > 0 { long } else { short }),
            _ => None,
        };
        self
    }

    /// The lifetime the provider said the writes got.
    #[must_use]
    pub fn with_write_lifetime(mut self, seconds: Option<u32>) -> Self {
        self.cache_write_lifetime_seconds = seconds;
        self
    }

    /// Whether a read restarts the lifetime of what it read in the cache
    /// this usage reports on, where the provider documents it.
    #[must_use]
    pub fn with_lifetime_renewed_by_reads(mut self, renewed: Option<bool>) -> Self {
        self.cache_lifetime_renewed_by_reads = renewed;
        self
    }

    /// Mark an earlier count as unreliable in this report. Simply omitting
    /// it would leave the reader's previous value intact.
    pub fn retract(&mut self, count: TokenCount) {
        self.clear_count(count);
        self.retracted.insert(count);
    }

    /// Clear a count locally, returning whether it was known. Use
    /// [`Self::retract`] to tell another reader to forget it too.
    pub fn clear_count(&mut self, count: TokenCount) -> bool {
        let value = match count {
            TokenCount::Input => &mut self.input_tokens,
            TokenCount::Output => &mut self.output_tokens,
            TokenCount::CacheReadInput => &mut self.cache_read_input_tokens,
            TokenCount::CacheWriteInput => &mut self.cache_write_input_tokens,
            TokenCount::CacheWriteLongInput => &mut self.cache_write_long_input_tokens,
        };
        value.take().is_some()
    }

    /// Forget withdrawn counts in a parallel account of this call without
    /// importing any of the report's numbers.
    pub fn clear_retracted(&mut self, report: &Self) {
        for &count in &report.retracted {
            self.clear_count(count);
        }
    }

    /// Sum increments of one response. Omission leaves a count alone.
    pub fn add(&mut self, other: &TokenUsage) {
        self.combine(other, u32::saturating_add);
    }

    /// Reconcile two accounts of the same total, for instance a witness
    /// and the sum of the chunks received so far. Keep the largest
    /// reported value of each count, even across partial reports.
    pub fn include_totals(&mut self, other: &TokenUsage) {
        self.combine(other, u32::max);
    }

    fn combine(&mut self, other: &TokenUsage, both: fn(u32, u32) -> u32) {
        // Retractions are instructions in a report. The accumulated total
        // carries only the counts that remain known.
        self.retracted.clear();
        self.clear_retracted(other);
        let count = |mine: &mut Option<u32>, theirs: Option<u32>| {
            if let Some(theirs) = theirs {
                *mine = Some(mine.map_or(theirs, |mine| both(mine, theirs)));
            }
        };
        count(&mut self.input_tokens, other.input_tokens);
        count(&mut self.output_tokens, other.output_tokens);
        count(
            &mut self.cache_read_input_tokens,
            other.cache_read_input_tokens,
        );
        count(
            &mut self.cache_write_input_tokens,
            other.cache_write_input_tokens,
        );
        count(
            &mut self.cache_write_long_input_tokens,
            other.cache_write_long_input_tokens,
        );
        self.cache_write_lifetime_seconds = self
            .cache_write_lifetime_seconds
            .max(other.cache_write_lifetime_seconds);
        self.cache_lifetime_renewed_by_reads = self
            .cache_lifetime_renewed_by_reads
            .or(other.cache_lifetime_renewed_by_reads);
    }
}

/// Reason the model stopped generating tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// Natural end of response.
    Stop,
    /// Hit the max_tokens limit.
    Length,
    /// Model chose to invoke a tool.
    ToolUse,
    /// The provider explicitly refused the request.
    Refusal,
    /// Content was filtered by safety systems.
    ContentFilter,
    /// Reason not recognised or not provided.
    Unknown,
}

impl FinishReason {
    /// Once this outcome is known, no further calls from the reply may start.
    pub fn cuts_off_tool_calls(&self) -> bool {
        matches!(self, Self::Length | Self::ContentFilter | Self::Refusal)
    }
}

/// A specific invocation of a tool by the model.
///
/// `call_id` is assigned by the provider and used to correlate this call
/// with its `ToolResult` across async execution boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ToolCall {
    /// Provider-assigned identifier; links this call to its result.
    pub call_id: String,
    pub name: String,
    /// Arguments the model supplied, matching the tool's `input_schema`.
    #[ts(type = "unknown")]
    pub arguments: serde_json::Value,
}

/// The outcome of executing a tool call.
///
/// `is_error` distinguishes a tool that ran but produced an error message
/// (e.g. command not found, permission denied) from one that succeeded.
/// Both cases carry a `content` string the model can read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ToolResult {
    /// Matches the `call_id` on the originating `ToolCall`.
    pub call_id: String,
    pub content: String,
    /// True when the tool execution failed; false on success.
    pub is_error: bool,
}

/// The control a provider adapter puts on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EffortControl {
    /// A named level the model accepts natively.
    Level { level: Effort },
    /// A numeric thinking budget, for a model whose control is a budget.
    Budget { tokens: u32 },
    /// Reasoning switched off through the model's own disable.
    Disabled,
    /// Reasoning switched on, for a model whose control is only a switch:
    /// it reasons at its own depth, since it takes no level.
    Enabled,
    /// No control sent: the model declares none.
    Omitted,
}

/// The outcome of resolving an intent against a capability — what was
/// asked, what is sent, and whether the two differ.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ResolvedEffort {
    /// The intent as chosen.
    pub requested: Effort,
    /// The control the adapter sends.
    pub control: EffortControl,
    /// When the control expresses a different level from the request —
    /// a clamp, or `off` on a model that cannot disable — the level the
    /// control stands for; `None` when the request was honoured as is.
    pub clamped_to: Option<Effort>,
    /// A one-line account of any substitution, for the record.
    pub note: Option<String>,
    /// The fields the model names for its effort, where it names any; the
    /// control decides which of them the request writes. Absent, the
    /// adapter's own field carried the control.
    // Boxed: seldom set, and this record rides inside every turn's futures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub parameters: Option<Box<crate::client::settings::EffortParameters>>,
}

impl ResolvedEffort {
    /// The named level the request serves the model at: the level the
    /// control stands for, `off` where it switches reasoning off, and
    /// `None` where no level reaches the model — no control is sent, or a
    /// switch turns reasoning on at the model's own depth.
    pub fn served_level(&self) -> Option<Effort> {
        match self.control {
            EffortControl::Omitted | EffortControl::Enabled => None,
            EffortControl::Level { .. }
            | EffortControl::Budget { .. }
            | EffortControl::Disabled => Some(self.clamped_to.unwrap_or(self.requested)),
        }
    }
}

/// Where a resolved output limit came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum OutputLimitSource {
    /// The request's own value: a generation preset, or a bounded job's cap.
    Caller,
    /// The catalogue entry's `capabilities.output_limit`.
    Catalogue,
    /// What the provider's model listing declares for the model.
    Listing,
    /// The provider adapter's account of the model's documented limit.
    Adapter,
}

/// The output limit a request carries, and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ResolvedOutputLimit {
    pub tokens: u32,
    pub source: OutputLimitSource,
}

/// Content-free evidence describing one provider streaming response.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderResponseWitness {
    pub http_status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// Running totals for this response, which may overlap usage chunks.
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub content_blocks: Vec<ProviderContentBlockWitness>,
}

/// Shape and size of provider content blocks without retaining their content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ProviderContentBlockWitness {
    pub block_type: String,
    pub count: u32,
    #[ts(type = "number")]
    pub bytes: u64,
}
