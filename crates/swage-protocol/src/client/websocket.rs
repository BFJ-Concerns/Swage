//! The conversation socket: one conversation as it happens, for the client
//! that shows it.
//!
//! A view is a client that shows a conversation to a person and acts in it
//! for them: the web page, the desktop shell. It holds this socket for as
//! long as it shows the conversation, is told everything the conversation
//! does, and sends the person's messages and answers on it. One view holds
//! a conversation's socket at a time. A client that wants the outcome of
//! one submission and nothing else follows it on a stream of its own
//! ([`super::turn_follow`]), which is no view and is never refused for one.
//!
//! # The exchange
//!
//! The view opens a WebSocket at `/api/conversations/{id}/ws`, admitted as
//! any socket to the gateway is. The address's query names the channels the
//! view wants from its first frame ([`ConversationSocketQuery`]). The
//! gateway sends [`ServerEvent`] text frames and reads [`ClientEvent`] text
//! frames. What it sends opens in this order:
//!
//! 1. `attached`: the view holds the conversation. Or `error` with the
//!    code `already_connected`, where another view holds it and has shown
//!    that it is there; the gateway then closes the socket and acts on
//!    nothing sent on it.
//! 2. Where a turn is running, that turn so far: `turn_replay_started`,
//!    the turn's frames from its opening, `turn_replay_ended`.
//! 3. Live frames, until either end closes the socket.
//!
//! A conversation that is held when a socket asks for it may be held by a
//! view whose connection died without closing, which the gateway cannot
//! tell from one that is there until it has heard from it. So it asks the
//! holder, with a `heartbeat` sent at once, and the socket that asked waits
//! for its opening frame. A frame from the holder refuses the socket. The
//! holder closing its socket or falling silent (see *Liveness*) admits it,
//! the moment the gateway lets the holder go. The wait on one holder is
//! therefore never longer than the gateway waits on a silent view. Where
//! several sockets wait, one is admitted and the rest ask that new holder
//! in the same way. What a socket's view sent while it waited is acted on
//! once it is admitted.
//!
//! A refused view holds nothing and may dial again. Because a holder that
//! has just gone can have an answer still on its way, a view takes one
//! refusal as no proof of another view, and a second running as the fact.
//! A view sends nothing it means the gateway to act on before `attached`.
//!
//! # A running turn
//!
//! A conversation runs one turn at a time. A turn's frames open with
//! `turn_started` or `queue_drained`, which name it, and close with the
//! frame that says what became of it: `turn_complete`, `turn_failed`,
//! `turn_interrupted`, `cancelled`, `output_schema_failed`, or a turn-ending
//! `error` (such as `approval_timeout` or a runtime failure). An `error`
//! frame names no turn, and the gateway also sends `error` for a failed
//! client request (such as `request_failed` or `invalid_frame`) while a turn
//! carries on. All of a turn's output lies between its opening and closing
//! frames, so a `token`, `reasoning`, `tool_start` or `tool_end` frame names no turn: it
//! belongs to the turn opened last.
//!
//! A view draws a turn's output in the order its frames arrive. A run of
//! `token` frames is one passage of reply text. A run of `reasoning`
//! frames is a separate passage of provider-supplied reasoning.
//! A `tool_start` ends the passage
//! and begins a call, which the next `tool_end` carrying its `call_id`
//! settles. A call that carries a `parent_call_id` was made by the call it
//! names and is drawn with it. A `tool_start` sent again in a replay says
//! how long ago its call began (`began_ms_ago`). The reply the turn records holds the same
//! passages and calls, in the same order, as its parts
//! ([`MessagePart`](super::conversation::MessagePart)), so a view that
//! drew the turn as it ran and a view that reads it afterwards show the
//! same thing.
//!
//! `token` and `reasoning` frames carry the model's words as it writes them,
//! but for a round that a plugin's step settles once the model has answered,
//! whose text comes as one piece when the step returns. They wait for nothing
//! that settles the whole reply, so the words may differ from those the turn
//! records:
//!
//! - **A registered secret is shown, and recorded masked.** The view belongs
//!   to the person whose secret it is. Every other frame is masked.
//! - **A hook may rewrite the reply** once the model has written it.
//! - **An output schema may refuse the reply.** `output_schema_retry` says the
//!   model is answering again: a view drops the reply text it has drawn and
//!   keeps the reasoning and calls.
//!
//! The `message_appended` frame that follows the turn's closing frame carries
//! the recorded reply, which replaces what the view drew.
//!
//! # Joining a running turn
//!
//! A view attached while a turn runs is given that turn from its start.
//! The replay is the frames the view would have been sent had it been
//! attached, with the channels it named, since the turn opened: in the
//! order they were sent and each as it was sent, except that what began says
//! how long ago it did, that text is
//! coalesced, so a run of `token` frames may arrive as fewer and longer
//! ones, and if a turn's retained tool arguments and results exceed the
//! replay payload budget, the oldest oversized payloads are replaced in
//! the replay by a short notice while the full values remain in the
//! record once the turn settles. `turn_replay_started` and
//! `turn_replay_ended` enclose it.
//!
//! - **Nothing is lost or doubled.** The gateway attaches the view and
//!   reads the turn so far in one step. Every frame of the turn is either
//!   inside the replay or after it.
//! - **The replay replaces.** On `turn_replay_started` a view discards
//!   whatever it holds of a running turn's output, which may be left from
//!   an earlier socket or another turn, and builds the output again from
//!   the frames that follow.
//! - **A replayed beginning says how long ago it was.** The frames that open
//!   a turn, begin a shorter history or begin a proposed call carry
//!   `began_ms_ago` in a replay, so a view counts a wait from when it began
//!   and not from when the view attached.
//! - **`turn_replay_ended` means caught up.** The frames after it are sent
//!   as they happen. A turn that ends while its replay is being sent says
//!   so after this frame, as any live turn does.
//! - **No running turn, no replay.** `attached` names the running turn
//!   where there is one. Where it names none, a turn the view was showing
//!   as running has ended, and the record says how.
//! - **A question is known by its ID.** The replay carries each question
//!   the turn raised and what settled it. The gateway also tells an
//!   attaching view of every question still waiting in the conversation,
//!   so a view may be told of one twice: it is one question.
//!
//! Only a running turn is replayed. Everything else a view shows on
//! opening, it reads from the record: the messages, the queue, and each
//! ended turn's account.
//!
//! # Channels
//!
//! The `context`, `tools`, `tool_arguments` and `retry` channels each add frames that not
//! every view wants. The channels named in the upgrade's query are in
//! force from `attached` on, and so they decide what the replay carries. A
//! `subscribe` sent on the socket takes effect at its `subscribed`
//! acknowledgement. The `tool_arguments` channel starts with the current
//! partial arguments of each open proposal before further deltas. A view
//! that draws a running turn's tool calls therefore names `tools` at the
//! upgrade.
//!
//! # Liveness
//!
//! A socket can die without closing, and neither end is told. `attached`
//! declares the two periods that let each end find out:
//!
//! - **The gateway sends `heartbeat` every `heartbeat_interval_ms`**,
//!   whatever else it is sending, and once more whenever another socket
//!   asks for the conversation.
//! - **The view answers each `heartbeat` with its own, at once.** It keeps
//!   no timer for sending: a browser slows the timers of a page nobody is
//!   looking at, and does not slow its answer to a frame.
//! - **Any frame counts as hearing from the other end.**
//! - **A view that hears nothing for `silence_limit_ms`** takes the socket
//!   for dead, closes it and dials again. Dialling again is attaching: the
//!   exchange starts from `attached`, and a running turn is replayed.
//! - **The gateway gives up one interval sooner.** After
//!   `silence_limit_ms - heartbeat_interval_ms` without a frame from the
//!   view it closes the socket and releases the conversation, so a view
//!   that dials again after its own limit finds the conversation free.
//!
//! A turn is not the socket's: it runs on, and records what it does,
//! whether or not a view is attached.
//!
//! A new thing a view is told is a new variant of [`ServerEvent`]. One that
//! belongs to a turn is sent between that turn's opening and closing
//! frames and is replayed with them.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use super::context::AssemblyReport;

