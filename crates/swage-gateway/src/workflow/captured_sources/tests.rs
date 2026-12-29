use std::sync::Arc;
use std::sync::atomic::AtomicU32;

use serde_json::Value;
use swage_protocol::client::workflow::WorkflowBudget;
use swage_storage::{
    NewSourceObservation, NewWorkflowJournalIntent, NewWorkflowRun, NewWorkflowScript,
    ObservationOrigin, ObservationStore, TopicStore, WorkflowStore,
};
use swage_workflow::journal_args_hash;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{captured_sources_grant_for_run, complete_captured_sources};

use crate::workflow::command_loop::{PARK_TIMER_THRESHOLD_MS, run_host_commands};
use crate::workflow::engine_supervision::launch_existing_run;
use crate::workflow::host::HostCommand;
use crate::workflow::resolution::{CARRIED_WORKFLOW_ID_DOMAIN, EffectiveWorkflow};
use crate::workflow::start::source_hash;
use crate::workflow::test_support::{research_sweep_id, wait_for_terminal, workflow_test_state};

#[tokio::test(flavor = "multi_thread")]
async fn captured_sources_query_journals_the_run_scoped_store_read() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let worker = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "agent_call".into(),
            args_hash: "worker".into(),
            request: serde_json::json!({}),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("worker entry");
    let prior = storage
        .record_observation(NewSourceObservation {
            topic_id: topic.id,
            origin: ObservationOrigin {
                url: Some("https://example.test/prior".into()),
                local_path: None,
            },
            retrieved_at: chrono::Utc::now(),
            body_sha256: "a".repeat(64),
            body_bytes: 5,
            media_type: "text/plain".into(),
            capture_scope: None,
        })
        .await
        .expect("record prior source");
    let recorded = storage
        .record_observation(NewSourceObservation {
            topic_id: topic.id,
            origin: ObservationOrigin {
                url: Some("https://example.test/first".into()),
                local_path: None,
            },
            retrieved_at: chrono::Utc::now(),
            body_sha256: "a".repeat(64),
            body_bytes: 5,
            media_type: "text/plain".into(),
            capture_scope: Some(worker.id.to_string()),
        })
        .await
        .expect("record source");
    assert_eq!(
        recorded.id, prior.id,
        "the body deduplicates to prior evidence"
    );
    let other_run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("other run");
    let other_worker = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: other_run.id,
            seq: 0,
            kind: "agent_call".into(),
            args_hash: "other worker".into(),
            request: serde_json::json!({}),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("other worker entry");
    storage
        .record_observation(NewSourceObservation {
            topic_id: topic.id,
            origin: ObservationOrigin {
                url: Some("https://example.test/other-run".into()),
                local_path: None,
            },
            retrieved_at: chrono::Utc::now(),
            body_sha256: "c".repeat(64),
            body_bytes: 5,
            media_type: "text/plain".into(),
            capture_scope: Some(other_worker.id.to_string()),
        })
        .await
        .expect("record other-run source");
    let query = state
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 1,
            kind: "captured_sources".into(),
            args_hash: journal_args_hash(&serde_json::json!({"action": "captured_sources"})),
            request: serde_json::json!({"action": "captured_sources"}),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("query intent");
    let reading = complete_captured_sources(&state, run.id, topic.id, query.id)
        .await
        .expect("complete query");
    assert_eq!(
        reading,
        serde_json::json!({"sources": [{"url": "https://example.test/first", "observation_id": recorded.id}]})
    );
    let independent = storage
        .list_source_captures_by_scopes(topic.id, vec![worker.id.to_string()])
        .await
        .expect("independent store read");
    assert_eq!(
        independent
            .iter()
            .map(|source| source.observation_id)
            .collect::<Vec<_>>(),
        vec![recorded.id]
    );

    storage
        .record_observation(NewSourceObservation {
            topic_id: topic.id,
            origin: ObservationOrigin {
                url: Some("https://example.test/later".into()),
                local_path: None,
            },
            retrieved_at: chrono::Utc::now(),
            body_sha256: "b".repeat(64),
            body_bytes: 5,
            media_type: "text/plain".into(),
            capture_scope: Some(worker.id.to_string()),
        })
        .await
        .expect("record later source");
    let replay = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let (tx, rx) = mpsc::unbounded_channel();
    let host = tokio::spawn(run_host_commands(
        state.clone(),
        run.id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget::default(),
        replay,
        Arc::new(AtomicU32::new(0)),
        Arc::default(),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    tx.send(HostCommand::Record {
        kind: "log".into(),
        message: "consume the recorded worker slot".into(),
    })
    .expect("send replay worker slot");
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::CapturedSources { reply })
        .expect("send replayed captured-sources query");
    let replayed = receive
        .await
        .expect("receive replayed captured-sources query")
        .expect("replayed captured-sources query");
    drop(tx);
    host.await.expect("host loop");
    assert_eq!(replayed, reading, "replay must use the journalled reading");
}

