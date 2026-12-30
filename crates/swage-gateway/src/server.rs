use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderValue, Request},
    middleware::{self, Next},
    response::Response,
    routing::{delete, get, post, put},
};
use tower_http::trace::TraceLayer;
use tracing::Instrument;
use uuid::Uuid;

use crate::{
    assets, device, handlers, knowledge_mirror, shipped_docs, state::AppState, surface, websocket,
    workflow,
};

// ---------------------------------------------------------------------------
// Request ID correlation middleware
// ---------------------------------------------------------------------------

/// Axum middleware that assigns a UUID to every inbound HTTP request.
///
/// The UUID is:
/// 1. Recorded in a `request_id` field on the tracing span — all log entries
///    emitted during the request (handlers, services, providers) inherit it,
///    making a single request's log trail greppable by ID.
/// 2. Returned as an `X-Request-Id` response header so clients can correlate
///    their requests with server-side log entries.
async fn request_id_middleware(request: Request<Body>, next: Next) -> Response {
    let request_id = Uuid::new_v4();
    let id_str = request_id.to_string();

    // Run the rest of the request pipeline inside a span that carries the
    // request_id. Every tracing event within next.run() inherits this field.
    let mut response = async move { next.run(request).await }
        .instrument(tracing::info_span!("http_request", request_id = %request_id))
        .await;

    // Echo the ID back so clients can tie their request to server logs.
    if let Ok(header_value) = HeaderValue::from_str(&id_str) {
        response.headers_mut().insert("x-request-id", header_value);
    }

    response
}

// ---------------------------------------------------------------------------
// Activity recording middleware
// ---------------------------------------------------------------------------

/// Axum middleware that records gateway activity on every inbound HTTP request.
///
/// Resets the idle timer so that an active HTTP client keeps the gateway alive.
/// Called before the request reaches any handler, ensuring even rejected or
/// errored requests count as activity (the gateway is clearly not idle).
///
/// Health probes are deliberately excluded so process-manager polling does not
/// make the operator view look busier than it is.
async fn activity_recording_middleware(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if request.uri().path() != "/api/health" {
        state.activity_tracker.record_activity();
    }
    next.run(request).await
}

/// API paths whose answers carry text the person owns rather than a record:
/// the secret store, which exists to hand a generated value back once; the
/// recovery bundle, which carries the secret store to a new installation;
/// and the settings, which the page reads, edits and saves whole, so a
/// masked answer would be written back into the person's configuration.
const UNMASKED_API_PATHS: &[&str] = &["/api/secrets", "/api/recovery", "/api/settings"];

/// Mask registered secret values in every JSON answer the API gives
/// ([`crate::answer_masking`]). A handler
/// that answers with what it was sent, before or instead of what it stored,
/// is covered here.
async fn registered_value_masking_middleware(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let response = next.run(request).await;
    let owned_text = UNMASKED_API_PATHS
        .iter()
        .any(|owned| path == *owned || path.starts_with(&format!("{owned}/")));
    let is_json = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if !path.starts_with("/api/")
        || response
            .extensions()
            .get::<crate::answer_masking::MaskedResponse>()
            .is_some()
        || owned_text
        || !is_json
        || state
            .storage
            .registered_secret_values()
            .current()
            .is_empty()
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::error!(%error, %path, "response body could not be read for masking");
            return Response::builder()
                .status(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::empty())
                .expect("an empty response builds");
        }
    };
    let Ok(mut text) = String::from_utf8(bytes.to_vec()) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    if crate::answer_masking::mask_answer_text(state.storage.as_ref(), &mut text).await {
        parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    }
    Response::from_parts(parts, Body::from(text))
}

/// Build the axum router for the full gateway API and frontend shell.
///
/// # Routes
///
/// The router handles the following endpoints (in priority order):
/// - `POST /api/topics` / `GET /api/topics` - topic management
/// - conversation, thread, turn, approval, and agent-message APIs
/// - `GET /api/conversations/{id}/ws` - WebSocket upgrade for live turn events
/// - `POST /api/conversations/{id}/cancel` - stop a conversation's running turn
/// - `GET /api/work-surface/ws` - listen-only WebSocket for work-surface signals
/// - `GET /api/skills`, `POST /api/shutdown`, `GET /api/health`
/// - `*` - embedded frontend SPA (with fallback)
pub fn build_router(state: AppState) -> Router {
    api_routes()
        // Serve the compiled frontend SPA for all non-API paths.
        // API routes above take priority - the fallback only fires for
        // paths that don't match any registered route.
        .fallback(assets::serve_frontend)
        // Admit or refuse by the token gate before any handler runs; on a
        // loopback binding the layer passes everything through.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::access_gate::access_gate_middleware,
        ))
        // Refuse a socket, or a request that changes anything, made by a page
        // on another site (crate::same_origin).
        .layer(middleware::from_fn_with_state(
            std::sync::Arc::clone(&state.page_token),
            crate::same_origin::same_origin_middleware,
        ))
        // Refuse what a browser asks for ahead of a click, by whichever
        // route (crate::fetched_ahead).
        .layer(middleware::from_fn(
            crate::fetched_ahead::refuse_fetched_ahead,
        ))
        // Emit a tracing span for every inbound request.
        .layer(TraceLayer::new_for_http())
        // Assign a UUID request_id to each request; the ID is inherited by all
        // log entries within that request and returned as X-Request-Id.
        // Added last so it is the outermost layer (processes requests first).
        .layer(middleware::from_fn(request_id_middleware))
        // Record activity on every inbound request so presence and operator
        // views can show recent non-health work. Applied before request_id so
        // even early-exit paths update the timestamp.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            activity_recording_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            registered_value_masking_middleware,
        ))
        .with_state(state)
}

