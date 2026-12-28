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
        input_tokens: usage.input_tokens,
        usage,
    }
}

/// Anthropic's report of a call that read `read` and wrote `write` of its
/// `input`, every write kept for an hour.
fn written(input: u32, read: u32, write: u32) -> TokenUsage {
    TokenUsage::new(input, 10)
        .with_cache(Some(read), Some(write), Some(write))
        .with_lifetimes(300, 3600)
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

/// A key named `cache_control` in what a tool was given is the tool's, not
/// a cache marker: a call sending it otherwise opens otherwise.
#[test]
fn a_tools_own_cache_control_argument_is_part_of_the_opening() {
    let with_input = |value: &str| {
        let mut body = body("s", &["hello"]);
        body["messages"] = serde_json::json!([
            { "role": "user", "content": "fetch it" },
            { "role": "assistant", "content": [{
                "type": "tool_use",
                "id": "t1",
                "name": "fetch",
                "input": { "cache_control": value },
                "cache_control": { "type": "ephemeral" }
            }] }
        ]);
        RequestOpening::of(&body)
    };
    assert_ne!(with_input("no-cache"), with_input("max-age=3600"));
    let mut plain = body("s", &["hello"]);
    plain["messages"] = serde_json::json!([
        { "role": "user", "content": "fetch it" },
        { "role": "assistant", "content": [{
            "type": "tool_use",
            "id": "t1",
            "name": "fetch",
            "input": { "cache_control": "no-cache" }
        }] }
    ]);
    assert_eq!(
        RequestOpening::of(&plain),
        with_input("no-cache"),
        "the block's own marker is still set aside"
    );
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

/// A provider that caches by itself and reports only reads, below a
/// caching minimum Swage does not know, leaves its next turn nothing to
/// expect until it has read; once it has, a read short of the earlier
/// input still serves within its blocks, and none is a miss.
#[test]
fn a_provider_reporting_only_reads_is_expected_to_serve_once_it_has_read() {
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
    let missed = ledger.judge(call(
        session,
        start + chrono::Duration::seconds(20),
        &body("s", &["a", "b", "c", "d", "e", "f", "g"]),
        reads(2200, 0),
    ));
    assert_eq!(missed.verdict, PromptCacheVerdict::Missed);
    assert_eq!(missed.expected_tokens, Some(2100));
}

/// Prompts below the provider's caching minimum (Gemini 2.5 Pro's 4,096)
/// that report no reads leave nothing to expect, however long they are by
/// another provider's minimum.
#[test]
fn prompts_a_provider_never_read_are_not_missed() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    let reads = |input, read| TokenUsage::new(input, 5).with_cache(Some(read), None, None);
    ledger.judge(call(session, start, &body("s", &["a"]), reads(2000, 0)));
    let next = ledger.judge(call(
        session,
        start + chrono::Duration::seconds(5),
        &body("s", &["a", "b", "c"]),
        reads(2100, 0),
    ));
    assert_eq!(next.verdict, PromptCacheVerdict::NothingToRead);
}

/// A request that sends a tool call's arguments otherwise, right after
/// the shorter request before the call, is changed at the call, though it
/// still extends that shorter request whole.
#[test]
fn arguments_sent_otherwise_right_after_a_shorter_match_are_a_change() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    ledger.judge(call(
        session,
        start,
        &body("s", &["ask"]),
        written(3000, 0, 3000),
    ));
    ledger.judge(call(
        session,
        start + chrono::Duration::seconds(5),
        &body("s", &["ask", "call with long arguments", "result"]),
        written(9000, 3000, 6000),
    ));
    let next_turn = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(2),
        &body(
            "s",
            &[
                "ask",
                "call with arguments shortened",
                "result",
                "reply",
                "next",
            ],
        ),
        written(6200, 3000, 3200),
    ));
    assert_eq!(next_turn.verdict, PromptCacheVerdict::Changed);
    assert_eq!(next_turn.changed_at.as_deref(), Some("message 1"));
}