/// A skill a person authors under a shipped skill's name, carrying a
/// workflow of the shipped one's name, is a different workflow: its id is not
/// the shipped workflow's, so a run of it never resolves the shipped grants,
/// even in a scope where the shipped skill is the one discovery finds.
#[tokio::test(flavor = "multi_thread")]
async fn an_authored_carrier_of_a_shipped_name_never_takes_the_shipped_grants() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = "return typeof capturedSources;";
    let authored_skill = swage_config::skill::parse_skill_source(
        "---\ndescription: A person's own research skill.\n---\n\nInstructions.\n",
        std::path::Path::new("/agent/skills/research/SKILL.md"),
        "research",
        swage_config::HierarchyLevel::Global,
    )
    .expect("authored skill");
    assert!(!authored_skill.shipped);
    let authored = EffectiveWorkflow::from_carried(
        topic.id,
        &authored_skill,
        "research-sweep".into(),
        source.into(),
        false,
    )
    .expect("authored carried workflow");
    assert_ne!(authored.id, research_sweep_id(topic.id));

    let run = storage
        .create_workflow_run(NewWorkflowRun {
            inline_workflow_id: Some(authored.id),
            inline_workflow_name: Some("research-sweep".into()),
            inline_workflow_version: Some(1),
            carrying_skill: Some("research".into()),
            source: Some(source.into()),
            source_hash: source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("authored carrier's run");
    assert!(
        !captured_sources_grant_for_run(&state, &run)
            .await
            .expect("resolve the authored carrier's grant"),
        "the shipped research skill's grant must not reach a person's workflow of the same name"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn launch_resolves_captured_sources_from_the_persisted_authority_root() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = "return typeof capturedSources;";
    let (script, version) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "saved-sweep".into(),
            description: String::new(),
            source: source.into(),
            delivery_grant: None,
            captured_sources_grant: true,
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("saved script");
    storage
        .update_workflow_script(
            script.id,
            swage_storage::UpdateWorkflowScript {
                captured_sources_grant: Some(true),
                ..swage_storage::UpdateWorkflowScript::BY_A_PERSON
            },
        )
        .await
        .expect("grant captured sources to saved script");

    let saved = storage
        .create_workflow_run(NewWorkflowRun {
            script_version_id: Some(version.id),
            source: None,
            source_hash: source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("saved run");
    assert!(
        captured_sources_grant_for_run(&state, &saved)
            .await
            .expect("resolve saved grant")
    );
    launch_existing_run(state.clone(), saved.clone(), source.into(), None)
        .await
        .expect("launch saved run");
    wait_for_terminal(&state, saved.id).await;
    assert_eq!(
        storage
            .get_workflow_run(saved.id)
            .await
            .expect("saved run query")
            .expect("saved run")
            .final_output,
        Some(Value::String("function".into()))
    );

    let (_, ungranted_version) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "saved-ungranted-sweep".into(),
            description: String::new(),
            source: source.into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("ungranted saved script");
    let ungranted = storage
        .create_workflow_run(NewWorkflowRun {
            script_version_id: Some(ungranted_version.id),
            source: None,
            source_hash: source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("ungranted saved run");
    assert!(
        !captured_sources_grant_for_run(&state, &ungranted)
            .await
            .expect("resolve ungranted saved-script grant"),
        "a saved script without the grant must retain its persisted denial"
    );
    launch_existing_run(state.clone(), ungranted.clone(), source.into(), None)
        .await
        .expect("launch ungranted saved run");
    wait_for_terminal(&state, ungranted.id).await;
    assert_eq!(
        storage
            .get_workflow_run(ungranted.id)
            .await
            .expect("ungranted saved run query")
            .expect("ungranted saved run")
            .final_output,
        Some(Value::String("undefined".into()))
    );

    let carried = storage
        .create_workflow_run(NewWorkflowRun {
            inline_workflow_id: Some(crate::synthetic_id::synthetic_id(
                CARRIED_WORKFLOW_ID_DOMAIN,
                topic.id,
                "skill/research-sweep",
            )),
            inline_workflow_name: Some("research-sweep".into()),
            inline_workflow_version: Some(1),
            carrying_skill: Some("research".into()),
            source: Some(source.into()),
            source_hash: source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("carried run");
    assert!(
        !captured_sources_grant_for_run(&state, &carried)
            .await
            .expect("resolve carried grant"),
        "a counterfeit research carrier must retain its advertised denial"
    );
    launch_existing_run(state.clone(), carried.clone(), source.into(), None)
        .await
        .expect("launch ungranted carried run");
    wait_for_terminal(&state, carried.id).await;
    assert_eq!(
        storage
            .get_workflow_run(carried.id)
            .await
            .expect("ungranted carried run query")
            .expect("ungranted carried run")
            .final_output,
        Some(Value::String("undefined".into()))
    );

    let builtin = storage
        .create_workflow_run(NewWorkflowRun {
            inline_workflow_id: Some(research_sweep_id(topic.id)),
            inline_workflow_name: Some("research-sweep".into()),
            inline_workflow_version: Some(1),
            carrying_skill: Some("research".into()),
            source: Some(source.into()),
            source_hash: source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("built-in run");
    assert!(
        captured_sources_grant_for_run(&state, &builtin)
            .await
            .expect("resolve shipped research grant")
    );
}
