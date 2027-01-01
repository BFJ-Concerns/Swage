//! Regenerates the committed projections of the wire contract.
//!
//! Running `cargo test -p swage-protocol` rewrites both projections in
//! place, so drift between the Rust types and the committed artifacts
//! shows up as a dirty working tree rather than a silent mismatch:
//!
//! - TypeScript bindings → `frontend/src/lib/protocol/`
//! - JSON Schema (canonical artifact) → `crates/swage-protocol/schema/`
//!
//! A projection whose content has not changed is left untouched: see
//! [`write_projection`].

use std::path::{Path, PathBuf};

use ts_rs::TS;

use swage_protocol::{channel, client, device, hosting, plugin};

#[path = "support/projection_output.rs"]
mod projection_output;
#[path = "support/typescript_against_schema.rs"]
mod typescript_against_schema;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crate lives two levels below the repo root")
        .to_path_buf()
}

#[test]
fn typescript_bindings_are_regenerated() {
    // ts-rs writes every file it exports, changed or not, so it writes to a
    // directory of its own and only what differs is published from there.
    let generated = output_directory("typescript");
    let bindings = repo_root().join("frontend/src/lib/protocol");
    let cfg = ts_rs::Config::new().with_out_dir(&generated);

    use plugin::isolate::{
        CuratorInput, CuratorOutput, PluginCompletionReply, PluginCompletionRequest,
        PluginHandlerContext, ReplyControlInput, SuccessionSummary,
    };
    PluginHandlerContext::export_all(&cfg).expect("export plugin handler context");
    plugin::PluginProcessCallContext::export_all(&cfg).expect("export plugin process context");
    ReplyControlInput::export_all(&cfg).expect("export reply control input");
    PluginCompletionRequest::export_all(&cfg).expect("export plugin completion request");
    PluginCompletionReply::export_all(&cfg).expect("export plugin completion reply");
    plugin::isolate::PluginTurnRequest::export_all(&cfg).expect("export plugin turn request");
    plugin::isolate::PluginTurnReply::export_all(&cfg).expect("export plugin turn reply");
    plugin::isolate::JudgeRequest::export_all(&cfg).expect("export judge request");
    plugin::isolate::JudgeReply::export_all(&cfg).expect("export judge reply");
    CuratorInput::export_all(&cfg).expect("export curator input");
    CuratorOutput::export_all(&cfg).expect("export curator output");
    swage_protocol::provider::ToolResult::export_all(&cfg).expect("export tool dispatch output");
    SuccessionSummary::export_all(&cfg).expect("export succession summary");
    plugin::isolate::ModelReply::export_all(&cfg).expect("export model reply");
    plugin::isolate::ModelRequest::export_all(&cfg).expect("export model request");
    plugin::provider::ProviderInput::export_all(&cfg).expect("export provider input");
    plugin::provider::ProviderReply::export_all(&cfg).expect("export provider reply");
    {
        use plugin::provider_call::{
            ProviderCallReply, ProviderCallRequest, ReplyDecision, RequestDecision,
        };
        ProviderCallRequest::export_all(&cfg).expect("export provider call request");
        RequestDecision::export_all(&cfg).expect("export provider call request decision");
        ProviderCallReply::export_all(&cfg).expect("export provider call reply");
        ReplyDecision::export_all(&cfg).expect("export provider call reply decision");
    }
    client::runtime_settings::RuntimeSettings::export_all(&cfg).expect("export runtime settings");
    write_settings_controls();
    write_provider_addresses();
    write_settings_labels();

    plugin::ContextCompactionOutput::export_all(&cfg).expect("export context compaction");
    plugin::ContextOperation::export_all(&cfg).expect("export context operations");
    plugin::ContextProgramInput::export_all(&cfg).expect("export context input");
    plugin::ContextProgramOutput::export_all(&cfg).expect("export context output");
    hosting::sandbox::SandboxPolicy::export_all(&cfg).expect("export sandbox policy");
    hosting::GitCredentialRequest::export_all(&cfg).expect("export git credential request");
    hosting::GitCredentialResponse::export_all(&cfg).expect("export git credential response");
    hosting::LoginFetchRequest::export_all(&cfg).expect("export login fetch request");
    hosting::LoginFetchResponse::export_all(&cfg).expect("export login fetch response");
    hosting::GitSignRequest::export_all(&cfg).expect("export git sign request");
    hosting::GitSignResponse::export_all(&cfg).expect("export git sign response");
    // Exporting the top-level types pulls in every dependency they
    // reference, so the full surface lands in one pass.
    client::workflow::WorkflowRunEndingNotice::export_all(&cfg).expect("export ending notice");
    client::workflow::AnswerWorkflowRunHoldRequest::export_all(&cfg)
        .expect("export hold answer request");
    client::workflow::AnswerWorkflowRunHoldResponse::export_all(&cfg)
        .expect("export hold answer response");
    client::workflow::WorkflowWorkerActivity::export_all(&cfg).expect("export worker activity");
    client::workflow::WorkflowRunStatusRequest::export_all(&cfg).expect("export status request");
    client::workflow::DelegationStartResult::export_all(&cfg)
        .expect("export delegation start result");
    client::workflow::WorkflowRunStartResult::export_all(&cfg).expect("export run start result");
    client::channel::CreateChannelLinkCodeRequest::export_all(&cfg)
        .expect("export channel link code request");
    client::channel::ChannelLinkCodeResponse::export_all(&cfg)
        .expect("export channel link code response");
    client::channel::ChannelLinkListResponse::export_all(&cfg).expect("export channel links");
    client::channel::ChannelLinkCodeListResponse::export_all(&cfg).expect("export channel codes");
    client::error::ApiErrorBody::export_all(&cfg).expect("export api error body");
    client::host::HostSandboxResponse::export_all(&cfg).expect("export host sandbox");
    client::question::RememberedAnswerListResponse::export_all(&cfg)
        .expect("export remembered answers");
    client::browser_page::BrowserPageListResponse::export_all(&cfg).expect("export browser pages");
    client::browser_page::OpenBrowserPageRequest::export_all(&cfg)
        .expect("export opening a browser page");
    client::browser_page::BrowserPageViewQuery::export_all(&cfg)
        .expect("export browser page view query");
    client::browser_page::BrowserPageView::export_all(&cfg).expect("export browser page view");
    client::browser_page::BrowserPageInputRequest::export_all(&cfg)
        .expect("export browser page input");
    client::browser_page::BrowserPageInputResponse::export_all(&cfg)
        .expect("export how far browser page input got");
    client::browser_page::CloseBrowserPageRequest::export_all(&cfg)
        .expect("export closing a browser page");
    client::browser_page::CloseBrowserPageResponse::export_all(&cfg)
        .expect("export the result of closing a browser page");
    client::permission::SwitchPermissionPresetRequest::export_all(&cfg)
        .expect("export preset switch");
    client::permission::PermissionPresetResponse::export_all(&cfg).expect("export preset");
    client::permission::SetupResponse::export_all(&cfg).expect("export setup");
    client::permission::AnswerSetupRequest::export_all(&cfg).expect("export setup answer");
    client::resource::ResourceRefusal::export_all(&cfg).expect("export refusal");
    client::conversation::SetConversationEffortRequest::export_all(&cfg)
        .expect("export conversation effort request");
    client::conversation::ConversationEffortResponse::export_all(&cfg)
        .expect("export conversation effort");
    client::conversation::ConversationDeletionResponse::export_all(&cfg)
        .expect("export conversation deletion");
    client::topic::TopicDeletionResponse::export_all(&cfg).expect("export topic deletion");
    client::conversation::SetConversationModelRequest::export_all(&cfg)
        .expect("export conversation model request");
    client::conversation::ConversationModelResponse::export_all(&cfg)
        .expect("export conversation model");
    client::websocket::ClientEvent::export_all(&cfg).expect("export client events");
    client::websocket::ServerEvent::export_all(&cfg).expect("export server events");
    client::websocket::ConversationSocketQuery::export_all(&cfg)
        .expect("export conversation socket query");
    client::topic::CreateTopicRequest::export_all(&cfg).expect("export create topic");
    client::topic::UpdateTopicRequest::export_all(&cfg).expect("export update topic");
    client::topic::TopicListResponse::export_all(&cfg).expect("export topics");
    client::memory::MemoryScopeQuery::export_all(&cfg).expect("export memory scope query");
    client::memory::MemoryPageQuery::export_all(&cfg).expect("export memory page query");
    client::memory::MemoryPageListResponse::export_all(&cfg).expect("export memory pages");
    client::memory::MemoryPageResponse::export_all(&cfg).expect("export memory page");
    client::memory::MemoryInstructionRequest::export_all(&cfg)
        .expect("export memory instruction request");
    client::memory::MemoryInstructionResponse::export_all(&cfg)
        .expect("export memory instruction response");
    client::surface::RenameSurfaceRequest::export_all(&cfg).expect("export surface rename");
    client::surface::CreateSurfaceRequest::export_all(&cfg).expect("export create surface");
    client::surface::WriteSurfaceModuleResponse::export_all(&cfg)
        .expect("export write surface module response");
    client::surface::MoveSurfaceModuleRequest::export_all(&cfg)
        .expect("export move surface module request");
    client::surface::DeleteSurfaceModuleResponse::export_all(&cfg)
        .expect("export delete surface module response");
    client::surface::WriteSurfaceModuleRequest::export_all(&cfg)
        .expect("export write surface module");
    client::surface::SurfaceResponse::export_all(&cfg).expect("export surface");
    client::surface::SurfaceListResponse::export_all(&cfg).expect("export surfaces");
    client::surface::CreateSurfaceAnnotationRequest::export_all(&cfg)
        .expect("export create surface annotation");
    client::surface::UpdateSurfaceAnnotationRequest::export_all(&cfg)
        .expect("export update surface annotation");
    client::surface::DeleteSurfaceAnnotationResponse::export_all(&cfg)
        .expect("export delete surface annotation");
    client::surface::SaveSurfaceToLibraryRequest::export_all(&cfg)
        .expect("export save surface to library");
    client::surface::UpdateLibraryEntryRequest::export_all(&cfg)
        .expect("export update library entry");
    client::surface::LibraryEntryResponse::export_all(&cfg).expect("export library entry");
    client::surface::LibraryListResponse::export_all(&cfg).expect("export library list");
    client::surface::TopicDefaultSurfaceRequest::export_all(&cfg)
        .expect("export topic default surface");
    client::topic::CreateWorkspaceAttachmentRequest::export_all(&cfg)
        .expect("export attach workspace");
    client::plugin::PluginListResponse::export_all(&cfg).expect("export plugin list");
    client::plugin::ProviderWrapperSettings::export_all(&cfg)
        .expect("export provider wrapper settings");
    client::plugin::SaveProviderWrappersRequest::export_all(&cfg)
        .expect("export save provider wrappers");
    client::plugin::PluginControlPreview::export_all(&cfg).expect("export plugin control preview");
    client::plugin::InstallPluginRequest::export_all(&cfg).expect("export install plugin");
    client::plugin::PluginEnablementRequest::export_all(&cfg).expect("export plugin enablement");
    client::plugin::SetPluginSecretBinding::export_all(&cfg).expect("export plugin secret binding");
    client::plugin::PluginListQuery::export_all(&cfg).expect("export PluginListQuery");
    client::plugin::PluginSettingsQuery::export_all(&cfg).expect("export PluginSettingsQuery");
    client::plugin::SavePluginSettingsSection::export_all(&cfg)
        .expect("export SavePluginSettingsSection");
    client::plugin::PluginSettingsSectionValues::export_all(&cfg)
        .expect("export plugin section values");
    client::plugin::WebActionModules::export_all(&cfg).expect("export web action modules");
    client::plugin::ReplyControlOffers::export_all(&cfg).expect("export reply control offers");
    client::plugin::InvokeOfferedReplyControlRequest::export_all(&cfg)
        .expect("export offered reply control request");
    client::plugin::InvokeReplyControlRequest::export_all(&cfg)
        .expect("export reply control invocation");
    client::plugin::ReplyControlOutcome::export_all(&cfg).expect("export reply control outcome");
    client::turn_graph::TurnGraphResponse::export_all(&cfg).expect("export turn graph");
    client::turn_graph::ProposeTurnGraphRequest::export_all(&cfg)
        .expect("export propose turn graph");
    client::turn_graph::ActivateTurnGraphRequest::export_all(&cfg)
        .expect("export turn graph activation");
    client::turn_graph::TurnGraphDiff::export_all(&cfg).expect("export turn graph diff");
    client::topic::WorkspaceAttachmentListResponse::export_all(&cfg).expect("export workspaces");
    client::conversation::ConversationListResponse::export_all(&cfg).expect("export conversations");
    client::conversation::RecentSessionsResponse::export_all(&cfg).expect("export recent sessions");
    client::conversation::ConversationResponse::export_all(&cfg)
        .expect("export conversation response");
    client::conversation::CreateConversationRequest::export_all(&cfg)
        .expect("export create conversation request");
    client::conversation::ConversationDetail::export_all(&cfg).expect("export conversation detail");
    client::conversation::ConversationSearchQuery::export_all(&cfg)
        .expect("export conversation search query");
    client::conversation::ConversationSearchResponse::export_all(&cfg)
        .expect("export conversation matches");
    client::conversation::ThreadQuery::export_all(&cfg).expect("export thread query");
    client::conversation::ConversationThreadDetail::export_all(&cfg)
        .expect("export conversation thread");
    client::context::TurnContextResponse::export_all(&cfg).expect("export turn context");
    client::provider_account::TranslatedRequestEnvelope::export_all(&cfg)
        .expect("export translated request envelope");
    client::turn::SubmitTurnRequest::export_all(&cfg).expect("export submit turn");
    client::turn::SubmitTurnResponse::export_all(&cfg).expect("export submit turn response");
    client::conversation::RecentSessionsQuery::export_all(&cfg)
        .expect("export recent session filters");
    client::turn::TurnListQuery::export_all(&cfg).expect("export turn filters");
    client::turn::TurnListResponse::export_all(&cfg).expect("export turn listing");
    client::turn::TurnPollResponse::export_all(&cfg).expect("export turn polling");
    client::turn_follow::TurnFollowRequest::export_all(&cfg).expect("export follow request");
    client::turn_follow::TurnFollowEvent::export_all(&cfg).expect("export follow events");
    client::turn::SendMessageRequest::export_all(&cfg).expect("export send message");
    client::turn::MessageResponse::export_all(&cfg).expect("export message response");
    client::settings::SettingsResponse::export_all(&cfg).expect("export settings");
    client::settings_choices::SettingsChoicesResponse::export_all(&cfg)
        .expect("export settings choices");
    client::settings::EffortCapability::export_all(&cfg).expect("export effort capability");
    client::settings::SaveSettingsRequest::export_all(&cfg).expect("export save settings");
    client::settings::SettingsChangeRequest::export_all(&cfg).expect("export settings change");
    client::settings::ModelDiscoveryQuery::export_all(&cfg).expect("export model discovery query");
    client::host::WorkflowCapabilitiesResponse::export_all(&cfg)
        .expect("export workflow capabilities");
    client::settings::ModelDiscoveryResponse::export_all(&cfg).expect("export model discovery");
    client::settings::CheckModelRequest::export_all(&cfg).expect("export model check request");
    client::settings::ModelCheckResponse::export_all(&cfg).expect("export model check");
    client::settings::ProviderCapabilitiesRequest::export_all(&cfg)
        .expect("export provider capabilities request");
    client::settings::ProviderCapabilitiesResponse::export_all(&cfg)
        .expect("export provider capabilities");
    client::settings::RestartStatusResponse::export_all(&cfg).expect("export restart status");
    client::security_settings::SecuritySettingsResponse::export_all(&cfg)
        .expect("export security settings");
    client::security_settings::SaveSecuritySettingsRequest::export_all(&cfg)
        .expect("export save security settings");
    client::access::AccessStatusResponse::export_all(&cfg).expect("export access status");
    client::access::PairingCodeResponse::export_all(&cfg).expect("export pairing code");
    client::access::PairClientRequest::export_all(&cfg).expect("export pair client");
    client::access::PairClientResponse::export_all(&cfg).expect("export pair client response");
    client::page_token::PageTokenResponse::export_all(&cfg).expect("export page token");
    client::page_token::PageTokenQuery::export_all(&cfg).expect("export page token query");
    client::material::CreateAttachmentRequest::export_all(&cfg).expect("export attachment request");
    client::material::QueuedAttachmentResponse::export_all(&cfg).expect("export queued attachment");
    client::material::AttachmentListResponse::export_all(&cfg).expect("export attachments");
    client::material::CreateMaterialRequest::export_all(&cfg).expect("export material request");
    client::material::PromoteMaterialRequest::export_all(&cfg).expect("export material promotion");
    client::material::MaterialListResponse::export_all(&cfg).expect("export materials");
    client::material::AttachedMaterialsResponse::export_all(&cfg)
        .expect("export attached materials");
    client::recovery::RecoveryExportListResponse::export_all(&cfg).expect("export recovery list");
    client::topic::SetDefaultAgentRequest::export_all(&cfg).expect("export default agent choice");
    client::topic::DirectoryListing::export_all(&cfg).expect("export directory listing");
    client::topic::DirectoryQuery::export_all(&cfg).expect("export directory query");
    client::topic::UpdateWorkspaceTrustRequest::export_all(&cfg).expect("export workspace trust");
    client::topic::RelinkWorkspaceAttachmentRequest::export_all(&cfg)
        .expect("export workspace relink request");
    client::conversation::CreateConversationBranchRequest::export_all(&cfg)
        .expect("export conversation branch request");
    client::conversation::ConversationBranchResponse::export_all(&cfg)
        .expect("export conversation branch");
    client::conversation::ConversationBranchListResponse::export_all(&cfg)
        .expect("export conversation branch list");
    client::docs::DocumentListResponse::export_all(&cfg).expect("export document list");
    client::docs::DocumentResponse::export_all(&cfg).expect("export document");
    client::voice::TranscribeAudioResponse::export_all(&cfg)
        .expect("export transcription response");
    client::voice::SynthesiseSpeechResponse::export_all(&cfg).expect("export speech response");
    client::knowledge::KnowledgeSearchResponse::export_all(&cfg)
        .expect("export knowledge search response");
    client::knowledge::OrientationFindResponse::export_all(&cfg)
        .expect("export orientation find response");
    client::voice::VoiceCapabilitiesResponse::export_all(&cfg).expect("export voice capabilities");
    client::voice::TranscribeAudioRequest::export_all(&cfg).expect("export transcription");
    client::voice::SynthesiseSpeechRequest::export_all(&cfg).expect("export speech synthesis");
    client::provider_signin::StartProviderSignInRequest::export_all(&cfg)
        .expect("export sign-in request");
    client::provider_signin::StartProviderSignInResponse::export_all(&cfg)
        .expect("export sign-in response");
    client::provider_signin::ProviderSignInState::export_all(&cfg).expect("export sign-in state");
    client::schedule::CreateScheduleRequest::export_all(&cfg).expect("export create");
    client::schedule::UpdateScheduleRequest::export_all(&cfg).expect("export update");
    client::schedule::SendRunAgainRequest::export_all(&cfg).expect("export send again");
    client::schedule::Schedule::export_all(&cfg).expect("export schedule");
    client::schedule::ScheduleListResponse::export_all(&cfg).expect("export list");
    client::schedule::ScheduleRunListResponse::export_all(&cfg).expect("export runs");
    client::schedule::TriggerScheduleResponse::export_all(&cfg).expect("export trigger");
    client::workflow::CreateWorkflowScriptRequest::export_all(&cfg)
        .expect("export workflow create");
    client::workflow::UpdateWorkflowScriptRequest::export_all(&cfg)
        .expect("export workflow update");
    client::workflow::WorkflowScriptListResponse::export_all(&cfg)
        .expect("export workflow scripts");
    client::workflow::WorkflowScriptDetail::export_all(&cfg)
        .expect("export workflow script detail");
    client::workflow::WorkflowArgumentContract::export_all(&cfg)
        .expect("export workflow argument contract");
    client::workflow::StartWorkflowRunRequest::export_all(&cfg)
        .expect("export workflow run request");
    client::workflow::StartInlineWorkflowRunRequest::export_all(&cfg)
        .expect("export inline workflow run request");
    client::workflow::PostWorkflowRunEventRequest::export_all(&cfg)
        .expect("export workflow event post request");
    client::workflow::PostWorkflowRunEventResponse::export_all(&cfg)
        .expect("export workflow event post response");
    client::workflow::WorkflowDecisionEventPayload::export_all(&cfg)
        .expect("export workflow decision event payload");
    client::workflow::board::WorkflowBoard::export_all(&cfg).expect("export WorkflowBoard");
    client::workflow::board::BoardFollowRequest::export_all(&cfg)
        .expect("export BoardFollowRequest");
    client::workflow::board::BoardReceipt::export_all(&cfg).expect("export BoardReceipt");
    client::workflow::board::BoardSetup::export_all(&cfg).expect("export BoardSetup");
    client::workflow::board::BoardDirectory::export_all(&cfg).expect("export BoardDirectory");
    client::workflow::board::BoardPostRequest::export_all(&cfg).expect("export BoardPostRequest");
    client::workflow::board::BoardPost::export_all(&cfg).expect("export BoardPost");
    client::workflow::board::BoardDelivery::export_all(&cfg).expect("export BoardDelivery");
    client::workflow::WorkflowRunStanding::export_all(&cfg).expect("export workflow standing");
    client::workflow::WorkflowRunDetailResponse::export_all(&cfg).expect("export workflow detail");
    client::workflow::WorkflowRunListQuery::export_all(&cfg).expect("export workflow runs query");
    client::workflow::WorkflowRunListResponse::export_all(&cfg).expect("export workflow runs");
    client::workflow::WorkflowRunStartedEvent::export_all(&cfg)
        .expect("export workflow started event");
    client::workflow::WorkflowEntryEvent::export_all(&cfg).expect("export workflow entry event");
    client::workflow::WorkflowRunCompletedEvent::export_all(&cfg)
        .expect("export workflow completed event");
    client::workflow::WorkerIsolation::export_all(&cfg).expect("export worker isolation");
    client::skill::SkillListResponse::export_all(&cfg).expect("export skill catalogue");
    client::skill::SkillListQuery::export_all(&cfg).expect("export skill catalogue query");
    client::skill::SkillSwitchRequest::export_all(&cfg).expect("export skill switch request");
    client::skill::SkillSwitchResponse::export_all(&cfg).expect("export skill switch");
    hosting::CreateSecretRequest::export_all(&cfg).expect("export secret creation request");
    hosting::RotateSecretRequest::export_all(&cfg).expect("export secret rotation request");
    hosting::GenerateSecretRequest::export_all(&cfg).expect("export secret generation request");
    hosting::ChangeSecretRequest::export_all(&cfg).expect("export secret change request");
    hosting::SecretRemovalResponse::export_all(&cfg).expect("export secret removal response");
    hosting::LoginRequestQuery::export_all(&cfg).expect("export login request query");
    hosting::LoginRequestListResponse::export_all(&cfg).expect("export login requests");
    hosting::StoreRequestedLoginRequest::export_all(&cfg).expect("export requested login");
    hosting::AllowStoredLoginRequest::export_all(&cfg).expect("export allowed login");
    hosting::SecretValidationResponse::export_all(&cfg).expect("export secret validation response");
    hosting::SecretListResponse::export_all(&cfg).expect("export governed secret choices");
    hosting::PresenceSnapshotResponse::export_all(&cfg).expect("export hosting presence");
    hosting::ApprovalListResponse::export_all(&cfg).expect("export hosting approvals");
    hosting::ApprovalDecisionRequest::export_all(&cfg).expect("export hosting approval decision");
    hosting::ApprovalDecisionResponse::export_all(&cfg).expect("export hosting approval answer");
    hosting::OperatorOverviewResponse::export_all(&cfg).expect("export operator overview");
    hosting::OperatorHistoryResponse::export_all(&cfg).expect("export operator history");
    hosting::RunListQuery::export_all(&cfg).expect("export supervised run query");
    hosting::RunListResponse::export_all(&cfg).expect("export supervised run list");
    hosting::RunDetailResponse::export_all(&cfg).expect("export supervised run detail");
    hosting::OperatorUsageQuery::export_all(&cfg).expect("export operator usage query");
    hosting::OperatorUsageResponse::export_all(&cfg).expect("export operator usage");
    hosting::PromptCacheRecordQuery::export_all(&cfg).expect("export prompt cache query");
    hosting::PromptCacheRecordResponse::export_all(&cfg).expect("export prompt cache record");
    hosting::ModelCallQuery::export_all(&cfg).expect("export model call query");
    hosting::ModelCallListResponse::export_all(&cfg).expect("export model calls");
    hosting::AuditEventListResponse::export_all(&cfg).expect("export audit events");
    hosting::AgentDefinitionScopeQuery::export_all(&cfg).expect("export agent definition query");
    hosting::CreateAgentDefinitionRequest::export_all(&cfg)
        .expect("export agent definition create");
    hosting::UpdateAgentDefinitionRequest::export_all(&cfg)
        .expect("export agent definition update");
    hosting::AgentDefinitionListResponse::export_all(&cfg).expect("export agent definition list");
    hosting::EffectiveAgentDefinitionListResponse::export_all(&cfg)
        .expect("export effective agent definition list");
    hosting::AgentDefinitionMutationResponse::export_all(&cfg)
        .expect("export agent definition mutation");
    hosting::KnowledgeMirrorRegenerateResponse::export_all(&cfg)
        .expect("export knowledge mirror regenerate");
    device::RegisterDeviceRequest::export_all(&cfg).expect("export device registration");
    device::DeviceListResponse::export_all(&cfg).expect("export device list");
    device::DeviceFrame::export_all(&cfg).expect("export device frames");
    device::GatewayFrame::export_all(&cfg).expect("export gateway frames");
    swage_protocol::text_cuts::TextAroundCuts::export_all(&cfg).expect("export text cuts");
    channel::DevDmInboundRequest::export_all(&cfg).expect("export direct-message inbound");
    channel::DevThreadInboundRequest::export_all(&cfg).expect("export thread inbound");
    channel::ChannelInboundResponse::export_all(&cfg).expect("export channel response");
    channel::DeliveryLogQuery::export_all(&cfg).expect("export delivery query");
    channel::DeliveryLogResponse::export_all(&cfg).expect("export delivery log");
    channel::ChannelStatusListResponse::export_all(&cfg).expect("export channel status");

    publish_typescript(&generated, &bindings);
    std::fs::remove_dir_all(&generated).expect("remove generated TypeScript directory");

    // A handler reads an answer's age as a JavaScript number, which the
    // isolate hands it: a `bigint` binding would tell its author otherwise.
    let evidence = std::fs::read_to_string(bindings.join("ProviderEvidence.ts"))
        .expect("the evidence binding");
    assert!(evidence.contains("age_seconds: number"), "{evidence}");

    let create_topic = std::fs::read_to_string(
        repo_root().join("frontend/src/lib/protocol/CreateTopicRequest.ts"),
    )
    .expect("read generated create-topic binding");
    assert!(create_topic.contains("description?: string"));

    for type_name in ["ProviderSettings", "SaveProviderSettings"] {
        let binding = std::fs::read_to_string(
            repo_root().join(format!("frontend/src/lib/protocol/{type_name}.ts")),
        )
        .expect("read generated provider settings binding");
        assert!(
            binding.contains("worker_staleness_threshold_ms?: bigint | null"),
            "{type_name} must admit the null emitted for an unset threshold: {binding}"
        );
    }

    assert_defaulted_fields_reach_typescript_as_optional();

    assert_option_fields_project_as_optional_nullable(
        &repo_root().join("frontend/src/lib/protocol"),
    );

    let disagreements = typescript_against_schema::disagreements(
        &surface_schemas(),
        &repo_root().join("frontend/src/lib/protocol"),
    );
    assert!(
        disagreements.is_empty(),
        "{} TypeScript member(s) reject a value the canonical schema accepts:\n{}",
        disagreements.len(),
        disagreements.join("\n")
    );
}

