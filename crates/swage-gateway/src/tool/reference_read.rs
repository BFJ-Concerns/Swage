//! One entry point for text kept by Swage. Classification is shared with
//! dispatch. The individual readers still establish access to their target.
use async_trait::async_trait;
use serde_json::Value;
use swage_core::ToolError;
use swage_tool::{
    context::ToolContext,
    operation::{self, Operation},
    session_policy::CallEffect,
    tool::{AboutOtherTools, Tool, ToolDisplayHints},
};

use super::reading_definitions::{self as wording, Grant, REFERENCE_READ};

pub struct ReferenceReadTool {
    pub max_output_bytes: usize,
}

#[async_trait]
impl Tool for ReferenceReadTool {
    fn name(&self) -> &str {
        REFERENCE_READ
    }

    fn description(&self) -> &str {
        &wording::full(self.name()).0
    }

    fn parameters(&self) -> Value {
        wording::full(self.name()).1.clone()
    }

    fn describe_operations(&self, ops: &[&Operation]) -> Option<(String, Value)> {
        wording::project(self.name(), ops)
    }

    fn about_other_tools(&self) -> &[AboutOtherTools] {
        &[AboutOtherTools {
            tools: &["file_read"],
            text: wording::READ_ABOUT_FILE_READ,
        }]
    }

    fn continuation_fields(&self) -> &[&str] {
        &["follow_up"]
    }

    fn effect(&self, _: &Value) -> CallEffect {
        CallEffect::Observe
    }

