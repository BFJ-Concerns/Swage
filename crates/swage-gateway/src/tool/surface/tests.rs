use std::sync::Arc;

use swage_provider::LlmProvider;
use swage_storage::store::Storage;
use swage_storage::{NewSession, NewTopic, SessionOrigin, SessionStore, SqliteStorage, TopicStore};
use swage_tool::context::MockToolContext;
use tokio::sync::mpsc;

use crate::state::AppState;
use crate::test_support::MockProvider;
use crate::tool_executor::GatewayToolContext;

use super::*;
use swage_protocol::client::surface::{CreateSurfaceRequest, WriteSurfaceModuleRequest};

/// A session of its own in a fresh topic, with a tool context speaking
/// for an agent in it.
async fn session_ctx() -> (GatewayToolContext, AppState, Uuid) {
    context_with(SqliteStorage::in_memory().unwrap()).await
}

async fn context_with(storage: SqliteStorage) -> (GatewayToolContext, AppState, Uuid) {
    let storage = Arc::new(storage);
    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Planning".into(),
            slug: "planning".into(),
        },
    )
    .await
    .unwrap();
    let session = storage
        .create_session(NewSession {
            topic_id: topic.id,
            agent_id: "gateway".into(),
            origin: SessionOrigin::Direct,
            metadata: None,
            active_workspace_attachment_id: None,
        })
        .await
        .unwrap();
    let provider = Arc::new(MockProvider::new(vec![]));
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        provider as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let base = MockToolContext {
        agent_id: "gateway".into(),
        session_id: session.id.to_string(),
        working_directory: std::env::temp_dir(),
        allowed_paths: vec![],
        user_info: None,
        call_id: None,
        turn_id: None,
    };
    let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
    let ctx = GatewayToolContext::new(&base, ws_tx, storage as Arc<dyn Storage>)
        .with_app_state(Some(state.clone()));
    (ctx, state, session.id)
}

