//! Stop during diagnosis, runtime compaction and background comparisons.
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

use swage_protocol::client::{
    settings::CompactionThresholdConfig,
    turn_graph::{RevisionActivation, StepFiller, TurnBranch, TurnGraph, TurnSlot},
};
use tokio::{sync::mpsc, time::timeout};

use super::degradation_tests::seed_three_failed_reads;
use super::test_support::{
    SUCCESSOR_SUMMARY, SummarisingCapturingProvider, only_snapshot_records, run_continue_turn,
    seed_history,
};
use crate::test_support::{MockStorage, make_state_with_provider_and_root};

#[derive(Clone, Copy, PartialEq)]
enum Preparation {
    Diagnosis,
    TokenCount,
    Shadow,
    RuntimeSummary,
}

#[tokio::test]
async fn stop_drops_pending_diagnosis_requests_without_starting_fallback() {
    // Three parallel readers, then synthesis, then the conversation summary.
    // Stop with every reader pending, with one pending, and at each later stage.
    for answered in [0, 2, 3, 4] {
        stop_during_preparation(Preparation::Diagnosis, answered).await;
    }
}

#[tokio::test]
async fn stop_drops_the_runtime_token_count() {
    stop_during_preparation(Preparation::TokenCount, 0).await;
}

#[tokio::test]
async fn stop_drops_a_runtime_summary_without_a_graph_step() {
    stop_during_preparation(Preparation::RuntimeSummary, 0).await;
}

