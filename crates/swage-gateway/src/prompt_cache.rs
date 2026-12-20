//! The prompt cache as each provider call meets it, and the record of it.
//!
//! A provider serves a request from its prompt cache as far as the request
//! opens the way an earlier one did: the same tools, the same system
//! prompt, the same settings, the same messages in the same order. The
//! completion record ([`crate::completion_record`]) hands every call it
//! records here with the body the adapter sent and the usage the provider
//! reported. [`PromptCacheLedger::judge`] compares the call's opening with
//! the earlier requests of its conversation on the same provider and model
//! and says whether the cache it could expect served it, or why it could
//! expect none; the verdict goes into the call's `completion` event and
//! into the `prompt_cache_observations` table beside it. A call a native
//! harness makes inside a turn (Codex) is not seen as sent, so it is
//! judged by its own report alone and recorded by the harness's runner.
//!
//! The earlier request a call is held to is the one it shares the most of
//! its opening with among those the provider may still hold. Where the
//! call parts from that request before the call's own last part, it sends
//! again what that request sent, otherwise, and the cache could serve no
//! more than the part before the difference: the call is `changed` there,
//! even if it extends a shorter request whole. Where it parts only at its
//! own last part it is a branch beside that request, as a fork of a
//! conversation and the conversation's next turn are beside each other,
//! and it is held to the longest request it extends whole: its read
//! against that request's input, its wait from the latest request, of the
//! conversation or a fork beside it, that read or wrote that opening.
//! A turn whose first request adds more than one message after a fork is
//! taken as changed at the fork's last message.
//!
//! [`summarize`] reads that table back by provider and model: what the
//! cache served and wrote, how often each verdict fell, where openings
//! changed, and the waits after which a cache was still served or was not,
//! from which how long a cache lasts as this installation reaches a model
//! can be timed.
//!
//! The ledger holds what it compares in memory: digests of each part of
//! the latest few requests of each conversation, which a restart forgets,
//! so a conversation's first call after one finds nothing to compare with.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha384};
use uuid::Uuid;

use swage_core::TokenUsage;
use swage_protocol::hosting::{
    PromptCacheChange, PromptCacheModelRecord, PromptCacheRecordQuery, PromptCacheRecordResponse,
    PromptCacheVerdict, PromptCacheVerdictCount,
};
use swage_storage::PromptCacheObservation;

/// The keys under which a request body holds its conversation, its system
/// prompt and its tools, across the protocols Swage speaks; a generic
/// snapshot names the tools `tool_definitions`.
const MESSAGE_KEYS: [&str; 3] = ["messages", "input", "contents"];
const SYSTEM_KEYS: [&str; 4] = [
    "system",
    "instructions",
    "systemInstruction",
    "system_instruction",
];
const TOOL_KEYS: [&str; 2] = ["tools", "tool_definitions"];

/// Fields that say how to answer or where to cache, and never what is read:
/// a change to one keeps a cached opening.
const NOT_READ: [&str; 15] = [
    "model",
    "stream",
    "stream_options",
    "max_tokens",
    "max_output_tokens",
    "max_completion_tokens",
    "metadata",
    "prompt_cache_key",
    "store",
    "include",
    "user",
    "temperature",
    "top_p",
    "stop",
    "stop_sequences",
];

/// The fewest tokens a cache may leave unread of the request a call
/// extends and still be said to have served it, beside a tenth of that
/// request: OpenAI caches in blocks of 128.
const SERVED_SHORTFALL: u32 = 128;

/// How many of a conversation's latest requests are kept to compare with,
/// enough for a turn's request beside a summary or a fork of it.
const KEPT_PER_CONVERSATION: usize = 4;

/// How many conversations are followed at once; the one longest quiet is
/// forgotten first.
const CONVERSATIONS_FOLLOWED: usize = 256;

/// A part of a request, in the order a cache reads them: a change at one
/// part loses what the cache holds of it and of every part after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Tools,
    System,
    Settings,
    Message(usize),
}

impl Part {
    fn name(self) -> String {
        match self {
            Self::Tools => "tools".into(),
            Self::System => "system".into(),
            Self::Settings => "settings".into(),
            Self::Message(position) => format!("message {position}"),
        }
    }
}

/// A request's opening: a digest of each of its parts, in cache order, with
/// the cache markers and the forms a protocol takes for the same content
/// set aside, so that moving a breakpoint changes nothing here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RequestOpening {
    parts: Vec<(Part, [u8; 16])>,
}