    fn display_hints(&self) -> ToolDisplayHints {
        ToolDisplayHints {
            summary_param: Some("reference"),
        }
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let key = operation::permission_name(self.name(), &params)?;
        match Grant::named(key) {
            Some(Grant::Documents) => self.document(&params),
            Some(Grant::Materials) => self.material(&params, ctx).await,
            Some(Grant::Results) => self.stored_result(&params, ctx).await,
            _ => unreachable!("the reference reader has only three grants"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        test_support::sqlite_state_with_session,
        tool::{ToolDispatcher, knowledge::KnowledgeSearchTool},
        tool_executor::GatewayToolContext,
    };
    use serde_json::json;
    use std::sync::Arc;
    use swage_protocol::client::question::QuestionSubject;
    use swage_tool::{
        context::MockToolContext,
        permission::{PermissionConfig, RequireApprovalEntry},
    };

    fn dispatcher(allow: &[&str], ask: &[&str]) -> Arc<ToolDispatcher> {
        let all = ToolDispatcher::allow_all(vec![
            Arc::new(ReferenceReadTool {
                max_output_bytes: 512,
            }) as Arc<dyn Tool>,
            Arc::new(KnowledgeSearchTool),
        ]);
        Arc::new(ToolDispatcher::new(
            Arc::clone(all.registry()),
            PermissionConfig {
                allow: allow.iter().map(|name| name.to_string()).collect(),
                require_approval: ask
                    .iter()
                    .map(|name| RequireApprovalEntry {
                        tool_name: name.to_string(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            },
            Default::default(),
            Default::default(),
            Default::default(),
            false,
        ))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_research_writer_and_a_cards_only_agent_can_each_search_only_their_part() {
        let (state, session) = sqlite_state_with_session().await;
        let base = MockToolContext::new("gateway", session.to_string());
        for grant in ["knowledge_search", "knowledge_orient"] {
            let d = dispatcher(&[grant], &[]);
            let ctx = GatewayToolContext::new(
                &base,
                tokio::sync::mpsc::unbounded_channel().0,
                state.storage.clone(),
            )
            .with_app_state(Some(state.clone()))
            .with_session_dispatcher(Some(d.clone()));
            let defs = d.tool_definitions();
            assert_eq!(defs.len(), 1);
            assert_eq!(defs[0]["name"], "knowledge_search");
            let schema = &defs[0]["parameters"];
            if grant == "knowledge_search" {
                assert_eq!(schema["required"], json!(["query"]));
                assert!(schema["properties"].get("search_in").is_none());
            } else {
                assert_eq!(schema["properties"]["search_in"]["enum"], json!(["cards"]));
            }
            for (tool, args, cards) in [
                ("knowledge_search", json!({"query":"rain"}), false),
                (
                    "knowledge_search",
                    json!({"search_in":"cards","query":"rain"}),
                    true,
                ),
                ("knowledge_orient", json!({}), true),
            ] {
                let result = d.dispatch(tool, args, &ctx, "gateway").await;
                if cards == (grant == "knowledge_orient") {
                    let value = result.unwrap().result;
                    assert_eq!(value.get("cards").is_some(), cards);
                    assert_eq!(value.get("results").is_some(), !cards);
                } else {
                    assert!(matches!(result, Err(ToolError::PermissionDenied { .. })));
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn evidence_matches_the_kept_text_and_returns_a_literal_excerpt() {
        use crate::tool::knowledge::KnowledgeRecordTool;

        let root = tempfile::tempdir().unwrap();
        let (mut state, session) = sqlite_state_with_session().await;
        state.config_root = root.path().to_owned();
        let base = MockToolContext::new("gateway", session.to_string());
        let ctx = GatewayToolContext::new(
            &base,
            tokio::sync::mpsc::unbounded_channel().0,
            state.storage.clone(),
        )
        .with_app_state(Some(state));
        let long = format!("rain {}sun", "cloud ".repeat(50));
        for (source, text) in [("weather", long.as_str()), ("rainfall", "rain")] {
            KnowledgeRecordTool
                .execute(
                    json!({
                        "url": format!("https://example.test/{source}"),
                        "content": format!("{source} report: {text} and hail"),
                        "extracted_text": text,
                    }),
                    &ctx,
                )
                .await
                .unwrap();
        }

        for grants in [
            &["knowledge_search"][..],
            &["knowledge_search", "knowledge_orient"],
        ] {
            let d = dispatcher(grants, &[]);
            let context = ctx.clone().with_session_dispatcher(Some(d.clone()));
            let search = async |query: &str| {
                d.dispatch(
                    "knowledge_search",
                    json!({"query": query}),
                    &context,
                    "gateway",
                )
                .await
                .unwrap()
                .result
            };
            let found = search("rain sun").await;
            let hits = found["results"].as_array().unwrap();
            assert_eq!(hits.len(), 1);
            let hit = &hits[0];
            assert_eq!(hit["source"], "https://example.test/weather");
            let excerpt = hit["passage"].as_str().unwrap();
            assert!(long.contains(excerpt));
            assert!(excerpt.contains("rain") || excerpt.contains("sun"));
            assert!(excerpt.len() < long.len());
            assert_eq!(hit["citable"], false);
            assert!(
                search("sun").await["results"][0]["passage"]
                    .as_str()
                    .unwrap()
                    .contains("sun")
            );
            assert_eq!(
                search("rain fog").await["results"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
            assert_eq!(search("hail").await["results"], json!([]));
        }
    }

    #[tokio::test]
    async fn old_documents_continue_by_reference_without_enabling_other_reads() {
        let ctx = MockToolContext::new("gateway", "session");
        let d = dispatcher(&["docs_read"], &[]);
        let defs = d.tool_definitions();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0]["name"], "reference_read");
        let first = d
            .dispatch(
                "docs_read",
                json!({"name":"first-session","max_output_bytes":32}),
                &ctx,
                "gateway",
            )
            .await
            .unwrap()
            .result;
        let next = &first["follow_up"];
        let second = d
            .dispatch(
                next["tool"].as_str().unwrap(),
                next["arguments"].clone(),
                &ctx,
                "gateway",
            )
            .await
            .unwrap()
            .result;
        let text = format!(
            "{}{}",
            first["output"].as_str().unwrap(),
            second["output"].as_str().unwrap()
        );
        assert!(
            crate::shipped_docs::find_by_name("first-session")
                .unwrap()
                .contents
                .starts_with(&text)
        );
        for reference in [json!(uuid::Uuid::new_v4()), json!("tool_call:1")] {
            assert!(matches!(
                d.dispatch(
                    "reference_read",
                    json!({"reference":reference}),
                    &ctx,
                    "gateway"
                )
                .await,
                Err(ToolError::PermissionDenied { .. })
            ));
        }
        for grant in ["tool_result_read", "material_read"] {
            let d = dispatcher(&[grant], &[]);
            assert_eq!(
                d.tool_definitions()[0]["parameters"]["required"],
                json!(["reference"])
            );
            assert!(matches!(
                d.dispatch("reference_read", json!({}), &ctx, "gateway")
                    .await,
                Err(ToolError::PermissionDenied { .. })
            ));
        }
    }

    #[tokio::test]
    async fn a_question_keeps_the_grant_for_the_reference_or_search_chosen() {
        let ctx = MockToolContext::new("gateway", "session");
        let d = dispatcher(
            &["*"],
            &["material_read", "tool_result_read", "knowledge_orient"],
        );
        let id = uuid::Uuid::new_v4();
        for (name, args, grant) in [
            ("reference_read", json!({"reference":id}), "material_read"),
            ("material_read", json!({"id":id}), "material_read"),
            (
                "reference_read",
                json!({"reference":"tool_call:1"}),
                "tool_result_read",
            ),
            ("knowledge_search", json!({}), "knowledge_orient"),
        ] {
            let ToolError::RequiresApproval { call } =
                d.dispatch(name, args, &ctx, "gateway").await.unwrap_err()
            else {
                panic!("approval needed for {grant}")
            };
            assert_eq!(
                call.subject,
                QuestionSubject::ToolCall {
                    tool: grant.to_owned(),
                    action: None
                }
            );
        }
        assert!(matches!(
            d.review_subject("material_read", &json!({"id":"first-session"}), &ctx)
                .await,
            Err(ToolError::InvalidParameters { .. })
        ));
        assert!(
            d.dispatch(
                "material_read",
                json!({"id":"first-session"}),
                &ctx,
                "gateway"
            )
            .await
            .is_err()
        );
    }
}