#[tokio::test]
async fn the_turn_can_finish_or_stop_while_a_shadow_is_still_writing() {
    for stop in [false, true] {
        let storage = Arc::new(MockStorage::new());
        let (requests, mut pending) = mpsc::unbounded_channel();
        let provider = Arc::new(SummarisingCapturingProvider {
            hold: Some(requests),
            hold_stream: stop,
            ..Default::default()
        });
        let (state, session_id) =
            make_state_with_provider_and_root(provider.clone(), storage.clone(), None).await;
        configure_summaries(&state, Preparation::Shadow).await;
        seed_history(&storage, session_id, 32).await;
        let running = state.clone();
        let turn = tokio::spawn(async move { run_continue_turn(&running, session_id).await });
        let live = timeout(Duration::from_secs(10), pending.recv())
            .await
            .unwrap()
            .unwrap();
        live.send(()).await.unwrap();
        let shadow = timeout(Duration::from_secs(10), pending.recv())
            .await
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(10), async {
            while provider.streamed.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the reply starts while the trial is pending");
        if stop {
            crate::turn::cancel_turn(&state, session_id).await.unwrap();
            timeout(Duration::from_secs(5), shadow.closed())
                .await
                .expect("Stop drops the trial");
        }
        timeout(Duration::from_secs(5), turn)
            .await
            .expect("the reply does not wait for the trial")
            .unwrap();
        if !stop {
            shadow.send(()).await.unwrap();
        }
        let comparison = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(event) = storage
                    .db
                    .lock()
                    .await
                    .audit_events
                    .iter()
                    .find(|event| event.event_kind == "turn_graph_shadow")
                    .cloned()
                {
                    break event;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the comparison is recorded");
        assert_eq!(comparison.session_id, Some(session_id));
        assert_eq!(comparison.entity_id, "trial");
        assert_eq!(comparison.metadata["live_summary"], SUCCESSOR_SUMMARY);
        if stop {
            assert!(comparison.metadata["shadow_failure"].is_string());
        } else {
            assert_eq!(comparison.metadata["shadow_summary"], SUCCESSOR_SUMMARY);
        }
        let db = storage.db.lock().await;
        let records = only_snapshot_records(&db);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["calls"].as_array().unwrap().len(), 1);
        let asked = provider.asked.lock().unwrap();
        assert_eq!(asked.len(), 2);
        assert_eq!(
            serde_json::to_value(&asked[0]).unwrap(),
            serde_json::to_value(&asked[1]).unwrap()
        );
    }
}

async fn configure_summaries(state: &crate::state::AppState, preparation: Preparation) {
    let mut config = state.active_config();
    config.runtime.context.compaction_threshold = Some(CompactionThresholdConfig::Messages(16));
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    if preparation == Preparation::Shadow {
        let mut step = graph.live_step(TurnSlot::Succession).unwrap().clone();
        let from = std::mem::replace(&mut step.id, "trial-summary".into());
        graph.branches.push(TurnBranch {
            id: "trial".into(),
            from,
            steps: vec![step],
        });
        config.experimentation.locations.insert(
            "turn_graph.trial".into(),
            swage_config::model::ExperimentLocationConfig {
                enabled: true,
                forced_variant: Some("shadow".into()),
            },
        );
    } else {
        graph.steps.retain(|step| step.slot != TurnSlot::Succession);
    }
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{revision:?}"
    );
    state.replace_runtime(
        config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
}

async fn stop_during_preparation(preparation: Preparation, answered: usize) {
    let storage = Arc::new(MockStorage::new());
    let (requests, mut pending) = mpsc::unbounded_channel();
    let provider = Arc::new(SummarisingCapturingProvider {
        hold: Some(requests),
        hold_counts: preparation == Preparation::TokenCount,
        ..Default::default()
    });
    let (state, session_id) =
        make_state_with_provider_and_root(provider.clone(), storage.clone(), None).await;
    let thread_id = seed_history(&storage, session_id, 32).await;
    if preparation == Preparation::Diagnosis {
        seed_three_failed_reads(&storage, thread_id).await;
    }
    if preparation == Preparation::RuntimeSummary {
        configure_summaries(&state, preparation).await;
    } else {
        let mut config = state.active_config();
        config.runtime.context.compaction_threshold = Some(CompactionThresholdConfig::Tokens(1));
        state.replace_runtime(
            config,
            state.active_provider(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
        );
    }
    let running = state.clone();
    let turn = tokio::spawn(async move { run_continue_turn(&running, session_id).await });
    // The three readers start together, and once they have all answered
    // the synthesis and the notes start together.
    let started = if preparation == Preparation::Diagnosis {
        if answered < 3 { 3 } else { 5 }
    } else {
        answered + 1
    };
    let mut held = Vec::new();
    for i in 0..started {
        let request = timeout(Duration::from_secs(10), pending.recv())
            .await
            .unwrap()
            .unwrap();
        if i < answered {
            request.send(()).await.unwrap();
            timeout(Duration::from_secs(5), request.closed())
                .await
                .unwrap();
        } else {
            held.push(request);
        }
    }
    if preparation == Preparation::Diagnosis && answered == 2 {
        // Hold the question write open. The last reader must be dropped
        // on withdrawal, before the turn's cancellation signal fires.
        state
            .turn_ownership
            .session(session_id)
            .stop(crate::turn::STOPPED_BY_PERSON.into(), async |_| {
                timeout(Duration::from_secs(5), held[0].closed())
                    .await
                    .unwrap();
                assert!(!turn.is_finished());
            })
            .await
            .unwrap();
    } else {
        crate::turn::cancel_turn(&state, session_id).await.unwrap();
    }
    timeout(Duration::from_secs(5), turn)
        .await
        .expect("Stop must not wait for the provider")
        .unwrap();
    assert!(held.iter().all(mpsc::Sender::is_closed));
    assert!(pending.is_empty(), "another request started after Stop");
    assert_eq!(
        provider.completions.load(Ordering::SeqCst),
        if preparation == Preparation::TokenCount {
            0
        } else {
            started
        }
    );
    assert!(provider.streamed.lock().unwrap().is_empty());
    let conversation = crate::service::ConversationService::new(storage.clone(), storage.clone())
        .get_conversation(session_id)
        .await
        .unwrap();
    let last = conversation.messages.last().unwrap();
    assert_eq!(last.content, "continue");
    assert_eq!(
        last.turn_state,
        Some(swage_protocol::client::conversation::TurnState::Cancelled)
    );
    let db = storage.db.lock().await;
    let turn_id = *db.snapshots.keys().next().unwrap();
    assert!(
        !db.provider_rounds
            .iter()
            .any(|round| round.turn_id == turn_id)
    );
    if preparation == Preparation::Diagnosis {
        let records = only_snapshot_records(&db);
        assert_eq!(records.len(), 1);
        assert!(
            records[0]["failure_reason"]
                .as_str()
                .unwrap()
                .contains("stopped")
        );
        // Every request had left. Stop says so of each it cut off.
        let calls = records[0]["calls"].as_array().unwrap();
        assert_eq!(calls.len(), started);
        assert!(calls.iter().all(|call| call["request"].is_object()));
        let unanswered = calls.iter().filter(|c| c["failure_reason"].is_string());
        assert_eq!(unanswered.count(), started - answered);
    }
}