/// A request whose provider reported no usage between a cached request
/// and the next leaves the next held to what the cached one left fresh.
#[test]
fn a_call_without_usage_does_not_hide_what_was_cached_before_it() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    ledger.judge(call(
        session,
        start,
        &body("s", &["a"]),
        written(30_000, 0, 30_000),
    ));
    let silent = ledger.judge(CallToJudge {
        input_tokens: None,
        ..call(
            session,
            start + chrono::Duration::minutes(1),
            &body("s", &["a", "b", "c"]),
            TokenUsage::default(),
        )
    });
    assert_eq!(silent.verdict, PromptCacheVerdict::Unreported);
    let short = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(2),
        &body("s", &["a", "b", "c", "d", "e"]),
        written(32_100, 3000, 29_000),
    ));
    assert_eq!(short.verdict, PromptCacheVerdict::PartlyServed);
    assert_eq!(short.expected_tokens, Some(30_000));
}

/// A fork that read only part of the conversation's cache kept only that
/// part alive: the conversation's next turn, an hour after the cache was
/// last written whole, finds it lapsed.
#[test]
fn a_fork_that_read_part_of_the_cache_keeps_only_that_part_alive() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    ledger.judge(call(
        session,
        start,
        &body("s", &["hello", "hi", "again"]),
        written(30_000, 0, 30_000),
    ));
    let fork = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(40),
        &body("s", &["hello", "hi", "again", "answer", "write memory"]),
        written(30_100, 3000, 0),
    ));
    assert_eq!(fork.verdict, PromptCacheVerdict::PartlyServed);
    let turn = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(65),
        &body("s", &["hello", "hi", "again", "answer", "and then"]),
        written(30_100, 0, 30_100),
    ));
    assert_eq!(turn.verdict, PromptCacheVerdict::Lapsed);
    assert_eq!(turn.wait_ms, Some(65 * 60 * 1000));
}

/// The same on a provider that reports only reads: a fork that read a
/// tenth of what the conversation's request left in the cache is known to
/// have kept only that tenth alive, so the conversation's next turn finds
/// nothing read and is timed from the conversation's request.
#[test]
fn a_fork_that_read_part_of_a_reads_only_cache_keeps_only_that_part_alive() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    let read_only =
        |input: u32, read: u32| TokenUsage::new(input, 10).with_cache(Some(read), None, None);
    let first = ledger.judge(call(
        session,
        start,
        &body("s", &["hello", "hi", "again"]),
        read_only(30_000, 29_000),
    ));
    assert_eq!(first.verdict, PromptCacheVerdict::Served);
    let fork = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(40),
        &body("s", &["hello", "hi", "again", "answer", "write memory"]),
        read_only(30_100, 3000),
    ));
    assert_eq!(fork.verdict, PromptCacheVerdict::PartlyServed);
    let turn = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(65),
        &body("s", &["hello", "hi", "again", "answer", "and then"]),
        read_only(30_100, 0),
    ));
    assert_eq!(turn.verdict, PromptCacheVerdict::Missed);
    assert_eq!(turn.expected_tokens, Some(30_000));
    assert_eq!(turn.wait_ms, Some(65 * 60 * 1000));

    // A fork that read all of it kept all of it alive.
    let session = Uuid::new_v4();
    ledger.judge(call(
        session,
        start,
        &body("s", &["hello", "hi", "again"]),
        read_only(30_000, 29_000),
    ));
    ledger.judge(call(
        session,
        start + chrono::Duration::minutes(40),
        &body("s", &["hello", "hi", "again", "answer", "write memory"]),
        read_only(30_100, 29_900),
    ));
    let turn = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(65),
        &body("s", &["hello", "hi", "again", "answer", "and then"]),
        read_only(30_100, 0),
    ));
    assert_eq!(turn.verdict, PromptCacheVerdict::Missed);
    assert_eq!(turn.wait_ms, Some(25 * 60 * 1000));
}

/// A report through OpenRouter of a call to a model whose cache keeps a
/// write five minutes, restarted by a read (Alibaba's) or not (Gemini's
/// explicit cache).
fn five_minutes(input: u32, read: u32, write: u32, renewed: bool) -> TokenUsage {
    TokenUsage::new(input, 10)
        .with_cache(Some(read), Some(write), None)
        .with_write_lifetime((write > 0).then_some(300))
        .with_lifetime_renewed_by_reads(Some(renewed))
}