use super::question::{AnswerScope, OnceDuration, QuestionOwner, QuestionSubject};

// ---------------------------------------------------------------------------
// The upgrade
// ---------------------------------------------------------------------------

/// The query a view's socket address carries, beside whatever admits the
/// socket: `…/ws?channels=tools,retry`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationSocketQuery {
    /// The channels in force from the socket's first frame: their names,
    /// joined by commas. Absent means none. A name the gateway does not
    /// recognise is ignored, as `subscribe` ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<String>,
    /// A name the view gives itself, the same on every socket it opens. The
    /// conversation's record names the view that holds its socket by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<Uuid>,
}

impl ConversationSocketQuery {
    /// The query that names `channels`.
    pub fn naming<'a>(channels: impl IntoIterator<Item = &'a str>) -> Self {
        let names: Vec<&str> = channels.into_iter().collect();
        Self {
            channels: (!names.is_empty()).then(|| names.join(",")),
            view: None,
        }
    }

    /// The names the query carries, in the order it gives them.
    pub fn channel_names(&self) -> Vec<String> {
        self.channels
            .iter()
            .flat_map(|names| names.split(','))
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()
    }
}

/// How often a gateway sends `heartbeat` where nothing sets another
/// interval. `attached` declares the interval in force.
pub const DEFAULT_HEARTBEAT_INTERVAL_MS: u64 = 5_000;

