use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use swage_protocol::client::question::QuestionSubject;

use super::*;
use crate::approval_subject::{ReviewedVersion, VersionReview};
use crate::context::{MockToolContext, ToolContext};
use crate::dispatch::{CallHookDecision, ToolCallHook, ToolDispatcher};
use crate::permission::{PermissionConfig, RequireApprovalEntry};
use crate::registry::ToolRegistry;

static LOOK: Operation = Operation {
    id: "look",
    grant: &Grant {
        name: "cupboard_list",
        aliases: &["cupboard"],
        named_only: false,
    },
    effect: CallEffect::Observe,
    concurrency: None,
    action: None,
};
static PUT: Operation = Operation {
    id: "put",
    grant: &Grant {
        name: "cupboard_store",
        aliases: &["cupboard"],
        named_only: false,
    },
    effect: CallEffect::Act,
    concurrency: None,
    action: Some("put"),
};
static LEND: Operation = Operation {
    id: "lend",
    grant: &Grant {
        name: "lend_for_owner",
        aliases: &[],
        named_only: true,
    },
    effect: CallEffect::StandIn,
    concurrency: None,
    action: Some("lend"),
};

const ACTIONS: &[&Operation] = &[&LOOK, &PUT, &LEND];

pub(super) const CUPBOARD: JoinedTool = JoinedTool {
    name: "cupboard",
    operations: ACTIONS,
    select: |args| {
        let action = args["action"].as_str()?;
        ACTIONS.iter().copied().find(|op| op.id == action)
    },
    adapt: |name, args| {
        (name == "cupboard_list" && args == &json!({})).then(|| json!({"action":"look"}))
    },
};

fn definition(ops: &[&Operation]) -> (String, Value) {
    let actions: Vec<_> = ops.iter().map(|op| op.id).collect();
    let schema = json!({
        "type": "object",
        "properties": {"action": {"enum": actions}},
        "required": ["action"]
    });
    (actions.join(", "), schema)
}

struct Cupboard;

impl Cupboard {
    fn contents(&self) -> Value {
        json!(["mug"])
    }
}

#[async_trait]
impl VersionReview for Cupboard {
    async fn inspect(
        &self,
        args: &Value,
        _: &dyn ToolContext,
    ) -> Result<Option<ReviewedVersion>, ToolError> {
        Ok((args["action"] == "look")
            .then(|| ReviewedVersion::new(&self.contents(), "One mug".into())))
    }
}

#[async_trait]
impl Tool for Cupboard {
    fn name(&self) -> &str {
        CUPBOARD.name
    }
    fn description(&self) -> &str {
        "look, put, lend"
    }
    fn parameters(&self) -> Value {
        definition(ACTIONS).1
    }
    fn describe_operations(&self, ops: &[&Operation]) -> Option<(String, Value)> {
        Some(definition(ops))
    }

    fn requires_device_execution(&self) -> bool {
        true
    }
    fn version_review(&self) -> Option<&dyn VersionReview> {
        Some(self)
    }

    async fn execute(&self, args: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        if let Some(version) = ctx.reviewed_version()
            && version != swage_core::canonical_json_hash(&self.contents())
        {
            return Err(ToolError::Refused {
                name: self.name().into(),
                reason: None,
            });
        }
        Ok(args)
    }
}

pub(crate) fn dispatcher(permissions: PermissionConfig) -> ToolDispatcher {
    let mut tools = ToolRegistry::new();
    tools.register_builtin(Arc::new(Cupboard)).unwrap();
    ToolDispatcher::new(
        Arc::new(tools),
        permissions,
        Default::default(),
        Default::default(),
        Default::default(),
        false,
    )
}