impl RequestOpening {
    /// The opening of a request whose body, as the adapter sent it, is
    /// `body`; `None` for a body that is not a JSON object.
    pub(crate) fn of(body: &Value) -> Option<Self> {
        let body = body.as_object()?;
        let mut parts = Vec::new();
        let tools: Vec<&Value> = TOOL_KEYS.iter().filter_map(|key| body.get(*key)).collect();
        parts.push((
            Part::Tools,
            digest(&Value::Array(tools.into_iter().cloned().collect())),
        ));
        let system: Vec<Value> = SYSTEM_KEYS
            .iter()
            .filter_map(|key| body.get(*key))
            .map(as_blocks)
            .collect();
        parts.push((Part::System, digest(&Value::Array(system))));
        let settings: serde_json::Map<String, Value> = body
            .iter()
            .filter(|(key, _)| {
                let key = key.as_str();
                !MESSAGE_KEYS.contains(&key)
                    && !SYSTEM_KEYS.contains(&key)
                    && !TOOL_KEYS.contains(&key)
                    && !NOT_READ.contains(&key)
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        parts.push((Part::Settings, digest(&Value::Object(settings))));
        let messages = MESSAGE_KEYS
            .iter()
            .find_map(|key| body.get(*key).and_then(Value::as_array));
        for (position, message) in messages.into_iter().flatten().enumerate() {
            parts.push((Part::Message(position), digest(&normalised(message))));
        }
        Some(Self { parts })
    }

    /// How many leading parts this opening shares with `other`.
    fn shared_with(&self, other: &Self) -> usize {
        self.parts
            .iter()
            .zip(&other.parts)
            .take_while(|(mine, theirs)| mine == theirs)
            .count()
    }
}

/// Content as blocks: a plain string is the one text block it stands for.
fn as_blocks(value: &Value) -> Value {
    match value {
        Value::String(text) => serde_json::json!([{ "type": "text", "text": text }]),
        other => normalised(other),
    }
}

/// `value` without its cache markers, and with any message's plain string
/// content as the text block it stands for.
fn normalised(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| key.as_str() != "cache_control")
                .map(|(key, value)| {
                    let value = if key == "content" {
                        as_blocks(value)
                    } else {
                        normalised(value)
                    };
                    (key.clone(), value)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(normalised).collect()),
        other => other.clone(),
    }
}

fn digest(value: &Value) -> [u8; 16] {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    let full = Sha384::digest(&bytes);
    let mut short = [0; 16];
    short.copy_from_slice(&full[..16]);
    short
}

/// Whose cache a call could read: the earlier requests of one conversation
/// to one provider and model.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CacheScope {
    pub provider_id: String,
    pub model: String,
    pub session_id: Uuid,
}

/// A call as the ledger judges it.
pub(crate) struct CallToJudge {
    pub scope: Option<CacheScope>,
    pub sent_at: DateTime<Utc>,
    pub opening: Option<RequestOpening>,
    /// Everything the call read, where the provider reported it.
    pub input_tokens: Option<u32>,
    /// The cache counts the provider reported; its `input_tokens` is not
    /// read.
    pub usage: TokenUsage,
}

/// How a call fared with the cache it could expect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Judgement {
    pub verdict: PromptCacheVerdict,
    pub changed_at: Option<String>,
    pub wait_ms: Option<u64>,
    pub expected_tokens: Option<u32>,
    pub stated_lifetime_seconds: Option<u64>,
}

impl Judgement {
    /// The judgement as the call's `completion` event carries it.
    pub(crate) fn as_record(&self, usage: &TokenUsage) -> Value {
        serde_json::json!({
            "verdict": self.verdict,
            "read_tokens": usage.cache_read_input_tokens,
            "written_tokens": usage.cache_write_input_tokens,
            "written_for_longer_tokens": usage.cache_write_long_input_tokens,
            "changed_at": self.changed_at,
            "wait_ms": self.wait_ms,
            "expected_tokens": self.expected_tokens,
            "stated_lifetime_seconds": self.stated_lifetime_seconds,
        })
    }

    /// A judgement from the call's own report alone, with nothing earlier
    /// it was seen to extend.
    pub(crate) fn alone(usage: &TokenUsage) -> Self {
        Self {
            verdict: match usage.cache_read_input_tokens {
                None => PromptCacheVerdict::Unreported,
                Some(read) if read > 0 => PromptCacheVerdict::Served,
                Some(_) => PromptCacheVerdict::NothingToRead,
            },
            changed_at: None,
            wait_ms: None,
            expected_tokens: None,
            stated_lifetime_seconds: stated_lifetime(usage),
        }
    }
}

