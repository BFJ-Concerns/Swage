use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use swage_core::{Role, StreamChunk};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::NewThread;
use swage_storage::store::{SessionStore, ThreadStore, TopicStore};
use swage_tool::session_policy::TurnAttendance;
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingMultiRoundProvider, MockStorage, make_state_with_config_and_storage,
};
use crate::turn::{process_turn, process_turn_with_existing_turn_and_focus_and_model};

fn vision_capable_config() -> swage_config::ResolvedConfig {
    // The default provider protocol (OpenAI) advertises vision, which is
    // what the intake gate reads.
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.entries.insert(
        "openai".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::OpenAi,
            ..Default::default()
        },
    );
    config.models.default = "gpt".into();
    config.models.entries.insert(
        "gpt".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "openai".into(),
            model_id: "gpt-4o".into(),
            ..Default::default()
        },
    );
    config
}

fn text_only_config() -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.entries.insert(
        "codex".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::Codex,
            ..Default::default()
        },
    );
    config.models.default = "codex".into();
    config.models.entries.insert(
        "codex".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "codex".into(),
            model_id: "fake-codex".into(),
            ..Default::default()
        },
    );
    config
}

/// The image intake journey at the gateway seam: an image part submitted
/// beside the text is recorded with the user message in the wire's own
/// shape, rebuilt into history as a content part, and reaches the provider
/// request as `ContentPart::ImageUrl` in submission order.
#[tokio::test(flavor = "multi_thread")]
async fn an_image_attachment_is_recorded_and_reaches_the_provider_as_a_content_part() {
    let storage = Arc::new(MockStorage::new());
    let (provider, captured_requests) = CapturingMultiRoundProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "a cat".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]]);
    let topic = storage.general_scope().await.expect("topic");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("session");
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("thread");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        vision_capable_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    assert!(state.default_workflow_capabilities().vision());

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session.id,
        None,
        TurnInput::with_attachments(
            "What is in this picture?",
            vec![MessageAttachment::ImageUrl {
                url: "https://example.test/cat.png".into(),
            }],
        ),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn with an image completes");

    // Recorded beside the text, in the wire's own shape.
    let stored = storage.db.lock().await.messages.clone();
    let user = stored
        .iter()
        .find(|message| message.role == Role::User)
        .expect("stored user message");
    assert_eq!(user.content, "What is in this picture?");
    assert_eq!(
        user.attachments,
        vec![serde_json::json!({"kind": "image_url", "url": "https://example.test/cat.png"})]
    );

    // On the provider request as content parts, text first.
    let requests = captured_requests.lock().expect("captured requests");
    let user_message = requests[0]
        .messages
        .iter()
        .find(|message| {
            message.role() == Role::User
                && message.text_content().contains("What is in this picture?")
        })
        .expect("user message reached the provider");
    // The time the turn began follows the person's own parts.
    let (stamp, sent) = user_message
        .content()
        .split_last()
        .expect("the message carries parts");
    assert!(
        swage_context::turn_time::turn_time_in(stamp).is_some(),
        "{stamp:?}"
    );
    assert_eq!(
        sent,
        &[
            ContentPart::Text {
                text: "What is in this picture?".into()
            },
            ContentPart::ImageUrl {
                url: "https://example.test/cat.png".into()
            },
        ]
    );
}

/// A provider that cannot consume images refuses the submission before any
/// record is written: a part the model never sees must not ride along.
#[tokio::test(flavor = "multi_thread")]
async fn an_image_attachment_is_refused_before_persistence_when_the_provider_lacks_vision() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) =
        make_state_with_config_and_storage(vec![], text_only_config(), Arc::clone(&storage)).await;
    assert!(!state.default_workflow_capabilities().vision());

    let (tx, _rx) = mpsc::unbounded_channel();
    let error = process_turn(
        &state,
        session_id,
        None,
        TurnInput::with_attachments(
            "What is in this picture?",
            vec![MessageAttachment::ImageUrl {
                url: "https://example.test/cat.png".into(),
            }],
        ),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect_err("an unsupported attachment must fail the turn");
    assert!(
        matches!(&error, GatewayError::ValidationError(message) if message.contains("image")),
        "{error}"
    );

    let db = storage.db.lock().await;
    assert!(
        db.messages.is_empty(),
        "nothing is persisted for a refused turn"
    );
    assert!(
        db.turns.is_empty(),
        "no turn record is created for a refused turn"
    );
}

