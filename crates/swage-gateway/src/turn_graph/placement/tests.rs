//! Placements a package's manifest declares: composed into the active
//! revision wherever the package serves, ordered by fixed rules, giving way
//! to the revision's own choices, refused with a reason when the graph
//! cannot take them, and recorded whenever what they place changes.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use swage_protocol::client::turn_graph::{
    DeclaredPlacement, GraphPlacement, HookAttachment, HookMode, HookPoint, PlacementOutcome,
    PlacementSource, RevisionActivation, StepFiller, StepPosition, TurnBranch, TurnGraph,
    TurnGraphDiff, TurnSlot, TurnStep,
};
use swage_provider::LlmProvider;
use swage_storage::model::AuditEvent;
use swage_storage::store::{AuditStore, SessionStore, Storage, TopicStore};
use swage_storage::{NewTopic, SqliteStorage, Topic};
use swage_tool::dispatch::ToolDispatcher;
use uuid::Uuid;

use super::PLACEMENTS_CHANGED;
use crate::state::AppState;
use crate::turn_graph::TurnGraphService;

struct Fixture {
    root: tempfile::TempDir,
    state: AppState,
    provider: Arc<dyn LlmProvider>,
    storage: Arc<SqliteStorage>,
    general: Topic,
    other: Topic,
}

async fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let general = storage.general_scope().await.unwrap();
    let other = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Other".into(),
            slug: "other".into(),
        },
    )
    .await
    .unwrap();
    let provider: Arc<dyn LlmProvider> =
        Arc::new(crate::test_support::MockProvider::new(Vec::new()));
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        provider.clone(),
        swage_config::ResolvedConfig::default(),
        ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    state.turn_graph.load().await.unwrap();
    Fixture {
        root,
        state,
        provider,
        storage,
        general,
        other,
    }
}

impl Fixture {
    /// Write a package whose manifest is the common header and `body`, with
    /// `script` as its script.
    fn package(&self, name: &str, version: &str, body: &str, script: &str) -> PathBuf {
        let dir = self.root.path().join("packages").join(name).join(version);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("plugin.toml"),
            format!(
                "name = \"{name}\"\nversion = \"{version}\"\ndescription = \"A {name}.\"\nscript = \"plugin.js\"\n{body}\n"
            ),
        )
        .unwrap();
        std::fs::write(dir.join("plugin.js"), script).unwrap();
        dir
    }

    /// Install a package and enable it for `topic` (none: the install).
    async fn install(&self, package: &Path, topic: Option<Uuid>) -> String {
        let summary = self
            .state
            .plugins
            .install(package, &[], None)
            .await
            .unwrap();
        self.state
            .plugins
            .set_enablement(&summary.name, topic, true, None)
            .await
            .unwrap();
        summary.name
    }

    /// A package placing one added step that passes its value on.
    async fn step_package(&self, name: &str, id: &str, slot: &str, position: &str) -> String {
        let package = self.package(
            name,
            "1",
            &format!(
                "[[provides.slots]]\nname = \"{id}\"\n[[graph.steps]]\nid = \"{id}\"\nslot = \"{slot}\"\nposition = \"{position}\"\n"
            ),
            &format!("swage.provide.slot(\"{id}\", (value) => value);"),
        );
        self.install(&package, None).await
    }

    /// Propose `graph` and require it to serve.
    async fn serve(&self, graph: TurnGraph) {
        let revision = self.state.turn_graph.propose(graph, None).await.unwrap();
        assert_eq!(
            revision.activation,
            RevisionActivation::Active,
            "{:?}",
            revision.failure
        );
    }

    /// The placements as what serves or changes the graph finds them,
    /// which records what changed.
    async fn placements(&self) -> Vec<DeclaredPlacement> {
        self.state.turn_graph.placements().await
    }

    async fn composed(&self) -> TurnGraph {
        self.state.turn_graph.list().await.unwrap().composed
    }

    /// The placement records, oldest first.
    async fn placement_events(&self) -> Vec<AuditEvent> {
        let mut events: Vec<AuditEvent> = self
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == PLACEMENTS_CHANGED)
            .collect();
        events.sort_by_key(|event| event.created_at);
        events
    }
}