/// The API's routes as a granted tool calls them on an agent's behalf
/// ([`crate::tool::resource`]): the handlers the network router serves,
/// reached from inside the process. The layers that admit a network peer
/// are left off, since the caller is not one and the tool's grant has
/// already admitted it. Answers are masked as the network's are.
pub(crate) fn agent_router(state: AppState) -> Router {
    api_routes()
        .layer(middleware::from_fn_with_state(
            state.clone(),
            registered_value_masking_middleware,
        ))
        .with_state(state)
}

/// Every API route with its handler: the one table the network router and
/// an agent's in-process calls are both built from.
fn api_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/directories",
            get(handlers::directories::list_directories),
        )
        // Topic CRUD
        .route(
            "/api/topics",
            post(handlers::topics::create_topic).get(handlers::topics::list_topics),
        )
        .route(
            "/api/topics/{id}",
            get(handlers::topics::get_topic)
                .put(handlers::topics::update_topic)
                .delete(handlers::topics::delete_topic),
        )
        .route(
            "/api/topics/{id}/workspaces",
            get(handlers::topics::list_topic_workspaces)
                .post(handlers::topics::attach_topic_workspace),
        )
        .route(
            "/api/topics/{topic_id}/workspaces/{workspace_id}",
            delete(handlers::topics::detach_topic_workspace),
        )
        .route(
            "/api/topics/{topic_id}/workspaces/{workspace_id}/trust",
            put(handlers::topics::update_topic_workspace_trust),
        )
        .route(
            "/api/topics/{topic_id}/workspaces/{workspace_id}/relink",
            put(handlers::topics::relink_topic_workspace),
        )
        .route(
            "/api/topics/{id}/knowledge-mirror",
            post(knowledge_mirror::regenerate),
        )
        .route(
            "/api/topics/{id}/workflow-scripts",
            get(workflow::list_scripts).post(workflow::create_script),
        )
        .route(
            "/api/workflow-scripts/{id}",
            get(workflow::get_script).put(workflow::update_script),
        )
        .route(
            "/api/workflow-scripts/{id}/runs",
            post(workflow::start_saved_run),
        )
        .route(
            swage_protocol::client::routes::WORKFLOW_RUN_LIST_PATH,
            get(workflow::list_runs_for_caller).post(workflow::start_inline_run),
        )
        .route(
            swage_protocol::client::routes::WORKFLOW_RUN_STANDING_PATH,
            get(workflow::get_run_standing),
        )
        .route(
            swage_protocol::client::routes::WORKFLOW_RUN_PATH,
            get(workflow::get_run_for_caller),
        )
        .route(
            swage_protocol::client::routes::WORKFLOW_BOARD_PATH,
            get(workflow::get_board).post(workflow::post_board),
        )
        .route(
            swage_protocol::client::routes::WORKFLOW_FOLLOWING_PATH,
            post(workflow::follow_discussion),
        )
        .route(
            swage_protocol::client::routes::WORKFLOW_RUN_EVENTS_PATH,
            post(workflow::post_run_event),
        )
        .route(
            swage_protocol::client::routes::WORKFLOW_RUN_HOLDS_PATH,
            post(workflow::answer_hold),
        )
        .route(
            swage_protocol::client::routes::WORKFLOW_RUN_CANCEL_PATH,
            post(workflow::cancel_run),
        )
        .route(
            swage_protocol::client::routes::WORKFLOW_RUN_RESUME_PATH,
            post(workflow::resume_run_for_caller),
        )
        .route(
            "/api/conversations/{id}/permission-preset",
            get(handlers::conversations::get_permission_preset)
                .put(handlers::conversations::switch_permission_preset),
        )
        .route(
            "/api/conversations/{id}/effort",
            get(handlers::conversations::get_conversation_effort)
                .put(handlers::conversations::set_conversation_effort),
        )
        .route(
            "/api/conversations/{id}/model",
            put(handlers::conversations::set_conversation_model),
        )
        .route(
            "/api/conversations/{id}/branches",
            get(handlers::conversations::list_conversation_branches)
                .post(handlers::conversations::create_conversation_branch),
        )
        .route(
            "/api/threads/{id}",
            get(handlers::conversations::get_thread_detail),
        )
        .route(
            "/api/threads/{id}/abandon",
            post(handlers::conversations::abandon_thread),
        )
        // The platform's own documentation, compiled in and read-only.
        .route("/api/docs", get(shipped_docs::list_documents))
        .route("/api/docs/{name}", get(shipped_docs::get_document))
        // Conversation CRUD
        .route(
            "/api/conversations",
            post(handlers::conversations::create_conversation),
        )
        .route(
            "/api/conversations",
            get(handlers::conversations::list_conversations),
        )
        .route(
            "/api/conversations/search",
            get(handlers::conversations::search_conversations),
        )
        .route(
            "/api/sessions",
            get(handlers::conversations::list_recent_sessions),
        )
        .route(
            "/api/conversations/{id}",
            get(handlers::conversations::get_conversation)
                .delete(handlers::conversations::delete_conversation),
        )
        .route(
            "/api/conversations/{id}/cancel",
            post(handlers::turns::cancel_conversation_turn),
        )
        .route("/api/conversations/{id}/ws", get(websocket::ws_handler))
        .route(
            "/api/work-surface/ws",
            get(websocket::work_surface_ws_handler),
        )
        .route(
            "/api/sessions/{id}/attachments",
            get(handlers::attachments::list_session_attachments),
        )
        .route(
            "/api/sessions/{id}/materials",
            get(handlers::materials::list_session_materials),
        )
        .route(
            "/api/sessions/{id}/materials/attached",
            get(handlers::materials::list_attached_materials),
        )
        // Topic-scoped session routes. These supplement /api/conversations
        // and allow the frontend to fetch/create sessions per topic.
        .route(
            "/api/topics/{topic_id}/sessions",
            get(handlers::conversations::list_topic_sessions)
                .post(handlers::conversations::create_topic_session),
        )
        .route(
            "/api/topics/{id}/attachments",
            get(handlers::attachments::list_topic_attachments),
        )
        .route(
            "/api/topics/{id}/materials",
            get(handlers::materials::list_topic_materials),
        )
        // Skills listing — resolved hierarchy for a topic/agent combination.
        .route("/api/skills", get(handlers::skills::list_skills))
        .route(
            "/api/skills/{name}/switch",
            put(handlers::skills::switch_skill),
        )
        // Installed plugins: list, install, remove and enable per install or topic.
        .route(
            "/api/plugins",
            get(handlers::plugins::list_plugins).post(handlers::plugins::install_plugin),
        )
        .route(
            "/api/plugins/package/controls",
            post(handlers::plugins::preview_plugin_controls),
        )
        .route(
            "/api/plugins/{name}",
            delete(handlers::plugins::remove_plugin),
        )
        .route(
            "/api/plugins/{name}/enablement",
            put(handlers::plugins::set_plugin_enablement),
        )
        .route(
            "/api/plugins/{name}/secret-bindings",
            put(handlers::plugins::set_plugin_secret_binding),
        )
        .route(
            "/api/plugins/{name}/settings/{section}",
            get(handlers::plugins::get_plugin_settings_section)
                .put(handlers::plugins::save_plugin_settings_section),
        )
        .route(
            "/api/conversations/{id}/web-actions",
            post(handlers::plugins::select_web_actions),
        )
        .route(
            "/api/conversations/{id}/reply-controls",
            get(handlers::plugins::list_reply_controls),
        )
        .route(
            "/api/conversations/{id}/messages/{message_id}/reply-controls/{control_id}",
            post(handlers::plugins::invoke_offered_reply_control),
        )
        .route(
            "/api/conversations/{id}/messages/{message_id}/reply-controls/{plugin}/{control}",
            post(handlers::plugins::invoke_reply_control),
        )
        .route("/api/turn-graph", get(handlers::turn_graph::get_turn_graph))
        .route(
            "/api/turn-graph/revisions",
            post(handlers::turn_graph::propose_turn_graph),
        )
        .route(
            "/api/turn-graph/revisions/{revision}",
            get(handlers::turn_graph::get_turn_graph_revision),
        )
        .route(
            "/api/turn-graph/revisions/{revision}/activate",
            post(handlers::turn_graph::activate_turn_graph_revision),
        )
        .route(
            "/api/turn-graph/diff/{from}/{to}",
            get(handlers::turn_graph::diff_turn_graph),
        )
        .route(
            "/api/capabilities",
            get(handlers::gateway::workflow_capabilities),
        )
        // External communication channel gateway.
        .route(
            "/api/channels/dev-dm/inbound",
            post(handlers::channels::channel_dev_dm_inbound),
        )
        .route(
            "/api/channels/dev-thread/inbound",
            post(handlers::channels::channel_dev_thread_inbound),
        )
        .route(
            "/api/channels",
            get(handlers::channels::list_channel_statuses),
        )
        .route(
            "/api/onboarding/channels",
            get(handlers::channels::list_channel_links)
                .post(handlers::channels::create_channel_link),
        )
        .route(
            "/api/onboarding/channels/link-codes",
            get(handlers::channels::list_channel_link_codes)
                .post(handlers::channels::create_channel_link_code),
        )
        .route(
            "/api/onboarding/devices/pairing-codes",
            post(handlers::devices::create_device_pairing_code),
        )
        .route(
            "/api/onboarding/devices/redeem",
            post(handlers::devices::redeem_device_pairing_code),
        )
        .route(
            "/api/recovery/exports",
            get(handlers::recovery::list_gateway_recovery_exports)
                .post(handlers::recovery::capture_gateway_recovery_export),
        )
        .route(
            "/api/recovery/exports/{id}",
            get(handlers::recovery::get_gateway_recovery_export),
        )
        .route(
            "/api/recovery/import",
            post(handlers::recovery::import_gateway_recovery),
        )
        .route("/api/deliveries/log", get(handlers::channels::delivery_log))
        .route(
            "/api/operator/overview",
            get(handlers::operator::operator_overview),
        )
        .route(
            "/api/operator/history",
            get(handlers::operator::operator_history),
        )
        .route(
            "/api/operator/audit-events",
            get(handlers::operator::operator_audit_events),
        )
        .route(
            "/api/operator/model-calls",
            get(handlers::operator::operator_model_calls),
        )
        .route(
            "/api/topics/{topic_id}/agent-definitions",
            get(handlers::agent_definitions::list_effective_agent_definitions),
        )
        .route(
            "/api/agent-definitions/default",
            put(handlers::agent_definitions::set_default_agent),
        )
        .route(
            "/api/agent-definitions",
            get(handlers::agent_definitions::list_general_agent_definitions),
        )
        .route(
            "/api/sessions/{session_id}/surfaces",
            get(surface::list_surfaces_handler).post(surface::create_surface_handler),
        )
        .route("/api/surface-library", get(surface::list_library_handler))
        .route(
            "/api/surface-library/{entry_id}",
            get(surface::get_library_entry_handler)
                .put(surface::update_library_entry_handler)
                .delete(surface::delete_library_entry_handler),
        )
        .route(
            "/api/surfaces/{surface_id}/save",
            post(surface::save_surface_to_library_handler),
        )
        .route(
            "/api/topics/{topic_id}/default-surfaces",
            get(surface::list_topic_default_surfaces_handler)
                .post(surface::add_topic_default_surface_handler),
        )
        .route(
            "/api/topics/{topic_id}/default-surfaces/{entry_id}",
            delete(surface::remove_topic_default_surface_handler),
        )
        .route(
            "/api/surfaces/{surface_id}",
            get(surface::get_surface_handler).post(surface::rename_surface_handler),
        )
        .route(
            "/api/surfaces/{surface_id}/modules",
            post(surface::write_surface_module_handler),
        )
        .route(
            "/api/surfaces/{surface_id}/modules/{module_id}",
            delete(surface::delete_surface_module_handler),
        )
        .route(
            "/api/surfaces/{surface_id}/modules/{module_id}/position",
            post(surface::move_surface_module_handler),
        )
        .route(
            "/api/surfaces/{surface_id}/modules/{module_id}/restore",
            post(surface::restore_surface_module_handler),
        )
        .route(
            "/api/surfaces/{surface_id}/annotations/{annotation_id}/resolve",
            post(surface::resolve_surface_annotation_handler),
        )
        .route(
            "/api/surfaces/{surface_id}/annotations/{annotation_id}/restore",
            post(surface::restore_surface_annotation_handler),
        )
        .route(
            "/api/surfaces/{surface_id}/annotations",
            post(surface::create_surface_annotation_handler),
        )
        .route(
            "/api/surface-annotations/{annotation_id}",
            post(surface::update_surface_annotation_handler)
                .delete(surface::delete_surface_annotation_handler),
        )
        .route(
            "/api/operator/agent-definitions",
            get(handlers::agent_definitions::list_agent_definitions)
                .post(handlers::agent_definitions::create_agent_definition),
        )
        .route(
            "/api/operator/agent-definitions/{agent_id}",
            put(handlers::agent_definitions::update_agent_definition)
                .delete(handlers::agent_definitions::delete_agent_definition),
        )
        .route(
            "/api/operator/search",
            get(handlers::operator::operator_search),
        )
        .route(
            "/api/operator/usage",
            get(handlers::operator::operator_usage),
        )
        .route(
            "/api/operator/prompt-cache",
            get(handlers::operator::operator_prompt_cache),
        )
        .route(
            "/api/secrets",
            get(handlers::secrets::list_secrets).post(handlers::secrets::create_secret),
        )
        .route(
            "/api/secrets/generate",
            post(handlers::secrets::generate_secret),
        )
        .route(
            "/api/secrets/{id}",
            get(handlers::secrets::get_secret).delete(handlers::secrets::remove_secret),
        )
        .route(
            "/api/secrets/{id}/details",
            put(handlers::secrets::change_secret),
        )
        .route(
            "/api/login-requests",
            get(handlers::secrets::list_login_requests),
        )
        .route(
            "/api/login-requests/{id}/store",
            post(handlers::secrets::store_requested_login),
        )
        .route(
            "/api/login-requests/{id}/allow",
            post(handlers::secrets::allow_stored_login),
        )
        .route(
            "/api/login-requests/{id}/decline",
            post(handlers::secrets::decline_login_request),
        )
        .route(
            "/api/secrets/{id}/rotate",
            post(handlers::secrets::rotate_secret),
        )
        .route(
            "/api/secrets/{id}/revoke",
            post(handlers::secrets::revoke_secret),
        )
        .route(
            "/api/secrets/{id}/restore",
            post(handlers::secrets::restore_secret),
        )
        .route(
            "/api/secrets/{id}/validate",
            post(handlers::secrets::validate_secret),
        )
        .route(
            "/api/memory/pages",
            get(handlers::memory::list_memory_pages),
        )
        .route("/api/memory/page", get(handlers::memory::get_memory_page))
        .route(
            "/api/memory/instructions",
            post(handlers::memory::apply_memory_instruction),
        )
        .route(
            "/api/operator/runs",
            get(handlers::operator::list_operator_runs),
        )
        .route(
            "/api/operator/runs/{kind}/{id}",
            get(handlers::operator::get_operator_run),
        )
        // Turn context snapshots — assembly reports for past turns.
        .route(
            "/api/turns/{id}/context",
            get(handlers::turns::get_turn_context),
        )
        // Programmatic interface — async turn submission and polling.
        .route("/api/turns", post(handlers::turns::submit_turn))
        .route(
            swage_protocol::client::turn_follow::TURN_FOLLOW_PATH,
            get(websocket::turn_follow::follow_turn),
        )
        .route("/api/turns/{id}", get(handlers::turns::get_turn))
        // Turn listing per conversation.
        .route(
            swage_protocol::client::routes::CONVERSATION_TURNS_PATH,
            get(handlers::turns::list_turns),
        )
        // Agent messaging — send and query inter-agent messages.
        .route(
            "/api/messages",
            post(handlers::agent_messages::send_agent_message),
        )
        .route(
            "/api/messages/{id}",
            get(handlers::agent_messages::get_message_status),
        )
        .route(
            "/api/attachments",
            post(handlers::attachments::create_attachment),
        )
        .route("/api/materials", post(handlers::materials::create_material))
        .route(
            "/api/materials/{id}",
            get(handlers::materials::get_material),
        )
        .route(
            "/api/materials/{id}/archive",
            post(handlers::materials::archive_material),
        )
        .route(
            "/api/materials/{id}/restore",
            post(handlers::materials::restore_material),
        )
        .route(
            "/api/materials/{id}/promote",
            post(handlers::materials::promote_material),
        )
        .route(
            "/api/background-jobs/{id}",
            get(handlers::attachments::get_background_job),
        )
        .route(
            "/api/background-jobs/{id}/retry",
            post(handlers::attachments::retry_background_job),
        )
        // Durable schedules and their recorded runs.
        .route(
            "/api/schedules",
            get(handlers::schedules::list_schedules).post(handlers::schedules::create_schedule),
        )
        .route(
            "/api/schedules/{id}",
            put(handlers::schedules::update_schedule).delete(handlers::schedules::delete_schedule),
        )
        .route(
            "/api/schedules/{id}/pause",
            post(handlers::schedules::pause_schedule),
        )
        .route(
            "/api/schedules/{id}/resume",
            post(handlers::schedules::resume_schedule),
        )
        .route(
            "/api/schedules/{id}/trigger",
            post(handlers::schedules::trigger_schedule),
        )
        .route(
            "/api/schedules/{id}/script/stop",
            post(handlers::schedules::stop_schedule_script),
        )
        .route(
            "/api/schedules/{id}/runs",
            get(handlers::schedules::list_schedule_runs),
        )
        .route(
            "/api/schedules/{id}/runs/{run_id}/send",
            post(handlers::schedules::send_schedule_run_again),
        )
        // Runtime presence and liveness.
        .route("/api/presence", get(handlers::devices::presence_snapshot))
        .route(
            "/api/presence/devices/{id}",
            axum::routing::delete(handlers::devices::disconnect_device),
        )
        // Devices and attached devices.
        .route("/api/devices", get(handlers::devices::list_devices))
        .route(
            "/api/devices/register",
            post(handlers::devices::register_device),
        )
        // The connection a paired device dials; the gateway invokes
        // operations back over it.
        .route("/api/devices/connect", get(device::connect_handler))
        .route(
            "/api/voice/capabilities",
            get(handlers::voice::voice_capabilities),
        )
        .route("/api/settings", get(handlers::settings::get_settings))
        .route("/api/settings", put(handlers::settings::save_settings))
        .route(
            "/api/settings/changes",
            post(handlers::settings::change_settings),
        )
        .route(
            "/api/settings/choices",
            get(handlers::settings::get_settings_choices),
        )
        // The token gate on a binding beyond loopback: whether this request
        // is admitted, and pairing (crate::access_gate).
        .route("/api/access", get(handlers::access::access_status))
        .route("/api/host/sandbox", get(crate::host_sandbox::host_sandbox))
        .route(
            "/api/setup",
            get(crate::setup::get_setup).post(crate::setup::answer_setup),
        )
        .route(
            crate::access_gate::PAIRING_CODES_PATH,
            post(handlers::access::issue_pairing_code),
        )
        .route("/api/pair", post(handlers::access::pair_client))
        // What the gateway's own page reads before it opens a WebSocket and
        // presents on it (crate::page_token).
        .route(
            swage_protocol::client::routes::PAGE_TOKEN_PATH,
            get(crate::page_token::get_page_token),
        )
        // Security checks per scope: the install here, a topic under
        // /api/topics/{id}/settings/security.
        .route(
            "/api/settings/security",
            get(handlers::settings::get_install_security_settings)
                .put(handlers::settings::save_install_security_settings),
        )
        .route(
            "/api/topics/{id}/settings/security",
            get(handlers::settings::get_topic_security_settings)
                .put(handlers::settings::save_topic_security_settings),
        )
        // What the person has allowed without being asked again, and
        // forgetting it (crate::question).
        .route(
            "/api/remembered-answers",
            get(crate::question::list_remembered_answers),
        )
        .route(
            "/api/remembered-answers/{id}",
            delete(crate::question::forget_remembered_answer),
        )
        .route(
            "/api/topics/{id}/remembered-answers",
            get(crate::question::list_topic_remembered_answers),
        )
        .route(
            "/api/settings/providers/{id}/models",
            post(handlers::providers::discover_draft_provider_models),
        )
        .route(
            "/api/settings/providers/{id}/models/refresh",
            post(handlers::providers::discover_provider_models),
        )
        .route(
            "/api/settings/providers/{id}/models/check",
            post(handlers::providers::check_provider_model),
        )
        .route(
            "/api/settings/provider-capabilities",
            post(handlers::providers::describe_provider_capabilities),
        )
        .route(
            "/api/settings/providers/{id}/sign-in",
            get(handlers::providers::provider_sign_in_state)
                .post(handlers::providers::start_provider_sign_in)
                .delete(handlers::providers::provider_sign_out),
        )
        .route(
            "/api/settings/provider-wrappers",
            get(handlers::plugins::get_provider_wrappers)
                .put(handlers::plugins::save_provider_wrappers),
        )
        .route(
            "/api/settings/restart-required",
            get(handlers::gateway::restart_status),
        )
        .route(
            "/api/settings/restart",
            post(handlers::gateway::restart_gateway),
        )
        .route(
            "/api/voice/transcriptions",
            post(handlers::voice::transcribe_audio),
        )
        .route(
            "/api/voice/speech",
            post(handlers::voice::synthesise_speech),
        )
        // Pages of the browser the person uses themselves.
        .route(
            "/api/browser-pages",
            get(handlers::browser_pages::list_browser_pages)
                .post(handlers::browser_pages::open_browser_page),
        )
        .route(
            "/api/browser-pages/{id}/view",
            get(handlers::browser_pages::view_browser_page),
        )
        .route(
            "/api/browser-pages/{id}/input",
            post(handlers::browser_pages::use_browser_page),
        )
        .route(
            "/api/browser-pages/{id}/close",
            post(handlers::browser_pages::close_browser_page),
        )
        .route("/api/agent-questions", get(handlers::agent_questions::list))
        .route(
            "/api/agent-questions/{id}",
            post(handlers::agent_questions::respond),
        )
        // Approval decisions via REST (same path for the web UI, CLI and external scripts).
        .route("/api/approvals", get(handlers::approvals::list_approvals))
        .route(
            "/api/approvals/{id}",
            post(handlers::approvals::decide_approval),
        )
        // Graceful shutdown endpoint — localhost only, broadcasts Shutdown event.
        .route("/api/shutdown", post(handlers::gateway::shutdown))
        // Health check — lightweight, no DB or provider calls.
        .route("/api/health", get(handlers::gateway::health))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    use swage_protocol::client::routes::{Method, routes};
    use swage_storage::store::{SecretStore, Storage, TopicStore};

    use super::build_router;
    use crate::{state::AppState, test_support::MockProvider};

    /// A binding beyond loopback admits an unpaired request only to liveness
    /// and pairing; a paired request, or one from the gateway's own machine,
    /// reaches everything.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lan_binding_admits_paired_and_loopback_requests_only() {
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;

        let storage = Arc::new(crate::test_support::MockStorage::new());
        let mut state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        state.access_gate = Arc::new(crate::access_gate::AccessGate::with_token(
            "0.0.0.0",
            "the-token",
        ));
        let router = build_router(state.clone());
        let send = |router: axum::Router,
                    method: &'static str,
                    uri: &'static str,
                    headers: Vec<(&'static str, String)>,
                    peer: Option<&'static str>| async move {
            let mut builder = Request::builder().method(method).uri(uri);
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            let body = if method == "POST" {
                Body::from("{}")
            } else {
                Body::empty()
            };
            let mut request = builder
                .header("content-type", "application/json")
                .body(body)
                .unwrap();
            if let Some(peer) = peer {
                request
                    .extensions_mut()
                    .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
            }
            router.oneshot(request).await.unwrap()
        };

        // Liveness and the access status answer anyone.
        assert_eq!(
            send(router.clone(), "GET", "/api/health", vec![], None)
                .await
                .status(),
            200
        );
        let status = send(router.clone(), "GET", "/api/access", vec![], None).await;
        assert_eq!(status.status(), 200);
        let status_body = to_bytes(status.into_body(), usize::MAX).await.unwrap();
        let status_json: serde_json::Value = serde_json::from_slice(&status_body).unwrap();
        assert_eq!(status_json["gated"], true);
        assert_eq!(status_json["admitted"], false);
        // What a browser kept for a person is named only to one admitted.
        assert!(status_json.get("kept_for").is_none());
        let paired = send(
            router.clone(),
            "GET",
            "/api/access",
            vec![("x-swage-token", "the-token".to_owned())],
            None,
        )
        .await;
        let paired_body = to_bytes(paired.into_body(), usize::MAX).await.unwrap();
        let paired_json: serde_json::Value = serde_json::from_slice(&paired_body).unwrap();
        assert_eq!(paired_json["admitted"], true);
        assert!(paired_json["kept_for"].is_string());

        // An unpaired request from beyond loopback is refused with the contract's code.
        let refused = send(router.clone(), "GET", "/api/topics", vec![], None).await;
        assert_eq!(refused.status(), 401);
        let refused_body = to_bytes(refused.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&refused_body).unwrap()["code"],
            "unauthorised"
        );

        // The token on a header, from loopback, or as the pairing cookie admits.
        assert_eq!(
            send(
                router.clone(),
                "GET",
                "/api/topics",
                vec![("x-swage-token", "the-token".into())],
                None
            )
            .await
            .status(),
            200
        );
        assert_eq!(
            send(
                router.clone(),
                "GET",
                "/api/topics",
                vec![("authorization", "Bearer the-token".into())],
                None
            )
            .await
            .status(),
            200
        );
        assert_eq!(
            send(
                router.clone(),
                "GET",
                "/api/topics",
                vec![],
                Some("127.0.0.1:5000")
            )
            .await
            .status(),
            200
        );
        assert_eq!(
            send(
                router.clone(),
                "GET",
                "/api/topics",
                vec![("x-swage-token", "wrong".into())],
                None
            )
            .await
            .status(),
            401
        );

        // Pairing codes are issued from the gateway's own machine only — a
        // remote request is refused by the gate before the handler sees it,
        // and a paired remote by the handler — and redeem once for the token,
        // set as the cookie a browser carries thereafter.
        assert_eq!(
            send(router.clone(), "POST", "/api/pair/codes", vec![], None)
                .await
                .status(),
            401
        );
        assert_eq!(
            send(
                router.clone(),
                "POST",
                "/api/pair/codes",
                vec![("x-swage-token", "the-token".into())],
                None
            )
            .await
            .status(),
            403
        );
        let issued = send(
            router.clone(),
            "POST",
            "/api/pair/codes",
            vec![],
            Some("127.0.0.1:5000"),
        )
        .await;
        assert_eq!(issued.status(), 201);
        let issued_body = to_bytes(issued.into_body(), usize::MAX).await.unwrap();
        let code =
            serde_json::from_slice::<serde_json::Value>(&issued_body).unwrap()["pairing_code"]
                .as_str()
                .unwrap()
                .to_owned();
        let pair_request = Request::builder()
            .method("POST")
            .uri("/api/pair")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({ "pairing_code": code }).to_string(),
            ))
            .unwrap();
        let paired = router.clone().oneshot(pair_request).await.unwrap();
        assert_eq!(paired.status(), 200);
        let cookie = paired
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(cookie.starts_with("swage_token=the-token;"), "{cookie}");
        assert!(
            cookie.contains("; Max-Age="),
            "a session cookie would unpair the browser when it closes: {cookie}"
        );
        let paired_body = to_bytes(paired.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&paired_body).unwrap()["token"],
            "the-token"
        );
        assert_eq!(
            send(
                router.clone(),
                "GET",
                "/api/topics",
                vec![("cookie", "swage_token=the-token".into())],
                None
            )
            .await
            .status(),
            200
        );
        let reused = Request::builder()
            .method("POST")
            .uri("/api/pair")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({ "pairing_code": code }).to_string(),
            ))
            .unwrap();
        assert_eq!(router.clone().oneshot(reused).await.unwrap().status(), 422);

        // Relaxing the gate admits without a token, at once.
        state.runtime_config.write().unwrap().server.access = swage_config::AccessGateMode::Warn;
        let warned = send(router.clone(), "GET", "/api/topics", vec![], None).await;
        assert_eq!(warned.status(), 200);
    }

    /// A gateway bound to one address of its machine issues a code to that
    /// machine over a real connection, from whichever address the system or a
    /// rule on it gives the connection.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_gateway_bound_to_one_network_address_pairs_from_its_own_machine() {
        use std::net::SocketAddr;

        let addresses: Vec<_> = swage_provider::own_addresses::interface_addresses()
            .unwrap()
            .into_iter()
            .filter(|address| address.is_ipv4() && !address.is_loopback())
            .collect();
        for bound in addresses {
            let storage = Arc::new(crate::test_support::MockStorage::new());
            let mut state = AppState::for_test(
                Arc::clone(&storage) as Arc<dyn Storage>,
                Arc::clone(&storage) as Arc<dyn TopicStore>,
                Arc::new(MockProvider::new(vec![])),
                swage_config::ResolvedConfig::default(),
                crate::tool::ToolDispatcher::allow_all(vec![]),
                None,
            );
            state.access_gate = Arc::new(crate::access_gate::AccessGate::with_token(
                &bound.to_string(),
                "the-token",
            ));
            let listener = tokio::net::TcpListener::bind((bound, 0)).await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(
                    listener,
                    build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .unwrap();
            });
            let client =
                swage_client::http::GatewayClient::from_local_address(&format!("http://{address}"))
                    .unwrap();
            client
                .issue_pairing_code()
                .await
                .unwrap_or_else(|error| panic!("bound to {bound}: {error}"));
            server.abort();
        }
    }

    /// A refused request for a code says where one comes from, and which
    /// address the gateway took it to be from.
    #[tokio::test]
    async fn a_refused_request_for_a_pairing_code_says_where_codes_come_from() {
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;

        let storage = Arc::new(crate::test_support::MockStorage::new());
        let mut state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        state.access_gate = Arc::new(crate::access_gate::AccessGate::with_token(
            "0.0.0.0",
            "the-token",
        ));
        for (token, status) in [("none", 401), ("the-token", 403)] {
            let mut request = Request::post("/api/pair/codes")
                .header("x-swage-token", token)
                .body(Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo("192.0.2.9:4000".parse::<SocketAddr>().unwrap()));
            let refused = build_router(state.clone()).oneshot(request).await.unwrap();
            assert_eq!(refused.status(), status);
            let body = to_bytes(refused.into_body(), usize::MAX).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let message = body["message"].as_str().unwrap();
            assert!(message.contains("`swage gateway pair`"), "{message}");
            assert!(message.contains("192.0.2.9"), "{message}");
        }
    }

    /// A page on another site cannot have the gateway read a provider's
    /// listing and save it, whichever method it sends and whatever its
    /// browser says of it; the gateway's own page can.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_page_on_another_site_cannot_have_a_listing_saved() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let endpoint = axum::Router::new().route(
            "/v1/models",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({"data": [{"id": "newly-listed"}]}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let home = crate::test_support::SwageHomeGuard::new();
        let (state, _) = crate::test_support::make_state_with_storage_and_root(
            vec![],
            Arc::new(crate::test_support::MockStorage::new()),
            Some(home.path().to_path_buf()),
        )
        .await;
        let document = serde_json::from_value(serde_json::json!({
            "default_provider": "local",
            "providers": {"local": {"protocol": "openai", "base_url": base_url}},
            "default_model": "local:fast",
            "models": {"local:fast": {"provider_id": "local", "model_id": "fast-wire", "aliases": []}},
            "generation_presets": {},
        }))
        .unwrap();
        crate::settings::save_settings(&state, document)
            .await
            .unwrap();
        let router = build_router(state.clone());
        let saved = || format!("{:?}", state.active_config().models.listings);
        let before = saved();
        assert!(!before.contains("newly-listed"), "{before}");

        let origin = ("origin", "https://elsewhere.example");
        let site = ("sec-fetch-site", "cross-site");
        for path in ["models", "models/refresh"] {
            for method in ["GET", "POST"] {
                // A `GET` for an image carries no `Origin`, and over plain
                // HTTP to a network address nothing says a page sent it.
                let sent: &[&[(&str, &str)]] = match method {
                    "GET" => &[&[origin, site], &[site], &[]],
                    _ => &[&[origin, site], &[origin]],
                };
                for headers in sent {
                    let mut request = Request::builder()
                        .method(method)
                        .uri(format!("/api/settings/providers/local/{path}"))
                        .header("host", "127.0.0.1:3000");
                    for (name, value) in *headers {
                        request = request.header(*name, *value);
                    }
                    let answer = router
                        .clone()
                        .oneshot(request.body(Body::empty()).unwrap())
                        .await
                        .unwrap();
                    let refused = if method == "GET" { 405 } else { 403 };
                    assert_eq!(answer.status(), refused, "{method} {path} {headers:?}");
                    assert_eq!(saved(), before, "{method} {path} {headers:?}");
                }
            }
        }

        let own = Request::post("/api/settings/providers/local/models/refresh")
            .header("host", "127.0.0.1:3000")
            .header("origin", "http://127.0.0.1:3000")
            .header(swage_protocol::client::page_token::PAGE_REQUEST_HEADER, "1")
            .body(Body::empty())
            .unwrap();
        assert_eq!(router.oneshot(own).await.unwrap().status(), 200);
        server.abort();
        assert!(saved().contains("newly-listed"), "{}", saved());
    }

    /// Every route the protocol manifest names is registered on the router
    /// with the same method and path template. The probe substitutes a nil
    /// UUID for each path parameter and asks only whether the router
    /// matched: a 404 or 405 means the manifest and the router disagree.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_manifest_route_is_registered_on_the_router() {
        let root = tempfile::tempdir().unwrap();
        let storage =
            Arc::new(swage_storage::SqliteStorage::open(&root.path().join("router.db")).unwrap());
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let router = build_router(state);
        for route in routes() {
            let path = route.probe_path();
            let method = match route.method {
                Method::Get => "GET",
                Method::Post => "POST",
                Method::Put => "PUT",
                Method::Delete => "DELETE",
            };
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(&path)
                        .header("content-type", "application/json")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            assert_ne!(
                status,
                axum::http::StatusCode::METHOD_NOT_ALLOWED,
                "{method} {} is in the manifest but the router has no such method",
                route.path
            );
            // A registered handler answering 404 for the nil entity carries
            // the wire error contract's body; an unregistered /api path falls
            // to the SPA fallback, whose 404 is bodiless. The body is the
            // discriminator, not the status.
            if status == axum::http::StatusCode::NOT_FOUND {
                let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                let parsed: Result<swage_protocol::client::error::ApiErrorBody, _> =
                    serde_json::from_slice(&bytes);
                assert!(
                    parsed.is_ok(),
                    "{method} {} is in the manifest but the router fell through to the fallback",
                    route.path
                );
            }
        }
    }

    /// A topic named with a registered value is created with its name
    /// masked and its slug, a key the product reads back, left as derived,
    /// in the store and in the answers; the topic list still answers.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_topic_named_with_a_registered_value_keeps_its_slug() {
        let root = tempfile::tempdir().unwrap();
        let storage =
            Arc::new(swage_storage::SqliteStorage::open(&root.path().join("mask.db")).unwrap());
        storage
            .registered_secret_values()
            .replace(vec!["73918264".to_string()]);
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let router = build_router(state);
        let request = |method: &str, body: &'static str| {
            Request::builder()
                .method(method)
                .uri("/api/topics")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        };

        let created = router
            .clone()
            .oneshot(request(
                "POST",
                r#"{"name":"Topic 73918264","description":"safe"}"#,
            ))
            .await
            .unwrap();
        assert!(created.status().is_success(), "{}", created.status());
        let bytes = to_bytes(created.into_body(), usize::MAX).await.unwrap();
        let topic: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(topic["name"], "Topic [REDACTED_SECRET]");
        assert_eq!(topic["slug"], "topic-73918264");

        let listed = router.oneshot(request("GET", "")).await.unwrap();
        assert!(listed.status().is_success(), "{}", listed.status());
        let bytes = to_bytes(listed.into_body(), usize::MAX).await.unwrap();
        let topics: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(topics["topics"][0]["name"], "Topic [REDACTED_SECRET]");
        assert_eq!(topics["topics"][0]["slug"], "topic-73918264");
    }
}
