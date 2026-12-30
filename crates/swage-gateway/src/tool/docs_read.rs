//! Reading the platform's own documentation from a turn.
//!
//! The documents are the gateway's compiled-in set (`crate::shipped_docs`),
//! so an agent reads how Swage behaves from the gateway it runs on, whatever
//! its working directory. A document longer than the tool's output limit
//! pages by byte offset, the same shape `url_fetch` uses.

use super::reference_read::ReferenceReadTool;
use serde_json::{Value, json};
use swage_core::ToolError;

use crate::shipped_docs;
use crate::tool::Tool;
use crate::tool::output_window::text_page;

impl ReferenceReadTool {
    pub(super) fn document(&self, params: &Value) -> Result<Value, ToolError> {
        let name = params
            .get("reference")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let Some(name) = name else {
            return Ok(json!({
                "documents": shipped_docs::list().documents,
            }));
        };

        let document =
            shipped_docs::find_by_name(name).ok_or_else(|| ToolError::InvalidParameters {
                name: self.name().to_owned(),
                message: super::reading_definitions::no_such_document(
                    name,
                    shipped_docs::document_names(),
                ),
            })?;
        let summary = shipped_docs::summary(document);

        let mut value = text_page(
            document.contents,
            self.max_output_bytes,
            self.name(),
            params,
            json!({"reference": name}),
        )?;
        let object = value
            .as_object_mut()
            .expect("text_page always returns an object");
        object.insert("name".to_owned(), json!(summary.name));
        object.insert("title".to_owned(), json!(summary.title));
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_tool::context::MockToolContext;

    fn context() -> MockToolContext {
        MockToolContext::new("gateway", uuid::Uuid::new_v4().to_string())
    }

    #[tokio::test]
    async fn without_a_name_the_tool_lists_every_document() {
        let output = ReferenceReadTool {
            max_output_bytes: 1 << 20,
        }
        .execute(json!({}), &context())
        .await
        .expect("listing");
        let documents = output["documents"].as_array().expect("documents array");
        assert_eq!(documents.len(), shipped_docs::SHIPPED_DOCUMENTS.len());
        assert!(
            documents
                .iter()
                .any(|entry| entry["name"] == "agents-and-permissions"
                    && entry["title"] == "Agents and permissions")
        );
    }

    #[tokio::test]
    async fn a_named_document_is_returned_whole_when_it_fits() {
        let output = ReferenceReadTool {
            max_output_bytes: 1 << 20,
        }
        .execute(json!({ "reference": "first-session" }), &context())
        .await
        .expect("document");
        assert_eq!(output["name"], "first-session");
        assert_eq!(output["title"], "First session");
        assert_eq!(
            output["output"].as_str().expect("output text"),
            shipped_docs::find_by_name("first-session")
                .expect("shipped")
                .contents
        );
        assert!(output.get("follow_up").is_none());
    }

    #[tokio::test]
    async fn a_long_document_pages_with_a_follow_up_naming_this_tool() {
        let tool = ReferenceReadTool {
            max_output_bytes: 512,
        };
        let first = tool
            .execute(
                json!({ "reference": "workflow-engine", "max_output_bytes": 128 }),
                &context(),
            )
            .await
            .expect("first page");
        assert_eq!(first["truncated"], true);
        assert_eq!(first["follow_up"]["tool"], "reference_read");
        assert_eq!(
            first["follow_up"]["arguments"]["reference"],
            "workflow-engine"
        );
        let next = first["follow_up"]["arguments"]["offset_bytes"]
            .as_u64()
            .expect("next offset");
        assert!(next > 0 && next <= 128);
        assert_eq!(first["follow_up"]["arguments"]["max_output_bytes"], 128);

        let second = tool
            .execute(
                json!({ "reference": "workflow-engine", "offset_bytes": next }),
                &context(),
            )
            .await
            .expect("second page");
        let whole = shipped_docs::find_by_name("workflow-engine")
            .expect("shipped")
            .contents;
        assert!(whole[next as usize..].starts_with(second["output"].as_str().expect("text")));
    }

    #[tokio::test]
    async fn an_unknown_name_names_the_documents_that_exist() {
        let error = ReferenceReadTool {
            max_output_bytes: 1 << 20,
        }
        .execute(json!({ "reference": "nope" }), &context())
        .await
        .expect_err("unknown document");
        let ToolError::InvalidParameters { message, .. } = error else {
            panic!("expected a refusal of the document name, got {error}");
        };
        assert!(message.contains("nope"), "{message}");
        for name in shipped_docs::document_names() {
            assert!(message.contains(name), "missing {name} in {message}");
        }
    }
}