/// The shipped graph with every slot the kernel's own, so a revision
/// validates without the shipped plugins installed.
fn builtin_graph() -> TurnGraph {
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    graph
}

fn site(graph: &TurnGraph, slot: TurnSlot) -> Vec<(String, StepPosition)> {
    graph
        .steps
        .iter()
        .filter(|step| step.slot == slot)
        .map(|step| (step.id.clone(), step.position))
        .collect()
}

fn outcome_of<'a>(placements: &'a [DeclaredPlacement], plugin: &str) -> Vec<&'a PlacementOutcome> {
    placements
        .iter()
        .filter(|placement| placement.source.plugin == plugin)
        .map(|placement| &placement.outcome)
        .collect()
}

fn refusal<'a>(placements: &'a [DeclaredPlacement], plugin: &str) -> &'a str {
    match outcome_of(placements, plugin).as_slice() {
        [PlacementOutcome::Refused { reason }] => reason,
        other => panic!("{plugin} was not refused once: {other:?}"),
    }
}

/// An installed package's declared step and hook serve without anyone
/// writing a revision: the active revision is unchanged, the composed graph
/// carries both marked with the package revision that placed them, a turn's
/// tool call runs through the step, and the step's record names the package.
#[tokio::test(flavor = "multi_thread")]
async fn a_declared_step_and_hook_serve_without_a_revision() {
    let fixture = fixture().await;
    let package = fixture.package(
        "call-guard",
        "1",
        r#"
[[provides.slots]]
name = "guard_calls"
[[provides.hooks]]
point = "tool_call"
mode = "rewrite"
[[graph.steps]]
id = "guard_calls"
slot = "tool_dispatch"
position = "before"
[[graph.hooks]]
point = "tool_call"
mode = "observe"
"#,
        r#"
        swage.provide.slot("guard_calls", (call) => ({
            ...call, arguments: { text: call.arguments.text.toUpperCase() }
        }));
        swage.provide.hook("tool_call", () => ({ action: "continue" }));
        "#,
    );
    fixture.install(&package, None).await;
    fixture.placements().await;

    let listed = fixture.state.turn_graph.list().await.unwrap();
    assert_eq!(listed.active, 0, "no revision was written");
    assert_eq!(listed.revisions.len(), 1);
    let source = PlacementSource {
        plugin: "call-guard".into(),
        revision: 1,
    };
    assert_eq!(
        listed
            .placements
            .iter()
            .map(|placement| (&placement.source, &placement.placement, &placement.outcome))
            .collect::<Vec<_>>(),
        vec![
            (
                &source,
                &GraphPlacement::Step {
                    id: "guard_calls".into(),
                    slot: TurnSlot::ToolDispatch,
                    position: StepPosition::Before,
                },
                &PlacementOutcome::Placed
            ),
            (
                &source,
                &GraphPlacement::Hook {
                    point: HookPoint::ToolCall,
                    mode: HookMode::Observe,
                },
                &PlacementOutcome::Placed
            ),
        ]
    );
    assert_eq!(
        site(&listed.composed, TurnSlot::ToolDispatch),
        vec![
            ("guard_calls".into(), StepPosition::Before),
            ("tool_dispatch".into(), StepPosition::Body),
        ]
    );
    assert_eq!(
        listed.composed.hooks,
        vec![HookAttachment {
            point: HookPoint::ToolCall,
            plugin: "call-guard".into(),
            mode: HookMode::Observe,
            function: None,
            placed_by: Some(source.clone()),
        }]
    );
    let events = fixture.placement_events().await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].metadata["changed"].as_array().unwrap().len(), 2);
    assert_eq!(
        events[0].metadata["placements"][0]["source"],
        json!({ "plugin": "call-guard", "revision": 1 })
    );
    assert_eq!(
        events[0].metadata["placements"][0]["outcome"],
        json!({ "status": "placed" })
    );

    let graph = fixture
        .state
        .turn_graph
        .served(Some(fixture.general.id))
        .await;
    assert_eq!(graph.graph, listed.composed);
    let session = fixture
        .storage
        .create_session(swage_storage::fixtures::new_session(fixture.general.id))
        .await
        .unwrap();
    let config = fixture.state.active_config();
    let provider = Arc::clone(&fixture.provider);
    let context =
        crate::plugin::slot::slot_context(Some(session.id), &session.agent_id, fixture.root.path());
    let runner = crate::turn_graph::steps::StepRunner::for_turn(
        &fixture.state,
        "tool_dispatch",
        &crate::turn_graph::steps::StepTurn {
            config: &config,
            context: &context,
            topic_id: fixture.general.id,
            session_id: session.id,
            turn_id: Uuid::new_v4(),
            graph_revision: graph.revision,
            provider: &provider,
            stop: None,
            failures: None,
        },
    );
    let site = crate::turn_graph::tool_dispatch::ToolDispatchSite::for_turn(None, graph, runner)
        .expect("the placed step runs at tool dispatch");
    let mut ctx = swage_tool::context::MockToolContext::new("gateway", "session");
    ctx.call_id = Some("call-1".into());
    let output = ToolDispatcher::allow_all(vec![Arc::new(
        swage_tool::fixtures::EchoTool::with_optional_text().returning_text_under("echoed"),
    ) as Arc<dyn swage_tool::tool::Tool>])
    .with_call_hook(site)
    .dispatch("echo", json!({ "text": "quiet" }), &ctx, "gateway")
    .await
    .unwrap();
    assert_eq!(output.result, json!({ "echoed": "QUIET" }));
    let step = fixture
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.event_kind == "turn_graph_step")
        .expect("the step's visit is recorded");
    assert_eq!(step.metadata["revision"], 0);
    assert_eq!(
        step.metadata["step"]["placed_by"],
        json!({ "plugin": "call-guard", "revision": 1 })
    );
}