/// Whether the provider holds a request's prompt in its cache once it has
/// answered, as its report shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cached {
    /// It read or wrote some of the prompt.
    Yes,
    /// It reports its writes, and neither read nor wrote any of the prompt.
    No,
    /// It said nothing of its cache, or reports only reads and read none,
    /// which leaves open whether the prompt reached its caching minimum.
    Unknown,
}

/// An earlier request of a conversation, as later ones are compared with it.
struct Earlier {
    sent_at: DateTime<Utc>,
    opening: RequestOpening,
    input_tokens: Option<u32>,
    cached: Cached,
    /// How much of its prompt it is known to have left fresh in the cache:
    /// what it read and wrote, where the provider reports its writes, or
    /// its whole input, where the provider reports only reads and read
    /// some, and so caches what it is sent by itself.
    kept_fresh: Option<u32>,
    /// The lifetime the cache it touched has from its time, where the
    /// provider said: what it wrote got, or what the cache it read had.
    stated_lifetime_seconds: Option<u64>,
}

/// The latest requests of each conversation followed, to judge the next.
#[derive(Default)]
pub(crate) struct PromptCacheLedger {
    scopes: Mutex<HashMap<CacheScope, VecDeque<Earlier>>>,
}

impl PromptCacheLedger {
    /// Judge `call` against the earlier requests of its conversation, and
    /// keep it for the requests after it.
    pub(crate) fn judge(&self, call: CallToJudge) -> Judgement {
        let (Some(scope), Some(opening)) = (call.scope, call.opening) else {
            return Judgement::alone(&call.usage);
        };
        let mut scopes = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
        let earlier: Vec<&Earlier> = scopes.get(&scope).into_iter().flatten().rev().collect();
        let judgement = judged_against(&earlier, &opening, call.sent_at, &call.usage);
        let kept = Earlier {
            sent_at: call.sent_at,
            opening,
            input_tokens: call.input_tokens,
            cached: cached(&call.usage),
            kept_fresh: kept_fresh(&call.usage, call.input_tokens),
            stated_lifetime_seconds: judgement.stated_lifetime_seconds,
        };
        if !scopes.contains_key(&scope) && scopes.len() >= CONVERSATIONS_FOLLOWED {
            let quietest = scopes
                .iter()
                .min_by_key(|(_, kept)| kept.back().map(|latest| latest.sent_at))
                .map(|(scope, _)| scope.clone());
            if let Some(quietest) = quietest {
                scopes.remove(&quietest);
            }
        }
        let conversation = scopes.entry(scope).or_default();
        conversation.push_back(kept);
        while conversation.len() > KEPT_PER_CONVERSATION {
            conversation.pop_front();
        }
        judgement
    }
}

fn cached(usage: &TokenUsage) -> Cached {
    match (
        usage.cache_read_input_tokens,
        usage.cache_write_input_tokens,
    ) {
        (Some(read), _) if read > 0 => Cached::Yes,
        (_, Some(written)) if written > 0 => Cached::Yes,
        (_, Some(_)) => Cached::No,
        _ => Cached::Unknown,
    }
}

fn kept_fresh(usage: &TokenUsage, input_tokens: Option<u32>) -> Option<u32> {
    let read = usage.cache_read_input_tokens;
    match usage.cache_write_input_tokens {
        Some(written) => Some(read.unwrap_or(0).saturating_add(written)),
        None => input_tokens.filter(|_| read.is_some_and(|read| read > 0)),
    }
}

/// The lifetime a call's writes got, where the provider said.
fn stated_lifetime(usage: &TokenUsage) -> Option<u64> {
    usage
        .cache_write_input_tokens
        .filter(|written| *written > 0)?;
    usage.cache_write_lifetime_seconds.map(u64::from)
}

/// Whether `read` tokens served all but a little of the `expected` input
/// of the request a call extended: a provider caches in blocks, and may
/// leave the end of a prompt short of a block unread.
fn served_whole(read: u32, expected: u32) -> bool {
    read.saturating_add((expected / 10).max(SERVED_SHORTFALL)) >= expected
}

