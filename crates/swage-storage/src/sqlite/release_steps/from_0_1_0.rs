//! The step from the schema release 0.1.0 shipped to the release after it.
//!
//! 0.1.0 kept everything about a model call in its `completion` audit
//! event, beside everything the call was sent. The next form keeps what a
//! list of model calls shows of each call in `model_calls`, so that a list
//! is read without the events. A carried store's calls are listed as they
//! were recorded: each `completion` event gives its row, with no purpose,
//! since 0.1.0 recorded none, and ended to the millisecond.
//!
//! A turn that ran in an installed program (Codex, Antigravity, Claude
//! Code) made model calls the gateway never saw, and the next form records
//! such a turn with an event of its own
//! ([`INSTALLED_PROGRAM_TURN_EVENT`](crate::INSTALLED_PROGRAM_TURN_EVENT)),
//! so that a list of a session's model calls can say they are missing from
//! it. 0.1.0 recorded no such event. What it did record is each call a
//! program reported, in the record of prompt-cache use, under an id that
//! is no `completion` event's: a carried turn with such a call gets its
//! event, naming the provider the call was recorded under. A carried turn
//! whose program reported no call is not known to have run in one.

use super::Step;

pub(super) const STEP: Step = Step {
    afterwards: LIST_THE_CALLS_ALREADY_RECORDED,
    ..Step::BY_NAME
};

const LIST_THE_CALLS_ALREADY_RECORDED: &str = "
    INSERT INTO model_calls (
        event_id, session_id, ended_at, turn_id, purpose, model, outcome,
        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
        cache_write_long_tokens, cache_verdict, cost_usd, duration_ms
    )
    SELECT id, session_id,
           strftime('%Y-%m-%dT%H:%M:%f', created_at) || '000Z',
           json_extract(metadata_json, '$.turn_id'),
           json_extract(metadata_json, '$.purpose'),
           COALESCE(json_extract(metadata_json, '$.model'), ''),
           COALESCE(json_extract(metadata_json, '$.outcome'), ''),
           json_extract(metadata_json, '$.input_tokens'),
           json_extract(metadata_json, '$.output_tokens'),
           json_extract(metadata_json, '$.prompt_cache.read_tokens'),
           json_extract(metadata_json, '$.prompt_cache.written_tokens'),
           json_extract(metadata_json, '$.prompt_cache.written_for_longer_tokens'),
           json_extract(metadata_json, '$.prompt_cache.verdict'),
           json_extract(metadata_json, '$.cost_usd'),
           json_extract(metadata_json, '$.duration_ms')
      FROM audit_events
     WHERE event_kind = 'completion'
     ORDER BY rowid;

    INSERT INTO audit_events (
        id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at
    )
    SELECT lower(printf('%s-%s-4%s-8%s-%s',
                        hex(randomblob(4)), hex(randomblob(2)),
                        substr(hex(randomblob(2)), 2), substr(hex(randomblob(2)), 2),
                        hex(randomblob(6)))),
           reported.session_id, 'turn', reported.turn_id, 'installed_program_turn',
           'The turn ran in a program installed on this machine, which sent its own requests to its model: the gateway recorded no model call of it',
           json_object('provider_id', MIN(reported.provider_id)),
           MIN(reported.observed_at)
      FROM prompt_cache_observations AS reported
     WHERE reported.turn_id IS NOT NULL
       AND reported.session_id IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM audit_events AS completion
                        WHERE completion.id = reported.call_id)
     GROUP BY reported.session_id, reported.turn_id;
";

#[cfg(test)]
mod tests {
    use swage_config::ResolvedConfig;
    use swage_core::ScopeLocation;
    use uuid::Uuid;

    use super::super::super::SqliteStorage;
    use super::super::{DataRoot, SkillBundleDigests, made_by_release};
    use crate::store::AuditStore;
    use crate::{ModelCallFilter, ProgramTurnCalls};

    /// A data root holding nothing the step reads.
    struct Empty;

    impl DataRoot for Empty {
        fn catalogue_config(&self, _: &ScopeLocation, _: &str) -> Result<ResolvedConfig, String> {
            Ok(ResolvedConfig::default())
        }

        fn managed_secret_key(&self) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn skill_bundle_digests(&self, _: &str) -> Result<Option<SkillBundleDigests>, String> {
            Ok(None)
        }
    }

    const SESSION: &str = "5f0c5b0e-6a55-4a0e-9d5e-0c1f5a0e7a11";
    const TURN: &str = "0d1c7c0a-1a0b-4c6e-8f43-5b2f6d1e9a22";
    const PROGRAM_TURN: &str = "7a8b9c0d-2b1c-4d7f-9a54-6c3a7e2f0b33";

