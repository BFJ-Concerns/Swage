//! The client surface's HTTP route manifest: every route named once, with
//! its method, path template, path parameters, request body, and response
//! body, so the OpenAPI document and the generated TypeScript client are
//! projections of the same table the router is checked against.
//!
//! The manifest also says whether calling a route can change anything
//! ([`Route::effect`]), which whatever admits or refuses a call by its
//! effect reads here and never from the method.
//!
//! A route's request and response types are the protocol crate's own; the
//! manifest names them by their schema name, which is how the JSON Schema
//! document already refers to them under `$defs`. Failures are not listed
//! per route: every route answers a failure with
//! [`super::error::ApiErrorBody`], projected once as the shared response.

use std::borrow::Cow;

use schemars::JsonSchema;

use crate::hosting::{
    AllowStoredLoginRequest, ApprovalDecisionRequest, ApprovalDecisionResponse, ApprovalListQuery,
    ApprovalListResponse, ChangeSecretRequest, CreateSecretRequest,
    EffectiveAgentDefinitionListResponse, GenerateSecretRequest, LoginRequest,
    LoginRequestListResponse, LoginRequestQuery, RotateSecretRequest, SecretListResponse,
    SecretRemovalResponse, SecretResponse, SecretValidationResponse, StoreRequestedLoginRequest,
};

use super::{
    access::{AccessStatusResponse, PairClientRequest, PairClientResponse, PairingCodeResponse},
    agent_question::{AgentQuestion, AgentQuestions, AgentQuestionsQuery, RespondToQuestion},
    browser_page::{
        BrowserPageInputRequest, BrowserPageInputResponse, BrowserPageListResponse,
        BrowserPageSummary, BrowserPageView, BrowserPageViewQuery, CloseBrowserPageRequest,
        CloseBrowserPageResponse, OpenBrowserPageRequest,
    },
    channel::{
        ChannelLinkCodeListResponse, ChannelLinkCodeResponse, ChannelLinkListResponse,
        CreateChannelLinkCodeRequest,
    },
    context::TurnContextResponse,
    conversation::{
        ConversationBranchListResponse, ConversationBranchResponse, ConversationDeletionResponse,
        ConversationDetail, ConversationEffortResponse, ConversationListResponse,
        ConversationModelResponse, ConversationResponse, ConversationSearchQuery,
        ConversationSearchResponse, ConversationThreadDetail, CreateConversationBranchRequest,
        CreateConversationRequest, RecentSessionsQuery, RecentSessionsResponse,
        SetConversationEffortRequest, SetConversationModelRequest, ThreadQuery,
    },
    docs::{DocumentListResponse, DocumentResponse},
    host::{HostSandboxResponse, WorkflowCapabilitiesResponse},
    material::{
        AttachedMaterialsResponse, CreateMaterialRequest, MaterialListResponse, MaterialResponse,
    },
    memory::{
        MemoryInstructionRequest, MemoryInstructionResponse, MemoryPageListResponse,
        MemoryPageQuery, MemoryPageResponse, MemoryScopeQuery,
    },
    page_token::PageTokenResponse,
    permission::{
        AnswerSetupRequest, PermissionPresetResponse, SetupResponse, SwitchPermissionPresetRequest,
    },
    plugin::{
        InstallPluginRequest, InvokeOfferedReplyControlRequest, InvokeReplyControlRequest,
        PluginControlPreview, PluginEnablementRequest, PluginListQuery, PluginListResponse,
        PluginSettingsQuery, PluginSettingsSectionValues, PluginSummary, ProviderWrapperSettings,
        ReplyControlOffers, ReplyControlOutcome, SavePluginSettingsSection,
        SaveProviderWrappersRequest, SetPluginSecretBinding, WebActionModules,
    },
    provider_signin::{
        ProviderSignInState, StartProviderSignInRequest, StartProviderSignInResponse,
    },
    question::RememberedAnswerListResponse,
    recovery::{RecoveryExportListResponse, RecoveryExportSummary},
    security_settings::{SaveSecuritySettingsRequest, SecuritySettingsResponse},
    settings::{
        CheckModelRequest, ModelCheckResponse, ModelDiscoveryQuery, ModelDiscoveryResponse,
        ProviderCapabilitiesRequest, ProviderCapabilitiesResponse, RestartStatusResponse,
        SaveProviderSettings, SaveSettingsRequest, SettingsChangeRequest, SettingsResponse,
    },
    settings_choices::SettingsChoicesResponse,
    skill::{SkillListQuery, SkillListResponse, SkillSwitchRequest, SkillSwitchResponse},
    surface::{
        CreateSurfaceAnnotationRequest, CreateSurfaceRequest, DeleteSurfaceAnnotationResponse,
        DeleteSurfaceModuleResponse, LibraryEntryResponse, LibraryListResponse,
        MoveSurfaceModuleRequest, RenameSurfaceRequest, SaveSurfaceToLibraryRequest,
        SurfaceAnnotationView, SurfaceListResponse, SurfaceResponse, TopicDefaultSurfaceRequest,
        UpdateLibraryEntryRequest, UpdateSurfaceAnnotationRequest, WriteSurfaceModuleRequest,
        WriteSurfaceModuleResponse,
    },
    topic::{
        CreateTopicRequest, CreateWorkspaceAttachmentRequest, DirectoryListing, DirectoryQuery,
        RelinkWorkspaceAttachmentRequest, SetDefaultAgentRequest, TopicDeletionResponse,
        TopicListResponse, TopicResponse, UpdateTopicRequest, UpdateWorkspaceTrustRequest,
        WorkspaceAttachmentListResponse, WorkspaceAttachmentResponse,
    },
    turn::{
        SubmitTurnRequest, SubmitTurnResponse, TurnListQuery, TurnListResponse, TurnPollResponse,
    },
    turn_graph::{
        ActivateTurnGraphRequest, ProposeTurnGraphRequest, TurnGraphDiff, TurnGraphResponse,
        TurnGraphRevision,
    },
    workflow::{
        AnswerWorkflowRunHoldRequest, AnswerWorkflowRunHoldResponse, PostWorkflowRunEventRequest,
        PostWorkflowRunEventResponse, WorkflowRun, WorkflowRunDetailResponse, WorkflowRunListQuery,
        WorkflowRunListResponse, WorkflowRunStanding, WorkflowScriptDetail,
        WorkflowScriptListResponse,
    },
};

/// Where the gateway's page reads its page token ([`super::page_token`]).
pub const CONVERSATION_TURNS_PATH: &str = "/api/conversations/{id}/turns";
pub const PAGE_TOKEN_PATH: &str = "/api/page-token";
pub const WORKFLOW_RUN_LIST_PATH: &str = "/api/topics/{id}/workflow-runs";
pub const WORKFLOW_RUN_STANDING_PATH: &str = "/api/workflow-runs/{id}/standing";
pub const WORKFLOW_BOARD_PATH: &str = "/api/workflow-runs/{id}/board";
pub const WORKFLOW_FOLLOWING_PATH: &str = "/api/workflow-runs/{id}/board/following";
pub const WORKFLOW_RUN_PATH: &str = "/api/workflow-runs/{id}";
pub const WORKFLOW_RUN_EVENTS_PATH: &str = "/api/workflow-runs/{id}/events";
pub const WORKFLOW_RUN_HOLDS_PATH: &str = "/api/workflow-runs/{id}/holds";
pub const WORKFLOW_RUN_CANCEL_PATH: &str = "/api/workflow-runs/{id}/cancel";
pub const WORKFLOW_RUN_RESUME_PATH: &str = "/api/workflow-runs/{id}/resume";

/// HTTP method, as the OpenAPI document spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
}

impl Method {
    pub const fn as_str(self) -> &'static str {
        match self {
            Method::Get => "get",
            Method::Post => "post",
            Method::Put => "put",
            Method::Delete => "delete",
        }
    }

    /// The effect HTTP gives the method: `GET` reads and every other method
    /// changes. A route's own effect is [`Route::effect`].
    const fn stated_effect(self) -> Effect {
        match self {
            Method::Get => Effect::Reads,
            Method::Post | Method::Put | Method::Delete => Effect::Changes,
        }
    }
}

/// What calling a route does beyond answering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Changes nothing: the answer is all the call leaves behind.
    Reads,
    /// Can change something the gateway stores or does, or something
    /// outside it, whether or not a given call does.
    Changes,
}

/// The routes that only answer under a method other than `GET`, as a query
/// too large for a URL does under `POST`, each by its `operation_id` under a
/// comment saying why it takes that method.
///
/// There is no list the other way. A handler that can store or start
/// anything takes another method than `GET`, because a page on another site
/// can have the person's browser send a `GET` that nothing marks as that
/// page's, and the gateway serves every `GET` for that reason.
const READS_UNDER_ANOTHER_METHOD: &[&str] = &[
    // Answers what a turn would do with the model rows its body carries,
    // saved or draft, and stores and sends nothing; POST only to carry
    // the rows.
    "describe_provider_capabilities",
];

