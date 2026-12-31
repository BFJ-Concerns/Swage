use swage_storage::store::{AuditStore, SessionStore, TopicStore};

use super::*;

use crate::test_support::PendingProvider;

/// A branch from the succession step is a shadow only where the
/// experimentation seam draws it: off for the location, or off altogether,
/// the path stays single; forced to the shadow variant, the branch runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_shadow_branch_is_absent_where_experimentation_is_off_for_its_location() {
    use swage_protocol::client::turn_graph::{
        StepFiller, TurnBranch, TurnGraph, TurnSlot, TurnStep,
    };
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("general scope");
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .expect("session");
    let root = tempfile::tempdir().expect("gateway root");
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(PendingProvider),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    state.turn_graph.load().await.expect("revision 0");
    let mut graph = TurnGraph::shipped();
    // No plugin is installed here: use the kernel's fillers on the live
    // path, and shadow its summariser in the branch.
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    graph.branches.push(TurnBranch {
        id: "trial".into(),
        from: TurnSlot::Succession.as_str().into(),
        steps: vec![TurnStep {
            id: "trial-succession".into(),
            position: swage_protocol::client::turn_graph::StepPosition::Body,
            slot: TurnSlot::Succession,
            filler: StepFiller::Builtin,
            placed_by: None,
        }],
    });
    let proposed = state
        .turn_graph
        .propose(graph.clone(), None)
        .await
        .expect("proposed");
    assert_eq!(
        proposed.activation,
        swage_protocol::client::turn_graph::RevisionActivation::Active
    );
    let context = crate::plugin::slot::slot_context(
        Some(session.id),
        "agent-a",
        std::path::Path::new("/work"),
    );

    let mut off = swage_config::ResolvedConfig::default();
    off.experimentation.enabled = false;
    let shadows = super::succession_shadows(
        &state,
        &graph,
        &off,
        session.id,
        Uuid::new_v4(),
        &context,
        Some(topic.id),
    )
    .await;
    assert!(
        shadows.is_empty(),
        "experimentation off keeps the path single"
    );

    let mut location_off = swage_config::ResolvedConfig::default();
    location_off.experimentation.locations.insert(
        "turn_graph.trial".into(),
        swage_config::model::ExperimentLocationConfig {
            enabled: false,
            forced_variant: None,
        },
    );
    let shadows = super::succession_shadows(
        &state,
        &graph,
        &location_off,
        session.id,
        Uuid::new_v4(),
        &context,
        Some(topic.id),
    )
    .await;
    assert!(
        shadows.is_empty(),
        "experimentation off for the branch's location keeps the path single"
    );

    let mut forced = swage_config::ResolvedConfig::default();
    forced.experimentation.locations.insert(
        "turn_graph.trial".into(),
        swage_config::model::ExperimentLocationConfig {
            enabled: true,
            forced_variant: Some("shadow".into()),
        },
    );
    // A fresh session: the draws above recorded "live" for the first one.
    let second = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .expect("second session");
    let shadows = super::succession_shadows(
        &state,
        &graph,
        &forced,
        second.id,
        Uuid::new_v4(),
        &context,
        Some(topic.id),
    )
    .await;
    assert_eq!(shadows.len(), 1, "the forced variant draws the shadow");
    assert_eq!(shadows[0].branch, "trial");
}

