use super::*;

fn body(system: &str, messages: &[&str]) -> Value {
    serde_json::json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "stream": true,
        "system": [{ "type": "text", "text": system, "cache_control": { "type": "ephemeral" } }],
        "tools": [{ "name": "read", "input_schema": { "type": "object" } }],
        "messages": messages
            .iter()
            .map(|text| serde_json::json!({ "role": "user", "content": text }))
            .collect::<Vec<_>>(),
    })
}

fn scope(session_id: Uuid) -> CacheScope {
    CacheScope {
        provider_id: "anthropic".into(),
        model: "claude-opus-5-5".into(),
        session_id,
    }
}

fn call(session_id: Uuid, sent_at: DateTime<Utc>, body: &Value, usage: TokenUsage) -> CallToJudge {
    CallToJudge {
        scope: Some(scope(session_id)),
        sent_at,
        opening: RequestOpening::of(body),
        usage,
    }
}

fn written(input: u32, read: u32, write: u32) -> TokenUsage {
    TokenUsage::new(input, 10).with_cache(Some(read), Some(write), Some(write))
}

/// Moving a breakpoint, or sending a message's text as a string where an
/// earlier request sent it as a block, leaves an opening as it was.
#[test]
fn an_opening_ignores_cache_markers_and_the_form_of_its_text() {
    let plain = body("Be careful.", &["hello"]);
    let mut marked = plain.clone();
    marked["messages"][0]["content"] = serde_json::json!([
        { "type": "text", "text": "hello", "cache_control": { "type": "ephemeral", "ttl": "1h" } }
    ]);
    marked["max_tokens"] = serde_json::json!(128);
    assert_eq!(RequestOpening::of(&plain), RequestOpening::of(&marked));
}

/// A conversation's next turn opens as its last request did, and the cache
/// that request wrote serves it; one that served nothing is a miss.
#[test]
fn the_next_turn_is_served_or_missed_by_the_cache_it_expects() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    let first = ledger.judge(call(
        session,
        start,
        &body("Be careful.", &["hello"]),
        written(3000, 0, 3000),
    ));
    assert_eq!(first.verdict, PromptCacheVerdict::NothingToRead);
    assert_eq!(first.stated_lifetime_seconds, Some(3600));

    let next = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(20),
        &body("Be careful.", &["hello", "hi", "again"]),
        written(3200, 3000, 200),
    ));
    assert_eq!(next.verdict, PromptCacheVerdict::Served);
    assert_eq!(next.wait_ms, Some(20 * 60 * 1000));
    assert_eq!(next.expected_tokens, Some(3000));

    let missed = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(21),
        &body("Be careful.", &["hello", "hi", "again", "ok", "more"]),
        written(3400, 0, 3400),
    ));
    assert_eq!(missed.verdict, PromptCacheVerdict::Missed);
}

/// A request sent after the lifetime the provider said the cache it could
/// read was written for has lapsed, whatever the cache did.
#[test]
fn a_request_after_the_stated_lifetime_has_lapsed() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    ledger.judge(call(
        session,
        start,
        &body("Be careful.", &["hello"]),
        written(3000, 0, 3000),
    ));
    let late = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(61),
        &body("Be careful.", &["hello", "hi", "again"]),
        written(3200, 0, 3200),
    ));
    assert_eq!(late.verdict, PromptCacheVerdict::Lapsed);
}

/// Where the opening differs from every earlier request, the record names
/// the first part that differs.
#[test]
fn a_changed_opening_names_where_it_changed() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    ledger.judge(call(
        session,
        start,
        &body("Be careful.", &["hello", "hi", "again"]),
        written(3000, 0, 3000),
    ));
    let changed = ledger.judge(call(
        session,
        start + chrono::Duration::seconds(30),
        &body("Be careful.", &["hello", "HI", "again", "next"]),
        written(3100, 1500, 1600),
    ));
    assert_eq!(changed.verdict, PromptCacheVerdict::Changed);
    assert_eq!(changed.changed_at.as_deref(), Some("message 1"));

    let new_system = ledger.judge(call(
        session,
        start + chrono::Duration::seconds(40),
        &body("Be brief.", &["hello", "HI", "again", "next"]),
        written(3100, 0, 3100),
    ));
    assert_eq!(new_system.changed_at.as_deref(), Some("system"));
}

/// A fork of a conversation is served from the conversation's cache, and
/// the conversation's next turn still finds its own request to compare
/// with, though the fork came between.
#[test]
fn a_fork_and_the_turn_after_it_both_read_the_conversation() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    ledger.judge(call(
        session,
        start,
        &body("Be careful.", &["hello", "hi", "again"]),
        written(3000, 0, 3000),
    ));
    let fork = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(10),
        &body(
            "Be careful.",
            &["hello", "hi", "again", "answer", "write memory"],
        ),
        written(3100, 3000, 100),
    ));
    assert_eq!(fork.verdict, PromptCacheVerdict::Served);
    let turn = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(12),
        &body(
            "Be careful.",
            &["hello", "hi", "again", "answer", "and then"],
        ),
        written(3100, 3000, 100),
    ));
    assert_eq!(turn.verdict, PromptCacheVerdict::Served);
}