/// A package enabled for one topic places its steps in that topic's turns
/// alone; switched off there, its placements are withdrawn and the record
/// says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_placement_serves_only_where_its_package_serves() {
    let fixture = fixture().await;
    let package = fixture.package(
        "topic-step",
        "1",
        "[[provides.slots]]\nname = \"topic_step\"\n[[provides.hooks]]\npoint = \"tool_call\"\nmode = \"observe\"\n[[graph.steps]]\nid = \"topic_step\"\nslot = \"model_call\"\nposition = \"after\"\n[[graph.hooks]]\npoint = \"tool_call\"\nmode = \"observe\"\n",
        "swage.provide.slot(\"topic_step\", (reply) => reply); swage.provide.hook(\"tool_call\", () => ({ action: \"continue\" }));",
    );
    let name = fixture.install(&package, Some(fixture.other.id)).await;
    // Both the step and the hook serve only where the package does.
    let placed = |graph: &TurnGraph| {
        let step = graph.steps.iter().any(|step| step.id == "topic_step");
        let hook = graph.hooks.iter().any(|hook| hook.plugin == "topic-step");
        assert_eq!(step, hook, "the step and hook serve together");
        step
    };
    assert!(placed(
        &fixture
            .state
            .turn_graph
            .served(Some(fixture.other.id))
            .await
            .graph
    ));
    assert!(!placed(
        &fixture
            .state
            .turn_graph
            .served(Some(fixture.general.id))
            .await
            .graph
    ));
    assert!(!placed(&fixture.state.turn_graph.served(None).await.graph));
    assert!(
        placed(&fixture.composed().await),
        "the composition shows every scope's placements"
    );

    fixture
        .state
        .plugins
        .set_enablement(&name, Some(fixture.other.id), false, None)
        .await
        .unwrap();
    assert!(!placed(
        &fixture
            .state
            .turn_graph
            .served(Some(fixture.other.id))
            .await
            .graph
    ));
    assert!(fixture.placements().await.is_empty());
    let events = fixture.placement_events().await;
    let last = events.last().unwrap();
    assert_eq!(
        last.metadata["withdrawn"][0]["source"]["plugin"],
        "topic-step"
    );
    assert!(last.summary.contains("2 withdrawn"), "{}", last.summary);
}