/// A plugin declaring itself a variant of a slot's function is drawn in
/// the named filler's place through the experimentation seam: off, the
/// named filler serves; forced, the variant does; and the draw is recorded.
#[tokio::test(flavor = "multi_thread")]
async fn an_installed_variant_of_a_slot_shadows_the_named_filler_through_the_draw() {
    use swage_protocol::client::turn_graph::StepFiller;
    let dir = tempfile::tempdir().expect("plugins root");
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("general scope");
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .expect("session");
    // The state's plugin service installs under `<root>/plugins`; the
    // packages are written beside it.
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(PendingProvider),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        dir.path().to_path_buf(),
    );
    let write = |name: &str, variant_of: &str| {
        let root = dir.path().join("packages").join(name);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("plugin.toml"),
            format!(
                "name = \"{name}\"\nversion = \"1\"\ndescription = \"A {name}.\"\nscript = \"plugin.js\"\ngrants = [\"model\"]\n{variant_of}\n[[provides.slots]]\nname = \"succession\"\n"
            ),
        )
        .unwrap();
        std::fs::write(
            root.join("plugin.js"),
            format!(r#"swage.provide.slot("succession", (input) => ({{ summary: "{name}" }}));"#),
        )
        .unwrap();
        root
    };
    for (name, variant_of) in [("base", ""), ("alt", "variant_of = [\"slot.succession\"]")] {
        state
            .plugins
            .install(&write(name, variant_of), &[], None)
            .await
            .expect("installs");
        state
            .plugins
            .set_enablement(name, None, true, None)
            .await
            .expect("enables");
    }
    let named = StepFiller::Plugin {
        name: "base".into(),
    };
    let context_for = |session: Uuid| {
        crate::plugin::slot::slot_context(Some(session), "agent-a", std::path::Path::new("/work"))
    };
    let fresh_session = || {
        let storage = Arc::clone(&storage);
        async move {
            storage
                .create_session(swage_storage::fixtures::new_session(topic.id))
                .await
                .expect("session")
                .id
        }
    };
    let draws_for = |session: Uuid| {
        let storage = Arc::clone(&storage);
        async move {
            storage
                .list_audit_events_filtered(swage_storage::AuditEventFilter {
                    session_id: Some(session),
                    entity_kind: Some("experiment_location".to_owned()),
                    entity_id: Some("slot.succession".to_owned()),
                    event_kind: Some("variant_selected".to_owned()),
                    ..Default::default()
                })
                .await
                .expect("draws")
        }
    };
    let forcing = |variant: &str| {
        let mut config = swage_config::ResolvedConfig::default();
        config.experimentation.locations.insert(
            "slot.succession".into(),
            swage_config::model::ExperimentLocationConfig {
                enabled: true,
                forced_variant: Some(variant.into()),
            },
        );
        config
    };

    // Off: the named filler serves, and the decision is on the record.
    let mut off = swage_config::ResolvedConfig::default();
    off.experimentation.enabled = false;
    let (summariser, fallback) = super::summariser_for(
        &state,
        &off.experimentation,
        &named,
        &context_for(session.id),
        Some(topic.id),
        session.id,
        Some(Uuid::new_v4()),
    )
    .await;
    assert_eq!(summariser.describe(), "plugin base");
    assert_eq!(fallback, None);
    assert_eq!(summariser.served_as(), "plugin base", "nothing on trial");
    let draws = draws_for(session.id).await;
    assert_eq!(draws.len(), 1, "off is a recorded decision");
    assert_eq!(draws[0].metadata["variant"], "base");
    assert_eq!(draws[0].metadata["reason"], "disabled");

    // Forced: the installed variant shadows the named filler.
    let forced = forcing("alt");
    let second = fresh_session().await;
    let (summariser, fallback) = super::summariser_for(
        &state,
        &forced.experimentation,
        &named,
        &context_for(second),
        Some(topic.id),
        second,
        Some(Uuid::new_v4()),
    )
    .await;
    assert_eq!(summariser.describe(), "plugin alt");
    assert_eq!(fallback, None);
    assert_eq!(draws_for(second).await[0].metadata["variant"], "alt");

    // The session's recorded choice outlives the variant's enablement: once
    // the variant is disabled, the named filler serves and the turn says
    // why.
    state
        .plugins
        .set_enablement("alt", None, false, None)
        .await
        .expect("disables");
    let (summariser, fallback) = super::summariser_for(
        &state,
        &forced.experimentation,
        &named,
        &context_for(second),
        Some(topic.id),
        second,
        Some(Uuid::new_v4()),
    )
    .await;
    assert_eq!(summariser.describe(), "plugin base");
    // The person is told of the location, never of the choice drawn there.
    assert_eq!(summariser.served_as(), "the plugin serving slot.succession");
    assert!(
        fallback.as_deref().is_some_and(|reason| {
            reason.contains("recorded choice at slot.succession") && !reason.contains("'alt'")
        }),
        "{fallback:?}"
    );

    // A disabled variant is no candidate for the seam: with a second
    // variant beside it, pinning that one serves it, and pinning the
    // disabled one is a draw the seam refuses, the named filler serving.
    state
        .plugins
        .install(
            &write("alt2", "variant_of = [\"slot.succession\"]"),
            &[],
            None,
        )
        .await
        .expect("installs");
    state
        .plugins
        .set_enablement("alt2", None, true, None)
        .await
        .expect("enables");
    let third = fresh_session().await;
    let (summariser, fallback) = super::summariser_for(
        &state,
        &forcing("alt2").experimentation,
        &named,
        &context_for(third),
        Some(topic.id),
        third,
        Some(Uuid::new_v4()),
    )
    .await;
    assert_eq!(summariser.describe(), "plugin alt2");
    assert_eq!(fallback, None);
    let fourth = fresh_session().await;
    let (summariser, fallback) = super::summariser_for(
        &state,
        &forced.experimentation,
        &named,
        &context_for(fourth),
        Some(topic.id),
        fourth,
        Some(Uuid::new_v4()),
    )
    .await;
    assert_eq!(summariser.describe(), "plugin base");
    assert!(
        fallback
            .as_deref()
            .is_some_and(|reason| reason.contains("could not be drawn") && reason.contains("alt")),
        "{fallback:?}"
    );
    assert!(
        draws_for(fourth).await.is_empty(),
        "a refused draw records no choice; the turn's record carries the refusal"
    );

    // No candidates at all is a default-only decision, recorded like any
    // other.
    state
        .plugins
        .set_enablement("alt2", None, false, None)
        .await
        .expect("disables");
    let fifth = fresh_session().await;
    let (summariser, fallback) = super::summariser_for(
        &state,
        &swage_config::ResolvedConfig::default().experimentation,
        &named,
        &context_for(fifth),
        Some(topic.id),
        fifth,
        Some(Uuid::new_v4()),
    )
    .await;
    assert_eq!(summariser.describe(), "plugin base");
    assert_eq!(fallback, None);
    let draws = draws_for(fifth).await;
    assert_eq!(draws.len(), 1);
    assert_eq!(draws[0].metadata["reason"], "default_only");
}