/// The canonical schema of every published surface, as written to disk.
fn surface_schemas() -> Vec<serde_json::Value> {
    fn schema<T: schemars::JsonSchema>() -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(T)).expect("schema serialises")
    }
    vec![
        schema::<client::ClientSurface>(),
        schema::<device::DeviceSurface>(),
        schema::<channel::ChannelSurface>(),
        schema::<hosting::HostingSurface>(),
        schema::<plugin::PluginProcessSurface>(),
        schema::<plugin::isolate::PluginIsolateSurface>(),
        schema::<plugin::provider::PluginProviderSurface>(),
        schema::<plugin::provider_call::PluginProviderCallSurface>(),
    ]
}

/// A field the wire contract fills in for itself when the sender omits it.
struct DefaultedField {
    type_name: String,
    wire_name: String,
    location: String,
}

/// Every `#[serde(default)]` field must reach TypeScript as an optional
/// property: a sender that legitimately leaves one out is accepted on the
/// wire, so a projection that demands it turns a valid request into a
/// type error.
fn assert_defaulted_fields_reach_typescript_as_optional() {
    let directory = repo_root().join("frontend/src/lib/protocol");
    let fields = defaulted_fields();

    // Guards the reader below against silently matching nothing: the
    // sweep only means something while it still finds a field known to
    // be defaulted.
    assert!(
        fields.iter().any(
            |field| field.type_name == "CreateTopicRequest" && field.wire_name == "description"
        ),
        "the source sweep stopped finding defaulted fields",
    );

    let mut required = Vec::new();
    for field in fields {
        // A type with no binding on disk has no TypeScript projection —
        // the regeneration above never touched it.
        let Ok(binding) =
            std::fs::read_to_string(directory.join(format!("{}.ts", field.type_name)))
        else {
            continue;
        };
        if !binding.contains(&format!("{}?:", field.wire_name)) {
            required.push(format!(
                "{} — {}.{}",
                field.location, field.type_name, field.wire_name
            ));
        }
    }

    assert!(
        required.is_empty(),
        "defaulted fields projected as required TypeScript properties:\n{}",
        required.join("\n"),
    );
}

