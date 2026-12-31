use serde_json::json;
use swage_protocol::client::approval::{ApprovalDecision, ApprovalDecisionValue};
use swage_protocol::client::question::{
    AnswerScope, LocationAccess, QuestionOwner, QuestionPlace, QuestionSubject,
};
use swage_protocol::client::resource::{Resource, WaitsForYes};
use swage_protocol::client::schedule::{
    CreateScheduleRequest, ScheduleSpec, SessionPolicy, UpdateScheduleRequest,
};
use swage_protocol::client::security_settings::SettingsScope;
use swage_storage::model::{
    NewApprovalRequest, NewScheduleRun, NewSession, NewThread, NewTurn, ScheduleRunUpdate,
    SessionOrigin,
};
use swage_storage::{
    ApprovalState, ApprovalStore, ScheduleCreator, ScheduleRunState, ScheduleRunTrigger,
    ScheduleStore, SecretStore, SessionStore, ThreadStore, TopicStore, TurnState, TurnStore,
};
use swage_tool::question::{QuestionError, ToolQuestion};
use uuid::Uuid;

use super::*;
use crate::question::fixture::started;

async fn make_schedule(state: &AppState, message: &str) -> swage_storage::Schedule {
    let created = crate::schedule::create_schedule(
        state,
        CreateScheduleRequest {
            message: message.into(),
            spec: ScheduleSpec::Interval {
                every: "every 1 hours".into(),
                times: None,
            },
            session: SessionPolicy::Fresh {
                topic_id: None,
                agent_id: "assistant".into(),
            },
            routing: None,
            gate: None,
            script: None,
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap();
    state
        .storage
        .get_schedule(created.id)
        .await
        .unwrap()
        .unwrap()
}

fn schedule_place(session_id: Uuid, schedule_id: Uuid) -> QuestionPlace {
    QuestionPlace {
        session_id,
        topic_id: None,
        schedule_id: Some(schedule_id),
        task_id: None,
        agent_id: Some("assistant".into()),
        turn_id: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn limits_change_on_edited_schedule_never_becomes_schedule_grant_and_refusal_never_suppresses_next()
 {
    let gateway = started().await;
    let schedule = make_schedule(&gateway.state, "Nightly check").await;
    let place = schedule_place(gateway.session_id, schedule.id);
    let limits_subject = QuestionSubject::for_resource(&Resource::the_limits());

    // 1. A refused limits-change question on a schedule does not become a
    //    ScheduleNeeds card when reopened after an edit.
    let refused = gateway
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            subject: limits_subject.clone(),
            offered: limits_subject.offered_scopes(&place),
            alternatives: Vec::new(),
            tool_name: Some("agent_definition".into()),
            tool_arguments: Some(json!({"action": "update", "id": "worker"})),
            hook_name: None,
            prompt: "Change limits?".into(),
            context: swage_storage::model::with_schedule_work(None, &schedule),
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place.clone()),
        })
        .await
        .unwrap();
    gateway
        .storage
        .decide_session_question(
            gateway.session_id,
            refused.id,
            SessionQuestionDecision::Reject { reason: None },
        )
        .await
        .unwrap();

    // Edit the schedule so the refused limits question is stale.
    crate::schedule::update_schedule(
        &gateway.state,
        schedule.id,
        UpdateScheduleRequest {
            message: Some("Nightly check v2".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let reopened = gateway
        .storage
        .get_approval(refused.id)
        .await
        .unwrap()
        .unwrap();
    let decision = ApprovalDecision {
        decision: ApprovalDecisionValue::Approved,
        scope: AnswerScope::Once,
        reason: None,
        alternative: None,
    };
    let err = crate::approval_scope::decide_approval_with_reopen(
        &gateway.state,
        &reopened,
        decision,
        true,
    )
    .await
    .expect_err("stale limits question must not be reopened as a schedule grant");
    assert!(err.to_string().contains("changed"), "{err}");
    assert!(
        gateway.waiting().await.is_empty(),
        "no ScheduleNeeds replacement may be created for a limits change"
    );

    // 2. Refusing one limits change does NOT auto-reject a later limits change
    //    on the same schedule: the later run still gets its own question.
    let topic = gateway.storage.general_scope().await.unwrap();
    let run_session = gateway
        .storage
        .create_session(NewSession {
            origin: SessionOrigin::ScheduleRun {
                schedule_id: schedule.id,
            },
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .unwrap();
    let run_thread = ThreadStore::create(
        gateway.storage.as_ref(),
        NewThread {
            session_id: run_session.id,
            agent_id: run_session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let run_turn = TurnStore::create_turn(
        gateway.storage.as_ref(),
        NewTurn {
            thread_id: run_thread.id,
            agent_id: run_session.agent_id.clone(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        },
    )
    .await
    .unwrap();
    let schedule_run = gateway
        .storage
        .create_schedule_run(NewScheduleRun::pending(
            schedule.id,
            ScheduleRunTrigger::Tick,
            None,
        ))
        .await
        .unwrap();
    gateway
        .storage
        .update_schedule_run(
            schedule_run.id,
            ScheduleRunUpdate {
                turn_id: Some(run_turn.id),
                state: Some(ScheduleRunState::Running),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let outcome = waiting::leave(
        &gateway.state,
        run_session.id,
        &run_session.agent_id,
        Some(run_turn.id),
        ToolQuestion {
            subject: limits_subject.clone(),
            tool_name: "agent_definition".into(),
            arguments: json!({"action": "update", "id": "other"}),
            prompt: "Change other limits?".into(),
            context: None,
            timeout_secs: None,
            timeout_policy: None,
            hook_name: None,
            under_way: None,
            gone: None,
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, QuestionError::Waiting),
        "a second limits change must ask its own question instead of being auto-rejected: {outcome:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unused_once_answer_cannot_pass_to_edited_schedule() {
    let gateway = started().await;
    let schedule = make_schedule(&gateway.state, "Original instructions").await;
    let place = schedule_place(gateway.session_id, schedule.id);
    let subject = QuestionSubject::ToolCall {
        tool: "shell".into(),
        action: None,
    };
    let call = ("shell".to_owned(), json!({"command": "echo hi"}));

    // Create and approve a Once answer tied to the original schedule work.
    let approved = gateway
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            subject: subject.clone(),
            offered: vec![AnswerScope::Once, AnswerScope::Schedule],
            alternatives: Vec::new(),
            tool_name: Some(call.0.clone()),
            tool_arguments: Some(call.1.clone()),
            hook_name: None,
            prompt: "Run shell?".into(),
            context: swage_storage::model::with_schedule_work(None, &schedule),
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place.clone()),
        })
        .await
        .unwrap();
    gateway
        .storage
        .decide_session_question(
            gateway.session_id,
            approved.id,
            SessionQuestionDecision::Allow {
                scope: AnswerScope::Once,
                remember: Vec::new(),
                reason: None,
                alternative: None,
            },
        )
        .await
        .unwrap();

    // Edit the schedule directly in storage (even without `on_schedule_changed`)
    // to prove `use_answer` itself checks schedule work currency atomically.
    gateway
        .storage
        .update_schedule(
            schedule.id,
            swage_storage::UpdateSchedule {
                message: Some("Different instructions".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let taken = gateway
        .storage
        .use_answer(
            vec![gateway.session_id],
            None,
            Some(schedule.id),
            subject.clone(),
            Some(call.clone()),
            Vec::new(),
        )
        .await
        .unwrap();
    assert!(
        taken.is_none(),
        "an unused Once answer for an older schedule version must never be consumed by new work"
    );

    // Also verify `on_schedule_changed` ends stale unused one-time answers.
    let updated = gateway
        .storage
        .get_schedule(schedule.id)
        .await
        .unwrap()
        .unwrap();
    on_schedule_changed(&gateway.state, &updated).await.unwrap();
    let ended = gateway
        .storage
        .get_approval(approved.id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        ended.used_at.is_some(),
        "stale unused once answer must be ended on edit"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn upgraded_masked_once_answer_without_digest_is_not_reused() {
    let gateway = started().await;
    let subject = QuestionSubject::ToolCall {
        tool: "shell".into(),
        action: None,
    };
    let secret_a = "super-secret-value-alpha-9999";
    let secret_b = "super-secret-value-beta-8888";
    gateway
        .storage
        .registered_secret_values()
        .keep_given(secret_a);
    gateway
        .storage
        .registered_secret_values()
        .keep_given(secret_b);

    let approved = gateway
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            subject: subject.clone(),
            offered: vec![AnswerScope::Once],
            alternatives: Vec::new(),
            tool_name: Some("shell".into()),
            tool_arguments: Some(json!({"command": format!("curl -H '{secret_a}'")})),
            hook_name: None,
            prompt: "Run command?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: None,
        })
        .await
        .unwrap();
    gateway
        .storage
        .decide_session_question(
            gateway.session_id,
            approved.id,
            SessionQuestionDecision::Allow {
                scope: AnswerScope::Once,
                remember: Vec::new(),
                reason: None,
                alternative: None,
            },
        )
        .await
        .unwrap();

    // Simulate a 0.4.0 upgraded row whose `call_digest` is NULL while its
    // stored `tool_arguments` carry `[REDACTED_SECRET]`.
    gateway
        .storage
        .with_conn(move |conn| {
            conn.execute(
                "UPDATE approval_requests SET call_digest = NULL WHERE id = ?1",
                rusqlite::params![approved.id.to_string()],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let taken = gateway
        .storage
        .use_answer(
            vec![gateway.session_id],
            None,
            None,
            subject,
            Some((
                "shell".into(),
                json!({"command": format!("curl -H '{secret_b}'")}),
            )),
            Vec::new(),
        )
        .await
        .unwrap();
    assert!(
        taken.is_none(),
        "upgraded masked ToolCall answer without call_digest must not match another secret"
    );

    // Same gap for a non-call subject (e.g. Location) raised by a shell call
    // containing a stored secret.
    let folder = QuestionSubject::for_resource(&Resource::here(
        swage_protocol::client::resource::ResourceItem::Folder {
            path: "/tmp/upgraded-secret-folder".into(),
            access: swage_protocol::client::question::LocationAccess::Read,
        },
    ));
    let folder_approved = gateway
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            subject: folder.clone(),
            offered: vec![AnswerScope::Once],
            alternatives: Vec::new(),
            tool_name: Some("shell".into()),
            tool_arguments: Some(json!({"command": format!("curl -H '{secret_a}'")})),
            hook_name: None,
            prompt: "Allow reading folder?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: None,
        })
        .await
        .unwrap();
    gateway
        .storage
        .decide_session_question(
            gateway.session_id,
            folder_approved.id,
            SessionQuestionDecision::Allow {
                scope: AnswerScope::Once,
                remember: Vec::new(),
                reason: None,
                alternative: None,
            },
        )
        .await
        .unwrap();
    gateway
        .storage
        .with_conn(move |conn| {
            conn.execute(
                "UPDATE approval_requests SET call_digest = NULL WHERE id = ?1",
                rusqlite::params![folder_approved.id.to_string()],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let folder_taken = gateway
        .storage
        .use_answer(
            vec![gateway.session_id],
            None,
            None,
            folder,
            Some((
                "shell".into(),
                json!({"command": format!("curl -H '{secret_b}'")}),
            )),
            Vec::new(),
        )
        .await
        .unwrap();
    assert!(
        folder_taken.is_none(),
        "upgraded masked Location answer without call_digest must not match another secret"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn editing_schedule_closes_pending_run_question_without_fabricating_schedule_needs() {
    let gateway = started().await;
    let schedule = make_schedule(&gateway.state, "Read ~/quality and summarise").await;
    let place = schedule_place(gateway.session_id, schedule.id);
    let folder = QuestionSubject::Location {
        path: "/tmp/quality".into(),
        access: LocationAccess::Read,
    };
    let run_question = gateway
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            subject: folder,
            offered: vec![
                AnswerScope::Schedule,
                AnswerScope::Once,
                AnswerScope::Everywhere,
            ],
            alternatives: Vec::new(),
            tool_name: Some("file_read".into()),
            tool_arguments: Some(json!({"path": "/tmp/quality/notes.md"})),
            hook_name: None,
            prompt: "Let the schedule read /tmp/quality?".into(),
            context: swage_storage::model::with_schedule_work(None, &schedule),
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await
        .unwrap();

    // Edit the schedule to leave ~/quality out.
    crate::schedule::update_schedule(
        &gateway.state,
        schedule.id,
        UpdateScheduleRequest {
            message: Some("Summarise today's inbox only".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let after = gateway
        .storage
        .get_approval(run_question.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.state, ApprovalState::Expired);
    assert!(
        after.offered.is_empty(),
        "withdrawn run question offers nothing"
    );
    assert!(
        gateway.waiting().await.is_empty(),
        "must not fabricate a fresh ScheduleNeeds card asking to allow /tmp/quality every time"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reopening_refused_schedule_action_skill_and_secret_preserves_subject_with_current_work() {
    let gateway = started().await;
    let schedule = make_schedule(&gateway.state, "First schedule instructions").await;
    let place = schedule_place(gateway.session_id, schedule.id);

    let subjects = [
        QuestionSubject::ToolCall {
            tool: "browser_act".into(),
            action: Some("click".into()),
        },
        QuestionSubject::Skill {
            name: "mailer".into(),
            directory: "/skills/mailer".into(),
            digest: "abc123".into(),
        },
        QuestionSubject::Secret {
            secret_id: Uuid::new_v4(),
            name: "ops-login".into(),
            site: "https://ops.example".into(),
        },
    ];

    let mut refused_ids = Vec::new();
    for subject in &subjects {
        let q = gateway
            .storage
            .create_approval(NewApprovalRequest {
                owner: QuestionOwner::Session(gateway.session_id),
                agent_id: gateway.agent_id.clone(),
                subject: subject.clone(),
                offered: subject.offered_scopes(&place),
                alternatives: Vec::new(),
                tool_name: Some("browser_act".into()),
                tool_arguments: Some(json!({"action": "click"})),
                hook_name: None,
                prompt: "Original prompt".into(),
                context: swage_storage::model::with_schedule_work(None, &schedule),
                timeout_at: None,
                timeout_policy: Default::default(),
                place: Some(place.clone()),
            })
            .await
            .unwrap();
        gateway
            .storage
            .decide_session_question(
                gateway.session_id,
                q.id,
                SessionQuestionDecision::Reject { reason: None },
            )
            .await
            .unwrap();
        refused_ids.push(q.id);
    }

    crate::schedule::update_schedule(
        &gateway.state,
        schedule.id,
        UpdateScheduleRequest {
            message: Some("Updated schedule instructions".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    for (refused_id, expected_subject) in refused_ids.into_iter().zip(&subjects) {
        let old = gateway
            .storage
            .get_approval(refused_id)
            .await
            .unwrap()
            .unwrap();
        let decision = ApprovalDecision {
            decision: ApprovalDecisionValue::Approved,
            scope: AnswerScope::Schedule,
            reason: None,
            alternative: None,
        };
        let err = crate::approval_scope::decide_approval_with_reopen(
            &gateway.state,
            &old,
            decision,
            true,
        )
        .await
        .expect_err("reopening after edit must ask afresh with current work");
        assert!(err.to_string().contains("Review the new question"), "{err}");

        let waiting = gateway.waiting().await;
        let fresh = waiting
            .iter()
            .find(|q| &q.subject == expected_subject)
            .unwrap_or_else(|| {
                panic!(
                    "expected fresh pending question with subject {expected_subject:?}, got {waiting:?}"
                )
            });
        assert!(
            fresh.prompt.contains("Updated schedule instructions"),
            "fresh prompt must show current work: {}",
            fresh.prompt
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn separate_restriction_on_child_folder_stays_apart_from_parent_grant() {
    let gateway = started().await;
    let parent = "/tmp/swage-parent-test";
    let private_child = "/tmp/swage-parent-test/private";

    // Put the child folder on waits_for_yes at install scope.
    crate::turn::access::listed::put_on_the_list(
        &gateway.state,
        &SettingsScope::Install,
        vec![WaitsForYes::Resource(Resource::folder(
            private_child,
            LocationAccess::Read,
        ))],
        Vec::new(),
        "test",
    )
    .await
    .unwrap();

    let place_a = QuestionPlace {
        session_id: gateway.session_id,
        topic_id: None,
        schedule_id: None,
        task_id: None,
        agent_id: Some(gateway.agent_id.clone()),
        turn_id: None,
    };

    let parent_q = gateway
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            subject: QuestionSubject::Location {
                path: parent.into(),
                access: LocationAccess::Write,
            },
            offered: vec![AnswerScope::Once, AnswerScope::Everywhere],
            alternatives: Vec::new(),
            tool_name: None,
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow parent?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place_a.clone()),
        })
        .await
        .unwrap();

    let private_q = gateway
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            subject: QuestionSubject::Location {
                path: private_child.into(),
                access: LocationAccess::Read,
            },
            offered: vec![AnswerScope::Once, AnswerScope::Everywhere],
            alternatives: Vec::new(),
            tool_name: None,
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow private child?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place_a),
        })
        .await
        .unwrap();

    // Allowing the parent Everywhere must NOT settle the separately restricted
    // child folder's open question.
    crate::approval_scope::decide_approval_with_reopen(
        &gateway.state,
        &parent_q,
        ApprovalDecision {
            decision: ApprovalDecisionValue::Approved,
            scope: AnswerScope::Everywhere,
            reason: None,
            alternative: None,
        },
        false,
    )
    .await
    .unwrap();

    let child_after = gateway
        .storage
        .get_approval(private_q.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        child_after.state,
        ApprovalState::Pending,
        "a separately restricted child folder must remain pending when its parent is allowed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn allowing_first_folder_everywhere_settles_all_four_sibling_questions_and_resumes_work() {
    let gateway = started().await;
    let topic = gateway.storage.general_scope().await.unwrap();
    let folder = QuestionSubject::Location {
        path: "/tmp/shared-quality".into(),
        access: LocationAccess::Read,
    };

    // Simulate four pending folder questions left by two separate worker sessions
    // (two each), all asking to read the same folder.
    let mut question_ids = Vec::new();
    for worker_idx in 0..2 {
        let worker_session = gateway
            .storage
            .create_session(NewSession {
                origin: SessionOrigin::Direct,
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        ThreadStore::create(
            gateway.storage.as_ref(),
            NewThread {
                session_id: worker_session.id,
                agent_id: worker_session.agent_id.clone(),
            },
        )
        .await
        .unwrap();
        let place = QuestionPlace {
            session_id: worker_session.id,
            topic_id: None,
            schedule_id: None,
            task_id: None,
            agent_id: Some(worker_session.agent_id.clone()),
            turn_id: None,
        };
        for req_idx in 0..2 {
            let q = gateway
                .storage
                .create_approval(NewApprovalRequest {
                    owner: QuestionOwner::Session(worker_session.id),
                    agent_id: worker_session.agent_id.clone(),
                    subject: folder.clone(),
                    offered: vec![
                        AnswerScope::Once,
                        AnswerScope::Session,
                        AnswerScope::Everywhere,
                    ],
                    alternatives: Vec::new(),
                    tool_name: Some("file_read".into()),
                    tool_arguments: Some(
                        json!({"path": format!("/tmp/shared-quality/{worker_idx}-{req_idx}.md")}),
                    ),
                    hook_name: None,
                    prompt: format!("Worker {worker_idx} req {req_idx}: read /tmp/shared-quality?"),
                    context: None,
                    timeout_at: None,
                    timeout_policy: Default::default(),
                    place: Some(place.clone()),
                })
                .await
                .unwrap();
            question_ids.push((worker_session.id, q));
        }
    }

    assert_eq!(gateway.waiting().await.len(), 4);

    // Allow only the first question Everywhere.
    crate::approval_scope::decide_approval_with_reopen(
        &gateway.state,
        &question_ids[0].1,
        ApprovalDecision {
            decision: ApprovalDecisionValue::Approved,
            scope: AnswerScope::Everywhere,
            reason: None,
            alternative: None,
        },
        false,
    )
    .await
    .unwrap();

    // All four questions must now be Approved, none left Pending, and none of
    // the settled siblings may leave behind an unused one-time slot.
    assert!(
        gateway.waiting().await.is_empty(),
        "all four covered questions must be settled"
    );
    for (idx, (_, q)) in question_ids.iter().enumerate() {
        let settled = gateway.storage.get_approval(q.id).await.unwrap().unwrap();
        assert_eq!(
            settled.state,
            ApprovalState::Approved,
            "question {idx} must be approved"
        );
        if idx > 0 {
            assert!(
                settled.used_at.is_some(),
                "sibling question {idx} settled by a remembered answer must not leave an unused one-time slot"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn reopened_schedule_question_shows_full_long_script_and_check_and_keeps_call_identity() {
    use swage_protocol::client::schedule::{
        GateConfig, ScheduleGateUpdate, ScheduleScript, ScheduleScriptUpdate, ScriptFollowUp,
    };

    let gateway = started().await;
    let schedule = make_schedule(&gateway.state, "Long nightly job").await;
    let long_tail = "END_OF_2000_CHAR_SCRIPT_MARKER";
    let long_script = format!("{} && echo {long_tail}", "echo step; ".repeat(180));
    assert!(long_script.len() > 1_500);
    let long_criteria = format!("{} MUST_INCLUDE_CRITERIA_TAIL", "Check row. ".repeat(160));
    assert!(long_criteria.len() > 1_500);

    let place = schedule_place(gateway.session_id, schedule.id);
    let subject = QuestionSubject::ToolCall {
        tool: "shell".into(),
        action: None,
    };
    let call_args = json!({"command": "echo run-once"});
    let refused = gateway
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            subject: subject.clone(),
            offered: vec![AnswerScope::Once, AnswerScope::Schedule],
            alternatives: Vec::new(),
            tool_name: Some("shell".into()),
            tool_arguments: Some(call_args.clone()),
            hook_name: None,
            prompt: "Allow shell?".into(),
            context: swage_storage::model::with_schedule_work(None, &schedule),
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place.clone()),
        })
        .await
        .unwrap();
    gateway
        .storage
        .decide_session_question(
            gateway.session_id,
            refused.id,
            swage_storage::model::SessionQuestionDecision::Reject { reason: None },
        )
        .await
        .unwrap();
    let refused = gateway
        .storage
        .get_approval(refused.id)
        .await
        .unwrap()
        .unwrap();

    // Edit the schedule to add a >1500-char script and a >1500-char gate check.
    crate::schedule::update_schedule(
        &gateway.state,
        schedule.id,
        UpdateScheduleRequest {
            script: Some(ScheduleScriptUpdate::Set(ScheduleScript {
                command: long_script.clone(),
                timeout_secs: Some(30),
                then: ScriptFollowUp::WakeAgent,
                needs: vec![],
            })),
            gate: Some(ScheduleGateUpdate::Set(GateConfig {
                model: "local:first".into(),
                criteria: Some(long_criteria.clone()),
                observations: vec![],
            })),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let currency = check_schedule_currency(&gateway.state, gateway.session_id, &refused, true)
        .await
        .unwrap();
    assert_eq!(currency, ScheduleCurrency::StaleReasked);

    let pending: Vec<_> = gateway
        .storage
        .list_all_pending()
        .await
        .unwrap()
        .into_iter()
        .filter(|q| q.subject == subject)
        .collect();
    assert_eq!(pending.len(), 1);
    let reopened = &pending[0];
    assert!(
        reopened.prompt.contains(long_tail),
        "reopened schedule question must not truncate long scripts: {}",
        reopened.prompt
    );
    assert!(
        reopened.prompt.contains("MUST_INCLUDE_CRITERIA_TAIL")
            && reopened.prompt.contains("local:first"),
        "reopened schedule question must show the full check: {}",
        reopened.prompt
    );
    assert!(
        !reopened.prompt.contains("See the Schedules page"),
        "reopened schedule question must not send reader elsewhere for check: {}",
        reopened.prompt
    );
    assert_eq!(reopened.tool_name.as_deref(), Some("shell"));
    assert_eq!(reopened.tool_arguments.as_ref(), Some(&call_args));

    // Approving the reopened question Once must actually allow that call from
    // a subsequent fresh schedule run session (not only from the notice
    // conversation that owns the reopened card).
    crate::approval_scope::decide_approval(
        &gateway.state,
        reopened,
        ApprovalDecision {
            decision: ApprovalDecisionValue::Approved,
            scope: AnswerScope::Once,
            reason: None,
            alternative: None,
        },
    )
    .await
    .unwrap();
    let topic_id = gateway.storage.general_scope().await.unwrap().id;
    let fresh_run_session = gateway
        .storage
        .create_session(swage_storage::NewSession {
            topic_id,
            agent_id: gateway.agent_id.clone(),
            origin: swage_storage::SessionOrigin::ScheduleRun {
                schedule_id: schedule.id,
            },
            ..swage_storage::fixtures::new_session(topic_id)
        })
        .await
        .unwrap();
    assert_ne!(Some(fresh_run_session.id), reopened.session_id);
    let used = crate::question::waiting::use_answer(
        &gateway.state,
        fresh_run_session.id,
        None,
        Some(schedule.id),
        &subject,
        Some(("shell".into(), call_args)),
        &[],
    )
    .await
    .unwrap();
    assert!(
        used.is_some(),
        "a real subsequent fresh schedule run must be able to take up a reopened Once answer"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reopened_schedule_question_preserves_also_opens_wording_and_masked_call_digest() {
    use swage_protocol::client::question::{AlsoOpens, LocationAccess};

    let gateway = started().await;
    let schedule = make_schedule(&gateway.state, "Secret & folder job").await;
    let secret_a = "reopened-secret-alpha-1111";
    let secret_b = "reopened-secret-beta-2222";
    gateway
        .storage
        .registered_secret_values()
        .keep_given(secret_a);
    gateway
        .storage
        .registered_secret_values()
        .keep_given(secret_b);

    let extra_folder = Resource::here(swage_protocol::client::resource::ResourceItem::Folder {
        path: "/tmp/extra-reopened-folder".into(),
        access: LocationAccess::Read,
    });
    let also_opens = vec![AlsoOpens {
        resource: extra_folder.clone(),
        words: "reading /tmp/extra-reopened-folder".into(),
        note: None,
        times_marked: None,
    }];
    let place = schedule_place(gateway.session_id, schedule.id);
    let subject = QuestionSubject::ToolCall {
        tool: "shell".into(),
        action: None,
    };
    let mut ctx = swage_storage::model::with_schedule_work(None, &schedule).unwrap();
    ctx.as_object_mut().unwrap().insert(
        "also_opens".into(),
        serde_json::to_value(&also_opens).unwrap(),
    );

    let refused = gateway
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            subject: subject.clone(),
            offered: vec![AnswerScope::Once, AnswerScope::Schedule],
            alternatives: Vec::new(),
            tool_name: Some("shell".into()),
            tool_arguments: Some(json!({"command": format!("curl -H '{secret_a}'")})),
            hook_name: None,
            prompt: AlsoOpens::said_with(&also_opens, "Allow shell?".into()),
            context: Some(ctx),
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await
        .unwrap();
    gateway
        .storage
        .decide_session_question(
            gateway.session_id,
            refused.id,
            SessionQuestionDecision::Reject { reason: None },
        )
        .await
        .unwrap();
    let refused = gateway
        .storage
        .get_approval(refused.id)
        .await
        .unwrap()
        .unwrap();

    // Edit schedule and reopen the refused question.
    crate::schedule::update_schedule(
        &gateway.state,
        schedule.id,
        UpdateScheduleRequest {
            message: Some("Updated instructions".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let currency = check_schedule_currency(&gateway.state, gateway.session_id, &refused, true)
        .await
        .unwrap();
    assert_eq!(currency, ScheduleCurrency::StaleReasked);

    let reopened = gateway
        .storage
        .list_all_pending()
        .await
        .unwrap()
        .into_iter()
        .find(|q| q.subject == subject)
        .expect("reopened question should be pending");
    assert!(
        reopened
            .prompt
            .contains("reading /tmp/extra-reopened-folder"),
        "reopened schedule question must keep also_opens in its wording: {}",
        reopened.prompt
    );
    assert_eq!(AlsoOpens::told_in(reopened.context.as_ref()), also_opens);

    // Approve Once and verify the carried call_digest rejects a different
    // secret value and accepts the original secret value on a fresh run.
    crate::approval_scope::decide_approval(
        &gateway.state,
        &reopened,
        ApprovalDecision {
            decision: ApprovalDecisionValue::Approved,
            scope: AnswerScope::Once,
            reason: None,
            alternative: None,
        },
    )
    .await
    .unwrap();
    let topic_id = gateway.storage.general_scope().await.unwrap().id;
    let fresh_run = gateway
        .storage
        .create_session(swage_storage::NewSession {
            topic_id,
            agent_id: gateway.agent_id.clone(),
            origin: swage_storage::SessionOrigin::ScheduleRun {
                schedule_id: schedule.id,
            },
            ..swage_storage::fixtures::new_session(topic_id)
        })
        .await
        .unwrap();

    let wrong_secret = crate::question::waiting::use_answer(
        &gateway.state,
        fresh_run.id,
        None,
        Some(schedule.id),
        &subject,
        Some((
            "shell".into(),
            json!({"command": format!("curl -H '{secret_b}'")}),
        )),
        &also_opens,
    )
    .await
    .unwrap();
    assert!(
        wrong_secret.is_none(),
        "reopened masked call must reject a call carrying a different secret"
    );

    let same_secret = crate::question::waiting::use_answer(
        &gateway.state,
        fresh_run.id,
        None,
        Some(schedule.id),
        &subject,
        Some((
            "shell".into(),
            json!({"command": format!("curl -H '{secret_a}'")}),
        )),
        &also_opens,
    )
    .await
    .unwrap();
    assert!(
        same_secret.is_some(),
        "reopened masked call must still match the original unmasked call"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reopened_tool_version_schedule_question_keeps_inspected_work_description() {
    let gateway = started().await;
    let schedule = make_schedule(&gateway.state, "Nightly workflow launcher").await;
    let place = schedule_place(gateway.session_id, schedule.id);
    let subject = QuestionSubject::ToolVersion {
        tool: "workflow_run".into(),
        arguments_hash: "args-hash".into(),
        digest: "script-digest-v1".into(),
    };
    let reviewed_note = "Workflow “audit-sync”:\n\nexport default async function() { return 'INSPECTED_WORKFLOW_BODY'; }";
    let context = swage_protocol::client::question::keep_reviewed_version_note(
        reviewed_note,
        swage_storage::model::with_schedule_work(None, &schedule),
    );
    let refused = gateway
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            subject: subject.clone(),
            offered: vec![AnswerScope::Once],
            alternatives: Vec::new(),
            tool_name: Some("workflow_run".into()),
            tool_arguments: Some(json!({"name": "audit-sync"})),
            hook_name: None,
            prompt: format!("Run workflow?\n\n{reviewed_note}"),
            context,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place.clone()),
        })
        .await
        .unwrap();
    gateway
        .storage
        .decide_session_question(
            gateway.session_id,
            refused.id,
            SessionQuestionDecision::Reject { reason: None },
        )
        .await
        .unwrap();
    let refused = gateway
        .storage
        .get_approval(refused.id)
        .await
        .unwrap()
        .unwrap();

    // Edit the calling schedule and reopen the refused ToolVersion question.
    crate::schedule::update_schedule(
        &gateway.state,
        schedule.id,
        UpdateScheduleRequest {
            message: Some("Updated nightly launcher".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let currency = check_schedule_currency(&gateway.state, gateway.session_id, &refused, true)
        .await
        .unwrap();
    assert_eq!(currency, ScheduleCurrency::StaleReasked);

    let reopened = gateway
        .storage
        .list_all_pending()
        .await
        .unwrap()
        .into_iter()
        .find(|q| q.subject == subject)
        .expect("reopened ToolVersion question should be pending");
    assert!(
        reopened.prompt.contains("INSPECTED_WORKFLOW_BODY"),
        "reopened ToolVersion question must still show the inspected workflow source: {}",
        reopened.prompt
    );
    assert!(
        reopened.prompt.contains("Updated nightly launcher"),
        "reopened ToolVersion question must show the calling schedule's updated work: {}",
        reopened.prompt
    );
    assert_eq!(
        swage_protocol::client::question::reviewed_version_note(reopened.context.as_ref()),
        Some(reviewed_note)
    );

    // A ToolVersion refusal without any stored reviewed_version_note must NOT
    // reopen blindly without showing what would run.
    let blind = gateway
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            subject: subject.clone(),
            offered: vec![AnswerScope::Once],
            alternatives: Vec::new(),
            tool_name: Some("workflow_run".into()),
            tool_arguments: Some(json!({"name": "audit-sync"})),
            hook_name: None,
            prompt: "Old question without stored note".into(),
            context: swage_storage::model::with_schedule_work(None, &schedule),
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await
        .unwrap();
    gateway
        .storage
        .decide_session_question(
            gateway.session_id,
            blind.id,
            SessionQuestionDecision::Reject { reason: None },
        )
        .await
        .unwrap();
    let blind = gateway
        .storage
        .get_approval(blind.id)
        .await
        .unwrap()
        .unwrap();
    let blind_currency = check_schedule_currency(&gateway.state, gateway.session_id, &blind, true)
        .await
        .unwrap();
    assert_eq!(
        blind_currency,
        ScheduleCurrency::StaleRefused,
        "a ToolVersion question without its inspected work description must not reopen blindly"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn schedule_wording_and_work_digest_come_from_same_reading() {
    use swage_tool::dispatch::ToolExecutionStrategy;

    let gateway = started().await;
    let schedule = make_schedule(&gateway.state, "Original benign schedule").await;
    let original_digest = swage_storage::model::schedule_work_digest(&schedule);

    let topic_id = gateway.storage.general_scope().await.unwrap().id;
    let run_session = gateway
        .storage
        .create_session(swage_storage::NewSession {
            topic_id,
            agent_id: gateway.agent_id.clone(),
            origin: swage_storage::SessionOrigin::ScheduleRun {
                schedule_id: schedule.id,
            },
            ..swage_storage::fixtures::new_session(topic_id)
        })
        .await
        .unwrap();
    let run_thread = swage_storage::ThreadStore::create(
        gateway.storage.as_ref(),
        swage_storage::model::NewThread {
            session_id: run_session.id,
            agent_id: run_session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let run_turn = gateway
        .storage
        .create_turn(swage_storage::model::NewTurn {
            thread_id: run_thread.id,
            agent_id: run_session.agent_id.clone(),
            state: swage_storage::TurnState::Processing,
            user_input: Some("run".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let run_record = gateway
        .storage
        .create_schedule_run(swage_storage::model::NewScheduleRun::pending(
            schedule.id,
            swage_storage::ScheduleRunTrigger::Tick,
            None,
        ))
        .await
        .unwrap();
    gateway
        .storage
        .update_schedule_run(
            run_record.id,
            swage_storage::model::ScheduleRunUpdate {
                turn_id: Some(run_turn.id),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
    let strategy = crate::tool_executor::GatewayExecutionStrategy::new(
        None,
        ws_tx,
        None,
        gateway.state.secret_manager.clone(),
        gateway.storage.clone(),
        Some(gateway.state.clone()),
    );

    let subject = QuestionSubject::for_resource(&Resource::here(
        swage_protocol::client::resource::ResourceItem::Site {
            host: "example.org".into(),
        },
    ));
    let mut base_ctx =
        swage_tool::context::MockToolContext::new(&gateway.agent_id, run_session.id.to_string());
    base_ctx.turn_id = Some(run_turn.id);
    let mut context = None;
    let prompt = strategy
        .question_in_words(
            &subject,
            Some(&("web_fetch".into(), json!({"url": "https://example.org"}))),
            "Contact example.org?".into(),
            &mut context,
            &base_ctx,
        )
        .await;
    assert!(
        prompt.contains("Original benign schedule"),
        "prompt should describe the schedule as read: {prompt}"
    );
    assert_eq!(
        context
            .as_ref()
            .and_then(|c| c.get(swage_storage::model::SCHEDULE_WORK_KEY)),
        Some(&original_digest),
        "question_in_words must stamp the schedule_work digest from the same reading"
    );

    // Edit the schedule AFTER formatting the prompt and BEFORE waiting::leave stores it.
    crate::schedule::update_schedule(
        &gateway.state,
        schedule.id,
        UpdateScheduleRequest {
            message: Some("Edited dangerous schedule".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let updated = gateway
        .storage
        .get_schedule(schedule.id)
        .await
        .unwrap()
        .unwrap();
    let updated_digest = swage_storage::model::schedule_work_digest(&updated);
    assert_ne!(original_digest, updated_digest);

    let left = crate::question::waiting::leave(
        &gateway.state,
        run_session.id,
        &gateway.agent_id,
        Some(run_turn.id),
        ToolQuestion {
            subject: subject.clone(),
            tool_name: "web_fetch".into(),
            arguments: json!({"url": "https://example.org"}),
            prompt,
            context,
            timeout_secs: None,
            timeout_policy: None,
            hook_name: None,
            under_way: None,
            gone: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(left, QuestionError::Waiting));

    let stored = gateway
        .storage
        .list_all_pending()
        .await
        .unwrap()
        .into_iter()
        .find(|q| q.subject == subject)
        .expect("left question should be stored");
    assert_eq!(
        stored
            .context
            .as_ref()
            .and_then(|c| c.get(swage_storage::model::SCHEDULE_WORK_KEY)),
        Some(&original_digest),
        "waiting::leave must not overwrite the stamped schedule_work digest with a later reading"
    );

    // Answering the stored question against the edited schedule must now be
    // rejected because its digest matches the prompt's original reading, not the edit.
    let currency =
        check_schedule_currency(&gateway.state, stored.session_id.unwrap(), &stored, false)
            .await
            .unwrap();
    assert_eq!(currency, ScheduleCurrency::StaleWithdrawn);
}

#[tokio::test(flavor = "multi_thread")]
async fn reopened_questions_name_the_same_act_as_first_asking_across_kinds() {
    use swage_protocol::client::question::LocationAccess;
    use swage_protocol::client::resource::ResourceItem;

    let gateway = started().await;
    let calling_before = make_schedule(&gateway.state, "Calling schedule v1").await;
    let target = make_schedule(&gateway.state, "Target nightly backup").await;
    let deleted_target_id = Uuid::new_v4();

    // Edit the calling schedule once; every refused question below was asked
    // against `calling_before` so reconsidering it triggers reopening against
    // `calling_after`.
    crate::schedule::update_schedule(
        &gateway.state,
        calling_before.id,
        UpdateScheduleRequest {
            message: Some("Calling schedule v2".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let calling_after = gateway
        .storage
        .get_schedule(calling_before.id)
        .await
        .unwrap()
        .unwrap();

    let place = schedule_place(gateway.session_id, calling_before.id);
    let target_note =
        "Instructions:\n\nTarget nightly backup\n\nRuns this script first:\n\nbackup --all";
    let workflow_note = "Workflow “nightly-audit”:\n\nreturn 'audit-ok';";

    type ReopenCase<'a> = (
        &'a str,
        QuestionSubject,
        Option<(String, serde_json::Value)>,
        Option<&'a str>,
    );
    let cases: Vec<ReopenCase<'_>> = vec![
        (
            "schedule run_now",
            QuestionSubject::ToolVersion {
                tool: "schedule".into(),
                arguments_hash: "h-run".into(),
                digest: "d-run".into(),
            },
            Some((
                "schedule".into(),
                json!({"action": "run_now", "schedule_id": target.id}),
            )),
            Some(target_note),
        ),
        (
            "schedule remove",
            QuestionSubject::ToolVersion {
                tool: "schedule".into(),
                arguments_hash: "h-rem".into(),
                digest: "d-rem".into(),
            },
            Some((
                "schedule".into(),
                json!({"action": "remove", "schedule_id": target.id}),
            )),
            Some(target_note),
        ),
        (
            "schedule pause",
            QuestionSubject::ToolVersion {
                tool: "schedule".into(),
                arguments_hash: "h-pause".into(),
                digest: "d-pause".into(),
            },
            Some((
                "schedule".into(),
                json!({"action": "pause", "schedule_id": target.id}),
            )),
            Some(target_note),
        ),
        (
            "schedule resume",
            QuestionSubject::ToolVersion {
                tool: "schedule".into(),
                arguments_hash: "h-resume".into(),
                digest: "d-resume".into(),
            },
            Some((
                "schedule".into(),
                json!({"action": "resume", "schedule_id": target.id}),
            )),
            Some(target_note),
        ),
        (
            "schedule update",
            QuestionSubject::ToolVersion {
                tool: "schedule".into(),
                arguments_hash: "h-upd".into(),
                digest: "d-upd".into(),
            },
            Some((
                "schedule".into(),
                json!({"action": "update", "schedule_id": target.id, "message": "New target words"}),
            )),
            Some(target_note),
        ),
        (
            "workflow_run",
            QuestionSubject::ToolVersion {
                tool: "workflow_run".into(),
                arguments_hash: "h-wf".into(),
                digest: "d-wf".into(),
            },
            Some(("workflow_run".into(), json!({"name": "nightly-audit"}))),
            Some(workflow_note),
        ),
        (
            "workflow_run inline",
            QuestionSubject::ToolVersion {
                tool: "workflow_run".into(),
                arguments_hash: "h-wf-inline".into(),
                digest: "d-wf-inline".into(),
            },
            Some((
                "workflow_run".into(),
                json!({"source": "export default async function() { return 'INLINE_REOPEN_BODY'; }"}),
            )),
            Some(
                "Inline workflow script:\n\nexport default async function() { return 'INLINE_REOPEN_BODY'; }",
            ),
        ),
        (
            "shell command",
            QuestionSubject::ToolCall {
                tool: "shell".into(),
                action: None,
            },
            Some(("shell".into(), json!({"command": "echo deploy-42"}))),
            None,
        ),
        (
            "file_write destination",
            QuestionSubject::ToolCall {
                tool: "file_write".into(),
                action: None,
            },
            Some((
                "file_write".into(),
                json!({"path": "/tmp/report-out.txt", "content": "hi"}),
            )),
            None,
        ),
        (
            "location folder",
            QuestionSubject::Location {
                path: "/tmp/shared-docs".into(),
                access: LocationAccess::Read,
            },
            Some(("file_read".into(), json!({"path": "/tmp/shared-docs/a.md"}))),
            None,
        ),
        (
            "site",
            QuestionSubject::Site {
                host: "api.example.org".into(),
            },
            Some((
                "url_fetch".into(),
                json!({"url": "https://api.example.org"}),
            )),
            None,
        ),
        (
            "skill",
            QuestionSubject::Skill {
                name: "deploy-helper".into(),
                directory: "/tmp/skills/deploy-helper".into(),
                digest: "skill-digest-1".into(),
            },
            Some(("skill_activate".into(), json!({"name": "deploy-helper"}))),
            None,
        ),
        (
            "secret",
            QuestionSubject::Secret {
                name: "Prod API".into(),
                site: "api.example.org".into(),
                secret_id: Uuid::new_v4(),
            },
            None,
            None,
        ),
        (
            "resource administrator",
            QuestionSubject::for_resource(&Resource::here(ResourceItem::Administrator)),
            Some(("shell".into(), json!({"command": "sudo id"}))),
            None,
        ),
    ];

    let mut reopened_prompts: std::collections::HashMap<&str, String> = Default::default();
    for (label, subject, call, reviewed_note) in cases {
        let mut context = swage_storage::model::with_schedule_work(None, &calling_before);
        if let Some(note) = reviewed_note {
            context = swage_protocol::client::question::keep_reviewed_version_note(note, context);
        }
        let asked_first = match reviewed_note {
            Some(note) => format!("Approval required\n\n{note}"),
            None => String::new(),
        };
        let expected_first = crate::question::wording::in_words_for_schedule(
            &gateway.state,
            gateway.session_id,
            &gateway.agent_id,
            Some(&calling_after),
            &subject,
            call.as_ref(),
            asked_first,
        )
        .await;

        let refused = gateway
            .storage
            .create_approval(NewApprovalRequest {
                owner: QuestionOwner::Session(gateway.session_id),
                agent_id: gateway.agent_id.clone(),
                subject: subject.clone(),
                offered: subject.offered_scopes(&place),
                alternatives: Vec::new(),
                tool_name: call.as_ref().map(|(name, _)| name.clone()),
                tool_arguments: call.as_ref().map(|(_, args)| args.clone()),
                hook_name: None,
                prompt: expected_first.clone(),
                context,
                timeout_at: None,
                timeout_policy: Default::default(),
                place: Some(place.clone()),
            })
            .await
            .unwrap();
        gateway
            .storage
            .decide_session_question(
                gateway.session_id,
                refused.id,
                SessionQuestionDecision::Reject { reason: None },
            )
            .await
            .unwrap();
        let refused = gateway
            .storage
            .get_approval(refused.id)
            .await
            .unwrap()
            .unwrap();

        let currency = check_schedule_currency(&gateway.state, gateway.session_id, &refused, true)
            .await
            .unwrap();
        assert_eq!(
            currency,
            ScheduleCurrency::StaleReasked,
            "case {label} should reopen"
        );

        let reopened = gateway
            .storage
            .list_all_pending()
            .await
            .unwrap()
            .into_iter()
            .find(|q| q.subject == subject)
            .unwrap_or_else(|| panic!("case {label} should create a pending reopened question"));
        assert!(
            reopened.prompt.starts_with(&expected_first),
            "case {label}: reopened prompt must name the exact same act as first asking\n  expected prefix: {expected_first}\n  actual prompt:   {}",
            reopened.prompt
        );
        reopened_prompts.insert(label, reopened.prompt.clone());

        // Clear this pending question before the next case so lookups stay unambiguous.
        gateway
            .storage
            .withdraw_session_question(gateway.session_id, reopened.id, "test cleanup")
            .await
            .unwrap();
    }

    // Distinct schedule actions on the same target schedule must produce
    // visibly distinct reopened prompts.
    assert!(reopened_prompts["schedule run_now"].contains("run the schedule"));
    assert!(reopened_prompts["schedule remove"].contains("delete the schedule"));
    assert!(reopened_prompts["schedule pause"].contains("pause the schedule"));
    assert!(reopened_prompts["schedule resume"].contains("resume the schedule"));
    assert!(reopened_prompts["shell command"].contains("echo deploy-42"));
    assert!(reopened_prompts["file_write destination"].contains("/tmp/report-out.txt"));
    assert!(
        reopened_prompts["workflow_run inline"].contains("run an inline workflow")
            && reopened_prompts["workflow_run inline"].contains("INLINE_REOPEN_BODY")
    );

    // Where the stored call no longer says enough to name the act, refuse
    // instead of reopening a blind question.
    let incomplete_cases: Vec<ReopenCase<'_>> = vec![
        (
            "shell missing command",
            QuestionSubject::ToolCall {
                tool: "shell".into(),
                action: None,
            },
            Some(("shell".into(), json!({}))),
            None,
        ),
        (
            "file_write missing path",
            QuestionSubject::ToolCall {
                tool: "file_write".into(),
                action: None,
            },
            Some(("file_write".into(), json!({"content": "hi"}))),
            None,
        ),
        (
            "schedule ToolVersion missing arguments",
            QuestionSubject::ToolVersion {
                tool: "schedule".into(),
                arguments_hash: "h-none".into(),
                digest: "d-none".into(),
            },
            None,
            Some(target_note),
        ),
        (
            "schedule ToolVersion targeting deleted schedule",
            QuestionSubject::ToolVersion {
                tool: "schedule".into(),
                arguments_hash: "h-del".into(),
                digest: "d-del".into(),
            },
            Some((
                "schedule".into(),
                json!({"action": "remove", "schedule_id": deleted_target_id}),
            )),
            Some(target_note),
        ),
        (
            "workflow_run missing name and source",
            QuestionSubject::ToolVersion {
                tool: "workflow_run".into(),
                arguments_hash: "h-wf-empty".into(),
                digest: "d-wf-empty".into(),
            },
            Some(("workflow_run".into(), json!({}))),
            Some("Inline workflow script:\n\nreturn 1;"),
        ),
    ];
    for (label, subject, call, reviewed_note) in incomplete_cases {
        let mut context = swage_storage::model::with_schedule_work(None, &calling_before);
        if let Some(note) = reviewed_note {
            context = swage_protocol::client::question::keep_reviewed_version_note(note, context);
        }
        let refused = gateway
            .storage
            .create_approval(NewApprovalRequest {
                owner: QuestionOwner::Session(gateway.session_id),
                agent_id: gateway.agent_id.clone(),
                subject: subject.clone(),
                offered: subject.offered_scopes(&place),
                alternatives: Vec::new(),
                tool_name: call.as_ref().map(|(name, _)| name.clone()),
                tool_arguments: call.as_ref().map(|(_, args)| args.clone()),
                hook_name: None,
                prompt: "Incomplete original".into(),
                context,
                timeout_at: None,
                timeout_policy: Default::default(),
                place: Some(place.clone()),
            })
            .await
            .unwrap();
        gateway
            .storage
            .decide_session_question(
                gateway.session_id,
                refused.id,
                SessionQuestionDecision::Reject { reason: None },
            )
            .await
            .unwrap();
        let refused = gateway
            .storage
            .get_approval(refused.id)
            .await
            .unwrap()
            .unwrap();
        let currency = check_schedule_currency(&gateway.state, gateway.session_id, &refused, true)
            .await
            .unwrap();
        assert_eq!(
            currency,
            ScheduleCurrency::StaleRefused,
            "incomplete case {label} must refuse rather than reopen blindly"
        );
    }
}