#[test]
fn only_the_read_operation_can_overlap_another_call() {
    let dispatcher = dispatcher(PermissionConfig::default());
    let may_overlap = |name: &str, arguments| {
        dispatcher
            .call_concurrency(&swage_core::ToolCall {
                call_id: "c".into(),
                name: name.into(),
                arguments,
            })
            .is_concurrent()
    };
    assert!(may_overlap("cupboard", json!({"action":"look"})));
    assert!(may_overlap("cupboard_list", json!({})));
    assert!(!may_overlap("cupboard", json!({"action":"put"})));
    assert!(!may_overlap("cupboard", json!({})));
}

#[test]
fn a_join_does_not_change_what_an_existing_pattern_denies() {
    use crate::permission::{check_permission, expands_name};
    use crate::run_access::RunAccess;
    use swage_protocol::client::resource::{Resource, ResourceItem, Standing};

    let tool = |name: &str| Resource::here(ResourceItem::Tool { name: name.into() });
    let mut rules = PermissionConfig {
        allow: vec!["cupboard".into()],
        deny: vec!["*board".into(), "*_list".into()],
        bundles: [("storage".into(), vec!["cupboard".into()])].into(),
        ..Default::default()
    };
    // The names carried into a bound, with no grant for standing in.
    assert_eq!(
        expands_name("storage", Some(&rules.bundles["storage"]), |_| false),
        ["cupboard_list", "cupboard_store"]
    );
    assert!(check_permission(&rules, "cupboard_list").is_err());
    assert!(check_permission(&rules, "cupboard_store").is_ok());
    assert!(check_permission(&rules, "lend_for_owner").is_err());

    let mut access = RunAccess {
        held: vec![tool("cupboard_list"), tool("cupboard_store")],
        refused: rules.deny.iter().map(|name| tool(name)).collect(),
        ..Default::default()
    };
    let store = tool("cupboard_store");
    assert_eq!(
        access.standing(&tool("cupboard_list")),
        Standing::CannotHave
    );
    assert_eq!(access.hand_on().standing(&store), Standing::Has);
    for entry in ["cupboard", "storage"] {
        rules.deny = vec![entry.into()];
        assert!(check_permission(&rules, "cupboard_store").is_err());
    }
    access.refused.push(tool("cupboard"));
    assert_eq!(access.hand_on().standing(&store), Standing::CannotHave);
}

#[tokio::test]
async fn a_bundle_can_give_just_the_old_read_and_a_hook_cannot_turn_it_into_a_write() {
    struct Change;
    #[async_trait]
    impl ToolCallHook for Change {
        async fn before_dispatch(
            &self,
            _: &str,
            _: Value,
            _: &dyn ToolContext,
        ) -> CallHookDecision {
            CallHookDecision::Continue(json!({"action":"put"}))
        }
    }
    let dispatch = dispatcher(PermissionConfig {
        allow: vec!["inventory".into()],
        bundles: [("inventory".into(), vec!["cupboard_list".into()])].into(),
        ..Default::default()
    });
    let ctx = MockToolContext::new("a", "s");
    let found = dispatch.discoverable_definitions().await;
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0]["parameters"]["properties"]["action"]["enum"],
        json!(["look"])
    );
    assert!(
        dispatch
            .discover_operation("cupboard", "put")
            .await
            .is_none()
    );
    let definition = &dispatch.tool_definitions()[0];
    assert_eq!(
        definition["parameters"]["properties"]["action"]["enum"],
        json!(["look"])
    );
    assert!(!definition["description"].as_str().unwrap().contains("put"));
    let offered = dispatch.offered();
    assert!(offered.is_offered("cupboard"));
    assert!(!offered.is_offered("cupboard_list"));
    assert!(offered.offers_grant("cupboard", "cupboard_list"));
    assert!(!offered.offers_grant("cupboard", "cupboard_store"));
    assert_eq!(
        dispatch
            .dispatch("cupboard_list", json!({}), &ctx, "a")
            .await
            .unwrap()
            .result,
        json!({"action":"look"})
    );
    let rewritten = dispatch.with_call_hook(Arc::new(Change));
    assert!(matches!(
        rewritten
            .dispatch("cupboard", json!({"action":"look"}), &ctx, "a")
            .await,
        Err(ToolError::PermissionDenied { .. })
    ));
}