/// Reads the defaulted fields out of the crate's own source, so a field
/// gains coverage the day it is declared rather than when someone
/// remembers to extend a list here.
fn defaulted_fields() -> Vec<DefaultedField> {
    let mut sources = Vec::new();
    collect_rust_sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut sources,
    );
    sources.sort();

    let mut fields = Vec::new();
    let mut declared = 0usize;

    for path in &sources {
        let source = std::fs::read_to_string(path).expect("read protocol source");
        declared += source.matches("#[serde(default").count();

        let mut owner: Option<String> = None;
        let mut attributes: Vec<&str> = Vec::new();
        for (index, line) in source.lines().enumerate() {
            let line = line.trim();
            if let Some(name) = declared_type(line) {
                owner = Some(name.to_owned());
                attributes.clear();
            } else if line.starts_with("#[") {
                attributes.push(line);
            } else if let Some(name) = declared_field(line) {
                if attributes
                    .iter()
                    .any(|attribute| attribute.starts_with("#[serde(default"))
                {
                    fields.push(DefaultedField {
                        type_name: owner.clone().expect("field declared inside a type"),
                        wire_name: wire_name(name, &attributes),
                        location: format!("{}:{}", path.display(), index + 1),
                    });
                }
                attributes.clear();
            } else if !line.is_empty() && !line.starts_with("//") {
                attributes.clear();
            }
        }
    }

    // Every `#[serde(default)]` in the crate must have landed on a field
    // the reader recognised; a shortfall means the sweep skipped one.
    assert_eq!(
        fields.len(),
        declared,
        "the source sweep missed a #[serde(default)] attribute",
    );
    fields
}

