//! Client surface: types spoken between the gateway and its own clients
//! (web frontend, CLI, desktop shell) over HTTP and WebSocket.

pub mod access;
pub mod agent_question;
pub mod approval;
pub mod browser_page;
pub mod channel;
pub mod context;
pub mod conversation;
pub mod delivery;
pub mod docs;
pub mod error;
pub mod host;
pub mod knowledge;
pub mod material;
pub mod memory;
pub mod openapi;
pub mod page_token;
pub mod permission;
pub mod plugin;
pub mod provider_account;
pub mod provider_signin;
pub mod question;
pub mod recovery;
pub mod resource;
pub mod routes;
pub mod runtime_settings;
pub mod schedule;
pub mod security_settings;
pub mod settings;
pub mod settings_change;
pub mod settings_choices;
pub mod settings_labels;
pub mod settings_section;
pub mod skill;
pub mod surface;
pub mod topic;
pub mod turn;
pub mod turn_follow;
pub mod turn_graph;
pub mod typescript_client;
pub mod voice;
pub mod websocket;
pub mod workflow;

use schemars::JsonSchema;

/// Anchor type for the client surface's schema document.
///
/// Every wire type on the surface is reachable from here, so a single
/// `schema_for!` call produces one document with the full type graph in
/// `$defs`. The struct itself never crosses the wire — it exists only so
/// the schema generator has a root to walk from.
#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct ClientSurface {
    secret_list: crate::hosting::SecretListResponse,
    create_secret_request: crate::hosting::CreateSecretRequest,
    change_secret_request: crate::hosting::ChangeSecretRequest,
    secret_removal: crate::hosting::SecretRemovalResponse,
    login_request: crate::hosting::LoginRequest,
    login_request_list: crate::hosting::LoginRequestListResponse,
    store_requested_login_request: crate::hosting::StoreRequestedLoginRequest,
    allow_stored_login_request: crate::hosting::AllowStoredLoginRequest,
    rotate_secret_request: crate::hosting::RotateSecretRequest,
    generate_secret_request: crate::hosting::GenerateSecretRequest,
    secret_validation: crate::hosting::SecretValidationResponse,
    effective_agent_definition_list: crate::hosting::EffectiveAgentDefinitionListResponse,
    api_error: error::ApiErrorBody,
    client_event: websocket::ClientEvent,
    server_event: websocket::ServerEvent,
    conversation_socket_query: websocket::ConversationSocketQuery,
    voice_capabilities: voice::VoiceCapabilitiesResponse,
    transcribe_audio: voice::TranscribeAudioRequest,
    transcribe_audio_response: voice::TranscribeAudioResponse,
    synthesise_speech: voice::SynthesiseSpeechRequest,
    synthesise_speech_response: voice::SynthesiseSpeechResponse,
    create_channel_link_code_request: channel::CreateChannelLinkCodeRequest,
    create_topic_request: topic::CreateTopicRequest,
    create_surface_request: surface::CreateSurfaceRequest,
    rename_surface_request: surface::RenameSurfaceRequest,
    memory_scope_query: memory::MemoryScopeQuery,
    memory_page_query: memory::MemoryPageQuery,
    memory_page_list: memory::MemoryPageListResponse,
    memory_page: memory::MemoryPageResponse,
    memory_instruction_request: memory::MemoryInstructionRequest,
    memory_instruction_response: memory::MemoryInstructionResponse,
    write_surface_module_request: surface::WriteSurfaceModuleRequest,
    write_surface_module_response: surface::WriteSurfaceModuleResponse,
    move_surface_module_request: surface::MoveSurfaceModuleRequest,
    delete_surface_module_response: surface::DeleteSurfaceModuleResponse,
    create_surface_annotation_request: surface::CreateSurfaceAnnotationRequest,
    update_surface_annotation_request: surface::UpdateSurfaceAnnotationRequest,
    delete_surface_annotation_response: surface::DeleteSurfaceAnnotationResponse,
    surface: surface::SurfaceResponse,
    surface_list: surface::SurfaceListResponse,
    save_surface_to_library_request: surface::SaveSurfaceToLibraryRequest,
    update_library_entry_request: surface::UpdateLibraryEntryRequest,
    library_entry: surface::LibraryEntryResponse,
    library_list: surface::LibraryListResponse,
    topic_default_surface_request: surface::TopicDefaultSurfaceRequest,
    update_topic_request: topic::UpdateTopicRequest,
    set_default_agent: topic::SetDefaultAgentRequest,
    directory_query: topic::DirectoryQuery,
    directory_listing: topic::DirectoryListing,
    topic_list: topic::TopicListResponse,
    topic_deletion: topic::TopicDeletionResponse,
    create_workspace_attachment_request: topic::CreateWorkspaceAttachmentRequest,
    update_workspace_trust_request: topic::UpdateWorkspaceTrustRequest,
    relink_workspace_attachment_request: topic::RelinkWorkspaceAttachmentRequest,
    workspace_attachment_list: topic::WorkspaceAttachmentListResponse,
    channel_link: channel::ChannelLinkResponse,
    channel_link_list: channel::ChannelLinkListResponse,
    channel_link_code_list: channel::ChannelLinkCodeListResponse,
    channel_status_list: crate::channel::ChannelStatusListResponse,
    channel_link_code_response: channel::ChannelLinkCodeResponse,
    create_conversation_request: conversation::CreateConversationRequest,
    create_conversation_branch_request: conversation::CreateConversationBranchRequest,
    set_conversation_model_request: conversation::SetConversationModelRequest,
    conversation_model: conversation::ConversationModelResponse,
    conversation: conversation::ConversationResponse,
    recent_sessions_query: conversation::RecentSessionsQuery,
    turn_list_query: turn::TurnListQuery,
    turn_list: turn::TurnListResponse,
    translated_request: provider_account::TranslatedRequestEnvelope,
    conversation_list: conversation::ConversationListResponse,
    recent_sessions: conversation::RecentSessionsResponse,
    conversation_deletion: conversation::ConversationDeletionResponse,
    conversation_detail: conversation::ConversationDetail,
    conversation_thread: conversation::ConversationThreadDetail,
    thread_query: conversation::ThreadQuery,
    conversation_search_query: conversation::ConversationSearchQuery,
    conversation_search: conversation::ConversationSearchResponse,
    conversation_branch: conversation::ConversationBranchResponse,
    conversation_branch_list: conversation::ConversationBranchListResponse,
    document_list: docs::DocumentListResponse,
    document: docs::DocumentResponse,
    turn_context: context::TurnContextResponse,
    submit_turn: turn::SubmitTurnRequest,
    message_attachment: turn::MessageAttachment,
    submit_turn_response: turn::SubmitTurnResponse,
    turn_poll: turn::TurnPollResponse,
    turn_follow_request: turn_follow::TurnFollowRequest,
    turn_follow_event: turn_follow::TurnFollowEvent,
    send_message: turn::SendMessageRequest,
    message_response: turn::MessageResponse,
    settings: settings::SettingsResponse,
    effort_capability: settings::EffortCapability,
    skills: skill::SkillListResponse,
    skill_list_query: skill::SkillListQuery,
    skill_switch_request: skill::SkillSwitchRequest,
    skill_switch: skill::SkillSwitchResponse,
    plugin_list: plugin::PluginListResponse,
    provider_wrapper_settings: plugin::ProviderWrapperSettings,
    save_provider_wrappers: plugin::SaveProviderWrappersRequest,
    plugin_control_preview: plugin::PluginControlPreview,
    install_plugin_request: plugin::InstallPluginRequest,
    plugin_enablement_request: plugin::PluginEnablementRequest,
    set_plugin_secret_binding: plugin::SetPluginSecretBinding,
    plugin_list_query: plugin::PluginListQuery,
    plugin_settings_query: plugin::PluginSettingsQuery,
    save_plugin_settings_section: plugin::SavePluginSettingsSection,
    plugin_settings_section_values: plugin::PluginSettingsSectionValues,
    web_action_modules: plugin::WebActionModules,
    reply_control_offers: plugin::ReplyControlOffers,
    invoke_offered_reply_control: plugin::InvokeOfferedReplyControlRequest,
    invoke_reply_control: plugin::InvokeReplyControlRequest,
    reply_control_outcome: plugin::ReplyControlOutcome,
    turn_graph: turn_graph::TurnGraphResponse,
    propose_turn_graph_request: turn_graph::ProposeTurnGraphRequest,
    activate_turn_graph_request: turn_graph::ActivateTurnGraphRequest,
    turn_graph_diff: turn_graph::TurnGraphDiff,
    save_settings: settings::SaveSettingsRequest,
    settings_change: settings::SettingsChangeRequest,
    settings_choices: settings_choices::SettingsChoicesResponse,
    security_settings: security_settings::SecuritySettingsResponse,
    remembered_answers: question::RememberedAnswerListResponse,
    browser_pages: browser_page::BrowserPageListResponse,
    open_browser_page: browser_page::OpenBrowserPageRequest,
    browser_page_view_query: browser_page::BrowserPageViewQuery,
    browser_page_view: browser_page::BrowserPageView,
    browser_page_input: browser_page::BrowserPageInputRequest,
    browser_page_input_response: browser_page::BrowserPageInputResponse,
    close_browser_page: browser_page::CloseBrowserPageRequest,
    close_browser_page_response: browser_page::CloseBrowserPageResponse,
    agent_questions: agent_question::AgentQuestions,
    respond_to_question: agent_question::RespondToQuestion,
    pending_questions: crate::hosting::ApprovalListResponse,
    answer_pending_question: crate::hosting::ApprovalDecisionRequest,
    pending_question_answer: crate::hosting::ApprovalDecisionResponse,
    switch_permission_preset: permission::SwitchPermissionPresetRequest,
    set_conversation_effort: conversation::SetConversationEffortRequest,
    conversation_effort: conversation::ConversationEffortResponse,
    permission_preset: permission::PermissionPresetResponse,
    setup: permission::SetupResponse,
    answer_setup: permission::AnswerSetupRequest,
    resource_refusal: resource::ResourceRefusal,
    access_status: access::AccessStatusResponse,
    host_sandbox: host::HostSandboxResponse,
    pairing_code: access::PairingCodeResponse,
    pair_client_request: access::PairClientRequest,
    pair_client_response: access::PairClientResponse,
    page_token: page_token::PageTokenResponse,
    page_token_query: page_token::PageTokenQuery,
    save_security_settings: security_settings::SaveSecuritySettingsRequest,
    model_discovery_query: settings::ModelDiscoveryQuery,
    model_discovery: settings::ModelDiscoveryResponse,
    check_model_request: settings::CheckModelRequest,
    model_check: settings::ModelCheckResponse,
    workflow_capabilities: host::WorkflowCapabilitiesResponse,
    provider_capabilities_request: settings::ProviderCapabilitiesRequest,
    provider_capabilities: settings::ProviderCapabilitiesResponse,
    save_provider_settings: settings::SaveProviderSettings,
    restart_status: settings::RestartStatusResponse,
    provider_sign_in_state: provider_signin::ProviderSignInState,
    start_provider_sign_in_request: provider_signin::StartProviderSignInRequest,
    start_provider_sign_in_response: provider_signin::StartProviderSignInResponse,
    create_attachment_request: material::CreateAttachmentRequest,
    queued_attachment: material::QueuedAttachmentResponse,
    attachment_list: material::AttachmentListResponse,
    create_material: material::CreateMaterialRequest,
    promote_material: material::PromoteMaterialRequest,
    material_list: material::MaterialListResponse,
    attached_materials: material::AttachedMaterialsResponse,
    recovery_exports: recovery::RecoveryExportListResponse,
    knowledge_search: knowledge::KnowledgeSearchResponse,
    orientation_find: knowledge::OrientationFindResponse,
    create_schedule_request: schedule::CreateScheduleRequest,
    update_schedule_request: schedule::UpdateScheduleRequest,
    send_run_again_request: schedule::SendRunAgainRequest,
    schedule: schedule::Schedule,
    schedule_list: schedule::ScheduleListResponse,
    schedule_run: schedule::ScheduleRun,
    schedule_run_list: schedule::ScheduleRunListResponse,
    trigger_schedule_response: schedule::TriggerScheduleResponse,
    create_workflow_script_request: workflow::CreateWorkflowScriptRequest,
    update_workflow_script_request: workflow::UpdateWorkflowScriptRequest,
    workflow_script_list: workflow::WorkflowScriptListResponse,
    workflow_script_detail: workflow::WorkflowScriptDetail,
    workflow_argument_contract: workflow::WorkflowArgumentContract,
    start_workflow_run_request: workflow::StartWorkflowRunRequest,
    start_inline_workflow_run_request: workflow::StartInlineWorkflowRunRequest,
    post_workflow_run_event_request: workflow::PostWorkflowRunEventRequest,
    post_workflow_run_event_response: workflow::PostWorkflowRunEventResponse,
    workflow_decision_event_payload: workflow::WorkflowDecisionEventPayload,
    workflow_board: workflow::board::WorkflowBoard,
    workflow_board_follow: workflow::board::BoardFollowRequest,
    workflow_board_receipt: workflow::board::BoardReceipt,
    workflow_board_setup: workflow::board::BoardSetup,
    workflow_board_directory: workflow::board::BoardDirectory,
    workflow_board_post_request: workflow::board::BoardPostRequest,
    workflow_board_post: workflow::board::BoardPost,
    workflow_board_delivery: workflow::board::BoardDelivery,
    workflow_run_standing: workflow::WorkflowRunStanding,
    workflow_run_detail: workflow::WorkflowRunDetailResponse,
    workflow_run_list_query: workflow::WorkflowRunListQuery,
    workflow_run_list: workflow::WorkflowRunListResponse,
    workflow_run_ending_notice: workflow::WorkflowRunEndingNotice,
    answer_workflow_run_hold_request: workflow::AnswerWorkflowRunHoldRequest,
    answer_workflow_run_hold_response: workflow::AnswerWorkflowRunHoldResponse,
    workflow_worker_activity: workflow::WorkflowWorkerActivity,
    workflow_run_status_request: workflow::WorkflowRunStatusRequest,
    delegation_start_result: workflow::DelegationStartResult,
    workflow_run_start_result: workflow::WorkflowRunStartResult,
    workflow_run_started_event: workflow::WorkflowRunStartedEvent,
    workflow_entry_event: workflow::WorkflowEntryEvent,
    workflow_run_completed_event: workflow::WorkflowRunCompletedEvent,
    worker_isolation: workflow::WorkerIsolation,
}