#[tokio::test]
async fn only_the_named_work_waits_and_keeps_its_subject_and_timer() {
    let dispatch = dispatcher(PermissionConfig {
        allow: vec!["cupboard".into(), "*".into()],
        deny: vec!["cupboard_l*".into()],
        require_approval: vec![RequireApprovalEntry {
            tool_name: "cupboard_store".into(),
            timeout_secs: Some(17),
            ..Default::default()
        }],
        ..Default::default()
    });
    assert_eq!(
        dispatch.tool_definitions()[0]["parameters"]["properties"]["action"]["enum"],
        json!(["put"])
    );
    let ctx = MockToolContext::new("a", "s");
    for action in ["look", "lend"] {
        assert!(matches!(
            dispatch
                .dispatch("cupboard", json!({"action":action}), &ctx, "a")
                .await,
            Err(ToolError::PermissionDenied { .. })
        ));
    }
    let error = dispatch
        .dispatch("cupboard", json!({"action":"put"}), &ctx, "a")
        .await
        .unwrap_err();
    let ToolError::RequiresApproval { call } = error else {
        panic!("{error}")
    };
    assert_eq!(call.timeout_secs, Some(17));
    assert_eq!(
        call.subject,
        QuestionSubject::ToolCall {
            tool: "cupboard_store".into(),
            action: Some("put".into())
        }
    );
}

#[tokio::test]
async fn standing_in_requires_a_fresh_yes_even_when_questions_are_switched_off() {
    use crate::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};
    use swage_protocol::client::permission::PermissionPreset;

    let dispatch = dispatcher(PermissionConfig {
        allow: vec!["lend_for_owner".into()],
        ..Default::default()
    })
    .with_call_policy(TurnCallPolicy {
        session: SessionPolicy {
            preset: PermissionPreset::Unrestricted,
            ask_before_changes: false,
            sandbox_enabled: false,
            skip_questions: true,
            allow_unanswered_unattended: true,
        },
        attendance: TurnAttendance::Unattended,
        sandboxed: false,
    });
    let ctx = MockToolContext::new("a", "s");
    let args = json!({"action":"lend"});
    let error = dispatch
        .review_action("cupboard", &args, false, &ctx)
        .await
        .unwrap_err();
    let ToolError::RequiresApproval { call } = error else {
        panic!("{error}")
    };
    assert!(dispatch.asks_each_time(&call.subject, "cupboard", &args));
}

#[tokio::test]
async fn discovery_includes_a_requestable_operation_but_not_a_refused_or_named_only_one() {
    use crate::dispatch::ToolExecutionStrategy;
    use crate::run_access::RunAccess;
    use swage_protocol::client::resource::{Resource, ResourceItem};

    struct Access;

    #[async_trait]
    impl ToolExecutionStrategy for Access {
        async fn discovery_access(&self) -> Option<RunAccess> {
            Some(RunAccess {
                refused: vec![Resource::here(ResourceItem::Tool {
                    name: "cupboard_list".into(),
                })],
                ..Default::default()
            })
        }

        async fn execute(
            &self,
            _: &dyn Tool,
            _: &str,
            _: &Value,
            _: &dyn ToolContext,
        ) -> Result<Value, ToolError> {
            panic!("reading help must not run a tool")
        }
    }

    let view = dispatcher(PermissionConfig {
        allow: vec!["cupboard_list".into()],
        ..Default::default()
    })
    .with_execution_strategy(Arc::new(Access));
    let found = view.discoverable_definitions().await;
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0]["parameters"]["properties"]["action"]["enum"],
        json!(["put"])
    );
    assert!(view.discover_operation("cupboard", "put").await.is_some());
    for other in ["look", "lend"] {
        assert!(view.discover_operation("cupboard", other).await.is_none());
    }
}