fn collect_rust_sources(directory: &Path, into: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).expect("read protocol source directory") {
        let path = entry.expect("read protocol source entry").path();
        if path.is_dir() {
            collect_rust_sources(&path, into);
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
            into.push(path);
        }
    }
}

/// The struct or enum a `struct Foo {` / `enum Foo {` line opens, or the
/// section type a settings declaration's `section … as Foo / PartialFoo {`
/// line names.
fn declared_type(line: &str) -> Option<&str> {
    if line.starts_with("section ") {
        let (_, named) = line.split_once(" as ")?;
        return named.split_whitespace().next();
    }
    let rest = line.strip_prefix("pub ").unwrap_or(line);
    let rest = rest
        .strip_prefix("struct ")
        .or_else(|| rest.strip_prefix("enum "))?;
    let name = rest
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()?;
    (!name.is_empty()).then_some(name)
}

/// Project just the editable sections into the browser bundle. Keep the keys
/// literal so a control addresses the same section as the Settings payload.
fn write_settings_controls() {
    let mut schema = schemars::generate::SchemaSettings::draft2020_12()
        .with(|settings| settings.inline_subschemas = true)
        .into_generator()
        .into_root_schema_for::<client::runtime_settings::RuntimeSettings>()
        .to_value();
    schema.sort_all_objects();
    let mut sections = Vec::new();
    for (section, definition) in schema["properties"].as_object().expect("runtime sections") {
        sections.push(serde_json::json!({
            "section": section,
            "panel": definition["x-settings-panel"].as_str().expect("settings panel"),
            "fields": definition["properties"],
            "saveRoute": definition["x-settings-save-route"].as_str().expect("settings save route"),
        }));
    }
    let mut controls = serde_json::Value::from(sections);
    controls.sort_all_objects();
    let body = serde_json::to_string_pretty(&controls).expect("settings controls serialise");
    write_projection(
        &repo_root().join("frontend/src/lib/protocol/settings-controls.ts"),
        &format!(
            "// Generated from the runtime settings schema.\nexport const settingsControls = {body} as const;\n"
        ),
    );
}