/// A text-only model behind an adapter that carries images refuses an image
/// attachment at intake, naming the model, rather than failing the turn at
/// the model call; a model that reads images behind the same adapter, chosen
/// for the session, is not refused for the default's answer.
#[tokio::test(flavor = "multi_thread")]
async fn an_image_attachment_is_refused_at_intake_for_a_model_that_reads_none() {
    let storage = Arc::new(MockStorage::new());
    let mut config = vision_capable_config();
    let text_only = config.models.entries.get_mut("gpt").expect("model");
    text_only.capabilities.reads_images = Some(false);
    let mut vision = text_only.clone();
    vision.capabilities.reads_images = None;
    config.models.entries.insert("vision".into(), vision);
    // The selected model's adapter is built for real; it reaches a loopback
    // listener that keeps what the request carried.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    config.providers.entries.get_mut("openai").unwrap().base_url =
        Some(format!("http://{}/v1", listener.local_addr().unwrap()));
    let received = tokio::spawn(async move {
        use tokio::io::AsyncReadExt as _;
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 8192];
        loop {
            let text = String::from_utf8_lossy(&request);
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())?
                    })
                    .expect("the request states its length");
                if body.len() >= length {
                    return serde_json::from_str::<serde_json::Value>(body)
                        .expect("the request body is JSON");
                }
            }
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => panic!("the request ended early: {text}"),
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }
    });
    let (state, session_id) =
        make_state_with_config_and_storage(vec![], config, Arc::clone(&storage)).await;
    // The default model's answer does not narrow what uploads are kept.
    assert!(state.default_workflow_capabilities().vision());

    let image = || {
        TurnInput::with_attachments(
            "What is in this picture?",
            vec![MessageAttachment::ImageUrl {
                url: "data:image/png;base64,cG5nLWJ5dGVz".into(),
            }],
        )
    };
    let refused = |error: &GatewayError| matches!(error, GatewayError::ValidationError(message) if message == "the selected model does not read images");
    let error = process_turn(
        &state,
        session_id,
        None,
        image(),
        mpsc::unbounded_channel().0,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect_err("a model that reads no images refuses an image");
    assert!(refused(&error), "{error}");
    {
        let db = storage.db.lock().await;
        assert!(db.messages.is_empty() && db.turns.is_empty());
    }

    let selected = tokio::time::timeout(
        Duration::from_secs(10),
        process_turn_with_existing_turn_and_focus_and_model(
            &state,
            session_id,
            None,
            image(),
            Some(crate::turn_queue::TurnEventReader::new(
                mpsc::unbounded_channel().0,
                Arc::new(Mutex::new(SubscriptionState::new(true))),
            )),
            None,
            None,
            None,
            crate::turn::TurnAuthority::New(None),
            TurnAttendance::Attended,
            None,
            Some("vision".into()),
        ),
    )
    .await
    .expect("the turn settles");
    if let Err(error) = &selected {
        assert!(!refused(error), "{error}");
    }
    assert!(!storage.db.lock().await.messages.is_empty());
    let request = tokio::time::timeout(Duration::from_secs(10), received)
        .await
        .expect("the selected model is asked")
        .unwrap();
    assert!(
        carries_image_part(&request, "data:image/png;base64,cG5nLWJ5dGVz"),
        "the request carries the image as an image part: {request}"
    );
}

/// Whether a Chat Completions request body sends `url` as an image part of
/// one of its messages: a `content` entry of type `image_url` whose
/// `image_url.url` is `url`.
fn carries_image_part(request: &serde_json::Value, url: &str) -> bool {
    request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .any(|part| part["type"] == "image_url" && part["image_url"]["url"] == url)
}

fn google_vision_config() -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.entries.insert(
        "google".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::Google,
            ..Default::default()
        },
    );
    config.models.default = "gemini".into();
    config.models.entries.insert(
        "gemini".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "google".into(),
            model_id: "gemini-2.5-flash".into(),
            ..Default::default()
        },
    );
    config
}

fn mixed_protocol_vision_config(
    default_protocol: swage_config::Protocol,
    selected_protocol: swage_config::Protocol,
) -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.entries.insert(
        "default-provider".into(),
        swage_config::ProviderEndpointConfig {
            protocol: default_protocol,
            ..Default::default()
        },
    );
    config.providers.entries.insert(
        "selected-provider".into(),
        swage_config::ProviderEndpointConfig {
            protocol: selected_protocol,
            command: Some("/bin/false".into()),
            ..Default::default()
        },
    );
    config.models.default = "default-model".into();
    config.models.entries.insert(
        "default-model".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "default-provider".into(),
            model_id: "default-wire-model".into(),
            ..Default::default()
        },
    );
    config.models.entries.insert(
        "selected-model".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "selected-provider".into(),
            model_id: "selected-wire-model".into(),
            ..Default::default()
        },
    );
    config
}

