//! Secrets stored, rotated, revoked and restored by an agent: only a
//! managed secret whose value it gives, owned as an agent's, and never
//! where an environment or file secret is read from.

use serde_json::{Value, json};

use super::super::tests::{changes_by, context, resource_tool, sqlite_state_with_session};
use crate::secret::{AGENT_OWNER, CreateSecretRequest, FILE_BACKEND, MANAGED_BACKEND};

fn creation(backend_kind: &str, owner_kind: &str) -> Value {
    let (value, external_reference) = if backend_kind == MANAGED_BACKEND {
        (json!("a-value-the-agent-gives"), Value::Null)
    } else {
        (Value::Null, json!("/etc/hostname"))
    };
    json!({
        "operation": "create_secret",
        "body": {
            "name": "service-token",
            "material_kind": "api_key",
            "owner_kind": owner_kind,
            "backend_kind": backend_kind,
            "scope_kind": "global",
            "scope_id": null,
            "value": value,
            "external_reference": external_reference,
        },
    })
}

#[test]
fn no_wildcard_grants_the_secrets() {
    assert!(swage_tool::permission::EXPLICIT_GRANT_TOOLS.contains(&"secret"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_an_agent_stores_is_its_own_and_recorded_against_its_session() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = sqlite_state_with_session().await;
    let tool = resource_tool("secret");
    let context = context(&state, session_id);

    let stored = tool
        .execute(creation(MANAGED_BACKEND, AGENT_OWNER), &context)
        .await
        .expect("a managed secret the agent owns is stored");
    assert_eq!(stored["owner_kind"], AGENT_OWNER);
    let id = stored["id"].as_str().expect("an id").to_owned();

    for operation in ["revoke_secret", "restore_secret"] {
        tool.execute(
            json!({"operation": operation, "path": {"id": id}}),
            &context,
        )
        .await
        .unwrap_or_else(|error| panic!("{operation}: {error}"));
    }
    let rotated = tool
        .execute(
            json!({"operation": "rotate_secret", "path": {"id": id}, "body": {"value": "a-new-value"}}),
            &context,
        )
        .await
        .expect("the agent rotates a managed secret by its value");
    assert_eq!(rotated["status"], "active");

    let recorded: Vec<_> = changes_by(&state, "secret")
        .await
        .into_iter()
        .map(|event| {
            assert_eq!(event.session_id, Some(session_id), "{event:?}");
            event.event_kind
        })
        .collect();
    for kind in ["created", "revoked", "restored", "rotated"] {
        assert!(
            recorded.iter().any(|event| event == kind),
            "{kind}: {recorded:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_store_a_secret_it_does_not_give_or_own() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = sqlite_state_with_session().await;
    let tool = resource_tool("secret");
    let context = context(&state, session_id);

    for (backend_kind, owner_kind, expected) in [
        (FILE_BACKEND, AGENT_OWNER, "person's to register"),
        ("env", AGENT_OWNER, "person's to register"),
        (MANAGED_BACKEND, "operator", "`owner_kind` \"agent\""),
    ] {
        let refused = tool
            .execute(creation(backend_kind, owner_kind), &context)
            .await
            .expect_err("refused");
        assert!(refused.to_string().contains(expected), "{refused}");
    }
    assert!(
        state
            .secret_manager
            .list_secrets()
            .await
            .unwrap()
            .secrets
            .is_empty(),
        "nothing was stored"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_does_not_change_where_a_secret_is_read_from() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = sqlite_state_with_session().await;
    let tool = resource_tool("secret");
    let context = context(&state, session_id);
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), "the-persons-token").unwrap();
    let persons = state
        .secret_manager
        .create_secret(CreateSecretRequest {
            name: "persons-token".into(),
            material_kind: "api_key".into(),
            owner_kind: "operator".into(),
            backend_kind: FILE_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: None,
            external_reference: Some(file.path().display().to_string()),
        })
        .await
        .unwrap();

    for body in [
        json!({"external_reference": "/etc/hostname"}),
        json!({"value": "a-value-the-agent-gives"}),
    ] {
        let refused = tool
            .execute(
                json!({"operation": "rotate_secret", "path": {"id": persons.id}, "body": body}),
                &context,
            )
            .await
            .expect_err("a file secret is the person's to change");
        assert!(
            refused.to_string().contains("person's to change"),
            "{refused}"
        );
    }
    let kept = state.secret_manager.get_secret(persons.id).await.unwrap();
    assert_eq!(
        kept.external_reference.as_deref(),
        Some(file.path().display().to_string().as_str())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_an_agent_stored_is_the_persons_once_the_person_replaces_its_value() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = sqlite_state_with_session().await;
    let tool = resource_tool("secret");
    let context = context(&state, session_id);
    let stored = tool
        .execute(creation(MANAGED_BACKEND, AGENT_OWNER), &context)
        .await
        .expect("stored");
    let id: uuid::Uuid = stored["id"].as_str().unwrap().parse().unwrap();

    // An agent's own new value keeps it the agent's.
    tool.execute(
        json!({"operation": "rotate_secret", "path": {"id": id}, "body": {"value": "another-agent-value"}}),
        &context,
    )
    .await
    .unwrap();
    let kept = state.storage.get_secret(id).await.unwrap().unwrap();
    assert!(crate::secret::an_agent_may_hand_on(&kept));

    // The person's value is one no agent was given.
    state
        .secret_manager
        .rotate_secret(
            id,
            crate::secret::RotateSecretRequest {
                value: Some("the-persons-value".into()),
                external_reference: None,
                metadata: None,
            },
        )
        .await
        .unwrap();
    let replaced = state.storage.get_secret(id).await.unwrap().unwrap();
    assert_eq!(replaced.owner_kind, crate::secret::PERSON_OWNER);
    assert!(!crate::secret::an_agent_may_hand_on(&replaced));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_generated_value_is_masked_before_the_agent_reads_the_answer() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = sqlite_state_with_session().await;
    let generated = resource_tool("secret")
        .execute(
            json!({
                "operation": "generate_secret",
                "body": {
                    "name": "webhook-signing",
                    "material_kind": "token",
                    "owner_kind": AGENT_OWNER,
                    "scope_kind": "global",
                    "scope_id": null,
                },
            }),
            &context(&state, session_id),
        )
        .await
        .expect("generated");

    // The answer is masked by the registered values on its way to the model,
    // so the value must be registered by the time the tool answers.
    let mut answer = generated.to_string();
    let value = generated["revealed_value"].as_str().expect("a value");
    assert!(answer.contains(value));
    assert!(state.storage.registered_secret_values().mask(&mut answer));
    assert!(!answer.contains(value), "{answer}");
}