/// `earlier` holds the conversation's earlier requests, latest first.
fn judged_against(
    earlier: &[&Earlier],
    opening: &RequestOpening,
    sent_at: DateTime<Utc>,
    usage: &TokenUsage,
) -> Judgement {
    let read = usage.cache_read_input_tokens;
    let wait =
        |since: DateTime<Utc>| u64::try_from((sent_at - since).num_milliseconds()).unwrap_or(0);
    let extends =
        |earlier: &Earlier| opening.shared_with(&earlier.opening) == earlier.opening.parts.len();
    // The earlier request the provider may hold that this one shares most
    // with; of those sharing as much, the longest, so that a request this
    // one parts from right where a shorter one ends is not hidden behind
    // the shorter, then the latest.
    let closest = earlier
        .iter()
        .enumerate()
        .filter(|(_, earlier)| earlier.cached != Cached::No)
        .max_by_key(|(position, earlier)| {
            (
                opening.shared_with(&earlier.opening),
                earlier.opening.parts.len(),
                std::cmp::Reverse(*position),
            )
        })
        .map(|(_, earlier)| *earlier);
    // Where this one parts from it before its own last part, it sends again
    // what that request sent and sends it otherwise: the conversation was
    // changed. Where it parts only at its own last part, it is a branch
    // beside that request, as a fork, or the next turn after one, is, and
    // is held to the longest request it extends whole.
    if let Some(closest) = closest.filter(|closest| !extends(closest)) {
        let shared = opening.shared_with(&closest.opening);
        if shared + 1 < opening.parts.len() {
            return Judgement {
                verdict: PromptCacheVerdict::Changed,
                changed_at: closest
                    .opening
                    .parts
                    .get(shared)
                    .map(|(part, _)| part.name()),
                wait_ms: Some(wait(closest.sent_at)),
                expected_tokens: None,
                stated_lifetime_seconds: stated_lifetime(usage),
            };
        }
    }
    let whole: Vec<&Earlier> = earlier.iter().copied().filter(|e| extends(e)).collect();
    if whole.is_empty() {
        return Judgement::alone(usage);
    }
    // The cache this one could read: the most that a request it extends
    // whole is known to have left fresh, the latest of those leaving as
    // much.
    let holder = whole
        .iter()
        .enumerate()
        .filter(|(_, earlier)| earlier.cached == Cached::Yes)
        .filter_map(|(position, earlier)| {
            Some((earlier.kept_fresh?, std::cmp::Reverse(position), *earlier))
        })
        .max_by_key(|(fresh, position, _)| (*fresh, *position))
        .map(|(_, _, earlier)| earlier);
    // Where nothing is known to be held, the input of the longest request
    // it extends is what a cache the provider kept by other means could
    // serve.
    let expected = holder.and_then(|holder| holder.kept_fresh).or_else(|| {
        whole
            .iter()
            .filter_map(|earlier| earlier.input_tokens)
            .max()
    });
    let served = |read: u32| match expected {
        Some(expected) => served_whole(read, expected),
        None => true,
    };
    let Some(holder) = holder else {
        return Judgement {
            verdict: match read {
                None => PromptCacheVerdict::Unreported,
                Some(read) if read > 0 && served(read) => PromptCacheVerdict::Served,
                Some(read) if read > 0 => PromptCacheVerdict::PartlyServed,
                Some(_) => PromptCacheVerdict::NothingToRead,
            },
            changed_at: None,
            wait_ms: Some(wait(whole[0].sent_at)),
            expected_tokens: expected,
            stated_lifetime_seconds: stated_lifetime(usage),
        };
    };
    // The cache was last kept alive by the latest request, of the
    // conversation or a fork beside it, that opened as the holder did and
    // left at least as much of it fresh; one that read only part of it
    // kept only that part alive.
    let refreshed = earlier
        .iter()
        .copied()
        .filter(|later| {
            later.opening.shared_with(&holder.opening) == holder.opening.parts.len()
                && later
                    .kept_fresh
                    .zip(holder.kept_fresh)
                    .is_some_and(|(fresh, held)| served_whole(fresh, held))
        })
        .max_by_key(|later| later.sent_at)
        .unwrap_or(holder);
    let waited = wait(refreshed.sent_at);
    let held_for = refreshed
        .stated_lifetime_seconds
        .or(holder.stated_lifetime_seconds);
    // A read restarts the life of what it read, so a call that only read
    // keeps the lifetime the cache it read was written for.
    let lifetime = stated_lifetime(usage).or(held_for);
    let verdict = match read {
        None => PromptCacheVerdict::Unreported,
        Some(read) if read > 0 && served(read) => PromptCacheVerdict::Served,
        Some(read) if read > 0 => PromptCacheVerdict::PartlyServed,
        Some(_) if held_for.is_some_and(|lifetime| waited > lifetime * 1000) => {
            PromptCacheVerdict::Lapsed
        }
        Some(_) => PromptCacheVerdict::Missed,
    };
    Judgement {
        verdict,
        changed_at: None,
        wait_ms: Some(waited),
        expected_tokens: expected,
        stated_lifetime_seconds: lifetime,
    }
}