/// The address Settings shows before a key is sent must be the one a
/// provider uses. Use the wire spelling of each protocol as the index.
fn write_provider_addresses() {
    use client::settings::ProviderProtocol as Protocol;
    let protocols = [
        Protocol::OpenAi,
        Protocol::OpenAiResponses,
        Protocol::Anthropic,
        Protocol::Google,
        Protocol::OpenRouter,
        Protocol::Codex,
        Protocol::Antigravity,
        Protocol::ClaudeSubscription,
        Protocol::Plugin,
    ];
    let mut addresses = serde_json::Map::new();
    for protocol in protocols {
        let name = serde_json::to_value(&protocol).expect("protocol serialises");
        addresses.insert(
            name.as_str().expect("protocol name").to_owned(),
            protocol.default_base_url().into(),
        );
    }
    let body = serde_json::to_string_pretty(&addresses).expect("addresses serialise");
    write_projection(
        &repo_root().join("frontend/src/lib/protocol/provider-addresses.ts"),
        &format!(
            "// Generated from ProviderProtocol in swage-protocol.\nimport type {{ ProviderProtocol }} from \"./ProviderProtocol\";\nexport const providerAddresses = {body} as const satisfies Record<ProviderProtocol, string>;\n"
        ),
    );
}

/// Project the Settings document's labels into the browser bundle, so a
/// Settings form shows a setting under the words its record names it by.
fn write_settings_labels() {
    let tables = [
        (
            "settingsLabels",
            &*client::settings_labels::SETTINGS_DOCUMENT,
        ),
        (
            "securitySettingsLabels",
            &*client::settings_labels::SECURITY_SETTINGS,
        ),
        (
            "topicSettingsLabels",
            &*client::settings_labels::TOPIC_SETTINGS,
        ),
    ];
    let mut output = "// Generated from the Settings labels in swage-protocol.\n".to_owned();
    for (name, table) in tables {
        let body =
            serde_json::to_string_pretty(table.by_pattern()).expect("settings labels serialise");
        output.push_str(&format!("export const {name} = {body} as const;\n"));
    }
    write_projection(
        &repo_root().join("frontend/src/lib/protocol/settings-labels.ts"),
        &output,
    );
}