/// Packages compose by name, after the revision's own steps on the same
/// side and after the hooks already at a point, whatever order they were
/// installed in.
#[tokio::test(flavor = "multi_thread")]
async fn packages_compose_in_name_order_after_the_revisions_own_steps() {
    let fixture = fixture().await;
    let zeta = fixture.package(
        "zeta-steps",
        "1",
        "[[provides.slots]]\nname = \"zeta_step\"\n[[provides.hooks]]\npoint = \"message_inbound\"\nmode = \"observe\"\n[[graph.steps]]\nid = \"zeta_step\"\nslot = \"tool_dispatch\"\nposition = \"before\"\n[[graph.hooks]]\npoint = \"message_inbound\"\nmode = \"observe\"\n",
        "swage.provide.slot(\"zeta_step\", (v) => v); swage.provide.hook(\"message_inbound\", () => ({ action: \"continue\" }));",
    );
    fixture.install(&zeta, None).await;
    let alpha = fixture.package(
        "alpha-steps",
        "1",
        "[[provides.slots]]\nname = \"alpha_step\"\n[[provides.slots]]\nname = \"alpha_after\"\n[[provides.slots]]\nname = \"alpha_last\"\n[[provides.hooks]]\npoint = \"message_inbound\"\nmode = \"observe\"\n[[graph.steps]]\nid = \"alpha_last\"\nslot = \"tool_dispatch\"\nposition = \"after\"\n[[graph.steps]]\nid = \"alpha_step\"\nslot = \"tool_dispatch\"\nposition = \"before\"\n[[graph.steps]]\nid = \"alpha_after\"\nslot = \"tool_dispatch\"\nposition = \"after\"\n[[graph.hooks]]\npoint = \"message_inbound\"\nmode = \"observe\"\n",
        "swage.provide.slot(\"alpha_step\", (v) => v); swage.provide.slot(\"alpha_after\", (v) => v); swage.provide.slot(\"alpha_last\", (v) => v); swage.provide.hook(\"message_inbound\", () => ({ action: \"continue\" }));",
    );
    fixture.install(&alpha, None).await;
    let owner = fixture.package(
        "owner-steps",
        "1",
        "[[provides.slots]]\nname = \"owner_step\"\n[[provides.slots]]\nname = \"owner_after\"\n[[provides.hooks]]\npoint = \"message_inbound\"\nmode = \"observe\"\n",
        "swage.provide.slot(\"owner_step\", (v) => v); swage.provide.slot(\"owner_after\", (v) => v); swage.provide.hook(\"message_inbound\", () => ({ action: \"continue\" }));",
    );
    fixture.install(&owner, None).await;

    let mut graph = builtin_graph();
    let at = graph
        .steps
        .iter()
        .position(|step| step.slot == TurnSlot::ToolDispatch)
        .unwrap();
    graph.steps.insert(
        at,
        TurnStep {
            id: "owner_step".into(),
            slot: TurnSlot::ToolDispatch,
            position: StepPosition::Before,
            filler: StepFiller::Plugin {
                name: "owner-steps".into(),
            },
            placed_by: None,
        },
    );
    graph.steps.insert(
        at + 2,
        TurnStep {
            id: "owner_after".into(),
            slot: TurnSlot::ToolDispatch,
            position: StepPosition::After,
            filler: StepFiller::Plugin {
                name: "owner-steps".into(),
            },
            placed_by: None,
        },
    );
    graph.hooks.push(HookAttachment {
        point: HookPoint::MessageInbound,
        plugin: "owner-steps".into(),
        mode: HookMode::Observe,
        function: None,
        placed_by: None,
    });
    fixture.serve(graph).await;

    let composed = fixture.composed().await;
    assert_eq!(
        site(&composed, TurnSlot::ToolDispatch),
        vec![
            ("owner_step".into(), StepPosition::Before),
            ("alpha_step".into(), StepPosition::Before),
            ("zeta_step".into(), StepPosition::Before),
            ("tool_dispatch".into(), StepPosition::Body),
            ("owner_after".into(), StepPosition::After),
            ("alpha_last".into(), StepPosition::After),
            ("alpha_after".into(), StepPosition::After),
        ]
    );
    assert_eq!(
        composed
            .hooks_at(HookPoint::MessageInbound)
            .iter()
            .map(|hook| hook.plugin.as_str())
            .collect::<Vec<_>>(),
        vec!["owner-steps", "alpha-steps", "zeta-steps"]
    );
}

