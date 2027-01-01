// Shared frontend types. Wire-contract types are generated from swage-protocol;
// this module remains a compatibility barrel while the non-wire UI state below
// stays authored locally.

import type { TopicResponse } from "./protocol/TopicResponse";
import type { WorkspaceAttachmentResponse } from "./protocol/WorkspaceAttachmentResponse";

import type { CreateTopicRequest as WireCreateTopicRequest } from "./protocol/CreateTopicRequest";
import type { UpdateTopicRequest as WireUpdateTopicRequest } from "./protocol/UpdateTopicRequest";
import type { CreateWorkspaceAttachmentRequest as WireCreateWorkspaceAttachmentRequest } from "./protocol/CreateWorkspaceAttachmentRequest";

export type CreateTopicRequest = Omit<WireCreateTopicRequest, "description"> & { description?: string };
export type UpdateTopicRequest = WireUpdateTopicRequest;
export type CreateWorkspaceAttachmentRequest = Omit<
  WireCreateWorkspaceAttachmentRequest,
  "set_as_default" | "permissions"
> & {
  set_as_default?: boolean;
  permissions?: string[];
};
export type { UpdateWorkspaceTrustRequest } from "./protocol/UpdateWorkspaceTrustRequest";

export type Topic = TopicResponse & {
  /** Settings belong to this record, but session requests omit its id. */
  isGeneral?: boolean;
  /** Client-side recency marker until the gateway persists last_opened_at. */
  last_opened_at?: string | null;
};
export type WorkspaceAttachment = WorkspaceAttachmentResponse;
export type { ProviderProtocol } from "./protocol/ProviderProtocol";
export type { ToolConfig } from "./protocol/ToolConfig";
export type { PythonExecuteToolConfig } from "./protocol/PythonExecuteToolConfig";
export type { SearchProviderConfig } from "./protocol/SearchProviderConfig";
export type { PricingConfig } from "./protocol/PricingConfig";
export type { ModelPricing } from "./protocol/ModelPricing";
export type { ObservabilityConfig } from "./protocol/ObservabilityConfig";
export type { CommunicationConfig } from "./protocol/CommunicationConfig";
export type { ContextTransferConfig } from "./protocol/ContextTransferConfig";
export type { ContextTransferTargetConfig } from "./protocol/ContextTransferTargetConfig";
export type { ContextTransferMode } from "./protocol/ContextTransferMode";
export type { ContextTransferField } from "./protocol/ContextTransferField";
export type { ApprovalTimeoutPolicy } from "./protocol/ApprovalTimeoutPolicy";
export type { RequireApprovalEntry } from "./protocol/RequireApprovalEntry";
export type { HitlConfig } from "./protocol/HitlConfig";
export type { ContextConfig } from "./protocol/ContextConfig";
export type { DiscoveredModel } from "./protocol/DiscoveredModel";
export type { ModelDiscoveryResponse } from "./protocol/ModelDiscoveryResponse";
export type { RestartStatusResponse } from "./protocol/RestartStatusResponse";

import type { ProviderSettings as WireProviderSettings } from "./protocol/ProviderSettings";
import type { ModelSettings as WireModelSettings } from "./protocol/ModelSettings";
import type { GenerationPresetConfig as WireGenerationPresetConfig } from "./protocol/GenerationPresetConfig";
import type { SandboxConfig as WireSandboxConfig } from "./protocol/SandboxConfig";
import type { SettingsResponse as WireSettingsResponse } from "./protocol/SettingsResponse";
import type { SaveSettingsRequest as WireSaveSettingsRequest } from "./protocol/SaveSettingsRequest";

export type ProviderSettings = Omit<
  WireProviderSettings,
  "api_key_secret_ref" | "api_key_env" | "command" | "state_dir"
> & {
  api_key_secret_ref?: string | null;
  api_key_env?: string | null;
  api_key?: string;
  // The choice a paste hides when it cannot follow a saved provider.
  // Both fields empty means no key. Never keep a copy of the paste here.
  keyBeforePaste?: Pick<WireProviderSettings, "api_key_secret_ref" | "api_key_env">;
  command?: string | null;
  state_dir?: string | null;
};
export type ModelSettings = Omit<WireModelSettings, "context_window" | "capabilities"> & {
  context_window?: number | null;
  capabilities?: WireModelSettings["capabilities"];
};
export type GenerationPresetConfig = Omit<
  WireGenerationPresetConfig,
  "max_tokens" | "temperature" | "metadata"
> & {
  max_tokens?: number | null;
  temperature?: number | null;
  metadata?: unknown | null;
};
export type SandboxConfig = WireSandboxConfig;
export type SettingsResponse = Omit<
  WireSettingsResponse,
  "providers" | "models" | "generation_presets" | "sandbox"
> & {
  providers: Record<string, ProviderSettings>;
  models: Record<string, ModelSettings>;
  generation_presets: Record<string, GenerationPresetConfig>;
  sandbox: SandboxConfig;
};
export type SettingsPayload = Omit<
  WireSaveSettingsRequest,
  "models" | "generation_presets"