/// How long a view waits in silence before it takes its socket for dead,
/// where nothing sets another limit: three heartbeats. `attached` declares
/// the limit in force.
pub const DEFAULT_SILENCE_LIMIT_MS: u64 = 15_000;

/// How long the gateway waits in silence before it releases a view's hold
/// on its conversation: one interval less than the view waits, so that a
/// view dialling again after its own limit is not refused for its own dead
/// socket.
pub const fn gateway_silence_limit_ms(heartbeat_interval_ms: u64, silence_limit_ms: u64) -> u64 {
    silence_limit_ms.saturating_sub(heartbeat_interval_ms)
}

// ---------------------------------------------------------------------------
// Client → Server event types
// ---------------------------------------------------------------------------

/// Events sent by the client over the WebSocket connection.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum ClientEvent {
    /// Send a message to the conversation, triggering a provider turn.
    SendMessage {
        /// Stop only this turn and run this message first, in a turn of its own.
        /// If that turn cannot be stopped, the message is refused.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interrupt_turn_id: Option<Uuid>,
        /// Deliver with this turn's next request, or queue if the turn finishes first.
        /// A message addressed to a turn cannot answer a question.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        steer_turn_id: Option<Uuid>,
        /// Hold for the next turn even if the words could answer a question.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[ts(optional, as = "Option<bool>")]
        queue_only: bool,
        /// Correlates a queued acknowledgement with this client's send.
        #[serde(skip_serializing_if = "Option::is_none")]
        client_id: Option<Uuid>,
        /// The failed turn whose request the person is sending again.
        /// A matching unanswered attempt stays in the transcript only.
        #[serde(skip_serializing_if = "Option::is_none")]
        retry_of: Option<Uuid>,
        content: String,
        /// Content parts submitted beside the text, in order; absent means
        /// text only. The same contract as `SubmitTurnRequest.attachments`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(optional, as = "Option<_>")]
        attachments: Vec<super::turn::MessageAttachment>,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<Uuid>,
        #[serde(skip_serializing_if = "Option::is_none")]
        selected_model_id: Option<String>,
        /// The question on show in the view when the person sent this message.
        /// When set, words read as an answer apply only to that question and
        /// never fall through to another question waiting behind it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, as = "Option<_>")]
        answering_approval_id: Option<Uuid>,
        /// True when the view confirmed no question card was showing at send
        /// time, so a delayed, reloaded or retried message is never captured
        /// by a question that appeared afterwards.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[ts(optional, as = "Option<bool>")]
        no_question_shown: bool,
    },
    /// Human responds to a pending approval request.
    ///
    /// The client sends this event when the user approves or rejects an action
    /// that was held for review by the agent's approval gate. The server
    /// resolves the pending `ApprovalRequired` event and unblocks (or cancels)
    /// the agent turn accordingly.
    ApprovalDecision {
        /// Identifies the approval request being resolved.
        approval_id: Uuid,
        /// The human's verdict: `"approved"` or `"rejected"`.
        decision: String,
        /// How widely an approved decision should apply.
        #[serde(default, skip_serializing_if = "AnswerScope::is_once")]
        #[ts(optional, as = "Option<_>")]
        scope: AnswerScope,
        /// Zero-based index into the question's alternatives for a
        /// remembered yes. Omit to allow the subject as asked.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alternative: Option<u32>,
        /// Optional explanation from the human reviewer.
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Whether the person explicitly chose to allow a question that was
        /// already refused or expired.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[ts(optional, as = "Option<_>")]
        allow_after_all: bool,
    },
    /// Subscribe to one or more observability channels by name.
    ///
    /// Recognised names are `"context"`, `"tools"`, `"tool_arguments"` and `"retry"`. The gateway
    /// ignores unknown names and acknowledges each request with `Subscribed`.
    /// The channels carry what is sent after that acknowledgement; a view
    /// that wants them from its first frame names them at the upgrade
    /// ([`ConversationSocketQuery`]).
    Subscribe { channels: Vec<String> },
    /// Unsubscribe from one or more observability channels by name.
    Unsubscribe { channels: Vec<String> },
    /// Client requests activating a named skill for the current session.
    ActivateSkill { name: String },
    /// Client requests deactivating a named skill for the current session.
    DeactivateSkill { name: String },
    /// The view's answer to the gateway's `heartbeat`, sent as soon as that
    /// frame is read. It asks for nothing: being heard is its whole effect.
    Heartbeat,
}

// ---------------------------------------------------------------------------
// Server → Client event types
// ---------------------------------------------------------------------------

/// A single JSON Schema validation error from output schema checking.
///
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct SchemaValidationError {
    /// JSON pointer to the failing location (e.g. `"/properties/name"`).
    pub path: String,
    /// Human-readable description of the constraint that was violated.
    pub message: String,
}