/// Where a read leaves a cache's lifetime alone, a fork reading the cache
/// four minutes after it was written does not keep it alive: a call six
/// minutes after the write that reads nothing finds it lapsed, timed from
/// the write. Where a read restarts the lifetime, the same call is a miss
/// two minutes after the fork.
#[test]
fn a_cache_whose_reads_keep_its_lifetime_lapses_from_its_write() {
    let ledger = PromptCacheLedger::default();
    let start = Utc::now();
    for (renewed, verdict, wait_minutes) in [
        (false, PromptCacheVerdict::Lapsed, 6),
        (true, PromptCacheVerdict::Missed, 2),
    ] {
        let session = Uuid::new_v4();
        ledger.judge(call(
            session,
            start,
            &body("s", &["hello", "hi", "again"]),
            five_minutes(30_000, 0, 30_000, renewed),
        ));
        let fork = ledger.judge(call(
            session,
            start + chrono::Duration::minutes(4),
            &body("s", &["hello", "hi", "again", "answer", "write memory"]),
            five_minutes(30_100, 30_000, 100, renewed),
        ));
        assert_eq!(fork.verdict, PromptCacheVerdict::Served);
        let turn = ledger.judge(call(
            session,
            start + chrono::Duration::minutes(6),
            &body("s", &["hello", "hi", "again", "answer", "and then"]),
            five_minutes(30_100, 0, 30_100, renewed),
        ));
        assert_eq!(turn.verdict, verdict, "renewed by reads: {renewed}");
        assert_eq!(turn.wait_ms, Some(wait_minutes * 60 * 1000));
        assert_eq!(turn.expected_tokens, Some(30_000));
    }
}

fn as_strs(messages: &[String]) -> Vec<&str> {
    messages.iter().map(String::as_str).collect()
}

/// Under the same terms, a fork that read the whole cache and left its
/// write count out restarted nothing, as one reporting a write of none
/// did not: the call six minutes after the write that reads nothing finds
/// the cache lapsed, timed from the write, whichever the fork reported.
#[test]
fn a_read_without_a_write_count_keeps_a_lifetime_reads_do_not_renew() {
    let ledger = PromptCacheLedger::default();
    let start = Utc::now();
    let mut judged = Vec::new();
    for fork_writes in [None, Some(0)] {
        let session = Uuid::new_v4();
        ledger.judge(call(
            session,
            start,
            &body("s", &["hello", "hi", "again"]),
            five_minutes(30_000, 0, 30_000, false),
        ));
        let fork = ledger.judge(call(
            session,
            start + chrono::Duration::minutes(4),
            &body("s", &["hello", "hi", "again", "answer", "write memory"]),
            TokenUsage::new(30_100, 10)
                .with_cache(Some(30_000), fork_writes, None)
                .with_lifetime_renewed_by_reads(Some(false)),
        ));
        assert_eq!(fork.verdict, PromptCacheVerdict::Served);
        let turn = ledger.judge(call(
            session,
            start + chrono::Duration::minutes(6),
            &body("s", &["hello", "hi", "again", "answer", "and then"]),
            TokenUsage::new(30_100, 10)
                .with_cache(Some(0), None, None)
                .with_lifetime_renewed_by_reads(Some(false)),
        ));
        assert_eq!(
            turn.verdict,
            PromptCacheVerdict::Lapsed,
            "fork writes {fork_writes:?}"
        );
        assert_eq!(turn.wait_ms, Some(6 * 60 * 1000));
        assert_eq!(turn.stated_lifetime_seconds, Some(300));
        judged.push((fork, turn));
    }
    assert_eq!(
        judged[0], judged[1],
        "an absent write count and one of none"
    );
}