/// One route on the client surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// The operation's identity — the generated client's function name.
    pub operation_id: &'static str,
    pub method: Method,
    /// The path template as the router registers it, `{name}` parameters
    /// included.
    pub path: &'static str,
    /// Parameters interpolated into the path template.
    pub path_parameters: Vec<Parameter>,
    /// Optional values rendered after the path as a query string.
    pub query_parameters: Vec<QueryParameter>,
    /// A one-line description for the document and the client's doc
    /// comment.
    pub summary: &'static str,
    /// The request body's schema name, when the route takes one.
    pub request: Option<Cow<'static, str>>,
    /// Whether callers may omit the request body altogether.
    pub request_optional: bool,
    /// The success status and the response body's schema name; `None` is
    /// a bodiless success.
    pub response: Response,
}

/// The wire representation used for a path or query value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterType {
    Uuid,
    String,
    Boolean,
}

impl ParameterType {
    pub const fn openapi_type(self) -> &'static str {
        match self {
            Self::Uuid | Self::String => "string",
            Self::Boolean => "boolean",
        }
    }

    pub const fn openapi_format(self) -> Option<&'static str> {
        match self {
            Self::Uuid => Some("uuid"),
            Self::String | Self::Boolean => None,
        }
    }

    pub const fn probe_value(self) -> &'static str {
        match self {
            Self::Uuid => "not-a-uuid",
            Self::String => "probe",
            Self::Boolean => "true",
        }
    }
}

/// One value interpolated into a route path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parameter {
    pub name: &'static str,
    pub kind: ParameterType,
}

/// One value appended to a route query string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryParameter {
    pub name: String,
    pub kind: ParameterType,
    pub required: bool,
    /// A null client argument is omitted from the URL.
    pub nullable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: Option<Cow<'static, str>>,
}

impl Route {
    /// The JSON Schema of this route's request body, complete in itself:
    /// a reference to the named schema, with it and every definition it
    /// refers to under `$defs`. `None` for a route that takes no body.
    pub fn request_schema(&self) -> Option<serde_json::Value> {
        static SURFACE: std::sync::LazyLock<serde_json::Value> =
            std::sync::LazyLock::new(|| schemars::schema_for!(super::ClientSurface).to_value());
        let name = self.request.as_deref()?;
        let surface = SURFACE.get("$defs")?.as_object()?;
        let mut definitions = serde_json::Map::new();
        let mut pending = vec![name.to_owned()];
        while let Some(next) = pending.pop() {
            if definitions.contains_key(&next) {
                continue;
            }
            let schema = surface.get(&next)?;
            referenced_definitions(schema, &mut pending);
            definitions.insert(next, schema.clone());
        }
        Some(serde_json::json!({
            "$ref": format!("{DEFINITION_PREFIX}{name}"),
            "$defs": definitions,
        }))
    }

    /// Render this template with deterministic values suitable for a router probe.
    pub fn probe_path(&self) -> String {
        self.path_parameters
            .iter()
            .fold(self.path.to_owned(), |path, parameter| {
                path.replace(
                    &format!("{{{}}}", parameter.name),
                    parameter.kind.probe_value(),
                )
            })
    }

    /// What calling this route does: the effect its method states, unless
    /// it is among [`READS_UNDER_ANOTHER_METHOD`].
    pub fn effect(&self) -> Effect {
        if READS_UNDER_ANOTHER_METHOD.contains(&self.operation_id) {
            Effect::Reads
        } else {
            self.method.stated_effect()
        }
    }
}

/// How a schema in the surface's document refers to one of its definitions.
const DEFINITION_PREFIX: &str = "#/$defs/";

/// Add the name of every definition `schema` refers to.
fn referenced_definitions(schema: &serde_json::Value, names: &mut Vec<String>) {
    match schema {
        serde_json::Value::Object(fields) => {
            for (key, value) in fields {
                match value.as_str().filter(|_| key == "$ref") {
                    Some(reference) => {
                        names.extend(reference.strip_prefix(DEFINITION_PREFIX).map(str::to_owned));
                    }
                    None => referenced_definitions(value, names),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                referenced_definitions(item, names);
            }
        }
        _ => {}
    }
}

fn schema<T: JsonSchema>() -> Option<Cow<'static, str>> {
    Some(T::schema_name())
}

/// Project a flat query object to URL parameters. A missing optional
/// property is omitted from the URL, whose values are always strings.
fn query_parameters<T: JsonSchema>() -> Vec<QueryParameter> {
    let schema = schemars::schema_for!(T).to_value();
    let properties = schema["properties"]
        .as_object()
        .expect("query schema must describe object properties");
    let required = schema["required"].as_array();
    let mut parameters: Vec<_> = properties
        .iter()
        .map(|(name, property)| {
            let value_type = &property["type"];
            let (scalar_type, nullable) = match value_type.as_array().map(Vec::as_slice) {
                Some([kind, null]) if null == "null" => (kind.as_str(), true),
                Some([null, kind]) if null == "null" => (kind.as_str(), true),
                _ => (value_type.as_str(), false),
            };
            let kind = match (scalar_type, property["format"].as_str()) {
                (Some("string"), Some("uuid")) => ParameterType::Uuid,
                (Some("string"), None) => ParameterType::String,
                (Some("boolean"), None) => ParameterType::Boolean,
                _ => panic!("unsupported query parameter {name}: {property}"),
            };
            QueryParameter {
                name: name.clone(),
                kind,
                nullable,
                required: required.is_some_and(|fields| {
                    fields
                        .iter()
                        .any(|field| field.as_str() == Some(name.as_str()))
                }),
            }
        })
        .collect();
    parameters.sort_by_key(|parameter| !parameter.required);
    parameters
}

/// Keep the published positional order of existing client parameters.
/// Required parameters still precede optional ones.
fn ordered_query_parameters<T: JsonSchema>(order: &[&str]) -> Vec<QueryParameter> {
    let mut parameters = query_parameters::<T>();
    parameters.sort_by_key(|parameter| {
        let index = order.iter().position(|name| *name == parameter.name);
        (!parameter.required, index.unwrap_or(order.len()))
    });
    parameters
}

pub const SEARCH_CONVERSATIONS_SUMMARY: &str = "Find `query.text` (required, literal, \
    case-insensitive) in what people, agents and tools said in every conversation, archived \
    ones and branches included, but not in the results of earlier searches. Each match gives a \
    masked excerpt, its time and speaker, and the conversation's opening words in \
    `opening_message`. Open one with `get_thread`. For the next page, repeat the search with \
    `next_cursor` as `query.cursor`.";

