//! A change followed by a reading of the item it created.

use serde_json::json;
use swage_protocol::client::routes::routes;
use swage_tool::{session_policy::CallEffect, tool::Tool, validation::validate_tool_schema};

use super::*;
use crate::tool::resource::{ResourceTool, conversation::CONVERSATION, tests};

const EXAMPLE: &[Reading] = &[
    Reading {
        operation: "create_conversation",
        summary: Some("Example creation"),
        present: Presentation::Change(&Identity),
    },
    Reading {
        operation: "get_conversation",
        summary: Some("Example identity view"),
        present: Presentation::Read(&Identity),
    },
];

struct Identity;

#[async_trait]
impl Receipt for Identity {
    async fn changed(&self, answer: Answer<'_>) -> Value {
        let id = &answer.value["id"];
        json!({
            "id": id,
            "follow_up": {
                "tool": answer.caller.tool,
                "arguments": {
                    "operation": "get_conversation",
                    "path": {"id": id},
                    "view": {"agent": true}
                }
            }
        })
    }
}

#[async_trait]
impl View for Identity {
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"agent": {"type": "boolean"}},
            "additionalProperties": false
        })
    }

    async fn read(
        &self,
        answer: Answer<'_>,
        _: &Call,
        view: Option<&Value>,
    ) -> Result<Value, ToolError> {
        let id = &answer.value["id"];
        let mut result = json!({"id": id, "own": id == answer.context.session_id()});
        if view.is_some_and(|view| view["agent"] == true) {
            result["agent"] = answer.value["agent_id"].clone();
        }
        Ok(result)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_can_offer_a_reading_but_cannot_be_continued_as_one() {
    let tool = ResourceTool::with_readings(&CONVERSATION, &routes(), EXAMPLE);
    let (state, session) = tests::sqlite_state_with_session().await;
    let context = tests::context(&state, session);
    let accepts =
        |args: &Value| validate_tool_schema(tool.name(), &tool.parameters(), args).is_ok();
    let invalid = json!({"operation":"create_conversation", "view":{"agent":true}});
    assert!(!accepts(&invalid));
    assert!(tool.execute(invalid, &context).await.is_err());

    let created = tool
        .execute(json!({"operation":"create_conversation"}), &context)
        .await
        .unwrap();
    let next = &created["follow_up"]["arguments"];
    assert!(accepts(next));
    assert_eq!(tool.effect(next), CallEffect::Observe);
    let read = tool.execute(next.clone(), &context).await.unwrap();
    assert_eq!(read["id"], created["id"]);
    assert_eq!(read["own"], false);
    assert!(read["agent"].is_string());
}