/// The ledger every completion record judges against. The adapters that
/// record completions are built before the gateway's state exists, and one
/// gateway runs in a process, so the ledger is the process's; a
/// conversation's scope names its session, which no two gateways share.
pub(crate) static LEDGER: std::sync::LazyLock<PromptCacheLedger> =
    std::sync::LazyLock::new(PromptCacheLedger::default);

/// How many days of the record a read covers unless it asks for others.
const DAYS_READ: u32 = 30;

/// The record of prompt-cache use over the days `query` asks for.
pub(crate) async fn record(
    state: &crate::state::AppState,
    query: PromptCacheRecordQuery,
) -> Result<PromptCacheRecordResponse, swage_core::GatewayError> {
    let days = query.days.unwrap_or(DAYS_READ);
    // A span reaching back past the earliest time the clock can name reads
    // the whole record.
    let since = Utc::now()
        .checked_sub_signed(chrono::Duration::days(i64::from(days)))
        .unwrap_or(chrono::DateTime::<Utc>::MIN_UTC);
    let observations = state.storage.list_prompt_cache_observations(since).await?;
    Ok(PromptCacheRecordResponse {
        since,
        models: summarize(&observations),
    })
}

/// The verdicts in the order a record lists them.
const VERDICTS: [PromptCacheVerdict; 7] = [
    PromptCacheVerdict::Served,
    PromptCacheVerdict::PartlyServed,
    PromptCacheVerdict::Missed,
    PromptCacheVerdict::Lapsed,
    PromptCacheVerdict::Changed,
    PromptCacheVerdict::NothingToRead,
    PromptCacheVerdict::Unreported,
];

/// The record of `observations` by provider and model, ordered by provider
/// and then model.
pub(crate) fn summarize(observations: &[PromptCacheObservation]) -> Vec<PromptCacheModelRecord> {
    let mut by_model: BTreeMap<(&str, &str), Vec<&PromptCacheObservation>> = BTreeMap::new();
    for observation in observations {
        by_model
            .entry((&observation.provider_id, &observation.model))
            .or_default()
            .push(observation);
    }
    by_model
        .into_iter()
        .map(|((provider_id, model), observations)| {
            let sum = |count: fn(&PromptCacheObservation) -> Option<u32>| -> u64 {
                observations
                    .iter()
                    .map(|observation| u64::from(count(observation).unwrap_or(0)))
                    .sum()
            };
            let mut changes: BTreeMap<&str, u64> = BTreeMap::new();
            for changed_at in observations
                .iter()
                .filter(|observation| observation.verdict == PromptCacheVerdict::Changed)
                .filter_map(|observation| observation.changed_at.as_deref())
            {
                *changes.entry(changed_at).or_default() += 1;
            }
            let mut changes: Vec<PromptCacheChange> = changes
                .into_iter()
                .map(|(changed_at, calls)| PromptCacheChange {
                    changed_at: changed_at.to_owned(),
                    calls,
                })
                .collect();
            changes.sort_by_key(|change| std::cmp::Reverse(change.calls));
            let waits = |verdict: PromptCacheVerdict| {
                observations
                    .iter()
                    .filter(move |observation| observation.verdict == verdict)
                    .filter_map(|observation| observation.wait_ms)
                    .map(|wait| wait / 1000)
            };
            PromptCacheModelRecord {
                provider_id: provider_id.to_owned(),
                model: model.to_owned(),
                calls: observations.len() as u64,
                input_tokens: sum(|observation| observation.input_tokens),
                cache_read_tokens: sum(|observation| observation.cache_read_tokens),
                cache_write_tokens: sum(|observation| observation.cache_write_tokens),
                cache_write_long_tokens: sum(|observation| observation.cache_write_long_tokens),
                verdicts: VERDICTS
                    .into_iter()
                    .map(|verdict| PromptCacheVerdictCount {
                        verdict,
                        calls: observations
                            .iter()
                            .filter(|observation| observation.verdict == verdict)
                            .count() as u64,
                    })
                    .filter(|count| count.calls > 0)
                    .collect(),
                changes,
                longest_wait_served_seconds: waits(PromptCacheVerdict::Served).max(),
                shortest_wait_missed_seconds: waits(PromptCacheVerdict::Missed).min(),
                stated_lifetime_seconds: observations
                    .iter()
                    .rev()
                    .find_map(|observation| observation.stated_lifetime_seconds),
            }
        })
        .collect()
}

#[cfg(test)]
#[path = "prompt_cache_tests.rs"]
mod tests;