/// A provider that caches by itself and reports only reads is expected to
/// serve a long enough prompt's next turn, and a short prompt leaves its
/// next turn nothing to expect.
#[test]
fn a_self_caching_provider_is_expected_to_serve_a_long_prompt() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    let reads = |input, read| TokenUsage::new(input, 5).with_cache(Some(read), None, None);
    ledger.judge(call(session, start, &body("s", &["a"]), reads(200, 0)));
    let short = ledger.judge(call(
        session,
        start + chrono::Duration::seconds(5),
        &body("s", &["a", "b", "c"]),
        reads(2000, 0),
    ));
    assert_eq!(short.verdict, PromptCacheVerdict::NothingToRead);
    let long = ledger.judge(call(
        session,
        start + chrono::Duration::seconds(9),
        &body("s", &["a", "b", "c", "d", "e"]),
        reads(2100, 1920),
    ));
    assert_eq!(long.verdict, PromptCacheVerdict::Served);
    assert_eq!(long.stated_lifetime_seconds, None);
}

/// A provider that says nothing of its cache is recorded as saying nothing.
#[test]
fn a_provider_that_reports_no_cache_is_unreported() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    let first = ledger.judge(call(
        session,
        start,
        &body("s", &["a"]),
        TokenUsage::new(5000, 5),
    ));
    assert_eq!(first.verdict, PromptCacheVerdict::Unreported);
    let outside = ledger.judge(CallToJudge {
        scope: None,
        sent_at: start,
        opening: RequestOpening::of(&body("s", &["a"])),
        usage: TokenUsage::new(5000, 5).with_cache(Some(4000), None, None),
    });
    assert_eq!(outside.verdict, PromptCacheVerdict::Served);
}

fn observation(
    model: &str,
    verdict: PromptCacheVerdict,
    wait_seconds: Option<u64>,
    changed_at: Option<&str>,
) -> PromptCacheObservation {
    PromptCacheObservation {
        completion_id: Uuid::new_v4(),
        observed_at: Utc::now(),
        provider_id: "anthropic".into(),
        model: model.into(),
        session_id: None,
        turn_id: None,
        input_tokens: 1000,
        cache_read_tokens: Some(800),
        cache_write_tokens: Some(200),
        cache_write_hour_tokens: Some(200),
        verdict,
        changed_at: changed_at.map(str::to_owned),
        wait_ms: wait_seconds.map(|seconds| seconds * 1000),
        expected_tokens: None,
        stated_lifetime_seconds: Some(3600),
    }
}

/// The record by provider and model sums what the cache served and wrote,
/// counts each verdict and each place an opening changed, and gives the
/// waits a cache did and did not survive.
#[test]
fn the_record_is_read_by_provider_and_model() {
    let records = summarize(&[
        observation("opus", PromptCacheVerdict::Served, Some(1200), None),
        observation("opus", PromptCacheVerdict::Served, Some(90), None),
        observation("opus", PromptCacheVerdict::Missed, Some(2400), None),
        observation("opus", PromptCacheVerdict::Changed, Some(5), Some("system")),
        observation(
            "opus",
            PromptCacheVerdict::Changed,
            Some(5),
            Some("message 3"),
        ),
        observation("opus", PromptCacheVerdict::Changed, Some(5), Some("system")),
        observation("haiku", PromptCacheVerdict::NothingToRead, None, None),
    ]);
    assert_eq!(records.len(), 2);
    let opus = records
        .iter()
        .find(|record| record.model == "opus")
        .unwrap();
    assert_eq!(opus.calls, 6);
    assert_eq!(opus.input_tokens, 6000);
    assert_eq!(opus.cache_read_tokens, 4800);
    assert_eq!(opus.cache_write_tokens, 1200);
    assert_eq!(
        opus.verdicts,
        [
            PromptCacheVerdictCount {
                verdict: PromptCacheVerdict::Served,
                calls: 2
            },
            PromptCacheVerdictCount {
                verdict: PromptCacheVerdict::Missed,
                calls: 1
            },
            PromptCacheVerdictCount {
                verdict: PromptCacheVerdict::Changed,
                calls: 3
            },
        ]
    );
    assert_eq!(opus.changes[0].changed_at, "system");
    assert_eq!(opus.changes[0].calls, 2);
    assert_eq!(opus.longest_wait_served_seconds, Some(1200));
    assert_eq!(opus.shortest_wait_missed_seconds, Some(2400));
    assert_eq!(opus.stated_lifetime_seconds, Some(3600));
}