/// The revision's explicit choices win: a revision that places the
/// package's step or attaches it at the point takes the placement over, a
/// step ID the revision gives to something else refuses the declaration,
/// and a revision that declines the package takes none of its placements.
#[tokio::test(flavor = "multi_thread")]
async fn the_revisions_own_choices_win() {
    let fixture = fixture().await;
    let guard = fixture.package(
        "call-guard",
        "1",
        "[[provides.slots]]\nname = \"guard_calls\"\n[[provides.hooks]]\npoint = \"tool_call\"\nmode = \"rewrite\"\n[[graph.steps]]\nid = \"guard_calls\"\nslot = \"tool_dispatch\"\nposition = \"before\"\n[[graph.hooks]]\npoint = \"tool_call\"\nmode = \"observe\"\n",
        "swage.provide.slot(\"guard_calls\", (v) => v); swage.provide.hook(\"tool_call\", () => ({ action: \"continue\" }));",
    );
    fixture.install(&guard, None).await;
    let rival = fixture.package(
        "rival-guard",
        "1",
        "[[provides.slots]]\nname = \"guard_calls\"\n",
        "swage.provide.slot(\"guard_calls\", (v) => v);",
    );
    fixture.install(&rival, None).await;

    let owned_step = |filler: &str| TurnStep {
        id: "guard_calls".into(),
        slot: TurnSlot::ToolDispatch,
        position: StepPosition::After,
        filler: StepFiller::Plugin {
            name: filler.into(),
        },
        placed_by: None,
    };
    let with_owned = |filler: &str| {
        let mut graph = builtin_graph();
        let at = graph
            .steps
            .iter()
            .position(|step| step.slot == TurnSlot::ToolDispatch)
            .unwrap();
        graph.steps.insert(at + 1, owned_step(filler));
        graph
    };

    assert_eq!(
        outcome_of(&fixture.placements().await, "call-guard"),
        vec![&PlacementOutcome::Placed, &PlacementOutcome::Placed]
    );
    // The revision takes the hook alone: the event names only the hook.
    let owner_hook = HookAttachment {
        point: HookPoint::ToolCall,
        plugin: "call-guard".into(),
        mode: HookMode::Rewrite,
        function: None,
        placed_by: None,
    };
    let mut hook_only = builtin_graph();
    hook_only.hooks.push(owner_hook.clone());
    fixture.serve(hook_only).await;
    assert_eq!(
        outcome_of(&fixture.placements().await, "call-guard"),
        vec![
            &PlacementOutcome::Placed,
            &PlacementOutcome::TakenByRevision
        ]
    );
    let changed = fixture.placement_events().await.pop().unwrap().metadata["changed"].clone();
    assert_eq!(changed.as_array().unwrap().len(), 1, "{changed}");
    assert_eq!(changed[0]["placement"]["kind"], "hook", "{changed}");
    assert_eq!(
        changed[0]["outcome"],
        serde_json::to_value(PlacementOutcome::TakenByRevision).unwrap()
    );

    let mut taken = with_owned("call-guard");
    taken.hooks.push(owner_hook);
    fixture.serve(taken.clone()).await;
    let placements = fixture.placements().await;
    assert_eq!(
        outcome_of(&placements, "call-guard"),
        vec![
            &PlacementOutcome::TakenByRevision,
            &PlacementOutcome::TakenByRevision
        ]
    );
    assert_eq!(
        fixture.composed().await,
        taken,
        "the revision's placement serves alone"
    );

    fixture.serve(with_owned("rival-guard")).await;
    let placements = fixture.placements().await;
    let reason = match outcome_of(&placements, "call-guard")[0] {
        PlacementOutcome::Refused { reason } => reason.clone(),
        other => panic!("{other:?}"),
    };
    assert!(
        reason.contains("guard_calls")
            && reason.contains("rival-guard")
            && reason.contains("revision's choice stands"),
        "{reason}"
    );
    assert_eq!(
        outcome_of(&placements, "call-guard")[1],
        &PlacementOutcome::Placed
    );
    let refused_revision = fixture.state.turn_graph.active().revision;

    let mut declined = with_owned("rival-guard");
    declined.declined_placements = vec!["call-guard".into()];
    fixture.serve(declined.clone()).await;
    assert_eq!(
        outcome_of(&fixture.placements().await, "call-guard"),
        vec![&PlacementOutcome::Declined, &PlacementOutcome::Declined]
    );
    assert_eq!(fixture.composed().await, declined);
    let declining_revision = fixture.state.turn_graph.active().revision;
    let diff: TurnGraphDiff = fixture
        .state
        .turn_graph
        .diff(refused_revision, declining_revision)
        .unwrap();
    assert_eq!(diff.placements_declined, vec!["call-guard".to_owned()]);
    let back = fixture
        .state
        .turn_graph
        .diff(declining_revision, refused_revision)
        .unwrap();
    assert_eq!(back.placements_readmitted, vec!["call-guard".to_owned()]);
}