> & {
  models: Record<string, ModelSettings>;
  generation_presets: Record<string, GenerationPresetConfig>;
};
export type ProviderDiscoveryDraft = Omit<ProviderSettings, "has_credential" | "api_key" | "keyBeforePaste">;

import type { ConversationSummary as WireConversationSummary } from "./protocol/ConversationSummary";
import type { ConversationDetail as WireConversationDetail } from "./protocol/ConversationDetail";
import type { PermissionPreset } from "./protocol/PermissionPreset";
import type { ConversationResponse as WireConversationResponse } from "./protocol/ConversationResponse";
import type { MessageView as WireMessageView } from "./protocol/MessageView";
import type { MessageOrigin } from "./protocol/MessageOrigin";
export type { MessageOrigin };
import type { ToolCallView as WireToolCallView } from "./protocol/ToolCallView";
import type { ConversationThreadDetail as WireConversationThreadDetail } from "./protocol/ConversationThreadDetail";
export type { ConversationBranchResponse as ConversationBranch } from "./protocol/ConversationBranchResponse";

export type ConversationSummary = Omit<WireConversationSummary, "selected_model_id"> & {
  selected_model_id?: string | null;
};
export type ConversationResponse = Omit<WireConversationResponse, "selected_model_id"> & {
  selected_model_id?: string | null;
};
export type { ActiveHelperView } from "./protocol/ActiveHelperView";
export type { QueuedMessageView } from "./protocol/QueuedMessageView";
import type { PermissionChoice } from "./ways-of-running";
import type { QueuedMessageView as WireQueuedMessageView } from "./protocol/QueuedMessageView";
export type ConversationDetail = Omit<
  WireConversationDetail,
  | "messages"
  | "selected_model_id"
  | "root_thread_id"
  | "most_recent_thread_id"
  | "queued"
  | "permission_preset"
  | "ask_before_changes"
> & {
  selected_model_id?: string | null;
  // How the session runs; a detail built locally for a just-created
  // conversation learns it on the first fetch.
  permission_preset?: PermissionPreset;
  ask_before_changes?: boolean;
  // The thread the detail's messages belong to; a detail built locally for
  // a just-created conversation learns it on the first fetch.
  root_thread_id?: string;
  // The thread something last happened on, among the root and the branches
  // not set aside: where the conversation opens when nothing names a thread.
  // A just-created conversation has only its root.
  most_recent_thread_id?: string;
  messages: MessageView[];
  // A branch can already be working before it has any message rows.
  processing?: boolean;
  // Messages held behind a running turn; absent when nothing waits.
  queued?: WireQueuedMessageView[];
  input_tokens?: number | null;
  output_tokens?: number | null;
};
export type ConversationThreadDetail = Omit<WireConversationThreadDetail, "messages"> & {
  messages: MessageView[];
};

import type { MessagePart } from "./message-parts";
export type { MessagePart } from "./message-parts";

export type ToolCallView = Omit<
  WireToolCallView,
  "arguments" | "result" | "status" | "duration_ms" | "total_bytes" | "parent_call_id" | "summary"
> & {
  // Any JSON the tool was called with or returned; a reader that wants a
  // particular shape checks for it first.
  arguments: unknown;
  result: unknown;
  status: string | null;
  duration_ms: number | null;
  total_bytes: number | null;
  parent_call_id?: string | null;
  summary?: string | null;
  sub_calls?: ToolCallView[];
  // When a call still running began, by this page's clock: its time so far
  // is counted from here, wherever the page was when the call started.
  started_at_ms?: number;
  // What a call still running last said it has done so far.
  progress?: string;
};

export type MessageView = Omit<
  WireMessageView,
  "id" | "position" | "client_id" | "role" | "parts" | "thread_id" | "turn_id" | "origin"
> & {
  // Absent on a message appended locally before the gateway has recorded
  // it; only a recorded message can be branched from.
  id?: string;
  position?: number;
  /** Identifies a submission on its originating client. */
  client_id?: string;
  thread_id?: string;
  turn_id?: string | null;
  role: "user" | "assistant";
  // Who wrote it. Absent on a row appended locally before the gateway
  // recorded it — the person's own typed message, the model's streamed
  // reply — where the role says which of the two it is.
  origin?: MessageOrigin;
  model?: string | null;
  // The message as it is drawn: its text and the tool calls it carries, in
  // the order they happened. Absent on a row appended locally that is its
  // text alone.
  parts?: MessagePart[];
};
// -------------------------------------------------------------------------
// Materials and attachments
// -------------------------------------------------------------------------

export type MaterialScopeKind = "session" | "topic";
export type { MaterialResponse as MaterialRecord } from "./protocol/MaterialResponse";
export type { AttachmentResponse as AttachmentRecord } from "./protocol/AttachmentResponse";
export type { BackgroundJobResponse as BackgroundJobRecord } from "./protocol/BackgroundJobResponse";
export type { QueuedAttachmentResponse as AttachmentQueuedResponse } from "./protocol/QueuedAttachmentResponse";

