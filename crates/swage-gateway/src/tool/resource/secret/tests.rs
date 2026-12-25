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
    assert_eq!(rotated["revealed_value"], Value::Null, "{rotated}");
    assert_eq!(stored["revealed_value"], Value::Null, "{stored}");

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
            details: Default::default(),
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
    assert_eq!(kept.owner_kind, AGENT_OWNER);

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
}

#[tokio::test(flavor = "multi_thread")]
async fn no_answer_gives_an_agent_a_generated_value_and_its_records_are_masked() {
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

    let id: uuid::Uuid = generated["id"].as_str().unwrap().parse().unwrap();
    let mut value = state
        .storage
        .get_managed_secret_value(id)
        .await
        .unwrap()
        .expect("a value was stored");
    assert_eq!(generated["revealed_value"], Value::Null);
    assert!(!generated.to_string().contains(&value), "{generated}");
    assert!(state.storage.registered_secret_values().mask(&mut value));
}

/// One stored secret that cannot be read is named in the listing, and every
/// other value is masked, one stored before this run began included.
#[tokio::test(flavor = "multi_thread")]
async fn every_other_value_is_masked_though_one_secret_cannot_be_read() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = sqlite_state_with_session().await;
    let tool = resource_tool("secret");
    let context = context(&state, session_id);
    state
        .storage
        .create_secret(swage_storage::NewSecretRecord {
            id: uuid::Uuid::new_v4(),
            name: "unreadable".into(),
            material_kind: "token".into(),
            owner_kind: "operator".into(),
            backend_kind: MANAGED_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            external_reference: None,
            metadata: json!({}),
            value: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    tool.execute(creation(MANAGED_BACKEND, AGENT_OWNER), &context)
        .await
        .unwrap();
    // A gateway starts with nothing masked until it has read the values.
    state.storage.registered_secret_values().replace(vec![]);
    assert_eq!(
        state.secret_manager.known_values().await.unwrap(),
        ["a-value-the-agent-gives"]
    );
    let listed = tool
        .execute(json!({"operation": "list_secrets"}), &context)
        .await
        .unwrap();
    assert_eq!(listed["problems"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["problems"][0]["name"], "unreadable");
    assert_eq!(listed["problems"][0]["kind"], "unreadable");

    let mut another = creation(MANAGED_BACKEND, AGENT_OWNER);
    another["body"]["name"] = json!("another-token");
    let stored = tool.execute(another, &context).await.unwrap();
    tool.execute(
        json!({"operation": "rotate_secret", "path": {"id": stored["id"]}, "body": {"value": "a-rotated-value"}}),
        &context,
    )
    .await
    .unwrap();
    for value in ["a-value-the-agent-gives", "a-rotated-value"] {
        let mut text = format!("the value is {value}");
        assert!(state.storage.registered_secret_values().mask(&mut text));
        assert!(!text.contains(value), "{text}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rotation_creation_would_refuse_leaves_the_working_value() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = sqlite_state_with_session().await;
    let tool = resource_tool("secret");
    let context = context(&state, session_id);
    let persons = state
        .secret_manager
        .create_secret(CreateSecretRequest {
            name: "one-time-codes".into(),
            material_kind: "totp_secret".into(),
            owner_kind: "operator".into(),
            backend_kind: MANAGED_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some("ABCDEFGHIJKLMNOP".into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    for (body, expected) in [
        (json!({}), "require a value"),
        (json!({"metadata": {"note": "x"}}), "require a value"),
        (json!({"value": "  "}), "must not be empty"),
        (json!({"value": "not a key"}), "setup key"),
    ] {
        let by_agent = tool
            .execute(
                json!({"operation": "rotate_secret", "path": {"id": persons.id}, "body": body}),
                &context,
            )
            .await
            .expect_err("an agent's rotation is refused");
        assert!(
            by_agent.to_string().contains(expected),
            "{body}: {by_agent}"
        );
        let by_person = state
            .secret_manager
            .rotate_secret(persons.id, serde_json::from_value(body.clone()).unwrap())
            .await
            .expect_err("a person's rotation is refused");
        assert!(
            by_person.to_string().contains(expected),
            "{body}: {by_person}"
        );
    }
    assert_eq!(
        state
            .secret_manager
            .resolve(&persons.reference)
            .await
            .unwrap()
            .value,
        "ABCDEFGHIJKLMNOP"
    );
    assert!(
        !state
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .iter()
            .any(|event| event.event_kind == "rotated"),
        "no refused rotation is on record as made"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_value_is_refused_for_a_secret_read_from_elsewhere() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, _) = sqlite_state_with_session().await;
    let request: CreateSecretRequest = serde_json::from_value(json!({
        "name": "from-a-file", "material_kind": "token", "owner_kind": "operator",
        "backend_kind": FILE_BACKEND, "scope_kind": "global",
        "external_reference": "/nonexistent/token",
    }))
    .unwrap();
    let secret = state.secret_manager.create_secret(request).await.unwrap();
    let refused = state
        .secret_manager
        .rotate_secret(
            secret.id,
            serde_json::from_value(json!({"value": "never-read"})).unwrap(),
        )
        .await
        .expect_err("the value would be stored and never used");
    assert!(
        refused.to_string().contains("would change nothing"),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn only_an_agents_call_makes_a_secret_an_agents() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, _) = sqlite_state_with_session().await;
    let mut request = creation(MANAGED_BACKEND, AGENT_OWNER)["body"].clone();
    for owner in ["agent", " agent "] {
        request["owner_kind"] = json!(owner);
        let refused = state
            .secret_manager
            .create_secret(serde_json::from_value(request.clone()).unwrap())
            .await
            .expect_err("a person's request cannot say a secret is an agent's");
        assert!(refused.to_string().contains("`owner_kind`"), "{refused}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_stores_a_password_for_one_website() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = sqlite_state_with_session().await;
    let tool = resource_tool("secret");
    let context = context(&state, session_id);
    let mut call = creation(MANAGED_BACKEND, AGENT_OWNER);
    call["body"]["material_kind"] = json!("password");
    call["body"]["scope_kind"] = json!("site");
    call["body"]["scope_id"] = json!("https://example.org/login");
    let refused = tool
        .execute(call.clone(), &context)
        .await
        .expect_err("a page is not a site");
    assert!(
        refused.to_string().contains("https://example.org"),
        "{refused}"
    );

    call["body"]["scope_id"] = json!("https://Example.org/");
    let stored = tool.execute(call, &context).await.expect("stored");
    assert_eq!(stored["scope_id"], "https://example.org");
    let reference = stored["reference"].as_str().unwrap();
    state
        .secret_manager
        .resolve_for_site(reference, None, "https://example.org")
        .await
        .expect("entered on its own site");
    state
        .secret_manager
        .resolve_for_site(reference, None, "https://example.com")
        .await
        .expect_err("and on no other");

    let generated = tool
        .execute(
            json!({"operation": "generate_secret", "body": {
                "name": "made-for-a-site", "material_kind": "password", "owner_kind": AGENT_OWNER,
                "scope_kind": "site", "scope_id": "example.org",
            }}),
            &context,
        )
        .await
        .expect_err("a generated secret's site is checked too");
    assert!(
        generated.to_string().contains("https://example.org"),
        "{generated}"
    );
}