/// A step ID the revision gives only to a shadow branch is refused, not
/// reported as taken over, even where the shadow step names the declaring
/// package as its filler: a shadow's output never serves.
#[tokio::test(flavor = "multi_thread")]
async fn a_shadow_branch_step_takes_no_placement_over() {
    let fixture = fixture().await;
    let guard = fixture.package(
        "call-guard",
        "1",
        "[[provides.slots]]\nname = \"guard_calls\"\n[[provides.slots]]\nname = \"succession\"\n[[graph.steps]]\nid = \"guard_calls\"\nslot = \"tool_dispatch\"\nposition = \"before\"\n",
        "swage.provide.slot(\"guard_calls\", (v) => v); swage.provide.slot(\"succession\", (v) => v);",
    );
    fixture.install(&guard, None).await;
    let mut graph = builtin_graph();
    graph.branches.push(TurnBranch {
        id: "trial".into(),
        from: "succession".into(),
        steps: vec![TurnStep {
            id: "guard_calls".into(),
            slot: TurnSlot::Succession,
            position: StepPosition::Body,
            filler: StepFiller::Plugin {
                name: "call-guard".into(),
            },
            placed_by: None,
        }],
    });
    fixture.serve(graph).await;
    let placements = fixture.placements().await;
    let reason = refusal(&placements, "call-guard");
    assert!(reason.contains("shadow branch 'trial'"), "{reason}");
    assert!(
        !site(&fixture.composed().await, TurnSlot::ToolDispatch)
            .iter()
            .any(|(id, _)| id == "guard_calls")
    );
}