/// The field a `name: Type,` line declares, in a struct body or an
/// enum variant's.
fn declared_field(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("pub ").unwrap_or(line);
    let (name, tail) = rest.split_once(':')?;
    if tail.starts_with(':') {
        return None;
    }
    let name = name.trim();
    let plain = name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    (!name.is_empty() && plain).then_some(name)
}

/// The name the field carries on the wire — its own, unless serde renames it.
fn wire_name(field: &str, attributes: &[&str]) -> String {
    for attribute in attributes {
        if !attribute.starts_with("#[serde(") {
            continue;
        }
        if let Some((_, rest)) = attribute.split_once("rename = \"")
            && let Some((renamed, _)) = rest.split_once('"')
        {
            return renamed.to_owned();
        }
    }
    field.to_owned()
}

/// A directory of this process's own under Cargo's directory for tests'
/// files, for output that is not to be published as it stands.
fn output_directory(name: &str) -> PathBuf {
    let directory =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("create projection output directory");
    directory
}

/// Write a projection only where its content differs from what is there.
///
/// Tests in this crate and in the gateway are compiled with some of these
/// files in them, and Cargo goes by a file's modification time: writing the
/// same content again makes the next build compile both crates again.
fn write_projection(path: &Path, content: &str) {
    if std::fs::read(path).is_ok_and(|current| current == content.as_bytes()) {
        return;
    }
    std::fs::write(path, content)
        .unwrap_or_else(|error| panic!("write projection {}: {error}", path.display()));
}