import type { CreateAttachmentRequest as WireCreateAttachmentRequest } from "./protocol/CreateAttachmentRequest";
import type { CreateMaterialRequest as WireCreateMaterialRequest } from "./protocol/CreateMaterialRequest";
export type CreateAttachmentRequest = Omit<WireCreateAttachmentRequest, "scope_kind" | "session_id" | "topic_id"> & {
  scope_kind: MaterialScopeKind;
  session_id?: string;
  topic_id?: string;
};
export type CreateMaterialRequest = Omit<WireCreateMaterialRequest, "scope_kind" | "session_id" | "topic_id" | "mime_type"> & {
  scope_kind: MaterialScopeKind;
  session_id?: string;
  topic_id?: string;
  mime_type?: string;
};

// -------------------------------------------------------------------------
// Operator surface types
// -------------------------------------------------------------------------

export type { OperatorGatewaySummary } from "./protocol/OperatorGatewaySummary";
export type { OperatorSessionSummary } from "./protocol/OperatorSessionSummary";
export type { OperatorDeviceSummary } from "./protocol/OperatorDeviceSummary";
export type { ChannelStatusResponse as ChannelStatusSummary } from "./protocol/ChannelStatusResponse";
export type { ApprovalSummary as OperatorApprovalSummary } from "./protocol/ApprovalSummary";
export type { OperatorOverviewResponse as OperatorOverview } from "./protocol/OperatorOverviewResponse";

export type { RecoveryExportSummary } from "./protocol/RecoveryExportSummary";
export type { RecoveryExportListResponse } from "./protocol/RecoveryExportListResponse";

// -------------------------------------------------------------------------
// WebSocket event types
// -------------------------------------------------------------------------

import type { ClientEvent as WireClientEvent } from "./protocol/ClientEvent";
import type { ServerEvent as WireServerEvent } from "./protocol/ServerEvent";
export type { SchemaValidationError } from "./protocol/SchemaValidationError";

export type ClientEvent = WireClientEvent;

type SendMessage = Extract<ClientEvent, { type: "send_message" }>;
/** The choice made for this message, kept even if it waits for a connection. */
export type SendTiming = Readonly<Pick<SendMessage, "steer_turn_id" | "interrupt_turn_id" | "queue_only">>;
export type TurnPrompt = string | (Pick<SendMessage, "content" | "retry_of"> & SendTiming);
export type KnownServerEvent = Exclude<WireServerEvent, { type: "unknown" }>;
export type KnownServerEventType = KnownServerEvent["type"];

// Runtime event recognition must cover every kind in the generated union.
const serverEventKinds = {
  attached: true,
  turn_replay_started: true,
  turn_replay_ended: true,
  heartbeat: true,
  subscribed: true,
  token: true,
  reasoning: true,
  context_compaction: true,
  tool_preparing: true,
  tool_arguments: true,
  tool_preparation_ended: true,
  tool_start: true,
  tool_progress: true,
  tool_end: true,
  surface_updated: true,
  library_updated: true,
  session_updated: true,
  session_materials_changed: true,
  schedules_changed: true,
  logins_changed: true,
  workflow_run_updated: true,
  agent_definitions_changed: true,
  settings_changed: true,
  context_assembled: true,
  turn_complete: true,
  output_schema_retry: true,
  provider_retry_started: true,
  provider_retry_settled: true,
  output_schema_failed: true,
  delegation_started: true,
  delegation_completed: true,
  workflow_run_started: true,
  workflow_entry_started: true,
  workflow_entry_completed: true,
  workflow_run_completed: true,
  error: true,
  cancelled: true,
  lagged: true,
  shutdown: true,
  skills_loaded: true,
  skill_activated: true,
  skill_already_active: true,
  skill_deactivated: true,
  approval_required: true,
  approval_confirmed: true,
  approval_expired: true,
  approval_decision_error: true,
  message_queued: true,
  message_refused: true,
  message_answered: true,
  queue_drained: true,
  queue_restored: true,
  queued_message_sent: true,
  request_recorded: true,
  turn_failed: true,
  turn_started: true,
  steering_available: true,
  turn_interrupted: true,
  messages_removed: true,
  message_appended: true,
  active_helpers_updated: true,
} satisfies Record<KnownServerEventType, true>;

export function isKnownServerEventType(type: string): type is KnownServerEventType {
  return Object.hasOwn(serverEventKinds, type);
}

export type UnknownServerEvent = Extract<WireServerEvent, { type: "unknown" }>;
export type ServerEvent = WireServerEvent;
// -------------------------------------------------------------------------
// Connection state
// -------------------------------------------------------------------------

export type ConnectionStatus = "connected" | "disconnected" | "reconnecting" | "error";

/** How the person chose that a session about to start will run. */
export interface ChosenPermissions extends PermissionChoice {
  /** Whether they confirmed it where starting so has to be confirmed. */
  confirmed: boolean;
}