/// A fork that makes many calls, each reading the one before it whole and
/// so the conversation's request too, leaves that request for the
/// conversation's next turn to be held to, timed from the fork's last
/// call.
#[test]
fn a_fork_making_many_calls_leaves_the_request_the_next_turn_extends() {
    let ledger = PromptCacheLedger::default();
    let start = Utc::now();
    for calls in [4_u32, 40] {
        let session = Uuid::new_v4();
        let mut messages = vec!["hello".to_owned(), "hi".to_owned(), "again".to_owned()];
        ledger.judge(call(
            session,
            start,
            &body("s", &as_strs(&messages)),
            written(30_000, 0, 30_000),
        ));
        let mut fork = messages.clone();
        fork.extend(["answer".to_owned(), "write memory".to_owned()]);
        let mut input = 30_000;
        for round in 0..calls {
            let at = start + chrono::Duration::seconds(i64::from(round) + 1);
            let judged = ledger.judge(call(
                session,
                at,
                &body("s", &as_strs(&fork)),
                written(input + 100, input, 100),
            ));
            assert_eq!(
                judged.verdict,
                PromptCacheVerdict::Served,
                "fork call {round}"
            );
            input += 100;
            fork.extend([format!("tool call {round}"), format!("tool result {round}")]);
        }
        messages.extend(["answer".to_owned(), "and then".to_owned()]);
        let turn = ledger.judge(call(
            session,
            start + chrono::Duration::minutes(5),
            &body("s", &as_strs(&messages)),
            written(30_100, 0, 30_100),
        ));
        assert_eq!(
            turn.verdict,
            PromptCacheVerdict::Missed,
            "after {calls} fork calls"
        );
        assert_eq!(turn.expected_tokens, Some(30_000));
        assert_eq!(
            turn.wait_ms,
            Some(5 * 60 * 1000 - u64::from(calls) * 1000),
            "after {calls} fork calls"
        );
    }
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
        input_tokens: Some(5000),
        usage: TokenUsage::new(5000, 5).with_cache(Some(4000), None, None),
    });
    assert_eq!(outside.verdict, PromptCacheVerdict::Served);
}

/// A request that extends one whose provider said nothing of its cache,
/// and says nothing itself, is unreported; one that reports reads after a
/// request the provider neither read nor wrote was still served.
#[test]
fn what_a_provider_left_unsaid_is_not_taken_for_nothing_to_read() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    let unsaid = |input| TokenUsage::new(input, 5);
    for (minute, messages) in [(0, &["a"][..]), (1, &["a", "b", "c"][..])] {
        let judged = ledger.judge(call(
            session,
            start + chrono::Duration::minutes(minute),
            &body("s", messages),
            unsaid(3000),
        ));
        assert_eq!(judged.verdict, PromptCacheVerdict::Unreported);
    }

    let other = Uuid::new_v4();
    ledger.judge(call(other, start, &body("s", &["a"]), written(3000, 0, 0)));
    let read = ledger.judge(call(
        other,
        start + chrono::Duration::minutes(1),
        &body("s", &["a", "b", "c"]),
        written(3100, 3000, 100),
    ));
    assert_eq!(read.verdict, PromptCacheVerdict::Served);
    assert_eq!(read.expected_tokens, Some(3000));
}

/// A read well short of the input of the request a call extends is a
/// partial service, not a success, and leaves the record's timing alone.
#[test]
fn a_read_well_short_of_what_was_cached_is_partly_served() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    ledger.judge(call(
        session,
        start,
        &body("s", &["a"]),
        written(30_000, 0, 30_000),
    ));
    let short = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(2),
        &body("s", &["a", "b", "c"]),
        written(30_100, 3000, 27_100),
    ));
    assert_eq!(short.verdict, PromptCacheVerdict::PartlyServed);
    assert_eq!(short.expected_tokens, Some(30_000));
}