/// Bring the published bindings up to date with the ones just generated.
///
/// ts-rs preserves trailing spaces around documented enum fields. They are
/// taken off here so the committed projection also satisfies the repository
/// whitespace gate.
fn publish_typescript(generated: &Path, bindings: &Path) {
    for entry in std::fs::read_dir(generated).expect("read generated TypeScript directory") {
        let entry = entry.expect("read generated TypeScript entry");
        let source = std::fs::read_to_string(entry.path()).expect("read generated TypeScript file");
        let normalised = source
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        write_projection(&bindings.join(entry.file_name()), &normalised);
    }
}

/// The OpenAPI document and the TypeScript client are projections of the
/// route manifest; like the schema, they are rewritten in place so drift
/// shows as a dirty tree at the gate.
fn client_route_projections_are_regenerated() {
    write_json_projection("client-openapi.json", client::openapi::document());

    let client_path = repo_root().join("frontend/src/lib/protocol/client.ts");
    write_projection(&client_path, &client::typescript_client::render());
}

fn client_schema_is_regenerated() {
    write_schema::<client::ClientSurface>("client.json");
}

fn device_schema_is_regenerated() {
    write_schema::<device::DeviceSurface>("device.json");
}

fn channel_schema_is_regenerated() {
    write_schema::<channel::ChannelSurface>("channel.json");
}