/// Events sent by the server to the client over the WebSocket connection.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum ServerEvent {
    /// The view holds the conversation. The first frame of every admitted
    /// socket.
    Attached {
        /// The channels in force from this frame on: the names the
        /// upgrade's query gave that the gateway recognises, in the order
        /// given.
        channels: Vec<String>,
        /// How often the gateway sends `heartbeat` on this socket.
        #[ts(type = "number")]
        heartbeat_interval_ms: u64,
        /// How long the view hears nothing before it takes the socket for
        /// dead and dials again. At least three times the interval, so that
        /// the gateway's own wait, one interval shorter, still outlasts a
        /// missed answer.
        #[ts(type = "number")]
        silence_limit_ms: u64,
        /// The turn running as the view was attached, whose replay follows
        /// at once. Absent where none runs.
        #[serde(skip_serializing_if = "Option::is_none")]
        running_turn_id: Option<Uuid>,
    },
    /// The frames that follow, up to `turn_replay_ended`, are the running
    /// turn from its start. The view discards what it holds of a running
    /// turn's output and builds it again from them.
    TurnReplayStarted { turn_id: Uuid },
    /// The view has the whole of the running turn so far. The turn's later
    /// frames are sent as they happen.
    TurnReplayEnded { turn_id: Uuid },
    /// The gateway's sign that the socket still carries frames, sent every
    /// `heartbeat_interval_ms`. The view answers with its own `heartbeat`.
    Heartbeat,
    /// A subscription request took effect on this connection.
    Subscribed {
        /// Recognised channels from this request, in the order requested.
        channels: Vec<String>,
    },
    /// A piece of the running turn's reply, in order, with registered
    /// secrets masked. A possible match can wait for the next piece.
    /// A replay may carry several pieces as one.
    Token { content: String },
    /// A fragment of the model's readable reasoning, separate from the
    /// reply and with registered secrets masked.
    Reasoning { content: String },
    /// Preparation of a shorter conversation history has begun or ended.
    ContextCompaction {
        active: bool,
        /// How long ago the preparation began, in milliseconds, on a frame sent again in a
        /// replay of the running turn, so that a view opened part-way
        /// through counts the wait from its beginning. Absent on the frame
        /// sent as it happens.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number | null")]
        began_ms_ago: Option<u64>,
    },
    /// A proposed call, indexed within this provider attempt. Only
    /// `tool_start` means execution has begun.
    ToolPreparing {
        index: u32,
        tool: String,
        /// How long ago the model began the call, in milliseconds, on a frame sent again in a
        /// replay of the running turn, so that a view opened part-way
        /// through counts the wait from its beginning. Absent on the frame
        /// sent as it happens.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number | null")]
        began_ms_ago: Option<u64>,
    },
    /// Unfinished JSON for the indexed proposal. A subscription starts
    /// with a snapshot, then sends fragments to append. Display only.
    ToolArguments {
        index: u32,
        content: String,
        replace: bool,
    },
    /// Drop the indexed proposal once it starts or ends without starting.
    /// No index discards the whole attempt, including on retry.
    ToolPreparationEnded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number | null")]
        index: Option<u32>,
    },
    /// The skills loaded into the turn's opening context (tools channel).
    SkillsLoaded { turn_id: Uuid, names: Vec<String> },
    /// A tool call of the running turn has begun execution. The next
    /// `ToolEnd` carrying this `call_id` settles it.
    ToolStart {
        call_id: String,
        tool: String,
        #[ts(type = "unknown")]
        arguments: serde_json::Value,
        /// call_id of the enclosing tool if this is a sub-tool invocation.
        ///
        /// Omitted from the serialised JSON when None so existing clients that
        /// do not handle sub-tools remain unaffected.
        #[serde(skip_serializing_if = "Option::is_none")]
        parent_call_id: Option<String>,
        /// One-line headline for the call, from the tool's declared display
        /// hints. Omitted when the tool declares none.
        #[serde(skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        /// How long ago the call began, in milliseconds, on a frame sent again
        /// in a replay of the running turn, so that a view opened part-way
        /// through a call counts its time from when it began. Absent on the
        /// frame sent as the call begins, which a view reads as it happens.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number | null")]
        began_ms_ago: Option<u64>,
    },
    /// What a running call says it has done so far, in words for the person,
    /// in place of what it said before. A call that says nothing has none.
    ToolProgress {
        call_id: String,
        message: String,
        /// call_id of the enclosing tool if this is a sub-tool invocation.
        #[serde(skip_serializing_if = "Option::is_none")]
        parent_call_id: Option<String>,
    },
    /// A tool call has finished. Contains the result and execution metadata.
    ToolEnd {
        #[serde(skip_serializing_if = "Option::is_none")]
        admitted_as: Option<super::conversation::ToolInvocation>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        execution: Option<super::conversation::ToolExecution>,
        call_id: String,
        tool: String,
        #[ts(type = "unknown")]
        result: serde_json::Value,
        /// "success" or "error".
        status: String,
        #[ts(type = "number")]
        duration_ms: u64,
        truncated: bool,
        #[ts(optional, type = "number | null")]
        total_bytes: Option<u64>,
        /// call_id of the enclosing tool if this is a sub-tool invocation.
        ///
        /// Omitted from the serialised JSON when None.
        #[serde(skip_serializing_if = "Option::is_none")]
        parent_call_id: Option<String>,
    },
    /// The server dropped `dropped` signals to this client because it fell
    /// behind. Clients showing surfaces refetch what they have open, as
    /// after a reconnect: a dropped signal may have been the only one.
    Lagged {
        #[ts(type = "number")]
        dropped: u64,
    },
    /// A surface changed: it was created, or a module was written or added.
    /// Clients showing surfaces refetch — the event is the signal, not the
    /// content.
    SurfaceUpdated {
        surface_id: Uuid,
        /// The module written; absent for surface-level changes (creation).
        #[serde(skip_serializing_if = "Option::is_none")]
        module_id: Option<Uuid>,
    },
    /// The shared surface library changed: an entry was saved, changed or
    /// removed.
    /// Clients showing the catalogue refetch it — the event is the signal,
    /// not the content.
    LibraryUpdated { entry_id: Uuid },
    /// A workflow run started, parked on a durable wait, or ended. Views of
    /// running work refetch; the event is the signal, not the content.
    WorkflowRunUpdated { run_id: Uuid },
    /// A schedule or its run history changed. Refetch the schedules on display.
    SchedulesChanged,
    /// A stored login or another secret was added, changed or removed. Refetch
    /// those on display, and the logins agents are waiting for.
    LoginsChanged,
    /// A session row may have changed or entered or left a list, or what
    /// the session holds beside its messages changed: its model, its
    /// effort, its branches. Refetch session lists to read the current rows
    /// from the gateway, and in a view of the session, what it shows of
    /// those.
    SessionUpdated { session_id: Uuid },
    /// The reference material attached to a session changed: some was
    /// attached, removed, restored or moved. A view that lists the session's
    /// material refetches the list. No session list changes with it, and a
    /// turn's start and end are not told this way, so the list is read only
    /// when it may have changed.
    SessionMaterialsChanged { session_id: Uuid },
    /// Agent pickers refetch their effective definitions after a mutation.
    AgentDefinitionsChanged,
    /// The topics there are, what a topic is set up with (its folders and
    /// its default surfaces among it), or install settings changed. Refetch
    /// their current readings.
    SettingsChanged,
    /// A message was recorded on a conversation by something other than the
    /// person at this client — a schedule's brief, a delegation's completion
    /// notice, a notice from the platform — so open views append it where it
    /// belongs without reloading. Carries the recorded message itself, the
    /// same view the conversation's detail would return.
    MessageAppended {
        session_id: Uuid,
        message: super::conversation::MessageView,
    },
    /// The set of detached helpers currently running for `session_id` changed.
    ActiveHelpersUpdated {
        session_id: Uuid,
        helpers: Vec<super::conversation::ActiveHelperView>,
    },
    /// This turn can receive a correction without ending the work in progress.
    SteeringAvailable { turn_id: Uuid, thread_id: Uuid },
    /// A message arrived while the session's turn was running and is held
    /// for the next turn; open views show it as queued.
    MessageQueued {
        session_id: Uuid,
        queued: super::conversation::QueuedMessageView,
    },
    /// A queued input has become a recorded message. Its queue id and
    /// originating client id let the view replace either pending copy.
    QueuedMessageSent {
        session_id: Uuid,
        queued_id: Uuid,
        message: super::conversation::MessageView,
    },
    /// The saved request and its turn state, sent as soon as the gateway
    /// holds the message and its attachments, again when its turn ends,
    /// and when inbound hooks rewrite a queued request.
    /// Match by the originating client ID if present, or by the saved
    /// message ID.
    RequestRecorded {
        session_id: Uuid,
        message: super::conversation::MessageView,
    },
    /// Messages the conversation no longer holds: queued input that a plugin
    /// refused, which is not kept, that a stop returned to the queue, or, by
    /// its queued ID, that was to go on with work since stopped. The views
    /// showing them drop them. `message_refused` follows for a refused
    /// one, and `queue_restored` for those returned.
    MessagesRemoved {
        session_id: Uuid,
        message_ids: Vec<Uuid>,
    },
    /// A turn has begun, whoever or whatever started it. The turn's first
    /// frame, live and in a replay.
    TurnStarted {
        turn_id: Uuid,
        thread_id: Uuid,
        /// Correlates a WebSocket submission with its local request.
        #[serde(skip_serializing_if = "Option::is_none")]
        client_id: Option<Uuid>,
        /// How long ago the turn began, in milliseconds, on a frame sent again in a
        /// replay of the running turn, so that a view opened part-way
        /// through counts the wait from its beginning. Absent on the frame
        /// sent as it happens.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number | null")]
        began_ms_ago: Option<u64>,
    },
    /// A batch of queued messages became a turn. The turn's first frame,
    /// live and in a replay.
    QueueDrained {
        session_id: Uuid,
        turn_id: Uuid,
        thread_id: Uuid,
        queued_ids: Vec<Uuid>,
        /// How long ago the turn began, in milliseconds, on a frame sent again in a
        /// replay of the running turn, so that a view opened part-way
        /// through counts the wait from its beginning. Absent on the frame
        /// sent as it happens.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number | null")]
        began_ms_ago: Option<u64>,
    },
    /// A Stop put inputs back at the front of their conversation's queue
    /// before they passed admission.
    QueueRestored {
        session_id: Uuid,
        inputs: Vec<super::conversation::QueuedMessageView>,
    },
    /// Context assembly completed for a turn.
    ///
    /// Contains the full assembly report for diagnostics and token budget
    /// inspection. Only delivered to connections subscribed to the `"context"`
    /// channel unless the report contains errors, in which case it is always
    /// sent so the client can surface assembly failures to the user.
    ContextAssembled {
        turn_id: Uuid,
        report: AssemblyReport,
    },
    /// The provider has finished and the turn has been committed.
    ///
    /// Always includes `turn_id` and carries any incomplete reason or validated
    /// structured output. Available usage fields require the `"context"`
    /// subscription.
    TurnComplete {
        turn_id: Uuid,
        /// Output-limit cause when the reply is incomplete.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        incomplete_reason: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number | null")]
        cost_microcents: Option<i64>,
        /// Validated, parsed JSON output when an output schema was configured and
        /// validation passed. Absent (serialised as omitted) when no schema is
        /// configured or when validation failed after retry exhaustion.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "unknown")]
        structured_output: Option<serde_json::Value>,
    },
    /// The reply did not meet the turn's output schema and the model is
    /// answering again. The `token` frames before this one are no part of the
    /// answer now being written. Where every attempt is refused, the turn
    /// fails and records what each of them said.
    OutputSchemaRetry {
        turn_id: Uuid,
        /// 1-indexed attempt number (first retry = 1).
        attempt: u32,
        /// Maximum configured retries for this turn.
        max_retries: u32,
        /// Validation errors from this attempt.
        errors: Vec<SchemaValidationError>,
    },
    /// Provider retry progress for the active turn.
    ProviderRetryStarted {
        turn_id: Uuid,
        attempt: u32,
        max_retries: u32,
        provider: String,
        #[ts(type = "number")]
        wait_ms: u64,
    },
    /// Provider retry wait has settled.
    ProviderRetrySettled {
        turn_id: Uuid,
        attempt: u32,
        max_retries: u32,
        provider: String,
        success: bool,
    },
    /// All schema validation retries were exhausted without a valid response.
    ///
    /// Always delivered regardless of subscription state — this is an error
    /// condition that the client must surface to the user.
    OutputSchemaFailed {
        failure_message: String,
        turn_id: Uuid,
        /// Total number of attempts made (including the initial attempt).
        attempts: u32,
        /// Validation errors from the final attempt.
        errors: Vec<SchemaValidationError>,
    },
    /// A delegation from one agent to another has started.
    /// Always delivered — clients need delegation lifecycle events to track
    /// sub-agent progress regardless of subscription state.
    DelegationStarted {
        parent_turn_id: Uuid,
        child_turn_id: Option<Uuid>,
        target_agent_id: String,
    },
    /// A delegation has completed (successfully or with failure).
    /// Always delivered — matches DelegationStarted semantics.
    DelegationCompleted {
        /// Output-limit cause when the child response is incomplete.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        incomplete_reason: Option<String>,
        parent_turn_id: Uuid,
        child_turn_id: Option<Uuid>,
        target_agent_id: String,
        success: bool,
    },
    /// A detached workflow run has started.
    WorkflowRunStarted {
        event: super::workflow::WorkflowRunStartedEvent,
    },
    /// A workflow journal entry changed state.
    WorkflowEntryStarted {
        event: super::workflow::WorkflowEntryEvent,
    },
    WorkflowEntryCompleted {
        event: super::workflow::WorkflowEntryEvent,
    },
    /// A detached workflow run reached a terminal state.
    WorkflowRunCompleted {
        event: super::workflow::WorkflowRunCompletedEvent,
    },
    /// A request or connection error. Carries no turn settlement.
    Error { code: String, message: String },
    /// A message this client sent did not reach the agent, and the
    /// conversation does not hold it: it neither started a turn nor joined
    /// the queue, or it waited there and a plugin refused it as its turn
    /// began. The view gives its text and attachments back to the composer
    /// and shows why, so it keeps its copy of a queued message until its turn
    /// answers. Any running turn carries on.
    MessageRefused {
        /// The client id the message was sent with, when it carried one.
        #[serde(skip_serializing_if = "Option::is_none")]
        client_id: Option<Uuid>,
        code: String,
        message: String,
    },
    /// A message this client sent was the person's answer to a question that
    /// was open in the conversation, and was taken as that. It is not
    /// recorded as a message: the question keeps the answer, and the view
    /// takes the sent text away.
    MessageAnswered {
        /// The client id the message was sent with, when it carried one.
        #[serde(skip_serializing_if = "Option::is_none")]
        client_id: Option<Uuid>,
        /// The question it answered.
        approval_id: Uuid,
        /// Whether the answer allows what was asked.
        allowed: bool,
        /// How far a yes reaches.
        scope: super::question::AnswerScope,
    },
    /// The identified turn ended on this error. Its recorded requests name
    /// the same turn, including requests announced after a view reconnects.
    TurnFailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        provider_failure: Option<super::conversation::ProviderFailure>,
        turn_id: Uuid,
        code: String,
        message: String,
    },
    /// The identified turn was interrupted.
    TurnInterrupted {
        turn_id: Uuid,
        code: String,
        message: String,
    },
    /// The identified turn was cancelled.
    Cancelled { turn_id: Uuid },
    /// The server is shutting down. Clients should clean up and disconnect.
    ///
    /// Always delivered regardless of subscription state — a client that
    /// misses this event will simply see the connection close without a
    /// graceful handshake.
    Shutdown { reason: String },
    /// A skill was successfully activated for the current session.
    ///
    /// Includes metadata so the client can display the skill without a
    /// separate lookup.
    SkillActivated {
        name: String,
        display_name: String,
        description: String,
        /// Token budget consumed by this skill's instructions in the context window.
        token_count: usize,
    },
    /// A skill was already active — no state change occurred.
    SkillAlreadyActive { name: String },
    /// A skill was successfully deactivated for the current session.
    SkillDeactivated { name: String },

    /// A tool call (or other action) requires human approval before proceeding.
    ///
    /// Delivered when the agent's dispatch pipeline raises an approval gate.
    /// The client should present the approval UI and respond with a
    /// `ClientEvent::ApprovalDecision`, before `timeout_at` where the
    /// question has a timer.
    ApprovalRequired {
        /// Unique identifier for this approval request.
        approval_id: Uuid,
        /// The execution waiting for this answer.
        #[serde(flatten)]
        owner: QuestionOwner,
        /// Agent that raised the gate.
        agent_id: String,
        /// What the person is asked to allow.
        subject: QuestionSubject,
        /// Other subjects the person may choose to remember, in index order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(optional, as = "Option<_>")]
        alternatives: Vec<QuestionSubject>,
        /// The scopes an allowing answer may be given, narrowest first. The
        /// client offers exactly these; a refusal is always open as well.
        offered: Vec<AnswerScope>,
        /// How long a one-time answer lasts, where it covers more than one use.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        once_duration: Option<OnceDuration>,
        /// The tool whose call raised the question, where a call did.
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
        /// That call's parsed arguments, for display with the question.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "unknown")]
        tool_arguments: Option<serde_json::Value>,
        /// Human-readable description of the action to be approved.
        prompt: String,
        /// Additional context the client may render to assist the decision.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "unknown")]
        context: Option<serde_json::Value>,
        /// ISO 8601 timestamp at which the question's timer runs out; absent
        /// where it has none and waits until answered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        timeout_at: Option<String>,
        /// Policy applied on expiry: `"reject"` or `"interrupt"`.
        timeout_policy: String,
    },
    /// The approval decision has been recorded and forwarded to the agent.
    ///
    /// Sent to the client that submitted the decision as an acknowledgement,
    /// and broadcast to other clients on the same session for consistency.
    ApprovalConfirmed {
        /// Identifier of the resolved approval request.
        approval_id: Uuid,
        /// The recorded decision: `"approved"` or `"rejected"`.
        decision: String,
        /// Optional explanation provided by the human reviewer.
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// An approval request timed out before a decision was submitted.
    ///
    /// The `timeout_policy` field indicates the action that was taken
    /// automatically as a result of the expiry.
    ApprovalExpired {
        /// Identifier of the expired approval request.
        approval_id: Uuid,
        /// Policy that was applied: `"reject"` or `"interrupt"`.
        timeout_policy: String,
    },
    /// A submitted approval decision was rejected by the server.
    ///
    /// Possible causes include attempting to decide an already-resolved request
    /// or submitting an unknown `approval_id`. The `error` field carries a
    /// machine-readable code; `message` gives a human-readable explanation.
    ApprovalDecisionError {
        /// Identifier of the approval request that could not be decided.
        approval_id: Uuid,
        /// Machine-readable error code (e.g. `"already_decided"`, `"not_found"`).
        error: String,
        /// Human-readable description of the error.
        message: String,
        /// Current state of the request, if known (e.g. `"approved"`, `"expired"`).
        #[serde(skip_serializing_if = "Option::is_none")]
        current_state: Option<String>,
    },
    /// A gateway event this client version does not understand.
    ///
    /// This is constructed by the Rust client after a tagged event fails to
    /// deserialise; the gateway never emits it directly.
    Unknown {
        event_type: String,
        #[ts(type = "unknown")]
        payload: serde_json::Value,
    },
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// One whole exchange as the gateway writes it to a view that attaches
    /// while a turn is between its two tool calls: the turn so far, replayed
    /// with its text coalesced, and then the rest of it as it happens.
    #[test]
    fn a_view_attached_mid_turn_reads_the_turn_from_its_start() {
        let turn_id = "0d6f2c1e-58a3-4e0b-9d57-6a1c2b7e9f40";
        let frames = [
            json!({
                "type": "attached",
                "channels": ["tools", "retry"],
                "heartbeat_interval_ms": 5000,
                "silence_limit_ms": 15000,
                "running_turn_id": turn_id
            }),
            json!({"type": "turn_replay_started", "turn_id": turn_id}),
            json!({
                "type": "turn_started",
                "turn_id": turn_id,
                "thread_id": "a3c1d5e7-9b2f-4c68-8e0a-7d4f6b1c2e95"
            }),
            json!({"type": "token", "content": "First passage, before any call. "}),
            json!({
                "type": "tool_start",
                "call_id": "call-1",
                "tool": "file_list",
                "arguments": {"path": "."}
            }),
            json!({
                "type": "tool_end",
                "call_id": "call-1",
                "tool": "file_list",
                "result": {"entries": ["README.md"]},
                "status": "success",
                "duration_ms": 12,
                "truncated": false,
                "total_bytes": null
            }),
            json!({"type": "token", "content": "Second passage, "}),
            json!({"type": "turn_replay_ended", "turn_id": turn_id}),
            json!({"type": "heartbeat"}),
            json!({"type": "token", "content": "between the calls."}),
            json!({"type": "turn_complete", "turn_id": turn_id}),
        ];

        for frame in frames {
            let event: ServerEvent =
                serde_json::from_value(frame.clone()).expect("the frame parses");
            assert_eq!(
                serde_json::to_value(&event).expect("the frame serialises"),
                frame,
                "the gateway writes the frame as the view reads it"
            );
        }
    }

    #[test]
    fn a_view_attached_to_an_idle_conversation_is_told_no_turn_runs() {
        let frame = json!({
            "type": "attached",
            "channels": [],
            "heartbeat_interval_ms": 5000,
            "silence_limit_ms": 15000
        });
        let event: ServerEvent = serde_json::from_value(frame.clone()).expect("the frame parses");

        assert!(matches!(
            event,
            ServerEvent::Attached {
                running_turn_id: None,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(&event).unwrap(), frame);
    }

    #[test]
    fn the_view_answers_a_heartbeat_with_a_bare_frame() {
        assert_eq!(
            serde_json::to_value(ClientEvent::Heartbeat).unwrap(),
            json!({"type": "heartbeat"})
        );
    }

    #[test]
    fn the_upgrade_query_names_its_channels_in_one_parameter() {
        let query = ConversationSocketQuery::naming(["tools", "retry"]);

        assert_eq!(
            serde_json::to_value(&query).unwrap(),
            json!({"channels": "tools,retry"})
        );
        assert_eq!(query.channel_names(), ["tools", "retry"]);
    }

    #[test]
    fn an_upgrade_that_names_no_channel_carries_no_parameter() {
        let query = ConversationSocketQuery::naming([]);

        assert_eq!(serde_json::to_value(&query).unwrap(), json!({}));
        assert!(query.channel_names().is_empty());
        let absent: ConversationSocketQuery = serde_json::from_value(json!({})).unwrap();
        assert_eq!(absent, query);
    }

    #[test]
    fn the_upgrade_query_passes_over_empty_names() {
        let query = ConversationSocketQuery {
            channels: Some(" tools,, retry ,".into()),
            view: None,
        };

        assert_eq!(query.channel_names(), ["tools", "retry"]);
    }

    /// The gateway releases a silent view before that view gives up and
    /// dials again, and still waits out one missed answer.
    #[test]
    fn the_gateway_gives_up_on_a_silent_view_one_interval_before_the_view_does() {
        let gateway =
            gateway_silence_limit_ms(DEFAULT_HEARTBEAT_INTERVAL_MS, DEFAULT_SILENCE_LIMIT_MS);

        assert_eq!(
            gateway + DEFAULT_HEARTBEAT_INTERVAL_MS,
            DEFAULT_SILENCE_LIMIT_MS
        );
        assert!(gateway >= 2 * DEFAULT_HEARTBEAT_INTERVAL_MS);
    }
}