async fn surface_with(ctx: &GatewayToolContext, sources: &[&str]) -> (Uuid, Vec<Uuid>) {
    let created = SurfaceWriteTool
        .execute(json!({"title": "Plan"}), ctx)
        .await
        .expect("create");
    let surface_id: Uuid = created["id"].as_str().unwrap().parse().unwrap();
    let mut ids = Vec::new();
    for source in sources {
        let written = SurfaceWriteTool
            .execute(json!({"surface_id": surface_id, "source": source}), ctx)
            .await
            .expect("append");
        assert_eq!(written["outcome"], "written");
        ids.push(written["module"]["id"].as_str().unwrap().parse().unwrap());
    }
    (surface_id, ids)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_edit_can_delete_a_passage_at_revision_zero() {
    let (ctx, _, _) = session_ctx().await;
    let (surface, modules) = surface_with(&ctx, &["Draft title"]).await;
    let edited = dispatcher(&[WRITE_TOOL], &[])
        .dispatch(
            WRITE_TOOL,
            json!({"surface_id":surface, "module_id":modules[0], "expected_revision":0,
                   "replace":{"old":"Draft ", "new":""}}),
            &ctx,
            "gateway",
        )
        .await
        .unwrap()
        .result;
    let read = SurfaceReadTool
        .execute(json!({"surface_id":surface}), &ctx)
        .await
        .unwrap();
    assert_eq!(read["modules"][0]["source"], "title");
    assert_eq!(edited["module"]["revision"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn unused_write_fields_do_not_select_operations_or_hide_invalid_arguments() {
    let (ctx, _state, _) = session_ctx().await;
    let dispatcher =
        crate::tool::ToolDispatcher::allow_all([Arc::new(SurfaceWriteTool) as Arc<dyn Tool>]);
    let mut params = json!({
        "title":"Plan","surface_id":"","surface_name":null,"rename":"",
        "resolve_annotation":null,"replace":{"old":"","new":""},
        "module_id":"","kind":"","source":"","expected_revision":null,
        "remove":false,"move_to":null,"annotation":"","save_as":"",
        "description":"","tags":[]
    });
    let created = dispatcher
        .dispatch(WRITE_TOOL, params.clone(), &ctx, "gateway")
        .await
        .unwrap()
        .result;
    assert_eq!(created["title"], "Plan");
    for extra in [
        json!({"rename":"Second"}),
        json!({"unknown":null}),
        json!({"module_id":"bad"}),
        json!({"move_to":0}),
    ] {
        let mut invalid = params.clone();
        invalid
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(
            dispatcher
                .dispatch(WRITE_TOOL, invalid, &ctx, "gateway")
                .await
                .is_err()
        );
    }
    params["title"] = Value::Null;
    params["surface_id"] = created["id"].clone();
    params["source"] = json!("Text");
    let write = dispatcher
        .dispatch(WRITE_TOOL, params, &ctx, "gateway")
        .await
        .unwrap()
        .result;
    let read = SurfaceReadTool
        .execute(json!({"surface_id":created["id"]}), &ctx)
        .await
        .unwrap();
    assert_eq!(read["modules"][0]["source"], "Text");
    assert_eq!(read["modules"][0]["id"], write["module"]["id"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_source_through_the_dispatcher_clears_the_module() {
    let (ctx, state, _) = session_ctx().await;
    let (surface_id, ids) = surface_with(&ctx, &["Text"]).await;
    let read = state
        .storage
        .get_surface_module(ids[0])
        .await
        .unwrap()
        .unwrap();
    let dispatcher =
        crate::tool::ToolDispatcher::allow_all([Arc::new(SurfaceWriteTool) as Arc<dyn Tool>]);
    // Every other field is a placeholder, as from a caller that fills
    // in each optional field.
    let params = json!({
        "title":"","surface_id":surface_id,"surface_name":null,"rename":"",
        "resolve_annotation":null,"replace":{"old":"","new":""},
        "module_id":ids[0],"kind":"","source":"","expected_revision":read.revision,
        "remove":false,"move_to":null,"annotation":"","save_as":"",
        "description":"","tags":[]
    });
    let cleared = dispatcher
        .dispatch(WRITE_TOOL, params, &ctx, "gateway")
        .await
        .unwrap()
        .result;
    assert_eq!(cleared["outcome"], "written");
    assert_eq!(cleared["module"]["id"], json!(ids[0]));
    let stored = state
        .storage
        .get_surface_module(ids[0])
        .await
        .unwrap()
        .expect("the module is kept");
    assert_eq!(stored.source, "");
    assert_eq!(stored.revision, read.revision + 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_that_makes_or_changes_a_surface_names_its_page_and_a_save_names_none() {
    let (ctx, _state, session_id) = session_ctx().await;
    let created = SurfaceWriteTool
        .execute(json!({"title": "Plan"}), &ctx)
        .await
        .expect("create");
    let surface_id = created["id"].as_str().unwrap();
    let page = format!("/conversations/{session_id}/surfaces/{surface_id}");
    assert_eq!(created["view_url"], page);

    let written = SurfaceWriteTool
        .execute(json!({"surface_id": surface_id, "source": "# Plan"}), &ctx)
        .await
        .expect("append");
    assert_eq!(written["view_url"], page);

    let saved = SurfaceWriteTool
        .execute(
            json!({"surface_id": surface_id, "save_as": "Plan", "description": "A plan"}),
            &ctx,
        )
        .await
        .expect("save");
    assert!(saved.get("view_url").is_none());

    let added = SurfaceLibraryTool
        .execute(json!({"add": saved["id"]}), &ctx)
        .await
        .expect("add");
    let added_id = added["id"].as_str().unwrap();
    assert_ne!(added_id, surface_id);
    assert_eq!(
        added["view_url"],
        format!("/conversations/{session_id}/surfaces/{added_id}")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn annotation_tags_keep_their_case_while_library_tags_are_canonical() {
    let (ctx, _state, _) = session_ctx().await;
    let (surface_id, ids) = surface_with(&ctx, &["# Plan"]).await;
    let tags = json!(["  Research ", "research", "PLANS", "", "Q3 Review"]);

    let note = SurfaceWriteTool
        .execute(
            json!({"surface_id": surface_id, "module_id": ids[0],
                       "annotation": "Check the dates", "tags": tags}),
            &ctx,
        )
        .await
        .expect("annotate");
    assert_eq!(
        note["tags"],
        json!(["Research", "research", "PLANS", "Q3 Review"])
    );

    let entry = SurfaceWriteTool
        .execute(
            json!({"surface_id": surface_id, "save_as": "Plan",
                       "description": "A plan", "tags": tags}),
            &ctx,
        )
        .await
        .expect("save");
    assert_eq!(entry["tags"], json!(["research", "plans", "q3 review"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_agent_replaces_only_against_the_revision_it_read_and_sees_what_changed() {
    let (ctx, _state, _) = session_ctx().await;
    let (surface_id, ids) = surface_with(&ctx, &["# Risks"]).await;
    let module_id = ids[0];

    let blind = SurfaceWriteTool
        .execute(
            json!({"surface_id": surface_id, "module_id": module_id, "source": "# Risks, revised"}),
            &ctx,
        )
        .await
        .unwrap_err();
    assert!(blind.to_string().contains("expected_revision"));

    let read = SurfaceReadTool
        .execute(json!({"surface_id": surface_id}), &ctx)
        .await
        .unwrap();
    let revision = read["modules"][0]["revision"].as_i64().unwrap();
    assert_eq!(revision, 0);

    // The user edits in between.
    surface::write_surface_module(
        ctx.app_state().unwrap(),
        surface_id,
        WriteSurfaceModuleRequest {
            module_id: Some(module_id),
            kind: None,
            source: "# Risks (user's wording)".into(),
            expected_revision: Some(0),
        },
        "user",
        None,
    )
    .await
    .unwrap();

    let refused = SurfaceWriteTool
            .execute(
                json!({"surface_id": surface_id, "module_id": module_id, "source": "# Risks, revised", "expected_revision": revision}),
                &ctx,
            )
            .await
            .expect("a stale replace is a result the agent reads, not a tool failure");
    assert_eq!(refused["outcome"], "stale");
    assert_eq!(refused["current"]["source"], "# Risks (user's wording)");
    let current_revision = refused["current"]["revision"].as_i64().unwrap();

    let landed = SurfaceWriteTool
            .execute(
                json!({"surface_id": surface_id, "module_id": module_id, "source": "# Risks, revised together", "expected_revision": current_revision}),
                &ctx,
            )
            .await
            .unwrap();
    assert_eq!(landed["outcome"], "written");
    assert_eq!(landed["module"]["revision"], current_revision + 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_agent_removes_and_moves_modules_on_its_own_sessions_surface() {
    let (ctx, state, _) = session_ctx().await;
    let (surface_id, ids) = surface_with(&ctx, &["# A", "# B", "# C"]).await;

    let moved = SurfaceWriteTool
        .execute(
            json!({"surface_id": surface_id, "module_id": ids[2], "move_to": 0}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(
        moved["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|module| module["source"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["# C", "# A", "# B"],
        "the result is the surface in its new order"
    );

    let removed = SurfaceWriteTool
        .execute(
            json!({"surface_id": surface_id, "module_id": ids[0], "remove": true}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(removed["deleted"], true);
    assert_eq!(removed["annotations_removed"], 0);
    let remaining = surface::surface_response(&state, surface_id)
        .await
        .unwrap()
        .modules;
    assert_eq!(
        remaining
            .iter()
            .map(|m| m.source.as_str())
            .collect::<Vec<_>>(),
        vec!["# C", "# B"]
    );

    let muddled = SurfaceWriteTool
        .execute(
            json!({"surface_id": surface_id, "module_id": ids[1], "remove": true, "source": "x"}),
            &ctx,
        )
        .await
        .unwrap_err();
    assert!(matches!(muddled, ToolError::InvalidParameters { .. }));
}

#[test]
fn surface_id_parsing_names_its_requirements() {
    let missing = parse_surface_id(READ_TOOL, &json!({})).unwrap_err();
    assert!(missing.to_string().contains("surface_id"));
    let malformed = parse_surface_id(READ_TOOL, &json!({"surface_id": "not-a-uuid"})).unwrap_err();
    assert!(malformed.to_string().contains("surface_read"));
}
#[tokio::test(flavor = "multi_thread")]
async fn workspace_read_resolves_a_title_and_preserves_annotations() {
    let (ctx, _, _) = session_ctx().await;
    let (id, modules) = surface_with(&ctx, &["# Content"]).await;
    SurfaceWriteTool
        .execute(
            json!({"surface_id": id, "module_id": modules[0], "annotation": "Remember the gate"}),
            &ctx,
        )
        .await
        .unwrap();
    let read = SurfaceReadTool
        .execute(json!({"surface_name": "Plan"}), &ctx)
        .await
        .unwrap();
    assert_eq!(read["id"], id.to_string());
    assert_eq!(
        read["modules"][0]["annotations"][0]["body"],
        "Remember the gate"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_bad_references_and_unknown_arguments_name_real_surfaces() {
    let (ctx, _, _) = session_ctx().await;
    let (id, _) = surface_with(&ctx, &["# Content"]).await;
    for params in [
        json!({"surfac_name": "Plan"}),
        json!({"surface_id": Uuid::new_v4()}),
    ] {
        let result = SurfaceReadTool.execute(params, &ctx).await;
        assert!(
            result.is_err(),
            "an invalid request must never silently list surfaces"
        );
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains(&id.to_string()) && error.contains("Plan"),
            "{error}"
        );
    }
    let error = SurfaceWriteTool
        .execute(
            json!({"surface_id": Uuid::new_v4(), "source": "wrong"}),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(&id.to_string()) && error.contains("Plan"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_name_resolution_refuses_foreign_and_ambiguous_titles() {
    let (ctx, state, session_id) = session_ctx().await;
    let session = state
        .storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap();
    let other = state
        .storage
        .create_session(NewSession {
            topic_id: session.topic_id,
            agent_id: "gateway".into(),
            origin: SessionOrigin::Direct,
            metadata: None,
            active_workspace_attachment_id: None,
        })
        .await
        .unwrap();
    surface::create_surface(
        &state,
        other.id,
        CreateSurfaceRequest {
            title: "Foreign".into(),
            library_entry_id: None,
        },
        "gateway",
    )
    .await
    .unwrap();
    let foreign = SurfaceReadTool
        .execute(json!({"surface_name": "Foreign"}), &ctx)
        .await;
    assert!(
        foreign.is_err(),
        "a foreign title must not resolve or return an index"
    );
    surface_with(&ctx, &[]).await;
    surface_with(&ctx, &[]).await;
    assert!(
        SurfaceReadTool
            .execute(json!({"surface_name": "Plan"}), &ctx)
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_library_result_carries_distinct_save_times() {
    let (ctx, _, _) = session_ctx().await;
    let (id, _) = surface_with(&ctx, &["# Content"]).await;
    let mut saved = Vec::new();
    for _ in 0..2 {
        saved.push(
            SurfaceWriteTool
                .execute(
                    json!({"surface_id": id, "save_as": "Plan", "description": "A plan"}),
                    &ctx,
                )
                .await
                .unwrap(),
        );
    }
    let catalogue = SurfaceLibraryTool.execute(json!({}), &ctx).await.unwrap();
    assert_eq!(catalogue["entries"].as_array().unwrap().len(), 2);
    for entry in catalogue["entries"].as_array().unwrap() {
        let original = saved.iter().find(|e| e["id"] == entry["id"]).unwrap();
        assert_eq!(entry["created_at"], original["created_at"]);
        assert_eq!(entry["updated_at"], original["updated_at"]);
        assert!(entry.get("origin_topic_id").is_some());
    }
    assert_ne!(saved[0]["created_at"], saved[1]["created_at"]);
    assert_ne!(saved[0]["updated_at"], saved[1]["updated_at"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_targeted_edits_preserve_unrelated_rows_and_refuse_bad_matches() {
    let (ctx, _, _) = session_ctx().await;
    let source = (1..=21)
        .map(|n| format!("Risk {n}: open\n"))
        .collect::<String>();
    let (id, modules) = surface_with(&ctx, &[&source]).await;
    let result = SurfaceWriteTool.execute(json!({"surface_id": id, "module_id": modules[0], "expected_revision": 0, "replace": {"old": "Risk 13: open", "new": "Risk 13: accepted"}}), &ctx).await;
    assert!(result.is_ok(), "targeted edit should succeed: {result:?}");
    let read = SurfaceReadTool
        .execute(json!({"surface_id": id}), &ctx)
        .await
        .unwrap();
    assert_eq!(
        read["modules"][0]["source"],
        source.replace("Risk 13: open", "Risk 13: accepted")
    );
    for old in ["missing", "open", ""] {
        assert!(SurfaceWriteTool.execute(json!({"surface_id": id, "module_id": modules[0], "expected_revision": 1, "replace": {"old": old, "new": "changed"}}), &ctx).await.is_err());
    }
    let stale = SurfaceWriteTool.execute(json!({"surface_id": id, "module_id": modules[0], "expected_revision": 0, "replace": {"old": "accepted", "new": "closed"}}), &ctx).await.unwrap();
    assert_eq!(stale["outcome"], "stale");
    assert_eq!(stale["current"]["source"], read["modules"][0]["source"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_whole_replacement_reports_removed_extent() {
    let (ctx, _, _) = session_ctx().await;
    for (prior, source, destructive) in [
        ("é🌿x", "é", true),
        (
            "A long register with many unrelated risks and decisions",
            "Risk 13",
            true,
        ),
        ("abcd", "ab", false),
    ] {
        let (id, modules) = surface_with(&ctx, &[prior]).await;
        let result = SurfaceWriteTool.execute(json!({"surface_id": id, "module_id": modules[0], "expected_revision": 0, "source": source}), &ctx).await.unwrap();
        assert_eq!(result["outcome"], "written");
        assert_eq!(
            result.get("removed_extent").is_some(),
            destructive,
            "{result}"
        );
        if destructive {
            assert_eq!(
                result["removed_extent"]["prior_characters"],
                prior.chars().count()
            );
            assert_eq!(
                result["removed_extent"]["new_characters"],
                source.chars().count()
            );
            assert_eq!(
                result["removed_extent"]["net_characters_removed"],
                prior.chars().count() - source.chars().count()
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_rename_leaves_library_and_origin_untouched() {
    let (ctx, _, _) = session_ctx().await;
    let (id, _) = surface_with(&ctx, &["# Keep content"]).await;
    let entry = SurfaceWriteTool
        .execute(
            json!({"surface_id": id, "save_as": "Atlas", "description": "A plan"}),
            &ctx,
        )
        .await
        .unwrap();
    let copy = SurfaceLibraryTool
        .execute(json!({"add": entry["id"]}), &ctx)
        .await
        .unwrap();
    let renamed = SurfaceWriteTool
        .execute(
            json!({"surface_id": copy["id"], "rename": "Boreal plan"}),
            &ctx,
        )
        .await;
    assert!(renamed.is_ok(), "rename should succeed: {renamed:?}");
    let read = SurfaceReadTool
        .execute(json!({"surface_id": copy["id"]}), &ctx)
        .await
        .unwrap();
    assert_eq!(read["title"], "Boreal plan");
    assert_eq!(
        SurfaceReadTool
            .execute(json!({"surface_id": id}), &ctx)
            .await
            .unwrap()["title"],
        "Plan"
    );
    assert_eq!(
        SurfaceLibraryTool.execute(json!({}), &ctx).await.unwrap()["entries"][0]["name"],
        "Atlas"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_resolved_notes_leave_tool_read_but_remain_in_http_and_record() {
    let (ctx, state, _) = session_ctx().await;
    let (id, modules) = surface_with(&ctx, &["# Content"]).await;
    let note = SurfaceWriteTool
        .execute(
            json!({"surface_id": id, "module_id": modules[0], "annotation": "Do this"}),
            &ctx,
        )
        .await
        .unwrap();
    let mut signals = state.broadcast.subscribe();
    let result = SurfaceWriteTool
        .execute(
            json!({"surface_id": id, "resolve_annotation": note["id"]}),
            &ctx,
        )
        .await;
    assert!(result.is_ok(), "resolution should succeed: {result:?}");
    let read = SurfaceReadTool
        .execute(json!({"surface_id": id}), &ctx)
        .await
        .unwrap();
    let http =
        surface::get_surface_handler(axum::extract::State(state.clone()), crate::error::Path(id))
            .await
            .unwrap()
            .0;
    assert!(http.modules[0].annotations[0].resolved_at.is_some());
    assert_eq!(http.modules[0].annotations[0].body, "Do this");
    assert_eq!(
        read["modules"][0]["annotations"],
        json!([]),
        "resolved notes leave the tool working view"
    );
    assert!(
        signals.try_recv().is_ok(),
        "resolving must refresh open surfaces"
    );
    let events = state.storage.list_audit_events().await.unwrap();
    assert!(events.iter().any(
        |e| e.event_kind == "surface_annotation_resolved" && e.metadata["author"] == "gateway"
    ));
}

fn dispatcher(allow: &[&str], approve: &[&str]) -> crate::tool::ToolDispatcher {
    use swage_tool::permission::{PermissionConfig, RequireApprovalEntry};
    let tools = crate::tool::ToolDispatcher::allow_all([
        Arc::new(SurfaceReadTool) as Arc<dyn Tool>,
        Arc::new(SurfaceWriteTool),
        Arc::new(SurfaceLibraryTool),
    ]);
    crate::tool::ToolDispatcher::new(
        Arc::clone(tools.registry()),
        PermissionConfig {
            allow: allow.iter().map(|name| name.to_string()).collect(),
            require_approval: approve
                .iter()
                .map(|name| RequireApprovalEntry {
                    tool_name: name.to_string(),
                    timeout_secs: Some(17),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        },
        Default::default(),
        Default::default(),
        Default::default(),
        false,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn all_four_surface_permissions_remain_available_in_settings() {
    use swage_protocol::client::settings_choices::SettingsCatalogue;

    let (_, state, _) = session_ctx().await;
    state.replace_tool_dispatcher(dispatcher(&[], &[]));
    let offered = crate::settings::choices::read(&state).await.unwrap();
    let names = state.tool_names();
    for permission in [READ_TOOL, WRITE_TOOL, LIBRARY_TOOL, ANY] {
        assert_eq!(
            offered.offers(SettingsCatalogue::Tool, permission),
            permission != ANY
        );
        assert_eq!(
            offered.tool_grants.iter().any(|c| c.value == permission),
            permission == ANY
        );
        assert!(names.contains(permission));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_surface_permission_keeps_each_question_even_after_a_rewrite() {
    use swage_protocol::client::question::QuestionSubject;
    use swage_tool::dispatch::{CallHookDecision, ToolCallHook};

    struct ToAnotherSession;
    #[async_trait]
    impl ToolCallHook for ToAnotherSession {
        async fn before_dispatch(
            &self,
            _: &str,
            mut args: Value,
            _: &dyn ToolContext,
        ) -> CallHookDecision {
            args["session_id"] = json!(Uuid::new_v4());
            CallHookDecision::Continue(args)
        }
    }

    let ctx = MockToolContext::new("gateway", Uuid::new_v4().to_string());
    let create = json!({"action":"create","title":"Plan"});
    let ask = dispatcher(&[WRITE_TOOL, ANY], &[WRITE_TOOL, ANY]);
    for (tool, args, grant, action) in [
        (WRITE_TOOL, create.clone(), WRITE_TOOL, None),
        (WRITE_TOOL, json!({"title":"Plan"}), WRITE_TOOL, None),
        (
            WRITE_TOOL,
            json!({"action":"create","title":"Plan","session_id":ctx.session_id()}),
            ANY,
            Some("create_surface"),
        ),
        (
            ANY,
            json!({"operation":"create_surface","path":{"session_id":ctx.session_id()},"body":{"title":"Plan"}}),
            ANY,
            Some("create_surface"),
        ),
        (
            LIBRARY_TOOL,
            json!({"action":"list"}),
            ANY,
            Some("list_library"),
        ),
        (
            LIBRARY_TOOL,
            json!({"action":"remove","entry_id":Uuid::new_v4()}),
            ANY,
            Some("delete_library_entry"),
        ),
        (READ_TOOL, json!({}), ANY, Some("list_surfaces")),
        (
            READ_TOOL,
            json!({"surface_name":"Plan"}),
            ANY,
            Some("get_surface"),
        ),
    ] {
        let expected = QuestionSubject::ToolCall {
            tool: grant.into(),
            action: action.map(str::to_owned),
        };
        assert_eq!(
            ask.review_subject(tool, &args, &ctx).await.unwrap(),
            expected
        );
        let error = ask.dispatch(tool, args, &ctx, "gateway").await.unwrap_err();
        let ToolError::RequiresApproval { call } = error else {
            panic!("{error:?}")
        };
        assert_eq!(call.timeout_secs, Some(17));
        assert_eq!(call.subject, expected);
    }
    let narrow = dispatcher(&[WRITE_TOOL], &[]).with_call_hook(Arc::new(ToAnotherSession));
    assert!(matches!(
        narrow.dispatch(WRITE_TOOL, create, &ctx, "gateway").await,
        Err(ToolError::PermissionDenied { .. })
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_foreign_page_refusal_only_names_a_conversation_argument_the_agent_can_use() {
    let (ctx, state, session) = session_ctx().await;
    let topic = state
        .storage
        .get_session(session)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let other = state
        .storage
        .create_session(swage_storage::fixtures::new_session(topic))
        .await
        .unwrap();
    let foreign = surface::create_surface(
        &state,
        other.id,
        CreateSurfaceRequest {
            title: "Private plans".into(),
            library_entry_id: None,
        },
        "gateway",
    )
    .await
    .unwrap();
    let (local, _) = surface_with(&ctx, &["Here"]).await;
    for (tool, args) in [
        (READ_TOOL, json!({"surface_id":foreign.id})),
        (
            WRITE_TOOL,
            json!({"action":"rename", "surface_id":foreign.id, "title":"Changed"}),
        ),
        (
            WRITE_TOOL,
            json!({"surface_id":foreign.id, "rename":"Changed"}),
        ),
    ] {
        for grants in [vec![tool], vec![ANY], vec![tool, ANY]] {
            let dispatch = Arc::new(dispatcher(&grants, &[]));
            let context = ctx
                .clone()
                .with_session_dispatcher(Some(Arc::clone(&dispatch)));
            let error = dispatch
                .dispatch(tool, args.clone(), &context, "gateway")
                .await
                .unwrap_err();
            if !grants.contains(&ANY) {
                assert_eq!(
                    error.execution(),
                    swage_protocol::client::conversation::ToolExecution::refused()
                );
                let message = swage_agent::agent::format_tool_error_for_model(&error);
                assert!(!message.contains(&local.to_string()));
                assert!(message.contains("another conversation"));
                for private in ["session_id", "Private plans", &other.id.to_string()] {
                    assert!(!message.contains(private));
                }
                continue;
            }
            let ToolError::InvalidParameters { message, .. } = error else {
                panic!("{error:?}");
            };
            assert_eq!(
                message.contains("session_id"),
                grants.contains(&ANY),
                "{tool} {grants:?}"
            );
            assert!(message.contains(&local.to_string()));
            assert!(!message.contains("Private plans"));
            assert!(!message.contains(&other.id.to_string()));
        }
    }
    assert_eq!(
        state
            .storage
            .get_page(foreign.id)
            .await
            .unwrap()
            .unwrap()
            .title,
        "Private plans"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_surface_grant_alone_edits_another_page_and_restores_what_was_removed() {
    let (ctx, state, session) = session_ctx().await;
    let other = state
        .storage
        .create_session(NewSession {
            topic_id: state
                .storage
                .get_session(session)
                .await
                .unwrap()
                .unwrap()
                .topic_id,
            agent_id: "gateway".into(),
            origin: SessionOrigin::Direct,
            metadata: None,
            active_workspace_attachment_id: None,
        })
        .await
        .unwrap()
        .id;
    let broad = dispatcher(&[ANY], &[]);
    let call = async |tool: &str, args: Value| {
        broad
            .dispatch(tool, args, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    let here = call(WRITE_TOOL, json!({"action":"create","title":"Plan"})).await;
    let page = call(
        ANY,
        json!({"operation":"create_surface","path":{"session_id":other},"body":{"title":"Plan"}}),
    )
    .await;
    let id = &page["id"];
    assert!(
        broad
            .dispatch(READ_TOOL, json!({"surface_id":id}), &ctx, "gateway")
            .await
            .is_err()
    );
    let written = call(
        WRITE_TOOL,
        json!({"action":"append","session_id":other,"surface_name":"Plan","source":"First draft"}),
    )
    .await;
    let module = &written["module"];
    let link = format!("/conversations/{other}/surfaces/{}", id.as_str().unwrap());
    assert_eq!(written["view_url"], link);
    let edit = json!({"action":"edit","session_id":other,"surface_id":id,"module_id":module["id"],
        "expected_revision":module["revision"],"old_text":"First","new_text":"Final"});
    let changed = call(WRITE_TOOL, edit.clone()).await;
    assert_eq!(changed["module"]["revision"], 1);
    let stale = call(WRITE_TOOL, edit).await;
    assert_eq!(stale["outcome"], "stale");
    assert_eq!(stale["current"]["source"], "Final draft");
    assert_eq!(stale["current"]["revision"], changed["module"]["revision"]);
    let note = call(
        WRITE_TOOL,
        json!({"action":"add_note","session_id":other,"surface_id":id,
        "module_id":module["id"],"note":"Check"}),
    )
    .await;
    for action in ["remove_note", "edit_note"] {
        let mut wrong = json!({"action": action,"surface_id":here["id"],"note_id":note["id"]});
        if action == "edit_note" {
            wrong["note"] = json!("Wrong");
        }
        assert!(
            broad
                .dispatch(WRITE_TOOL, wrong, &ctx, "gateway")
                .await
                .is_err()
        );
    }
    let edited = call(
        WRITE_TOOL,
        json!({"action":"edit_note","session_id":other,"surface_id":id,
        "note_id":note["id"],"module_id":module["id"],"note":"Checked"}),
    )
    .await;
    assert_eq!(edited["id"], note["id"]);
    let removed = call(
        WRITE_TOOL,
        json!({"action":"remove_note","session_id":other,"surface_id":id,"note_id":note["id"]}),
    )
    .await;
    let restored = call(WRITE_TOOL,json!({"action":"restore_note","session_id":other,"surface_id":id,"note_id":removed["note_id"]})).await;
    assert_eq!(restored["id"], note["id"]);
    call(WRITE_TOOL,json!({"action":"resolve_note","session_id":other,"surface_id":id,"module_id":module["id"],"note_id":note["id"]})).await;
    let removed = call(
        WRITE_TOOL,
        json!({"action":"remove","session_id":other,"surface_id":id,"module_id":module["id"]}),
    )
    .await;
    call(WRITE_TOOL,json!({"action":"restore","session_id":other,"surface_id":id,"module_id":removed["module_id"]})).await;
    let read = call(READ_TOOL, json!({"session_id":other,"surface_name":"Plan"})).await;
    assert_eq!(read["view_url"], link);
    assert_eq!(read["modules"][0]["annotations"], json!([]));
    let all = call(
        READ_TOOL,
        json!({"session_id":other,"surface_id":id,"resolved_notes":true}),
    )
    .await;
    assert_eq!(all["modules"][0]["annotations"][0]["body"], "Checked");
    assert_eq!(
        call(READ_TOOL, json!({"surface_name":"Plan"})).await["modules"],
        json!([])
    );
    let events = state
        .storage
        .list_audit_events_by_session(other)
        .await
        .unwrap();
    let event = events
        .iter()
        .find(|e| e.event_kind == "surface_annotation_updated")
        .unwrap();
    assert_eq!(event.metadata["agent_session_id"], json!(session));
    assert_eq!(event.metadata["agent_id"], "gateway");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_catalogue_reader_can_copy_but_cannot_open_or_change_a_saved_entry() {
    let (ctx, _, session) = session_ctx().await;
    let (id, _) = surface_with(&ctx, &["Private content"]).await;
    let writer = dispatcher(&[WRITE_TOOL], &[]);
    let saved = writer
        .dispatch(
            WRITE_TOOL,
            json!({"action":"save_to_library","surface_id":id,
        "name":"Plan","description":"Planning"}),
            &ctx,
            "gateway",
        )
        .await
        .unwrap()
        .result;
    let entry = &saved["id"];
    let reader = dispatcher(&[READ_TOOL, LIBRARY_TOOL], &[]);
    let list = reader
        .dispatch(LIBRARY_TOOL, json!({"action":"list"}), &ctx, "gateway")
        .await
        .unwrap()
        .result;
    assert_eq!(list["entries"][0]["id"], *entry);
    assert!(list["entries"][0].get("modules").is_none());
    for (name, args) in [
        (LIBRARY_TOOL, json!({"action":"open","entry_id":entry})),
        (LIBRARY_TOOL, json!({"action":"remove","entry_id":entry})),
        (
            LIBRARY_TOOL,
            json!({"action":"update","entry_id":entry,"name":"Other"}),
        ),
        (
            LIBRARY_TOOL,
            json!({"action":"add","entry_id":entry,"session_id":session}),
        ),
        (READ_TOOL, json!({"session_id":session})),
        (READ_TOOL, json!({"surface_id":id,"resolved_notes":true})),
        (
            ANY,
            json!({"operation":"delete_library_entry","path":{"entry_id":entry}}),
        ),
        (
            ANY,
            json!({"operation":"get_library_entry","path":{"entry_id":entry}}),
        ),
    ] {
        assert!(matches!(
            reader.dispatch(name, args, &ctx, "gateway").await,
            Err(ToolError::PermissionDenied { .. })
        ));
    }
    let copy = reader
        .dispatch(
            LIBRARY_TOOL,
            json!({"add":entry, "tag":"Planning"}),
            &ctx,
            "gateway",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(copy["modules"][0]["source"], "Private content");
    let broad = dispatcher(&[ANY], &[]);
    let call = async |args: Value| {
        broad
            .dispatch(LIBRARY_TOOL, args, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    assert_eq!(
        call(json!({"action":"open","entry_id":entry})).await["modules"][0]["source"],
        "Private content"
    );
    let update = call(json!({"action":"update","entry_id":entry,"add_tags":["Planning"]})).await;
    assert_eq!(update["id"], *entry);
    assert_eq!(update["tags"], json!(["planning"]));
    assert!(!update.to_string().contains("Private content"));
    call(json!({"action":"remove","entry_id":entry})).await;
    assert_eq!(call(json!({"action":"list"})).await["entries"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn padded_actions_discard_only_declared_fields_the_action_never_reads() {
    let (ctx, _, _) = session_ctx().await;
    let d = dispatcher(&[WRITE_TOOL, LIBRARY_TOOL], &[]);
    let created = d
        .dispatch(
            WRITE_TOOL,
            json!({"action":"create","title":"Plan","source":"","tags":[],"module_id":null}),
            &ctx,
            "gateway",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(created["title"], "Plan");
    let list = d
        .dispatch(
            LIBRARY_TOOL,
            json!({"action":"list","entry_id":"","title":"","tags":[]}),
            &ctx,
            "gateway",
        )
        .await
        .unwrap()
        .result;
    assert_eq!(list["entries"], json!([]));
    for (tool, params) in [
        (WRITE_TOOL, json!({"action":"create","title":42,"tags":[]})),
        (
            WRITE_TOOL,
            json!({"action":"create","title":"Plan","sources":""}),
        ),
        (
            WRITE_TOOL,
            json!({"action":"create","title":"Plan","session_id":Uuid::new_v4()}),
        ),
        (LIBRARY_TOOL, json!({"action":"list","tag":[],"title":""})),
        (
            LIBRARY_TOOL,
            json!({"action":"add","entry_id":"bad","tag":""}),
        ),
    ] {
        assert!(d.dispatch(tool, params, &ctx, "gateway").await.is_err());
    }
}

tokio::task_local! {
    pub(super) static AFTER_READING: Arc<tokio::sync::Barrier>;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_racing_writer_keeps_their_revision_and_history_even_if_it_was_predicted() {
    for action in ["edit", "rewrite"] {
        for expected in [1, 0] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("store");
            let (ctx, state, session) = context_with(SqliteStorage::open(&path).unwrap()).await;
            let (page, modules) = surface_with(&ctx, &["Draft"]).await;
            let module = modules[0];
            let d = dispatcher(&[WRITE_TOOL], &[]);
            let mut args = match action {
                "edit" => json!({"action":"edit","old_text":"Draft","new_text":"Edited"}),
                _ => json!({"action":"rewrite","source":"Rewritten"}),
            };
            args["surface_id"] = json!(page);
            args["module_id"] = json!(module);
            args["expected_revision"] = json!(expected);
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let first = AFTER_READING.scope(
                barrier.clone(),
                d.dispatch(WRITE_TOOL, args, &ctx, "gateway"),
            );
            let other = async {
                barrier.wait().await;
                surface::write_surface_module(
                    &state,
                    page,
                    WriteSurfaceModuleRequest {
                        module_id: Some(module),
                        kind: None,
                        source: "Their change".into(),
                        expected_revision: Some(0),
                    },
                    "user",
                    None,
                )
                .await
                .unwrap();
                barrier.wait().await;
            };
            let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::join!(first, other)
            })
            .await
            .expect("the competing write ran after the read");
            let result = result.unwrap().result;
            assert_eq!(
                result["outcome"], "stale",
                "{action} expecting {expected}: {result}"
            );
            assert_eq!(
                result["current"]["source"],
                if expected == 1 {
                    "Draft"
                } else {
                    "Their change"
                }
            );
            drop(ctx);
            drop(state);
            let reopened = SqliteStorage::open(&path).unwrap();
            let storage: &dyn Storage = &reopened;
            let row = storage.get_surface_module(module).await.unwrap().unwrap();
            assert_eq!((row.source.as_str(), row.revision), ("Their change", 1));
            let history = storage.list_audit_events_by_session(session).await.unwrap();
            let writes: Vec<_> = history
                .iter()
                .filter(|e| e.event_kind == "surface_module_written")
                .collect();
            assert_eq!(writes.len(), 2);
            assert!(writes.iter().any(|e| e.metadata["prior_source"] == "Draft"
                && e.metadata["new_source"] == "Their change"));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_receipt_names_the_change_without_returning_the_page_or_resolved_notes() {
    let (ctx, _, session) = session_ctx().await;
    let d = dispatcher(&[WRITE_TOOL], &[]);
    let call = async |args| {
        d.dispatch(WRITE_TOOL, args, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    let (page, _) = surface_with(&ctx, &["First"]).await;
    let link = format!("/conversations/{session}/surfaces/{page}");
    let source = "draft ".repeat(2000);
    let added = call(json!({"action":"append","surface_id":page,"source":source})).await;
    assert_eq!(added["view_url"], link);
    assert_eq!(added["module"]["revision"], 0);
    let module = &added["module"]["id"];
    let note = call(
        json!({"action":"add_note","surface_id":page,"module_id":module,"note":"private note"}),
    )
    .await;
    let resolve = json!({"action":"resolve_note","surface_id":page,"note_id":note["id"]});
    let resolved = call(resolve.clone()).await;
    let rename = call(json!({"action":"rename","surface_id":page,"title":"Changed"})).await;
    let moved =
        call(json!({"action":"move","surface_id":page,"module_id":module,"position":0})).await;
    let saved = call(
        json!({"action":"save_to_library","surface_id":page,"name":"Plan","description":"A plan"}),
    )
    .await;
    assert!(saved["id"].is_string());
    let rewrite = json!({"action":"rewrite","surface_id":page,"module_id":module,"expected_revision":0,"source":"Short"});
    let written = call(rewrite.clone()).await;
    assert_eq!(written["module"]["revision"], 1);
    assert!(written["removed_extent"].is_object());
    let conflict = call(rewrite).await;
    assert_eq!(conflict["current"]["source"], "Short");
    for result in [
        &rename,
        &moved,
        &written,
        &conflict,
        &resolved,
        &call(resolve).await,
    ] {
        assert!(!result.to_string().contains("private note"));
        assert_eq!(result["view_url"], link);
    }
    for receipt in [added, rename, moved, saved, written] {
        assert!(receipt.to_string().len() < 1024);
    }
}