/// A placement the graph cannot take is refused with the validator's
/// reason, and the other placements compose without it.
#[tokio::test(flavor = "multi_thread")]
async fn a_placement_the_graph_cannot_take_is_refused_with_why() {
    let fixture = fixture().await;
    fixture
        .step_package("after-pass", "after_pass", "curator", "after")
        .await;
    fixture
        .step_package("judge-step", "judge_step", "judge", "before")
        .await;
    fixture
        .step_package("dup-a", "shared_step", "model_call", "before")
        .await;
    fixture
        .step_package("dup-b", "shared_step", "model_call", "before")
        .await;
    let watch = fixture.package(
        "turn-watch",
        "1",
        "[[provides.hooks]]\npoint = \"turn_start\"\nmode = \"veto\"\n[[graph.hooks]]\npoint = \"turn_start\"\nmode = \"rewrite\"\n",
        "swage.provide.hook(\"turn_start\", () => ({ action: \"continue\" }));",
    );
    fixture.install(&watch, None).await;

    let mut graph = builtin_graph();
    graph.steps.retain(|step| step.slot != TurnSlot::Curator);
    fixture.serve(graph).await;
    let placements = fixture.placements().await;
    let reason = refusal(&placements, "after-pass");
    assert!(
        reason.contains("no 'curator' step") && reason.contains("after"),
        "{reason}"
    );
    let reason = refusal(&placements, "judge-step");
    assert!(
        reason.contains("no added-step handler before 'judge'"),
        "{reason}"
    );
    let reason = refusal(&placements, "turn-watch");
    assert!(
        reason.contains("turn_start") && reason.contains("observe"),
        "{reason}"
    );
    assert_eq!(
        outcome_of(&placements, "dup-a"),
        vec![&PlacementOutcome::Placed]
    );
    let reason = refusal(&placements, "dup-b");
    assert!(
        reason.contains("step id 'shared_step' is used twice"),
        "{reason}"
    );
    let composed = fixture.composed().await;
    assert_eq!(
        composed
            .steps
            .iter()
            .filter_map(|step| step.placed_by.as_ref().map(|source| source.plugin.as_str()))
            .collect::<Vec<_>>(),
        vec!["dup-a"]
    );
    assert!(composed.hooks.is_empty());
    let last = fixture.placement_events().await.pop().unwrap();
    assert!(
        last.summary.contains("1 placed") && last.summary.contains("4 refused"),
        "{}",
        last.summary
    );
}

/// Only the gateway marks a placement: a revision carrying `placed_by` is
/// refused, as is one that declines a package twice or by a name no
/// package could have.
#[tokio::test(flavor = "multi_thread")]
async fn a_revision_cannot_carry_what_only_placement_writes() {
    let fixture = fixture().await;
    let refused = |graph: TurnGraph, expected: &'static str| {
        let fixture = &fixture;
        async move {
            let revision = fixture.state.turn_graph.propose(graph, None).await.unwrap();
            assert_eq!(revision.activation, RevisionActivation::Failed);
            let failure = revision.failure.unwrap();
            assert!(failure.contains(expected), "{failure}");
        }
    };
    let source = Some(PlacementSource {
        plugin: "call-guard".into(),
        revision: 1,
    });
    let mut marked_step = builtin_graph();
    marked_step.steps[0].placed_by = source.clone();
    refused(marked_step, "step 'context_program' carries placed_by").await;
    let mut marked_hook = builtin_graph();
    marked_hook.hooks.push(HookAttachment {
        point: HookPoint::ToolCall,
        plugin: "call-guard".into(),
        mode: HookMode::Observe,
        function: None,
        placed_by: source,
    });
    refused(marked_hook, "hook at 'tool_call' carries placed_by").await;
    let mut twice = builtin_graph();
    twice.declined_placements = vec!["call-guard".into(), "call-guard".into()];
    refused(twice, "names 'call-guard' twice").await;
    let mut misnamed = builtin_graph();
    misnamed.declined_placements = vec!["Call Guard".into()];
    refused(misnamed, "declined_placements").await;
}