    /// A store as 0.1.0 left it: a conversation with two calls the gateway
    /// made, one in a turn and one that failed with nothing reported, and a
    /// turn that ran in an installed program, which reported two calls.
    fn carried() -> (tempfile::TempDir, std::path::PathBuf) {
        made_by_release::store(
            "0.1.0",
            &format!(
                r#"INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
                   VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
                   INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
                   VALUES ('{SESSION}', 'topic', 'gateway', 'now', 'now');
                   INSERT INTO audit_events
                       (id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at)
                   VALUES
                       ('served', '{SESSION}', 'completion', 'served', 'completion', 'completion m finished',
                        '{{"model":"m","turn_id":"{TURN}","outcome":"finished","input_tokens":1000,
                           "output_tokens":50,"cost_usd":0.25,"duration_ms":1200,
                           "prompt_cache":{{"verdict":"served","read_tokens":900,"written_tokens":100,
                                            "written_for_longer_tokens":40}},
                           "request":{{"body":"everything the call was sent"}}}}',
                        '2026-12-20T10:00:00.123456789+00:00'),
                       ('failed', NULL, 'completion', 'failed', 'completion', 'completion m failed',
                        '{{"model":"m","turn_id":null,"outcome":"failed","input_tokens":null,
                           "output_tokens":null,"cost_usd":null,"duration_ms":7,"prompt_cache":null}}',
                        '2026-12-20T10:00:01+00:00'),
                       ('another-kind', '{SESSION}', 'turn', '{TURN}', 'turn_state_changed', 'changed', '{{}}',
                        '2026-12-20T10:00:02+00:00');
                   INSERT INTO prompt_cache_observations
                       (call_id, observed_at, provider_id, model, session_id, turn_id, input_tokens,
                        cache_read_tokens, verdict)
                   VALUES
                       ('served', '2026-12-20T10:00:00.123456Z', 'anthropic', 'm', '{SESSION}', '{TURN}',
                        1000, 900, 'served'),
                       ('8d3f0f6e-0000-4000-8000-000000000001', '2026-12-20T11:00:00.000000Z', 'codex',
                        'gpt', '{SESSION}', '{PROGRAM_TURN}', 4000, 3000, 'served'),
                       ('8d3f0f6e-0000-4000-8000-000000000002', '2026-12-20T11:00:05.000000Z', 'codex',
                        'gpt', '{SESSION}', '{PROGRAM_TURN}', 5000, NULL, 'unreported');"#
            ),
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_carried_stores_model_calls_are_listed_as_they_were_recorded() {
        let (_directory, path) = carried();
        let store = SqliteStorage::open_in_data_root(&path, &Empty).unwrap();
        let session: Uuid = SESSION.parse().unwrap();

        let of_session = store
            .list_model_calls(ModelCallFilter {
                sessions: Some(vec![session]),
                before: None,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(of_session.calls.len(), 1);
        let served = &of_session.calls[0];
        assert_eq!(served.id, "served");
        assert_eq!(
            served.ended_at.to_rfc3339(),
            "2026-12-20T10:00:00.123+00:00"
        );
        assert_eq!(served.session_id, Some(session));
        assert_eq!(served.call.turn_id, Some(TURN.parse().unwrap()));
        assert_eq!(served.call.purpose, None, "0.1.0 recorded no purpose");
        assert_eq!(served.call.model, "m");
        assert_eq!(served.call.outcome, "finished");
        assert_eq!(served.call.input_tokens, Some(1000));
        assert_eq!(served.call.output_tokens, Some(50));
        assert_eq!(served.call.cache_read_tokens, Some(900));
        assert_eq!(served.call.cache_write_tokens, Some(100));
        assert_eq!(served.call.cache_write_long_tokens, Some(40));
        assert_eq!(
            served.call.cache_verdict,
            Some(swage_protocol::hosting::PromptCacheVerdict::Served)
        );
        assert_eq!(served.call.cost_usd, Some(0.25));
        assert_eq!(served.call.duration_ms, Some(1200));
        assert_eq!(of_session.totals.calls, 1);
        assert_eq!(of_session.totals.input_tokens, 1000);

        let of_none = store
            .list_model_calls(ModelCallFilter {
                sessions: None,
                before: None,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(of_none.calls.len(), 1);
        let failed = &of_none.calls[0];
        assert_eq!(failed.id, "failed");
        assert_eq!(failed.call.outcome, "failed");
        assert_eq!(failed.call.input_tokens, None);
        assert_eq!(failed.call.cache_verdict, None);
        assert_eq!(failed.call.duration_ms, Some(7));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_carried_turn_whose_program_reported_calls_is_known_to_have_run_in_one() {
        let (_directory, path) = carried();
        let store = SqliteStorage::open_in_data_root(&path, &Empty).unwrap();
        let session: Uuid = SESSION.parse().unwrap();

        assert_eq!(
            store.list_program_turn_calls(vec![session]).await.unwrap(),
            [ProgramTurnCalls {
                program: None,
                provider_id: Some("codex".into()),
                turns: 1,
                reported_calls: 2,
                input_tokens: Some(9000),
                output_tokens: None,
                output_turns: 0,
                cache_read_tokens: Some(3000),
                cache_write_tokens: None,
            }]
        );
        let events = store.list_audit_events_by_session(session).await.unwrap();
        let ran: Vec<_> = events
            .iter()
            .filter(|event| event.event_kind == crate::INSTALLED_PROGRAM_TURN_EVENT)
            .collect();
        assert_eq!(ran.len(), 1, "the turn the gateway called for has none");
        assert_eq!(ran[0].entity_kind, "turn");
        assert_eq!(ran[0].entity_id, PROGRAM_TURN);
        assert!(ran[0].id.parse::<Uuid>().is_ok());
        assert_eq!(
            ran[0].created_at.to_rfc3339(),
            "2026-12-20T11:00:00+00:00",
            "recorded as of the first call the program reported"
        );
    }
}
