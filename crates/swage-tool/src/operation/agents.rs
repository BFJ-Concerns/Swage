//! A definition can be edited only through its own grant. Choosing an
//! agent for another topic always uses the former topic operation.
use super::{Grant, JoinedTool, Operation};
use crate::session_policy::CallEffect::{self, Act, Admit, Observe};
use serde_json::Value;

const DEFINITIONS: Grant = Grant {
    name: "agent_definition",
    aliases: &[],
    named_only: false,
};
const TOPIC: Grant = Grant {
    name: "topic",
    aliases: &[],
    named_only: false,
};

const fn definition(action: &'static str, effect: CallEffect) -> Operation {
    Operation {
        id: action,
        grant: &DEFINITIONS,
        effect,
        concurrency: None,
        action: Some(action),
    }
}

const fn topic(action: &'static str, effect: CallEffect) -> Operation {
    Operation {
        id: action,
        grant: &TOPIC,
        effect,
        concurrency: None,
        action: Some(action),
    }
}

static LIST_TOPIC: Operation = topic("list_topic_agent_definitions", Observe);
static LIST_GLOBAL: Operation = topic("list_general_agent_definitions", Observe);
static CHOOSE: Operation = topic("set_default_agent", Admit);
const OPERATIONS: &[&Operation] = &[
    &definition("create", Act),
    &definition("update", Act),
    &definition("delete", Act),
    &definition("list", Observe),
    &definition("set_default", Admit),
    &definition("clear_default", Admit),
    &LIST_TOPIC,
    &LIST_GLOBAL,
    &CHOOSE,
];

// Only the dispatcher sets this for an unqualified choice. A caller
// holding both keeps the subject of the original agent_definition call.
pub const VIA_TOPIC: &str = "_via_topic";
pub(crate) fn bind_grant(name: &str, args: &mut Value, held: impl Fn(&str) -> bool) {
    if name == DEFINITIONS.name
        && let Some(fields) = args.as_object_mut()
    {
        fields.remove(VIA_TOPIC);
        if !held(DEFINITIONS.name)
            && held(TOPIC.name)
            && matches!(
                fields.get("action").and_then(Value::as_str),
                Some("list" | "set_default" | "clear_default")
            )
        {
            fields.insert(VIA_TOPIC.into(), Value::Bool(true));
        }
    }
}

fn select(args: &Value) -> Option<&'static Operation> {
    let action = args["action"].as_str()?;
    if args.get("topic").is_some() || args[VIA_TOPIC] == true {
        return match action {
            "list" if args["scope"] == "global" => Some(&LIST_GLOBAL),
            "list" => Some(&LIST_TOPIC),
            "set_default" | "clear_default" => Some(&CHOOSE),
            _ => None,
        };
    }
    OPERATIONS
        .iter()
        .copied()
        .find(|op| op.grant == &DEFINITIONS && op.id == action)
}

pub(super) const TOOLS: &[JoinedTool] = &[JoinedTool {
    name: DEFINITIONS.name,
    operations: OPERATIONS,
    select,
    // The original topic routes still serve saved calls, including
    // explain, the original catalogue and the installation choice.
    adapt: |_, _| None,
}];