/// A tool round's request, then the next turn's request sending that
/// round's result otherwise: the next turn still extends the turn's first
/// request whole, but lost what the round's request cached, and is
/// changed at the result.
#[test]
fn a_result_sent_otherwise_is_a_change_though_a_shorter_request_still_matches() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    ledger.judge(call(
        session,
        start,
        &body("s", &["ask"]),
        written(3000, 0, 3000),
    ));
    ledger.judge(call(
        session,
        start + chrono::Duration::seconds(5),
        &body("s", &["ask", "call", "a long result"]),
        written(20_000, 3000, 17_000),
    ));
    let next_turn = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(3),
        &body("s", &["ask", "call", "its envelope", "reply", "more"]),
        written(20_200, 3000, 17_200),
    ));
    assert_eq!(next_turn.verdict, PromptCacheVerdict::Changed);
    assert_eq!(next_turn.changed_at.as_deref(), Some("message 2"));
}

/// A fork that reads the conversation's cache keeps it alive, so the
/// conversation's next turn, an hour after the conversation's own request
/// but well within an hour of the fork, is served, and its wait is timed
/// from the fork.
#[test]
fn a_forks_read_keeps_the_conversations_cache_alive() {
    let ledger = PromptCacheLedger::default();
    let session = Uuid::new_v4();
    let start = Utc::now();
    ledger.judge(call(
        session,
        start,
        &body("s", &["hello", "hi", "again"]),
        written(3000, 0, 3000),
    ));
    let fork = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(40),
        &body("s", &["hello", "hi", "again", "answer", "write memory"]),
        written(3100, 3000, 0),
    ));
    assert_eq!(fork.verdict, PromptCacheVerdict::Served);
    let turn = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(65),
        &body("s", &["hello", "hi", "again", "answer", "and then"]),
        written(3100, 3000, 100),
    ));
    assert_eq!(turn.verdict, PromptCacheVerdict::Served);
    assert_eq!(turn.wait_ms, Some(25 * 60 * 1000));

    let quiet = ledger.judge(call(
        session,
        start + chrono::Duration::minutes(65 + 61),
        &body(
            "s",
            &["hello", "hi", "again", "answer", "and then", "ok", "now"],
        ),
        written(3300, 0, 3300),
    ));
    assert_eq!(quiet.verdict, PromptCacheVerdict::Lapsed);
}

fn observation(
    model: &str,
    verdict: PromptCacheVerdict,
    wait_seconds: Option<u64>,
    changed_at: Option<&str>,
) -> PromptCacheObservation {
    PromptCacheObservation {
        call_id: Uuid::new_v4(),
        observed_at: Utc::now(),
        provider_id: "anthropic".into(),
        model: model.into(),
        session_id: None,
        turn_id: None,
        input_tokens: Some(1000),
        cache_read_tokens: Some(800),
        cache_write_tokens: Some(200),
        cache_write_long_tokens: Some(200),
        output_tokens: Some(50),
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
        observation("opus", PromptCacheVerdict::PartlyServed, Some(5000), None),
        PromptCacheObservation {
            input_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_write_long_tokens: None,
            ..observation("opus", PromptCacheVerdict::Unreported, None, None)
        },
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
    assert_eq!(opus.calls, 8);
    assert_eq!(opus.input_tokens, 7000);
    assert_eq!(opus.cache_read_tokens, 5600);
    assert_eq!(opus.cache_write_tokens, 1400);
    assert_eq!(
        opus.verdicts,
        [
            PromptCacheVerdictCount {
                verdict: PromptCacheVerdict::Served,
                calls: 2
            },
            PromptCacheVerdictCount {
                verdict: PromptCacheVerdict::PartlyServed,
                calls: 1
            },
            PromptCacheVerdictCount {
                verdict: PromptCacheVerdict::Missed,
                calls: 1
            },
            PromptCacheVerdictCount {
                verdict: PromptCacheVerdict::Changed,
                calls: 3
            },
            PromptCacheVerdictCount {
                verdict: PromptCacheVerdict::Unreported,
                calls: 1
            },
        ]
    );
    assert_eq!(opus.changes[0].changed_at, "system");
    assert_eq!(opus.changes[0].calls, 2);
    assert_eq!(opus.longest_wait_served_seconds, Some(1200));
    assert_eq!(opus.shortest_wait_missed_seconds, Some(2400));
    assert_eq!(opus.stated_lifetime_seconds, Some(3600));
}