#[tokio::test(flavor = "multi_thread")]
async fn selected_openai_model_admits_a_web_image_when_the_default_is_google() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_config_and_storage(
        vec![
            StreamChunk::Delta {
                content: "a cat".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        mixed_protocol_vision_config(
            swage_config::Protocol::Google,
            swage_config::Protocol::OpenAi,
        ),
        Arc::clone(&storage),
    )
    .await;

    process_turn_with_existing_turn_and_focus_and_model(
        &state,
        session_id,
        None,
        TurnInput::with_attachments(
            "What is in this picture?",
            vec![MessageAttachment::ImageUrl {
                url: "https://example.test/cat.png".into(),
            }],
        ),
        Some(crate::turn_queue::TurnEventReader::new(
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Attended,
        None,
        Some("selected-model".into()),
    )
    .await
    .expect("the selected OpenAI provider can fetch a web image");
}

#[tokio::test(flavor = "multi_thread")]
async fn selected_codex_model_refuses_an_image_when_the_default_is_anthropic() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_config_and_storage(
        vec![],
        mixed_protocol_vision_config(
            swage_config::Protocol::Anthropic,
            swage_config::Protocol::Codex,
        ),
        Arc::clone(&storage),
    )
    .await;

    let error = tokio::time::timeout(
        Duration::from_secs(2),
        process_turn_with_existing_turn_and_focus_and_model(
            &state,
            session_id,
            None,
            TurnInput::with_attachments(
                "What is in this picture?",
                vec![MessageAttachment::ImageUrl {
                    url: "https://example.test/cat.png".into(),
                }],
            ),
            Some(crate::turn_queue::TurnEventReader::new(
                mpsc::unbounded_channel().0,
                Arc::new(Mutex::new(SubscriptionState::new(true))),
            )),
            None,
            None,
            None,
            crate::turn::TurnAuthority::New(None),
            TurnAttendance::Attended,
            None,
            Some("selected-model".into()),
        ),
    )
    .await
    .expect("attachment admission should settle before provider startup")
    .expect_err("the selected Codex provider cannot consume an image");

    assert!(
        matches!(&error, GatewayError::ValidationError(message) if message.contains("image")),
        "{error}"
    );
    let db = storage.db.lock().await;
    assert!(db.messages.is_empty(), "a refused image is not persisted");
    assert!(db.turns.is_empty(), "a refused turn is not persisted");
}

/// Gemini fetches nothing: `fileData.fileUri` addresses a resource already
/// held by the Google File API, so an ordinary web image URL is a reference
/// the model never resolves. The gate refuses it before anything is written
/// rather than sending an unusable reference and failing the turn at the
/// provider. An inline data URL, which the adapter carries as bytes, still
/// travels.
#[tokio::test(flavor = "multi_thread")]
async fn an_image_url_the_provider_cannot_resolve_is_refused_before_persistence() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) =
        make_state_with_config_and_storage(vec![], google_vision_config(), Arc::clone(&storage))
            .await;
    assert!(
        state.default_workflow_capabilities().vision(),
        "the Google adapter maps image parts"
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    let error = process_turn(
        &state,
        session_id,
        None,
        TurnInput::with_attachments(
            "What is in this picture?",
            vec![MessageAttachment::ImageUrl {
                url: "https://example.test/cat.png".into(),
            }],
        ),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect_err("a reference the provider cannot resolve must fail the turn");
    assert!(
        matches!(&error, GatewayError::ValidationError(message) if message.contains("resolve")),
        "{error}"
    );

    {
        let db = storage.db.lock().await;
        assert!(
            db.messages.is_empty(),
            "nothing is persisted for a refused turn"
        );
        assert!(
            db.turns.is_empty(),
            "no turn record is created for a refused turn"
        );
    }

    // The reference the adapter can inline is admitted by the same gate.
    crate::turn::check_attachment_support(
        &state.default_workflow_capabilities(),
        &swage_config::AttachmentsConfig::default(),
        &[MessageAttachment::ImageUrl {
            url: "data:image/png;base64,cG5nLWJ5dGVz".into(),
        }],
    )
    .expect("an inline data URL travels to Gemini as bytes");
}

#[tokio::test(flavor = "multi_thread")]
async fn image_scheme_refusals_are_audited_before_returning_without_a_provider_request() {
    use swage_storage::AuditStore;
    let storage = Arc::new(MockStorage::new());
    let (provider, requests) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: "seen".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "seen".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let (_, session_id) =
        make_state_with_config_and_storage(vec![], vision_capable_config(), Arc::clone(&storage))
            .await;
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        vision_capable_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    for (url, scheme) in [
        ("http://example.test/a.png", "http"),
        ("file:///private/image.png", "file"),
        ("ftp://example.test/a.png", "ftp"),
    ] {
        let (tx, _rx) = mpsc::unbounded_channel();
        let error = process_turn(
            &state,
            session_id,
            None,
            TurnInput::with_attachments(
                "look",
                vec![MessageAttachment::ImageUrl { url: url.into() }],
            ),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .expect_err("scheme must refuse the turn");
        assert!(
            matches!(&error, GatewayError::ValidationError(reason) if reason.contains(scheme) && reason.contains("https, data")),
            "{error}"
        );
        let events = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                session_id: Some(session_id),
                event_kind: Some("image_reference_refused".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let event = events
            .first()
            .expect("refusal is recorded before returning");
        assert_eq!(event.session_id, Some(session_id));
        assert_eq!(event.entity_kind, "session");
        assert_eq!(event.entity_id, session_id.to_string());
        assert_eq!(event.metadata["scheme"], scheme);
        if let GatewayError::ValidationError(reason) = &error {
            assert_eq!(event.metadata["reason"], *reason);
        }
        assert!(
            !event.metadata.to_string().contains(url),
            "do not record the reference itself"
        );
    }
    assert!(
        requests.lock().unwrap().is_empty(),
        "refused turns never call the provider"
    );
    let db = storage.db.lock().await;
    assert!(
        db.messages.is_empty() && db.turns.is_empty(),
        "refused inputs are not persisted"
    );
    drop(db);
    for url in ["https://example.test/a.png", "data:image/png;base64,cG5n"] {
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            TurnInput::with_attachments(
                "look",
                vec![MessageAttachment::ImageUrl { url: url.into() }],
            ),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .expect("default scheme reaches the provider");
        let captured = requests.lock().unwrap();
        let user = captured
            .last()
            .unwrap()
            .messages
            .iter()
            .rev()
            .find(|message| message.role() == Role::User)
            .unwrap();
        assert!(
            user.content()
                .contains(&ContentPart::ImageUrl { url: url.into() }),
            "accepted reference reaches provider intact"
        );
    }
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn image_scheme_refusal_survives_an_audit_write_failure() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) =
        make_state_with_config_and_storage(vec![], vision_capable_config(), Arc::clone(&storage))
            .await;
    let session = state
        .storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap();
    storage.fail_audit_writes.store(true, Ordering::SeqCst);
    let error = resolve_turn_model_and_attachments(
        &state,
        state.active_config(),
        None,
        &session,
        &[MessageAttachment::ImageUrl {
            url: "http://example.test/a.png".into(),
        }],
    )
    .await
    .expect_err("audit failure cannot admit the reference");
    assert!(
        matches!(&error, GatewayError::ValidationError(reason) if reason.contains("http") && reason.contains("https, data")),
        "{error}"
    );
    assert!(storage.db.lock().await.audit_events.is_empty());
}

/// A picture a person attaches is judged by what the model its next turn
/// would use reads, as the running configuration serves it now: a default
/// changed by a settings save from a text-only provider to one that reads
/// images takes the upload at once, and a conversation that selected a
/// model reading no images refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn an_uploaded_image_is_judged_by_the_turns_model_after_a_settings_save() {
    use base64::Engine as _;
    use swage_storage::store::SessionStore;

    let storage = Arc::new(MockStorage::new());
    let (state, session_id) =
        make_state_with_config_and_storage(vec![], text_only_config(), Arc::clone(&storage)).await;
    let upload = || crate::attachment::CreateAttachmentRequest {
        scope_kind: "session".into(),
        session_id: Some(session_id),
        topic_id: None,
        filename: "cat.png".into(),
        mime_type: "image/png".into(),
        content_base64: base64::engine::general_purpose::STANDARD.encode(b"png-bytes"),
    };

    let refused = crate::attachment::create_attachment(&state, upload())
        .await
        .expect_err("a text-only provider takes no image");
    assert!(refused.to_string().contains("vision"), "{refused}");

    let mut config = vision_capable_config();
    config.models.entries.insert(
        "text-only".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "openai".into(),
            model_id: "text-only".into(),
            capabilities: swage_config::ModelCapabilitiesConfig {
                reads_images: Some(false),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    state.replace_runtime(
        config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
    crate::attachment::create_attachment(&state, upload())
        .await
        .expect("the saved default reads images");

    storage
        .set_session_selected_model(session_id, Some("text-only".into()))
        .await
        .expect("select a text-only model");
    let refused = crate::attachment::create_attachment(&state, upload())
        .await
        .expect_err("the conversation's own model reads no images");
    assert!(refused.to_string().contains("vision"), "{refused}");
}