fn hosting_schema_is_regenerated() {
    write_schema::<hosting::HostingSurface>("hosting.json");
}

#[test]
fn plugin_process_schema_is_regenerated() {
    write_schema::<plugin::PluginProcessSurface>("plugin-process.json");
}
#[test]
fn plugin_isolate_schema_is_regenerated() {
    write_schema::<plugin::isolate::PluginIsolateSurface>("plugin-isolate.json");
}

#[test]
fn plugin_provider_schema_is_regenerated() {
    write_schema::<plugin::provider::PluginProviderSurface>("plugin-provider.json");
}

#[test]
fn plugin_provider_call_schema_is_regenerated() {
    write_schema::<plugin::provider_call::PluginProviderCallSurface>("plugin-provider-call.json");
}

#[test]
fn sandbox_schema_is_regenerated() {
    write_schema::<swage_protocol::sandbox::SandboxSurface>("sandbox.json");
}

fn write_schema<T: schemars::JsonSchema>(name: &str) {
    let schema = schemars::schema_for!(T);
    write_json_projection(
        name,
        serde_json::to_value(schema).expect("schema serialises"),
    );
}

/// Every JSON projection has the same byte representation across feature sets.
fn write_json_projection(name: &str, document: serde_json::Value) {
    let rendered = render_json_projection(document);

    let schema_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("schema")
        .join(name);
    std::fs::create_dir_all(schema_path.parent().expect("schema dir")).expect("create schema dir");
    write_projection(&schema_path, &rendered);
}

fn render_json_projection(mut document: serde_json::Value) -> String {
    document.sort_all_objects();
    serde_json::to_string_pretty(&document).expect("projection serialises") + "\n"
}

/// The one projection rule for `Option<T>` fields: the JSON Schema leaves
/// them out of `required` and admits null, so the TypeScript member is
/// `name?: T | null` — never the required-nullable `name: T | null`, which
/// would make the two projections disagree about whether a producer may
/// omit the key. Every struct in the crate carries
/// `#[ts(optional_fields = nullable)]`; this reads the generated bindings
/// back so a struct that forgets it fails here rather than in a client.
fn assert_option_fields_project_as_optional_nullable(bindings: &Path) {
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(bindings).expect("generated bindings directory") {
        let path = entry.expect("binding entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("ts") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read binding");
        let declaration: String = text
            .lines()
            .filter(|line| {
                let trimmed = line.trim_start();
                !(trimmed.starts_with("/**")
                    || trimmed.starts_with('*')
                    || trimmed.starts_with("//"))
            })
            .collect::<Vec<_>>()
            .join(" ");
        for member in declaration.split(", ") {
            let Some((name, ty)) = member.split_once(": ") else {
                continue;
            };
            let name = name.trim().trim_start_matches('{').trim();
            let is_identifier =
                !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if is_identifier
                && ty
                    .trim_end_matches(&[',', ' ', '}', ';'][..])
                    .ends_with("| null")
            {
                offenders.push(format!("{}: {name}", path.display()));
            }
        }
    }
    offenders.sort();
    assert!(
        offenders.is_empty(),
        "{} required-nullable member(s) in the generated bindings; every struct deriving TS carries #[ts(optional_fields = nullable)]:\n{}",
        offenders.len(),
        offenders.join("\n")
    );
}