/// Every route on the client surface, in registration order.
///
/// Adding a route is one entry here beside its handler: the OpenAPI
/// document, the generated client, and the router-coverage test all read
/// this table. A route whose handler does other than its method states also
/// takes an entry in [`DECLARED_EFFECTS`].
pub fn routes() -> Vec<Route> {
    vec![
        Route {
            operation_id: "list_channel_statuses",
            method: Method::Get,
            path: "/api/channels",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "List channel statuses.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<crate::channel::ChannelStatusListResponse>(),
            },
        },
        Route {
            operation_id: "list_channel_links",
            method: Method::Get,
            path: "/api/onboarding/channels",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "List linked channel conversations.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<ChannelLinkListResponse>(),
            },
        },
        Route {
            operation_id: "create_channel_link_code",
            method: Method::Post,
            path: "/api/onboarding/channels/link-codes",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Issue a single-use channel link code.",
            request_optional: false,
            request: schema::<CreateChannelLinkCodeRequest>(),
            response: Response {
                status: 201,
                body: schema::<ChannelLinkCodeResponse>(),
            },
        },
        Route {
            operation_id: "list_channel_link_codes",
            method: Method::Get,
            path: "/api/onboarding/channels/link-codes",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Read unredeemed channel link codes.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<ChannelLinkCodeListResponse>(),
            },
        },
        Route {
            operation_id: "list_topics",
            method: Method::Get,
            path: "/api/topics",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "List every topic.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<TopicListResponse>(),
            },
        },
        Route {
            operation_id: "create_topic",
            method: Method::Post,
            path: "/api/topics",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Create a topic.",
            request_optional: false,

            request: schema::<CreateTopicRequest>(),
            response: Response {
                status: 201,
                body: schema::<TopicResponse>(),
            },
        },
        Route {
            operation_id: "list_general_agent_definitions",
            method: Method::Get,
            path: "/api/agent-definitions",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "List the agents of sessions started in no topic, saying which a new session can \
                start as (`selectable`) and which it starts as where none is named \
                (`is_default`), with the installation's choice of starting agent \
                (`default_agent`).",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<EffectiveAgentDefinitionListResponse>(),
            },
        },
        Route {
            operation_id: "list_topic_agent_definitions",
            method: Method::Get,
            path: "/api/topics/{topic_id}/agent-definitions",
            path_parameters: vec![Parameter {
                name: "topic_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "List a topic's agents, saying which a new session can start as (`selectable`) \
                and which it starts as where none is named (`is_default`), with the topic's own \
                choice of starting agent (`default_agent`), absent where it follows the \
                installation's.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<EffectiveAgentDefinitionListResponse>(),
            },
        },
        Route {
            operation_id: "set_default_agent",
            method: Method::Put,
            path: "/api/agent-definitions/default",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Choose the starting agent for the installation or a topic.",
            request: schema::<SetDefaultAgentRequest>(),
            request_optional: false,
            response: Response {
                status: 204,
                body: None,
            },
        },
        Route {
            operation_id: "list_directories",
            method: Method::Get,
            path: "/api/directories",
            path_parameters: vec![],
            query_parameters: ordered_query_parameters::<DirectoryQuery>(&["path", "nearest"]),
            summary: "List the names of the folders inside the folder at `path` on the gateway's machine, or inside the home directory where `path` is left out. Files are never listed.",
            request: None,
            request_optional: false,
            response: Response {
                status: 200,
                body: schema::<DirectoryListing>(),
            },
        },
        Route {
            operation_id: "get_topic",
            method: Method::Get,
            path: "/api/topics/{id}",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read one topic.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<TopicResponse>(),
            },
        },
        Route {
            operation_id: "update_topic",
            method: Method::Put,
            path: "/api/topics/{id}",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Update a topic's name or description.",
            request_optional: false,

            request: schema::<UpdateTopicRequest>(),
            response: Response {
                status: 200,
                body: schema::<TopicResponse>(),
            },
        },
        Route {
            operation_id: "delete_topic",
            method: Method::Delete,
            path: "/api/topics/{id}",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Delete a topic with its conversations, and say what was stopped and what became of their folders.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<TopicDeletionResponse>(),
            },
        },
        Route {
            operation_id: "relink_topic_workspace",
            method: Method::Put,
            path: "/api/topics/{topic_id}/workspaces/{workspace_id}/relink",
            path_parameters: vec![
                Parameter {
                    name: "topic_id",
                    kind: ParameterType::Uuid,
                },
                Parameter {
                    name: "workspace_id",
                    kind: ParameterType::Uuid,
                },
            ],
            query_parameters: vec![],
            summary: "Relink a topic workspace attachment to a moved folder.",
            request: schema::<RelinkWorkspaceAttachmentRequest>(),
            request_optional: false,
            response: Response {
                status: 200,
                body: schema::<WorkspaceAttachmentResponse>(),
            },
        },
        Route {
            operation_id: "list_topic_workspaces",
            method: Method::Get,
            path: "/api/topics/{id}/workspaces",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "List the folders attached to a topic, with each one's access and trust.",
            request: None,
            request_optional: false,
            response: Response {
                status: 200,
                body: schema::<WorkspaceAttachmentListResponse>(),
            },
        },
        Route {
            operation_id: "attach_topic_workspace",
            method: Method::Post,
            path: "/api/topics/{id}/workspaces",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Attach a folder on the gateway's machine to a topic, so its sessions can work in it.",
            request: schema::<CreateWorkspaceAttachmentRequest>(),
            request_optional: false,
            response: Response {
                status: 201,
                body: schema::<WorkspaceAttachmentResponse>(),
            },
        },
        Route {
            operation_id: "update_topic_workspace_trust",
            method: Method::Put,
            path: "/api/topics/{topic_id}/workspaces/{workspace_id}/trust",
            path_parameters: vec![
                Parameter {
                    name: "topic_id",
                    kind: ParameterType::Uuid,
                },
                Parameter {
                    name: "workspace_id",
                    kind: ParameterType::Uuid,
                },
            ],
            query_parameters: vec![],
            summary: "Trust or stop trusting a folder attached to a topic.",
            request: schema::<UpdateWorkspaceTrustRequest>(),
            request_optional: false,
            response: Response {
                status: 200,
                body: schema::<WorkspaceAttachmentResponse>(),
            },
        },
        Route {
            operation_id: "detach_topic_workspace",
            method: Method::Delete,
            path: "/api/topics/{topic_id}/workspaces/{workspace_id}",
            path_parameters: vec![
                Parameter {
                    name: "topic_id",
                    kind: ParameterType::Uuid,
                },
                Parameter {
                    name: "workspace_id",
                    kind: ParameterType::Uuid,
                },
            ],
            query_parameters: vec![],
            summary: "Detach a folder from a topic. The folder itself is left as it is.",
            request: None,
            request_optional: false,
            response: Response {
                status: 204,
                body: None,
            },
        },
        Route {
            operation_id: "list_conversations",
            method: Method::Get,
            path: "/api/conversations",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "List the conversations that run in the general scope — started without a topic.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<ConversationListResponse>(),
            },
        },
        Route {
            operation_id: "create_conversation",
            method: Method::Post,
            path: "/api/conversations",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Create a conversation without a topic: a general assistant in the general scope.",
            request_optional: true,

            request: schema::<CreateConversationRequest>(),
            response: Response {
                status: 201,
                body: schema::<ConversationResponse>(),
            },
        },
        Route {
            operation_id: "search_conversations",
            method: Method::Get,
            path: "/api/conversations/search",
            path_parameters: vec![],
            query_parameters: query_parameters::<ConversationSearchQuery>(),
            summary: SEARCH_CONVERSATIONS_SUMMARY,
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<ConversationSearchResponse>(),
            },
        },
        Route {
            operation_id: "list_recent_sessions",
            method: Method::Get,
            path: "/api/sessions",
            path_parameters: vec![],
            query_parameters: ordered_query_parameters::<RecentSessionsQuery>(&[
                "topic_id", "archived",
            ]),
            summary: "The recent-sessions list across every scope, newest activity first, automated sessions grouped beneath their source; `topic_id` narrows to a topic and `archived=true` lists the archived sessions instead.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<RecentSessionsResponse>(),
            },
        },
        Route {
            operation_id: "list_topic_sessions",
            method: Method::Get,
            path: "/api/topics/{topic_id}/sessions",
            path_parameters: vec![Parameter {
                name: "topic_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "List conversations in a topic.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<ConversationListResponse>(),
            },
        },
        Route {
            operation_id: "create_topic_session",
            method: Method::Post,
            path: "/api/topics/{topic_id}/sessions",
            path_parameters: vec![Parameter {
                name: "topic_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Create a conversation in a topic.",
            request_optional: true,

            request: schema::<CreateConversationRequest>(),
            response: Response {
                status: 201,
                body: schema::<ConversationResponse>(),
            },
        },
        Route {
            operation_id: "get_conversation",
            method: Method::Get,
            path: "/api/conversations/{id}",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read a conversation.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<ConversationDetail>(),
            },
        },
        Route {
            operation_id: "list_conversation_turns",
            method: Method::Get,
            path: CONVERSATION_TURNS_PATH,
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: ordered_query_parameters::<TurnListQuery>(&[
                "thread_id",
                "state",
                "agent_id",
            ]),
            summary: "List turns in a conversation thread, optionally filtered by state or agent.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<TurnListResponse>(),
            },
        },
        Route {
            operation_id: "get_permission_preset",
            method: Method::Get,
            path: "/api/conversations/{id}/permission-preset",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read the preset a conversation runs under.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<PermissionPresetResponse>(),
            },
        },
        Route {
            operation_id: "switch_permission_preset",
            method: Method::Put,
            path: "/api/conversations/{id}/permission-preset",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Switch the preset a conversation runs under, or say what confirms the switch.",
            request_optional: false,

            request: schema::<SwitchPermissionPresetRequest>(),
            response: Response {
                status: 200,
                body: schema::<PermissionPresetResponse>(),
            },
        },
        Route {
            operation_id: "get_conversation_effort",
            method: Method::Get,
            path: "/api/conversations/{id}/effort",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read the effort chosen for a conversation. Where none is, each turn takes \
                      its model's default.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<ConversationEffortResponse>(),
            },
        },
        Route {
            operation_id: "set_conversation_effort",
            method: Method::Put,
            path: "/api/conversations/{id}/effort",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Set the effort a conversation's turns ask for, from its next turn on.",
            request_optional: false,

            request: schema::<SetConversationEffortRequest>(),
            response: Response {
                status: 200,
                body: schema::<ConversationEffortResponse>(),
            },
        },
        Route {
            operation_id: "set_conversation_model",
            method: Method::Put,
            path: "/api/conversations/{id}/model",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Choose the model a conversation runs on from its next turn, by a key or an alias its catalogue offers.",
            request: schema::<SetConversationModelRequest>(),
            request_optional: false,
            response: Response {
                status: 200,
                body: schema::<ConversationModelResponse>(),
            },
        },
        Route {
            operation_id: "list_conversation_branches",
            method: Method::Get,
            path: "/api/conversations/{id}/branches",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "List a conversation's branches: the sibling threads taken from earlier messages.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<ConversationBranchListResponse>(),
            },
        },
        Route {
            operation_id: "create_conversation_branch",
            method: Method::Post,
            path: "/api/conversations/{id}/branches",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Branch a conversation at an earlier message into a sibling thread.",
            request_optional: false,

            request: schema::<CreateConversationBranchRequest>(),
            response: Response {
                status: 201,
                body: schema::<ConversationBranchResponse>(),
            },
        },
        Route {
            operation_id: "get_thread",
            method: Method::Get,
            path: "/api/threads/{id}",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: query_parameters::<ThreadQuery>(),
            summary: "Read a whole thread and its branch lineage, by its `thread_id` as \
                      `path.id`. With a `message_id` as `query.around_message_id`, read just \
                      that message and its neighbours. For a match in a tool result, add its \
                      `call_id` as `query.around_call_id` and the text searched for as \
                      `query.text`.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<ConversationThreadDetail>(),
            },
        },
        Route {
            operation_id: "abandon_thread",
            method: Method::Post,
            path: "/api/threads/{id}/abandon",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Abandon a branch: it keeps its history and lineage but takes no further turns.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<ConversationThreadDetail>(),
            },
        },
        Route {
            operation_id: "delete_conversation",
            method: Method::Delete,
            path: "/api/conversations/{id}",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Delete a conversation, and say what was stopped and what became of its folder.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<ConversationDeletionResponse>(),
            },
        },
        Route {
            operation_id: "cancel_conversation_turn",
            method: Method::Post,
            path: "/api/conversations/{id}/cancel",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Stop the conversation's running turn, whichever client holds its connection.",
            request_optional: false,

            request: None,
            response: Response {
                status: 204,
                body: None,
            },
        },
        Route {
            operation_id: "list_workflow_scripts",
            method: Method::Get,
            path: "/api/topics/{id}/workflow-scripts",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "List the workflows a topic's sessions can start by name, without their scripts.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<WorkflowScriptListResponse>(),
            },
        },
        Route {
            operation_id: "get_workflow_script",
            method: Method::Get,
            path: "/api/workflow-scripts/{id}",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read a saved workflow with the script it runs.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<WorkflowScriptDetail>(),
            },
        },
        Route {
            operation_id: "list_workflow_runs",
            method: Method::Get,
            path: WORKFLOW_RUN_LIST_PATH,
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: query_parameters::<WorkflowRunListQuery>(),
            summary: "List workflow runs for a topic, optionally filtered by task.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<WorkflowRunListResponse>(),
            },
        },
        Route {
            operation_id: "get_workflow_run",
            method: Method::Get,
            path: WORKFLOW_RUN_PATH,
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read a workflow run with its journal.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<WorkflowRunDetailResponse>(),
            },
        },
        Route {
            operation_id: "get_workflow_run_standing",
            method: Method::Get,
            path: WORKFLOW_RUN_STANDING_PATH,
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read the state and number of open decisions on a workflow run.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<WorkflowRunStanding>(),
            },
        },
        Route {
            operation_id: "get_workflow_board",
            method: Method::Get,
            path: WORKFLOW_BOARD_PATH,
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read the discussions of a workflow run.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<super::workflow::board::WorkflowBoard>(),
            },
        },
        Route {
            operation_id: "post_workflow_board",
            method: Method::Post,
            path: WORKFLOW_BOARD_PATH,
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Open or reply to a discussion.",
            request_optional: false,
            request: schema::<super::workflow::board::BoardPostRequest>(),
            response: Response {
                status: 200,
                body: schema::<super::workflow::board::BoardReceipt>(),
            },
        },
        Route {
            operation_id: "follow_workflow_discussion",
            method: Method::Post,
            path: WORKFLOW_FOLLOWING_PATH,
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Follow or leave one discussion.",
            request_optional: false,
            request: schema::<super::workflow::board::BoardFollowRequest>(),
            response: Response {
                status: 200,
                body: schema::<super::workflow::board::WorkflowBoard>(),
            },
        },
        Route {
            operation_id: "post_workflow_run_event",
            method: Method::Post,
            path: WORKFLOW_RUN_EVENTS_PATH,
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Post an event to a workflow run.",
            request_optional: false,
            request: schema::<PostWorkflowRunEventRequest>(),
            response: Response {
                status: 200,
                body: schema::<PostWorkflowRunEventResponse>(),
            },
        },
        Route {
            operation_id: "answer_workflow_run_hold",
            method: Method::Post,
            path: WORKFLOW_RUN_HOLDS_PATH,
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Answer a decision a workflow run is waiting on.",
            request_optional: false,
            request: schema::<AnswerWorkflowRunHoldRequest>(),
            response: Response {
                status: 200,
                body: schema::<AnswerWorkflowRunHoldResponse>(),
            },
        },
        Route {
            operation_id: "cancel_workflow_run",
            method: Method::Post,
            path: WORKFLOW_RUN_CANCEL_PATH,
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Request cancellation of a workflow run.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<WorkflowRun>(),
            },
        },
        Route {
            operation_id: "resume_workflow_run",
            method: Method::Post,
            path: WORKFLOW_RUN_RESUME_PATH,
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Resume an interrupted workflow run.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<WorkflowRun>(),
            },
        },
        Route {
            operation_id: "list_session_materials",
            method: Method::Get,
            path: "/api/sessions/{id}/materials",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "List the reference material attached to a conversation, each with its status.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<MaterialListResponse>(),
            },
        },
        Route {
            operation_id: "list_attached_materials",
            method: Method::Get,
            path: "/api/sessions/{id}/materials/attached",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "List the reference material attached to a conversation now, by title and without its text.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<AttachedMaterialsResponse>(),
            },
        },
        Route {
            operation_id: "create_material",
            method: Method::Post,
            path: "/api/materials",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Attach text as reference material to a conversation or a topic, under a title and a relative path.",
            request_optional: false,
            request: schema::<CreateMaterialRequest>(),
            response: Response {
                status: 201,
                body: schema::<MaterialResponse>(),
            },
        },
        Route {
            operation_id: "archive_material",
            method: Method::Post,
            path: "/api/materials/{id}/archive",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Take attached material out of later turns. The file it came from is left \
                      as it is.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<MaterialResponse>(),
            },
        },
        Route {
            operation_id: "submit_turn",
            method: Method::Post,
            path: "/api/turns",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Send a message to a conversation, on its branch `thread_id` or, without \
                      one, the first branch it began on, starting a reply or waiting behind the \
                      one running.",
            request_optional: false,
            request: schema::<SubmitTurnRequest>(),
            response: Response {
                status: 202,
                body: schema::<SubmitTurnResponse>(),
            },
        },
        Route {
            operation_id: "get_turn",
            method: Method::Get,
            path: "/api/turns/{id}",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read what became of a sent message: waiting, running, or ended with its reply.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<TurnPollResponse>(),
            },
        },
        Route {
            operation_id: "get_turn_context",
            method: Method::Get,
            path: "/api/turns/{id}/context",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read a turn context report.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<TurnContextResponse>(),
            },
        },
        Route {
            operation_id: "list_memory_pages",
            method: Method::Get,
            path: "/api/memory/pages",
            path_parameters: vec![],
            query_parameters: query_parameters::<MemoryScopeQuery>(),
            summary: "List every memory page of one scope — general memory, or a topic's.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<MemoryPageListResponse>(),
            },
        },
        Route {
            operation_id: "get_memory_page",
            method: Method::Get,
            path: "/api/memory/page",
            path_parameters: vec![],
            query_parameters: query_parameters::<MemoryPageQuery>(),
            summary: "Read one memory page, whole, by the reference the index spells.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<MemoryPageResponse>(),
            },
        },
        Route {
            operation_id: "apply_memory_instruction",
            method: Method::Post,
            path: "/api/memory/instructions",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Change memory by instructing the platform's curator; the reply shows every page it changed.",
            request_optional: false,

            request: schema::<MemoryInstructionRequest>(),
            response: Response {
                status: 200,
                body: schema::<MemoryInstructionResponse>(),
            },
        },
        Route {
            operation_id: "list_plugins",
            method: Method::Get,
            path: "/api/plugins",
            path_parameters: vec![],
            query_parameters: query_parameters::<PluginListQuery>(),
            summary: "List the installed plugins: what each provides, its grants, secrets, revisions and where it is enabled.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<PluginListResponse>(),
            },
        },
        Route {
            operation_id: "preview_plugin_controls",
            method: Method::Post,
            path: "/api/plugins/package/controls",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Read the browser controls a plugin package offers without installing it.",
            request_optional: false,

            request: schema::<InstallPluginRequest>(),
            response: Response {
                status: 200,
                body: schema::<PluginControlPreview>(),
            },
        },
        Route {
            operation_id: "install_plugin",
            method: Method::Post,
            path: "/api/plugins",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Install a plugin package from a directory on the gateway's host and enable it where the request says (the whole install by default); an installed name takes a new revision.",
            request_optional: false,

            request: schema::<InstallPluginRequest>(),
            response: Response {
                status: 200,
                body: schema::<PluginSummary>(),
            },
        },
        Route {
            operation_id: "get_turn_graph",
            method: Method::Get,
            path: "/api/turn-graph",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "The turn graph: the active revision and every revision recorded.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<TurnGraphResponse>(),
            },
        },
        Route {
            operation_id: "propose_turn_graph",
            method: Method::Post,
            path: "/api/turn-graph/revisions",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Propose a revision of the turn graph: validated, recorded, and activated \
                      if valid; refused unrecorded if `replaces` is not the revision serving.",
            request_optional: false,

            request: schema::<ProposeTurnGraphRequest>(),
            response: Response {
                status: 200,
                body: schema::<TurnGraphRevision>(),
            },
        },
        Route {
            operation_id: "get_turn_graph_revision",
            method: Method::Get,
            path: "/api/turn-graph/revisions/{revision}",
            path_parameters: vec![Parameter {
                name: "revision",
                kind: ParameterType::String,
            }],
            query_parameters: vec![],
            summary: "One recorded revision of the turn graph.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<TurnGraphRevision>(),
            },
        },
        Route {
            operation_id: "activate_turn_graph_revision",
            method: Method::Post,
            path: "/api/turn-graph/revisions/{revision}/activate",
            path_parameters: vec![Parameter {
                name: "revision",
                kind: ParameterType::String,
            }],
            query_parameters: vec![],
            summary: "Make a recorded revision the one that serves, re-validated against what is installed now.",
            request_optional: false,

            request: schema::<ActivateTurnGraphRequest>(),
            response: Response {
                status: 200,
                body: schema::<TurnGraphRevision>(),
            },
        },
        Route {
            operation_id: "diff_turn_graph",
            method: Method::Get,
            path: "/api/turn-graph/diff/{from}/{to}",
            path_parameters: vec![
                Parameter {
                    name: "from",
                    kind: ParameterType::String,
                },
                Parameter {
                    name: "to",
                    kind: ParameterType::String,
                },
            ],
            query_parameters: vec![],
            summary: "What changed from one revision of the turn graph to another.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<TurnGraphDiff>(),
            },
        },
        Route {
            operation_id: "remove_plugin",
            method: Method::Delete,
            path: "/api/plugins/{name}",
            path_parameters: vec![Parameter {
                name: "name",
                kind: ParameterType::String,
            }],
            query_parameters: vec![],
            summary: "Remove an installed plugin, stop its execution and clear its enablement, secret bindings and settings.",
            request_optional: false,

            request: None,
            response: Response {
                status: 204,
                body: None,
            },
        },
        Route {
            operation_id: "set_plugin_enablement",
            method: Method::Put,
            path: "/api/plugins/{name}/enablement",
            path_parameters: vec![Parameter {
                name: "name",
                kind: ParameterType::String,
            }],
            query_parameters: vec![],
            summary: "Enable or disable a plugin for the install, or for one topic.",
            request_optional: false,

            request: schema::<PluginEnablementRequest>(),
            response: Response {
                status: 200,
                body: schema::<PluginSummary>(),
            },
        },
        Route {
            operation_id: "set_plugin_secret_binding",
            method: Method::Put,
            path: "/api/plugins/{name}/secret-bindings",
            path_parameters: vec![Parameter {
                name: "name",
                kind: ParameterType::String,
            }],
            query_parameters: vec![],
            summary: "Grant or revoke one declared secret for the specified plugin revision.",
            request_optional: false,
            request: schema::<SetPluginSecretBinding>(),
            response: Response {
                status: 200,
                body: schema::<PluginSummary>(),
            },
        },
        Route {
            operation_id: "get_plugin_settings_section",
            method: Method::Get,
            path: "/api/plugins/{name}/settings/{section}",
            path_parameters: vec![
                Parameter {
                    name: "name",
                    kind: ParameterType::String,
                },
                Parameter {
                    name: "section",
                    kind: ParameterType::String,
                },
            ],
            query_parameters: query_parameters::<PluginSettingsQuery>(),
            summary: "Read the section defaults or the effective values for a catalogue key.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<PluginSettingsSectionValues>(),
            },
        },
        Route {
            operation_id: "save_plugin_settings_section",
            method: Method::Put,
            path: "/api/plugins/{name}/settings/{section}",
            path_parameters: vec![
                Parameter {
                    name: "name",
                    kind: ParameterType::String,
                },
                Parameter {
                    name: "section",
                    kind: ParameterType::String,
                },
            ],
            query_parameters: query_parameters::<PluginSettingsQuery>(),
            summary: "Save section defaults or change a catalogue override against the named plugin revision.",
            request_optional: false,

            request: schema::<SavePluginSettingsSection>(),
            response: Response {
                status: 200,
                body: schema::<PluginSettingsSectionValues>(),
            },
        },
        Route {
            operation_id: "select_web_actions",
            method: Method::Post,
            path: "/api/conversations/{id}/web-actions",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Select and record web action replacements for this conversation.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<WebActionModules>(),
            },
        },
        Route {
            operation_id: "list_reply_controls",
            method: Method::Get,
            path: "/api/conversations/{id}/reply-controls",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "List the reply controls offered to this conversation.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<ReplyControlOffers>(),
            },
        },
        Route {
            operation_id: "invoke_offered_reply_control",
            method: Method::Post,
            path: "/api/conversations/{id}/messages/{message_id}/reply-controls/{control_id}",
            path_parameters: vec![
                Parameter {
                    name: "id",
                    kind: ParameterType::Uuid,
                },
                Parameter {
                    name: "message_id",
                    kind: ParameterType::Uuid,
                },
                Parameter {
                    name: "control_id",
                    kind: ParameterType::String,
                },
            ],
            query_parameters: vec![],
            summary: "Run an offered control on an assistant reply of the conversation.",
            request_optional: false,
            request: schema::<InvokeOfferedReplyControlRequest>(),
            response: Response {
                status: 200,
                body: schema::<ReplyControlOutcome>(),
            },
        },
        Route {
            operation_id: "invoke_reply_control",
            method: Method::Post,
            path: "/api/conversations/{id}/messages/{message_id}/reply-controls/{plugin}/{control}",
            path_parameters: vec![
                Parameter {
                    name: "id",
                    kind: ParameterType::Uuid,
                },
                Parameter {
                    name: "message_id",
                    kind: ParameterType::Uuid,
                },
                Parameter {
                    name: "plugin",
                    kind: ParameterType::String,
                },
                Parameter {
                    name: "control",
                    kind: ParameterType::String,
                },
            ],
            query_parameters: vec![],
            summary: "Run a plugin's control on an assistant reply of the conversation.",
            request_optional: false,

            request: schema::<InvokeReplyControlRequest>(),
            response: Response {
                status: 200,
                body: schema::<ReplyControlOutcome>(),
            },
        },
        Route {
            operation_id: "list_surfaces",
            method: Method::Get,
            path: "/api/sessions/{session_id}/surfaces",
            path_parameters: vec![Parameter {
                name: "session_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "List a session's surfaces — the work surfaces open with it.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<SurfaceListResponse>(),
            },
        },
        Route {
            operation_id: "create_surface",
            method: Method::Post,
            path: "/api/sessions/{session_id}/surfaces",
            path_parameters: vec![Parameter {
                name: "session_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Create a surface for a session: blank, or seeded from a library entry.",
            request_optional: false,

            request: schema::<CreateSurfaceRequest>(),
            response: Response {
                status: 200,
                body: schema::<SurfaceResponse>(),
            },
        },
        Route {
            operation_id: "list_library",
            method: Method::Get,
            path: "/api/surface-library",
            path_parameters: vec![],
            query_parameters: vec![QueryParameter {
                name: "tag".into(),
                kind: ParameterType::String,
                required: false,
                nullable: false,
            }],
            summary: "List all entries in the shared surface library with their ids, names, descriptions and tags, without module content. Pass `tag` to list only entries carrying that whole tag, ignoring case. For agents, entries sharing at least one tag with the calling session's topic come first, and `entries_not_shown` counts the entries excluded by `tag`.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<LibraryListResponse>(),
            },
        },
        Route {
            operation_id: "get_library_entry",
            method: Method::Get,
            path: "/api/surface-library/{entry_id}",
            path_parameters: vec![Parameter {
                name: "entry_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read a library entry with its module rows.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<LibraryEntryResponse>(),
            },
        },
        Route {
            operation_id: "update_library_entry",
            method: Method::Put,
            path: "/api/surface-library/{entry_id}",
            path_parameters: vec![Parameter {
                name: "entry_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Change a library entry's name, description or tags in place; a field left out stays as it is. The modules it saved, and surfaces seeded from it, are untouched.",
            request_optional: false,

            request: schema::<UpdateLibraryEntryRequest>(),
            response: Response {
                status: 200,
                body: schema::<LibraryEntryResponse>(),
            },
        },
        Route {
            operation_id: "delete_library_entry",
            method: Method::Delete,
            path: "/api/surface-library/{entry_id}",
            path_parameters: vec![Parameter {
                name: "entry_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Remove an entry from the library. Surfaces seeded from it are untouched.",
            request_optional: false,

            request: None,
            response: Response {
                status: 204,
                body: None,
            },
        },
        Route {
            operation_id: "save_surface_to_library",
            method: Method::Post,
            path: "/api/surfaces/{surface_id}/save",
            path_parameters: vec![Parameter {
                name: "surface_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Preserve a surface in the shared library with a name, a description of what it does and when to use it, and tags.",
            request_optional: false,

            request: schema::<SaveSurfaceToLibraryRequest>(),
            response: Response {
                status: 200,
                body: schema::<LibraryEntryResponse>(),
            },
        },
        Route {
            operation_id: "list_topic_default_surfaces",
            method: Method::Get,
            path: "/api/topics/{topic_id}/default-surfaces",
            path_parameters: vec![Parameter {
                name: "topic_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "The library entries a topic opens in each of its new sessions.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<LibraryListResponse>(),
            },
        },
        Route {
            operation_id: "add_topic_default_surface",
            method: Method::Post,
            path: "/api/topics/{topic_id}/default-surfaces",
            path_parameters: vec![Parameter {
                name: "topic_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Designate a library entry as one of a topic's default surfaces.",
            request_optional: false,

            request: schema::<TopicDefaultSurfaceRequest>(),
            response: Response {
                status: 200,
                body: schema::<LibraryListResponse>(),
            },
        },
        Route {
            operation_id: "remove_topic_default_surface",
            method: Method::Delete,
            path: "/api/topics/{topic_id}/default-surfaces/{entry_id}",
            path_parameters: vec![
                Parameter {
                    name: "topic_id",
                    kind: ParameterType::Uuid,
                },
                Parameter {
                    name: "entry_id",
                    kind: ParameterType::Uuid,
                },
            ],
            query_parameters: vec![],
            summary: "Withdraw a library entry from a topic's default surfaces.",
            request_optional: false,

            request: None,
            response: Response {
                status: 204,
                body: None,
            },
        },
        Route {
            operation_id: "get_surface",
            method: Method::Get,
            path: "/api/surfaces/{surface_id}",
            path_parameters: vec![Parameter {
                name: "surface_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read a surface.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<SurfaceResponse>(),
            },
        },
        Route {
            operation_id: "rename_surface",
            method: Method::Post,
            path: "/api/surfaces/{surface_id}",
            path_parameters: vec![Parameter {
                name: "surface_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Rename a surface.",
            request_optional: false,
            request: schema::<RenameSurfaceRequest>(),
            response: Response {
                status: 200,
                body: schema::<SurfaceResponse>(),
            },
        },
        Route {
            operation_id: "resolve_surface_annotation",
            method: Method::Post,
            path: "/api/surfaces/{surface_id}/annotations/{annotation_id}/resolve",
            path_parameters: vec![
                Parameter {
                    name: "surface_id",
                    kind: ParameterType::Uuid,
                },
                Parameter {
                    name: "annotation_id",
                    kind: ParameterType::Uuid,
                },
            ],
            query_parameters: vec![],
            summary: "Resolve a note while keeping it in the record.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<SurfaceAnnotationView>(),
            },
        },
        Route {
            operation_id: "write_surface_module",
            method: Method::Post,
            path: "/api/surfaces/{surface_id}/modules",
            path_parameters: vec![Parameter {
                name: "surface_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Write a surface module: append one, or replace one's source against the revision read — a moved-on revision is refused with the module as it now stands.",
            request_optional: false,

            request: schema::<WriteSurfaceModuleRequest>(),
            response: Response {
                status: 200,
                body: schema::<WriteSurfaceModuleResponse>(),
            },
        },
        Route {
            operation_id: "delete_surface_module",
            method: Method::Delete,
            path: "/api/surfaces/{surface_id}/modules/{module_id}",
            path_parameters: vec![
                Parameter {
                    name: "surface_id",
                    kind: ParameterType::Uuid,
                },
                Parameter {
                    name: "module_id",
                    kind: ParameterType::Uuid,
                },
            ],
            query_parameters: vec![],
            summary: "Remove a module from a surface, with the notes hung on it; both survive in the surface's history.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<DeleteSurfaceModuleResponse>(),
            },
        },
        Route {
            operation_id: "restore_surface_module",
            method: Method::Post,
            path: "/api/surfaces/{surface_id}/modules/{module_id}/restore",
            path_parameters: vec![
                Parameter {
                    name: "surface_id",
                    kind: ParameterType::Uuid,
                },
                Parameter {
                    name: "module_id",
                    kind: ParameterType::Uuid,
                },
            ],
            query_parameters: vec![],
            summary: "Put a removed module back where it was on its surface, with the notes that were on it. Answers with the surface as it then stands.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<SurfaceResponse>(),
            },
        },
        Route {
            operation_id: "restore_surface_annotation",
            method: Method::Post,
            path: "/api/surfaces/{surface_id}/annotations/{annotation_id}/restore",
            path_parameters: vec![
                Parameter {
                    name: "surface_id",
                    kind: ParameterType::Uuid,
                },
                Parameter {
                    name: "annotation_id",
                    kind: ParameterType::Uuid,
                },
            ],
            query_parameters: vec![],
            summary: "Put a removed note back on its module as it was. Refused where the module is no longer on the surface.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<SurfaceAnnotationView>(),
            },
        },
        Route {
            operation_id: "move_surface_module",
            method: Method::Post,
            path: "/api/surfaces/{surface_id}/modules/{module_id}/position",
            path_parameters: vec![
                Parameter {
                    name: "surface_id",
                    kind: ParameterType::Uuid,
                },
                Parameter {
                    name: "module_id",
                    kind: ParameterType::Uuid,
                },
            ],
            query_parameters: vec![],
            summary: "Place a module at a position among its surface's modules (0 first; past the end is last). Answers with the surface in its new order.",
            request_optional: false,

            request: schema::<MoveSurfaceModuleRequest>(),
            response: Response {
                status: 200,
                body: schema::<SurfaceResponse>(),
            },
        },
        Route {
            operation_id: "create_surface_annotation",
            method: Method::Post,
            path: "/api/surfaces/{surface_id}/annotations",
            path_parameters: vec![Parameter {
                name: "surface_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Create a surface annotation.",
            request_optional: false,

            request: schema::<CreateSurfaceAnnotationRequest>(),
            response: Response {
                status: 200,
                body: schema::<SurfaceAnnotationView>(),
            },
        },
        Route {
            operation_id: "update_surface_annotation",
            method: Method::Post,
            path: "/api/surface-annotations/{annotation_id}",
            path_parameters: vec![Parameter {
                name: "annotation_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Update a surface annotation.",
            request_optional: false,

            request: schema::<UpdateSurfaceAnnotationRequest>(),
            response: Response {
                status: 200,
                body: schema::<SurfaceAnnotationView>(),
            },
        },
        Route {
            operation_id: "delete_surface_annotation",
            method: Method::Delete,
            path: "/api/surface-annotations/{annotation_id}",
            path_parameters: vec![Parameter {
                name: "annotation_id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Delete a surface annotation.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<DeleteSurfaceAnnotationResponse>(),
            },
        },
        Route {
            operation_id: "list_secrets",
            method: Method::Get,
            path: "/api/secrets",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "List the stored secrets, each with what it is, whose, what may use it and its status, and never its value.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<SecretListResponse>(),
            },
        },
        Route {
            operation_id: "create_secret",
            method: Method::Post,
            path: "/api/secrets",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Store a secret, whose value the gateway keeps, or saves in the person's \
                      own password store where the settings name one, or reads from its \
                      environment, a file on its host or a command.",
            request_optional: false,
            request: schema::<CreateSecretRequest>(),
            response: Response {
                status: 201,
                body: schema::<SecretResponse>(),
            },
        },
        Route {
            operation_id: "generate_secret",
            method: Method::Post,
            path: "/api/secrets/generate",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Generate a managed secret.",
            request_optional: false,
            request: schema::<GenerateSecretRequest>(),
            response: Response {
                status: 201,
                body: schema::<SecretResponse>(),
            },
        },
        Route {
            operation_id: "get_secret",
            method: Method::Get,
            path: "/api/secrets/{id}",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read one stored secret as the listing shows it, never its value.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<SecretResponse>(),
            },
        },
        Route {
            operation_id: "change_secret",
            method: Method::Put,
            path: "/api/secrets/{id}/details",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Change what a stored secret is listed as and what is kept with it. \
                      `details` replaces all that is kept.",
            request_optional: false,
            request: schema::<ChangeSecretRequest>(),
            response: Response {
                status: 200,
                body: schema::<SecretResponse>(),
            },
        },
        Route {
            operation_id: "remove_secret",
            method: Method::Delete,
            path: "/api/secrets/{id}",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Remove a stored secret and its value for good.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<SecretRemovalResponse>(),
            },
        },
        Route {
            operation_id: "rotate_secret",
            method: Method::Post,
            path: "/api/secrets/{id}/rotate",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Replace a stored secret's value, or where an environment, file or command \
                      secret is read from; whatever uses the secret reads the new value from \
                      then on.",
            request_optional: false,
            request: schema::<RotateSecretRequest>(),
            response: Response {
                status: 200,
                body: schema::<SecretResponse>(),
            },
        },
        Route {
            operation_id: "revoke_secret",
            method: Method::Post,
            path: "/api/secrets/{id}/revoke",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Stop everything that uses a secret from reading it, until it is restored.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<SecretResponse>(),
            },
        },
        Route {
            operation_id: "restore_secret",
            method: Method::Post,
            path: "/api/secrets/{id}/restore",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Let whatever uses a revoked secret read it again.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<SecretResponse>(),
            },
        },
        Route {
            operation_id: "validate_secret",
            method: Method::Post,
            path: "/api/secrets/{id}/validate",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Report whether a secret can be read and its value suits its kind.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<SecretValidationResponse>(),
            },
        },
        Route {
            operation_id: "list_login_requests",
            method: Method::Get,
            path: "/api/login-requests",
            path_parameters: vec![],
            query_parameters: query_parameters::<LoginRequestQuery>(),
            summary: "List the logins agents are waiting for the person to store, in one conversation or in all.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<LoginRequestListResponse>(),
            },
        },
        Route {
            operation_id: "store_requested_login",
            method: Method::Post,
            path: "/api/login-requests/{id}/store",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Store the login the person entered for an agent's request, among the logins that agent may use.",
            request_optional: false,
            request: schema::<StoreRequestedLoginRequest>(),
            response: Response {
                status: 200,
                body: schema::<LoginRequest>(),
            },
        },
        Route {
            operation_id: "allow_stored_login",
            method: Method::Post,
            path: "/api/login-requests/{id}/allow",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Let the agent that asked for a login use the one of that name the person already has.",
            request_optional: false,
            request: schema::<AllowStoredLoginRequest>(),
            response: Response {
                status: 200,
                body: schema::<LoginRequest>(),
            },
        },
        Route {
            operation_id: "decline_login_request",
            method: Method::Post,
            path: "/api/login-requests/{id}/decline",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Decline to give an agent the login it asked for.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<LoginRequest>(),
            },
        },
        Route {
            operation_id: "list_recovery_exports",
            method: Method::Get,
            path: "/api/recovery/exports",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "List the recovery exports this gateway process holds, newest first, each as a summary that counts what it holds.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<RecoveryExportListResponse>(),
            },
        },
        Route {
            operation_id: "create_recovery_export",
            method: Method::Post,
            path: "/api/recovery/exports",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Capture a recovery export of this installation and return its summary, without the bundle, which is downloaded from Settings → Recovery.",
            request_optional: false,
            request: None,
            response: Response {
                status: 201,
                body: schema::<RecoveryExportSummary>(),
            },
        },
        Route {
            operation_id: "get_settings",
            method: Method::Get,
            path: "/api/settings",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Read gateway settings.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<SettingsResponse>(),
            },
        },
        Route {
            operation_id: "save_settings",
            method: Method::Put,
            path: "/api/settings",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Save gateway settings.",
            request_optional: false,

            request: schema::<SaveSettingsRequest>(),
            response: Response {
                status: 200,
                body: schema::<SettingsResponse>(),
            },
        },
        Route {
            operation_id: "list_skills",
            method: Method::Get,
            path: "/api/skills",
            path_parameters: vec![],
            query_parameters: query_parameters::<SkillListQuery>(),
            summary: "Read the skills a topic, or the general scope without one, resolves to, each with whether it is switched on.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<SkillListResponse>(),
            },
        },
        Route {
            operation_id: "switch_skill",
            method: Method::Put,
            path: "/api/skills/{name}/switch",
            path_parameters: vec![Parameter {
                name: "name",
                kind: ParameterType::String,
            }],
            query_parameters: vec![],
            summary: "Switch a skill on or off for the install, by its name.",
            request_optional: false,
            request: schema::<SkillSwitchRequest>(),
            response: Response {
                status: 200,
                body: schema::<SkillSwitchResponse>(),
            },
        },
        Route {
            operation_id: "change_settings",
            method: Method::Post,
            path: "/api/settings/changes",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Change the settings named in the body, as a merge patch over the saved settings, and keep the rest as they stand.",
            request_optional: false,
            request: schema::<SettingsChangeRequest>(),
            response: Response {
                status: 200,
                body: schema::<SettingsResponse>(),
            },
        },
        Route {
            operation_id: "get_settings_choices",
            method: Method::Get,
            path: "/api/settings/choices",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Read what the installation offers for each setting that names one of its own things: its tools, models, context assemblies, voice providers and their models, and image reference schemes, each with what it is or does.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<SettingsChoicesResponse>(),
            },
        },
        Route {
            operation_id: "access_status",
            method: Method::Get,
            path: "/api/access",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Whether the gateway gates this connection and whether it is admitted.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<AccessStatusResponse>(),
            },
        },
        Route {
            operation_id: "host_sandbox",
            method: Method::Get,
            path: "/api/host/sandbox",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Whether this machine can run the per-turn sandbox, as the gateway found when it started, and whether the install asks for it.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<HostSandboxResponse>(),
            },
        },
        Route {
            operation_id: "get_setup",
            method: Method::Get,
            path: "/api/setup",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Whether a new install still waits for the person to say how its agents run, and which way is offered first.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<SetupResponse>(),
            },
        },
        Route {
            operation_id: "answer_setup",
            method: Method::Post,
            path: "/api/setup",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Write how a new install's agents run into its configuration, as the person chose or as offered where they skipped the question. Refused once it has been answered.",
            request_optional: false,

            request: schema::<AnswerSetupRequest>(),
            response: Response {
                status: 200,
                body: schema::<SetupResponse>(),
            },
        },
        Route {
            operation_id: "issue_pairing_code",
            method: Method::Post,
            path: "/api/pair/codes",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Issue a one-time pairing code; from the gateway's own machine only, over loopback or from its bound address.",
            request_optional: true,

            request: None,
            response: Response {
                status: 201,
                body: schema::<PairingCodeResponse>(),
            },
        },
        Route {
            operation_id: "pair_client",
            method: Method::Post,
            path: "/api/pair",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Redeem a pairing code for the gateway's token, set as the browser's cookie; a few wrong codes spend every outstanding code.",
            request_optional: false,

            request: schema::<PairClientRequest>(),
            response: Response {
                status: 200,
                body: schema::<PairClientResponse>(),
            },
        },
        Route {
            operation_id: "get_page_token",
            method: Method::Get,
            path: PAGE_TOKEN_PATH,
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "The page token the gateway's own page presents on each WebSocket it opens; made anew each time the gateway starts.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<PageTokenResponse>(),
            },
        },
        Route {
            operation_id: "get_install_security_settings",
            method: Method::Get,
            path: "/api/settings/security",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Read the install's security checks: effective, overrides and relaxations.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<SecuritySettingsResponse>(),
            },
        },
        Route {
            operation_id: "save_install_security_settings",
            method: Method::Put,
            path: "/api/settings/security",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Replace the install's security overrides.",
            request_optional: false,

            request: schema::<SaveSecuritySettingsRequest>(),
            response: Response {
                status: 200,
                body: schema::<SecuritySettingsResponse>(),
            },
        },
        Route {
            operation_id: "get_topic_security_settings",
            method: Method::Get,
            path: "/api/topics/{id}/settings/security",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Read a topic's security checks: effective, overrides and relaxations.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<SecuritySettingsResponse>(),
            },
        },
        Route {
            operation_id: "save_topic_security_settings",
            method: Method::Put,
            path: "/api/topics/{id}/settings/security",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Replace a topic's security overrides.",
            request_optional: false,

            request: schema::<SaveSecuritySettingsRequest>(),
            response: Response {
                status: 200,
                body: schema::<SecuritySettingsResponse>(),
            },
        },
        Route {
            operation_id: "list_remembered_answers",
            method: Method::Get,
            path: "/api/remembered-answers",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "List every answer the install remembers, wherever it applies.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<RememberedAnswerListResponse>(),
            },
        },
        Route {
            operation_id: "list_topic_remembered_answers",
            method: Method::Get,
            path: "/api/topics/{id}/remembered-answers",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "List the answers remembered for a topic.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<RememberedAnswerListResponse>(),
            },
        },
        Route {
            operation_id: "forget_remembered_answer",
            method: Method::Delete,
            path: "/api/remembered-answers/{id}",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Forget a remembered answer, so that what it allowed is asked about again.",
            request_optional: false,

            request: None,
            response: Response {
                status: 204,
                body: None,
            },
        },
        Route {
            operation_id: "list_browser_pages",
            method: Method::Get,
            path: "/api/browser-pages",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "List the pages of the browser the person has open.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<BrowserPageListResponse>(),
            },
        },
        Route {
            operation_id: "open_browser_page",
            method: Method::Post,
            path: "/api/browser-pages",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Show the person a page of the browser to use themselves: the one a conversation's \
                agent has open, or one at an address. The agent is kept from it until it is closed.",
            request_optional: false,

            request: schema::<OpenBrowserPageRequest>(),
            response: Response {
                status: 200,
                body: schema::<BrowserPageSummary>(),
            },
        },
        Route {
            operation_id: "view_browser_page",
            method: Method::Get,
            path: "/api/browser-pages/{id}/view",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: ordered_query_parameters::<BrowserPageViewQuery>(&["seen"]),
            summary: "Read what a page the person has open shows. With `seen`, wait for it to change.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<BrowserPageView>(),
            },
        },
        Route {
            operation_id: "use_browser_page",
            method: Method::Post,
            path: "/api/browser-pages/{id}/input",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Click, type and move about on a page the person has open.",
            request_optional: false,

            request: schema::<BrowserPageInputRequest>(),
            response: Response {
                status: 200,
                body: schema::<BrowserPageInputResponse>(),
            },
        },
        Route {
            operation_id: "close_browser_page",
            method: Method::Post,
            path: "/api/browser-pages/{id}/close",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Finish with a page: hand it back to the conversation's agent, or close it undone.",
            request_optional: false,

            request: schema::<CloseBrowserPageRequest>(),
            response: Response {
                status: 200,
                body: schema::<CloseBrowserPageResponse>(),
            },
        },
        Route {
            operation_id: "list_agent_questions",
            method: Method::Get,
            path: "/api/agent-questions",
            path_parameters: vec![],
            query_parameters: query_parameters::<AgentQuestionsQuery>(),
            summary: "List open questions from agents, or the questions and answers in one thread.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<AgentQuestions>(),
            },
        },
        Route {
            operation_id: "respond_to_agent_question",
            method: Method::Post,
            path: "/api/agent-questions/{id}",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Begin, discard or send an answer to an agent's question.",
            request_optional: false,
            request: schema::<RespondToQuestion>(),
            response: Response {
                status: 200,
                body: schema::<AgentQuestion>(),
            },
        },
        Route {
            operation_id: "list_pending_questions",
            method: Method::Get,
            path: "/api/approvals",
            path_parameters: vec![],
            query_parameters: query_parameters::<ApprovalListQuery>(),
            summary: "List the questions sessions are waiting on the person to answer, optionally \
                      those one agent asked.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<ApprovalListResponse>(),
            },
        },
        Route {
            operation_id: "answer_pending_question",
            method: Method::Post,
            path: "/api/approvals/{id}",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::Uuid,
            }],
            query_parameters: vec![],
            summary: "Answer a waiting question: allow what it asks, with one of the scopes it \
                      offers, or refuse it.",
            request_optional: false,
            request: schema::<ApprovalDecisionRequest>(),
            response: Response {
                status: 200,
                body: schema::<ApprovalDecisionResponse>(),
            },
        },
        Route {
            operation_id: "list_documents",
            method: Method::Get,
            path: "/api/docs",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "List the platform's own documentation, hosted by the gateway.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<DocumentListResponse>(),
            },
        },
        Route {
            operation_id: "get_document",
            method: Method::Get,
            path: "/api/docs/{name}",
            path_parameters: vec![Parameter {
                name: "name",
                kind: ParameterType::String,
            }],
            query_parameters: vec![],
            summary: "Read one hosted document by name.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<DocumentResponse>(),
            },
        },
        Route {
            operation_id: "get_workflow_capabilities",
            method: Method::Get,
            path: "/api/capabilities",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Read the capabilities of the gateway's configured defaults.",
            request_optional: false,
            request: None,
            response: Response {
                status: 200,
                body: schema::<WorkflowCapabilitiesResponse>(),
            },
        },
        Route {
            operation_id: "discover_provider_models",
            method: Method::Post,
            path: "/api/settings/providers/{id}/models/refresh",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::String,
            }],
            query_parameters: query_parameters::<ModelDiscoveryQuery>(),
            summary: "Discover models for a configured provider.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<ModelDiscoveryResponse>(),
            },
        },
        Route {
            operation_id: "discover_draft_provider_models",
            method: Method::Post,
            path: "/api/settings/providers/{id}/models",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::String,
            }],
            query_parameters: query_parameters::<ModelDiscoveryQuery>(),
            summary: "Discover models for draft provider settings.",
            request_optional: false,

            request: schema::<SaveProviderSettings>(),
            response: Response {
                status: 200,
                body: schema::<ModelDiscoveryResponse>(),
            },
        },
        Route {
            operation_id: "check_provider_model",
            method: Method::Post,
            path: "/api/settings/providers/{id}/models/check",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::String,
            }],
            query_parameters: vec![],
            summary: "Ask a configured provider's model what it does, with a few small requests, \
                      and keep what is found.",
            request_optional: false,

            request: schema::<CheckModelRequest>(),
            response: Response {
                status: 200,
                body: schema::<ModelCheckResponse>(),
            },
        },
        Route {
            operation_id: "describe_provider_capabilities",
            method: Method::Post,
            path: "/api/settings/provider-capabilities",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Answer what a turn does with a provider's model rows, saved or draft.",
            request_optional: false,

            request: schema::<ProviderCapabilitiesRequest>(),
            response: Response {
                status: 200,
                body: schema::<ProviderCapabilitiesResponse>(),
            },
        },
        Route {
            operation_id: "get_provider_sign_in_state",
            method: Method::Get,
            path: "/api/settings/providers/{id}/sign-in",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::String,
            }],
            query_parameters: vec![],
            summary: "Read provider sign-in state.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<ProviderSignInState>(),
            },
        },
        Route {
            operation_id: "start_provider_sign_in",
            method: Method::Post,
            path: "/api/settings/providers/{id}/sign-in",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::String,
            }],
            query_parameters: vec![],
            summary: "Start provider sign-in.",
            request_optional: false,

            request: schema::<StartProviderSignInRequest>(),
            response: Response {
                status: 200,
                body: schema::<StartProviderSignInResponse>(),
            },
        },
        Route {
            operation_id: "sign_out_provider",
            method: Method::Delete,
            path: "/api/settings/providers/{id}/sign-in",
            path_parameters: vec![Parameter {
                name: "id",
                kind: ParameterType::String,
            }],
            query_parameters: vec![],
            summary: "Sign out a provider.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<ProviderSignInState>(),
            },
        },
        Route {
            operation_id: "get_provider_wrappers",
            method: Method::Get,
            path: "/api/settings/provider-wrappers",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Read the saved wrappers around the install's provider calls, and those that can be added.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<ProviderWrapperSettings>(),
            },
        },
        Route {
            operation_id: "save_provider_wrappers",
            method: Method::Put,
            path: "/api/settings/provider-wrappers",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Replace the wrappers around the install's provider calls, from the next start.",
            request_optional: false,

            request: schema::<SaveProviderWrappersRequest>(),
            response: Response {
                status: 200,
                body: schema::<ProviderWrapperSettings>(),
            },
        },
        Route {
            operation_id: "get_restart_status",
            method: Method::Get,
            path: "/api/settings/restart-required",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Read restart status.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<RestartStatusResponse>(),
            },
        },
        Route {
            operation_id: "restart_gateway",
            method: Method::Post,
            path: "/api/settings/restart",
            path_parameters: vec![],
            query_parameters: vec![],
            summary: "Restart the gateway.",
            request_optional: false,

            request: None,
            response: Response {
                status: 200,
                body: schema::<RestartStatusResponse>(),
            },
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_schema_carries_every_definition_it_refers_to() {
        for route in routes() {
            let Some(schema) = route.request_schema() else {
                assert_eq!(route.request, None, "{} has no schema", route.operation_id);
                continue;
            };
            let mut referenced = Vec::new();
            referenced_definitions(&schema, &mut referenced);
            assert!(!referenced.is_empty(), "{}", route.operation_id);
            for name in referenced {
                assert!(
                    schema["$defs"].get(&name).is_some(),
                    "{} refers to {name} without carrying it",
                    route.operation_id
                );
            }
        }
    }

    #[test]
    fn operation_ids_are_unique_and_path_parameters_match_the_template() {
        let routes = routes();
        let mut ids: Vec<&str> = routes.iter().map(|route| route.operation_id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), routes.len(), "operation ids must be unique");
        for route in &routes {
            for parameter in &route.path_parameters {
                assert!(
                    !parameter.name.is_empty()
                        && parameter
                            .name
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c == '_'),
                    "{}: parameter {parameter:?} is not a plain name",
                    route.path,
                );
            }
            let template_parameters: Vec<_> = route
                .path
                .split('/')
                .filter_map(|segment| segment.strip_prefix('{')?.strip_suffix('}'))
                .collect();
            assert_eq!(
                route
                    .path_parameters
                    .iter()
                    .map(|parameter| parameter.name)
                    .collect::<Vec<_>>(),
                template_parameters,
                "{}: path metadata must match its template",
                route.path,
            );
        }
    }

    #[test]
    fn every_route_declared_a_reading_is_one_its_method_does_not_state() {
        let routes = routes();
        for operation in READS_UNDER_ANOTHER_METHOD {
            let route = routes
                .iter()
                .find(|route| route.operation_id == *operation)
                .unwrap_or_else(|| panic!("{operation} is declared a reading and is no route"));
            assert_ne!(
                route.method.stated_effect(),
                Effect::Reads,
                "{operation}: its method already states this, so the declaration goes"
            );
        }
    }

    #[test]
    fn a_route_has_its_declared_effect_and_otherwise_its_methods() {
        let effect_of = |operation: &str| {
            routes()
                .into_iter()
                .find(|route| route.operation_id == operation)
                .unwrap_or_else(|| panic!("{operation} is no route"))
                .effect()
        };
        // Declared: a `POST` that only answers.
        assert_eq!(effect_of("describe_provider_capabilities"), Effect::Reads);
        // Undeclared: each takes what its method states.
        assert_eq!(effect_of("discover_provider_models"), Effect::Changes);
        assert_eq!(effect_of("get_topic"), Effect::Reads);
        assert_eq!(effect_of("create_topic"), Effect::Changes);
        assert_eq!(effect_of("save_settings"), Effect::Changes);
        assert_eq!(effect_of("delete_topic"), Effect::Changes);
    }

    #[test]
    fn every_named_schema_is_a_client_surface_type() {
        // The document refers to bodies under `$defs`; a name outside the
        // surface's schema would be a dangling reference.
        let schema = schemars::schema_for!(super::super::ClientSurface);
        let defs = schema
            .as_value()
            .get("$defs")
            .and_then(|defs| defs.as_object())
            .expect("client schema has $defs");
        for route in routes() {
            for name in route.request.iter().chain(route.response.body.iter()) {
                assert!(
                    defs.contains_key(name.as_ref()),
                    "{}: {name} is not on the client surface",
                    route.operation_id
                );
            }
        }
    }

    #[test]
    fn path_parameters_render_their_declared_probe_values() {
        let get = routes()
            .into_iter()
            .find(|route| route.operation_id == "get_topic")
            .unwrap();
        assert_eq!(get.probe_path(), "/api/topics/not-a-uuid");
    }

    #[test]
    fn non_uuid_path_parameters_use_their_declared_probe_value() {
        let discover = routes()
            .into_iter()
            .find(|route| route.operation_id == "discover_provider_models")
            .unwrap();
        assert_eq!(
            discover.probe_path(),
            "/api/settings/providers/probe/models/refresh"
        );
    }
}