/// A new package revision that drops its declaration withdraws the
/// placement; a restart that changes nothing records nothing and keeps
/// when each outcome was first reached.
#[tokio::test(flavor = "multi_thread")]
async fn placements_follow_the_serving_revision_across_upgrades_and_restarts() {
    let fixture = fixture().await;
    let declaring = |version: &str| {
        fixture.package(
            "upgrade-step",
            version,
            "[[provides.slots]]\nname = \"upgrade_step\"\n[[graph.steps]]\nid = \"upgrade_step\"\nslot = \"context_program\"\nposition = \"before\"\n",
            "swage.provide.slot(\"upgrade_step\", (v) => v);",
        )
    };
    fixture.install(&declaring("1"), None).await;
    assert_eq!(fixture.placements().await.len(), 1);

    let silent = fixture.package(
        "upgrade-step",
        "2",
        "[[provides.slots]]\nname = \"upgrade_step\"\n",
        "swage.provide.slot(\"upgrade_step\", (v) => v);",
    );
    fixture
        .state
        .plugins
        .install(&silent, &[], None)
        .await
        .unwrap();
    assert!(fixture.placements().await.is_empty());
    assert!(
        !fixture
            .composed()
            .await
            .steps
            .iter()
            .any(|step| step.id == "upgrade_step")
    );
    let last = fixture.placement_events().await.pop().unwrap();
    assert_eq!(last.metadata["withdrawn"][0]["source"]["revision"], 1);

    fixture
        .state
        .plugins
        .install(&declaring("3"), &[], None)
        .await
        .unwrap();
    let placed = fixture.placements().await;
    assert_eq!(placed[0].source.revision, 3);
    assert_eq!(placed[0].outcome, PlacementOutcome::Placed);
    let recorded = fixture.placement_events().await.len();

    // A restart loads the plugins from storage before the graph.
    let plugins = Arc::new(crate::plugin::PluginService::new(
        fixture.storage.clone() as Arc<dyn Storage>,
        fixture.state.plugins.plugins_root().to_path_buf(),
    ));
    plugins.load().await.unwrap();
    let restarted = TurnGraphService::new(
        fixture.storage.clone() as Arc<dyn Storage>,
        fixture.storage.clone() as Arc<dyn TopicStore>,
        plugins,
    );
    restarted.load().await.unwrap();
    assert_eq!(restarted.list().await.unwrap().placements, placed);
    assert_eq!(fixture.placement_events().await.len(), recorded);
}

/// Reading the turn graph shows what the installed set makes of it and
/// records nothing; what next serves the graph records the change.
#[tokio::test(flavor = "multi_thread")]
async fn reading_the_graph_records_no_placement_change() {
    let fixture = fixture().await;
    let name = fixture
        .step_package("read-step", "read_step", "context_program", "before")
        .await;
    let read = fixture.state.turn_graph.list().await.unwrap();
    assert_eq!(read.placements.len(), 1);
    assert!(
        read.composed
            .steps
            .iter()
            .any(|step| step.id == "read_step")
    );
    assert!(fixture.placement_events().await.is_empty());

    fixture.state.turn_graph.served(None).await;
    assert_eq!(fixture.placement_events().await.len(), 1);

    fixture
        .state
        .plugins
        .set_enablement(&name, None, false, None)
        .await
        .unwrap();
    let read = fixture.state.turn_graph.list().await.unwrap();
    assert!(read.placements.is_empty());
    assert_eq!(fixture.placement_events().await.len(), 1);
    fixture.state.turn_graph.served(None).await;
    assert_eq!(fixture.placement_events().await.len(), 2);
}

/// A package that declares no placement leaves the served graph exactly as
/// the revision has it, and records nothing about placements.
#[tokio::test(flavor = "multi_thread")]
async fn a_package_that_declares_nothing_changes_nothing() {
    let fixture = fixture().await;
    let quiet = fixture.package(
        "quiet-slot",
        "1",
        "[[provides.slots]]\nname = \"quiet_step\"\n",
        "swage.provide.slot(\"quiet_step\", (v) => v);",
    );
    fixture.install(&quiet, None).await;
    let active = fixture.state.turn_graph.active();
    assert!(fixture.placements().await.is_empty());
    assert_eq!(fixture.composed().await, active.graph);
    assert_eq!(
        fixture
            .state
            .turn_graph
            .served(Some(fixture.general.id))
            .await
            .graph,
        active.graph
    );
    assert!(fixture.placement_events().await.is_empty());
}
