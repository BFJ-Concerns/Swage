//! A recovery export captured by an agent, which reads what it counts and
//! never the bundle that carries every stored secret.

use serde_json::json;

use super::super::tests::{context, resource_tool, sqlite_state_with_session};
use crate::secret::{CreateSecretRequest, MANAGED_BACKEND};

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_captures_an_export_and_reads_only_its_summary() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = sqlite_state_with_session().await;
    state
        .secret_manager
        .create_secret(CreateSecretRequest {
            name: "service-token".into(),
            material_kind: "api_key".into(),
            owner_kind: "operator".into(),
            backend_kind: MANAGED_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some("the-stored-value".into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    let tool = resource_tool("recovery_export");
    let context = context(&state, session_id);

    let captured = tool
        .execute(json!({"operation": "create_recovery_export"}), &context)
        .await
        .expect("an export is captured");
    assert_eq!(captured["secrets"], 1);
    assert!(
        !captured.to_string().contains("the-stored-value"),
        "{captured}"
    );

    let listed = tool
        .execute(json!({"operation": "list_recovery_exports"}), &context)
        .await
        .expect("a reading");
    assert_eq!(listed["exports"][0]["id"], captured["id"]);

    // The bundle is downloaded from Settings → Recovery, by the person.
    let download = state.recovery_exports.lock().await[0].bundle.clone();
    assert_eq!(
        download.secrets[0].managed_value.as_deref(),
        Some("the-stored-value")
    );
}
