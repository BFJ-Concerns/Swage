//! What a question to the person is, and what an answer to one is
//! remembered as.
//!
//! A question names the work waiting for a yes. For a remembered yes the
//! asker may also offer other subjects covering that same work. The person
//! chooses one of them independently of the scope, or keeps the subject as
//! asked ([`super::approval::ApprovalDecision::selected_subject`]). Only
//! that choice expands into grants ([`QuestionSubject::allows`]).
//!
//! - which scopes an allowing answer may be given
//!   ([`QuestionSubject::offered_scopes`]);
//! - what a remembered answer allows afterwards
//!   ([`QuestionSubject::covers`]);
//! - which sessions a remembered answer is remembered for
//!   ([`RememberedFor::includes`]).
//!
//! One thing about an answer is not the subject's to decide: who gave it.
//! An answer an agent gave in the person's place leaves that agent's own
//! work out of the sessions it is remembered for
//! ([`RememberedAnswer::leaves_out`]). Whether a remembered answer applies
//! to a question is [`RememberedAnswer::applies`], the one rule that weighs
//! both the sessions and the work left out.
//!
//! The gates that raise a question, the route that takes its answer, the
//! turn configuration that applies remembered answers, the wire events and
//! the card that shows the question all read these three, and none keeps a
//! table of its own.
//!
//! A new kind of question is a new [`QuestionSubject`] variant with an arm
//! in `kind`, `offered_scopes` and `covers`. The stored answers, the event,
//! the decision route and the card take it from there.
//!
//! What an agent asks to use is a [`Resource`], and
//! [`QuestionSubject::for_resource`] is the one way from it to a question. A
//! folder, a tool and a site keep the subjects they have always had, so the
//! answers remembered under those go on allowing them; every other kind is
//! asked about as [`QuestionSubject::Resource`].
//!
//! A question may outlive the turn that raised it: it then belongs to the
//! session ([`QuestionOwner::Session`]), and the answer starts the work
//! again.
//!
//! A new answer to "for whom" is an [`AnswerScope`] and a [`RememberedFor`]
//! variant of the same name, the field of [`QuestionPlace`] that says which
//! one a question is asked in, and a nullable column of its own in the
//! store's `remembered_answers`.
//!
//! Only an allowing answer is remembered. A refusal settles the one
//! question it was given to.

use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use super::resource::{Resource, ResourceItem};

/// The execution waiting for the person's decision. Only a turn-owned
/// question can suspend a model turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QuestionOwner {
    #[serde(rename = "turn_id")]
    Turn(Uuid),
    ReplyAction(ReplyActionRef),
    /// A durable session decision that can be answered without a live waiter.
    #[serde(rename = "session_id")]
    Session(Uuid),
}

impl QuestionOwner {
    /// The model turn waiting for the answer, where a turn is.
    pub fn turn_id(&self) -> Option<Uuid> {
        match self {
            Self::Turn(id) => Some(*id),
            Self::ReplyAction(_) | Self::Session(_) => None,
        }
    }
}

/// What a one-time permission lasts for when it extends beyond one use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OnceDuration {
    Command,
    Action,
    Turn,
    ResumedTurn,
}

/// One invocation of a control on a stored reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct ReplyActionRef {
    pub invocation_id: Uuid,
    pub message_id: Uuid,
}

/// What the person is asked to allow.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuestionSubject {
    /// A call of a tool the session is granted and is asked about before it
    /// runs. The call's arguments are shown with the question and are not
    /// part of its subject: an answer is about the tool, or about one
    /// action of it.
    // The dispatcher works a call's subject out from the tool and the
    // call's arguments (`swage_tool::approval_subject`); nothing else makes
    // one for a call.
    ToolCall {
        /// The name the tool is registered under, whatever the action.
        tool: String,
        /// The action the call takes, for a tool whose actions are asked
        /// about one at a time: an answer then allows that action alone.
        /// Absent for a tool asked about as a whole, where an answer allows
        /// every call of it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        action: Option<String>,
    },
    /// One call against the version the person saw. Even a remembered
    /// answer requires both the same arguments and the same inspection.
    /// Neither digest grants use of the tool by name.
    ToolVersion {
        tool: String,
        /// SHA-384 of the canonical call arguments.
        arguments_hash: String,
        /// SHA-384 of the tool's account of what the call would act on
        /// and change, independent of how the question is worded.
        digest: String,
    },
    /// Activation or a direct call to a bundled script. A remembered
    /// answer covers the skill in this directory, however its files change.
    Skill {
        name: String,
        directory: String,
        /// The lowercase hex SHA-384 of the whole bundle, every file's path,
        /// mode and bytes: the version that was asked about. The copy that is
        /// run is checked against it.
        digest: String,
    },
    /// Reaching a directory outside the session's granted locations, for
    /// reading or for writing. `path` is the directory as the asker resolved
    /// it, absolute and canonical.
    Location {
        path: String,
        access: LocationAccess,
    },
    /// Driving the browser on a site. `host` is the site's host name in
    /// lower case.
    Site { host: String },
    /// Handing a registered secret to a site: a tool call that names the
    /// secret by reference and would put its value into a page there. A
    /// remembered answer covers this secret on this site alone, whatever the
    /// tool, and no answer about the tool covers it.
    Secret {
        secret_id: Uuid,
        /// The secret's name, as the person stored it.
        name: String,
        /// The site's origin: its scheme, host and any port of its own,
        /// such as `https://example.org`.
        site: String,
    },
    /// Using a named thing of a kind with no subject of its own above
    /// ([`QuestionSubject::for_resource`]).
    Resource { resource: Resource },
    /// Everything the runs of a schedule will use that waits for a yes,
    /// asked as the schedule is made so that no run has to. A yes is
    /// remembered as one answer for each ([`QuestionSubject::allows`]).
    ScheduleNeeds {
        schedule_id: Uuid,
        needs: Vec<Resource>,
    },
    /// Using a page of the agent's browser themselves, to do something there
    /// that is theirs alone to do, such as signing in. Allowing it says that
    /// it is done and gives the page back to the agent.
    SignIn {
        /// The origin of the page: its scheme, host and any port of its own,
        /// such as `https://example.org`.
        site: String,
        /// The session whose page it is, which a client asks for the page by
        /// (`browser_page::OpenBrowserPageRequest`).
        session_id: Uuid,
    },
    /// Running the turn's commands without the sandbox.
    Unsandboxed,
    /// Switching a session to the unrestricted preset, where it asks
    /// nothing and runs its commands without the sandbox.
    Unrestricted,
    /// Keeping a change an agent made to something the person may be
    /// reaching Swage through: the model that answers, the voice, or a
    /// linked chat. The change is in force while the question waits, and is
    /// undone unless the person says to keep it.
    KeepChange {
        /// What was changed, in the person's words.
        change: String,
    },
}

/// The kinds of question, for a setting or a record that is kept per kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QuestionKind {
    ToolCall,
    Location,
    Site,
    Unsandboxed,
    Unrestricted,
    KeepChange,
}

impl QuestionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ToolCall => "tool_call",
            Self::Location => "location",
            Self::Site => "site",
            Self::Unsandboxed => "unsandboxed",
            Self::Unrestricted => "unrestricted",
            Self::KeepChange => "keep_change",
        }
    }
}

impl std::fmt::Display for QuestionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a location is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LocationAccess {
    Read,
    Write,
}

impl LocationAccess {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }

    /// Whether a location allowed for `self` may be used for `asked`.
    /// Writing includes reading; reading never includes writing.
    pub fn includes(self, asked: LocationAccess) -> bool {
        self == LocationAccess::Write || asked == LocationAccess::Read
    }
}

impl std::fmt::Display for LocationAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How far an allowing answer reaches, narrowest first.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    Serialize,
    Deserialize,
    TS,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AnswerScope {
    /// The one question it was given to. Nothing is remembered.
    #[default]
    Once,
    /// Every question it covers in the same session.
    Session,
    /// Every question it covers in sessions of the same topic.
    Topic,
    /// Every question it covers in runs of the same schedule, now and later.
    Schedule,
    /// Every question it covers in work done under the same task definition.
    Task,
    /// Every question it covers in sessions of the same agent.
    Agent,
    /// Every question it covers in any session of the install.
    Everywhere,
}

impl AnswerScope {
    pub fn is_once(&self) -> bool {
        *self == Self::Once
    }
}

/// Where a question is asked. Each field but the session is absent where
/// there is no such thing there, and no answer can be given for one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct QuestionPlace {
    pub session_id: Uuid,
    /// The topic the session runs under.
    pub topic_id: Option<Uuid>,
    /// The schedule the work is a run of.
    #[serde(default)]
    pub schedule_id: Option<Uuid>,
    /// The task definition the work is done under.
    #[serde(default)]
    pub task_id: Option<String>,
    /// The agent that asks.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// The turn that asks, which says the thread the work goes on in.
    #[serde(default)]
    pub turn_id: Option<Uuid>,
}

impl QuestionPlace {
    /// Where an answer of `scope` given here is remembered, or `None` where
    /// that scope remembers nothing here: `Once` anywhere, and a topic, a
    /// schedule, a task or an agent where there is none.
    pub fn remembered_for(&self, scope: AnswerScope) -> Option<RememberedFor> {
        match scope {
            AnswerScope::Once => None,
            AnswerScope::Session => Some(RememberedFor::Session {
                session_id: self.session_id,
            }),
            AnswerScope::Topic => self
                .topic_id
                .map(|topic_id| RememberedFor::Topic { topic_id }),
            AnswerScope::Schedule => self
                .schedule_id
                .map(|schedule_id| RememberedFor::Schedule { schedule_id }),
            AnswerScope::Task => self
                .task_id
                .clone()
                .map(|task_id| RememberedFor::Task { task_id }),
            AnswerScope::Agent => self
                .agent_id
                .clone()
                .map(|agent_id| RememberedFor::Agent { agent_id }),
            AnswerScope::Everywhere => Some(RememberedFor::Everywhere),
        }
    }
}

/// The sessions a remembered answer applies to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum RememberedFor {
    Session { session_id: Uuid },
    Topic { topic_id: Uuid },
    Schedule { schedule_id: Uuid },
    Task { task_id: String },
    Agent { agent_id: String },
    Everywhere,
}

impl RememberedFor {
    pub fn scope(&self) -> AnswerScope {
        match self {
            Self::Session { .. } => AnswerScope::Session,
            Self::Topic { .. } => AnswerScope::Topic,
            Self::Schedule { .. } => AnswerScope::Schedule,
            Self::Task { .. } => AnswerScope::Task,
            Self::Agent { .. } => AnswerScope::Agent,
            Self::Everywhere => AnswerScope::Everywhere,
        }
    }

    /// Whether `place` is among the sessions `self` names. This is the
    /// place alone: whether a remembered answer applies to a question asked
    /// there also turns on the work it leaves out
    /// ([`RememberedAnswer::applies`]).
    pub fn includes(&self, place: &QuestionPlace) -> bool {
        match self {
            Self::Session { session_id } => *session_id == place.session_id,
            Self::Topic { topic_id } => place.topic_id == Some(*topic_id),
            Self::Schedule { schedule_id } => place.schedule_id == Some(*schedule_id),
            Self::Task { task_id } => place.task_id.as_ref() == Some(task_id),
            Self::Agent { agent_id } => place.agent_id.as_ref() == Some(agent_id),
            Self::Everywhere => true,
        }
    }
}

/// The work a question is asked in, as an answer that leaves some work out
/// needs it named ([`RememberedAnswer::leaves_out`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskingWork<'a> {
    /// The asking session and each session whose work started it, nearest
    /// first.
    Lineage(&'a [Uuid]),
    /// Work whose sessions cannot be named: it has no session of its own
    /// yet, or its lineage could not be read to its end. An answer that
    /// leaves any work out does not apply to it, since nothing shows that
    /// it is not the work left out.
    Unread,
}

/// An allowing answer that was asked to be remembered: what it allows, the
/// sessions it allows it in, and the work among them it leaves out.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
pub struct RememberedAnswer {
    pub subject: QuestionSubject,
    pub remembered_for: RememberedFor,
    /// The work this answer does not apply to, though `remembered_for`
    /// takes it in: the lineage of the agent that gave the answer in the
    /// person's place, which is that agent's session and each session
    /// whose work started it, nearest first. A question asked in a session
    /// that shares any of these in its own lineage is that agent's own
    /// work, or work started by the same work, and is still put to the
    /// person. Empty for an answer the person gave, which leaves nothing
    /// out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub leaves_out: Vec<Uuid>,
}

impl RememberedAnswer {
    /// The answer to remember when `subject` is allowed with `scope` at
    /// `place`, leaving nothing out; `None` where that scope remembers
    /// nothing there.
    pub fn given(
        subject: QuestionSubject,
        scope: AnswerScope,
        place: &QuestionPlace,
    ) -> Option<Self> {
        place.remembered_for(scope).map(|remembered_for| Self {
            subject,
            remembered_for,
            leaves_out: Vec::new(),
        })
    }

    /// This answer as given by an agent whose lineage is `lineage`: the
    /// same answer, applying to no question asked in that agent's work.
    pub fn leaving_out(self, lineage: Vec<Uuid>) -> Self {
        Self {
            leaves_out: lineage,
            ..self
        }
    }

    /// Whether this answer applies to a question asked at `place` in
    /// `work`: the place is among the sessions it was remembered for, and
    /// the work is none it leaves out.
    pub fn applies(&self, place: &QuestionPlace, work: AskingWork<'_>) -> bool {
        self.remembered_for.includes(place) && !self.leaves_out_work(work)
    }

    /// Whether `work` is work this answer leaves out: it shares a session
    /// with the lineage the answer names. An answer that leaves nothing
    /// out leaves out no work, read or unread.
    fn leaves_out_work(&self, work: AskingWork<'_>) -> bool {
        if self.leaves_out.is_empty() {
            return false;
        }
        match work {
            AskingWork::Lineage(sessions) => sessions
                .iter()
                .any(|session| self.leaves_out.contains(session)),
            AskingWork::Unread => true,
        }
    }

    /// Whether this answer already allows `asked` at `place` in `work`, so
    /// that the question is not put to the person again.
    pub fn covers(
        &self,
        asked: &QuestionSubject,
        place: &QuestionPlace,
        work: AskingWork<'_>,
    ) -> bool {
        self.applies(place, work) && self.subject.covers(asked)
    }
}

/// A remembered answer as a person reads it in the list they forget one
/// from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct RememberedAnswerEntry {
    pub id: Uuid,
    /// What the answer allows.
    pub subject: QuestionSubject,
    /// The sessions it allows it in.
    pub remembered_for: RememberedFor,
    /// The work among those sessions it does not apply to: the lineage of
    /// the agent that gave the answer in the person's place, that agent's
    /// own session first. A question asked in a session that shares any of
    /// them is still put to the person. Absent where the answer leaves
    /// nothing out, as one the person gave does.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub leaves_out: Vec<Uuid>,
    /// When it was given, ISO 8601.
    pub remembered_at: String,
}

/// The answers remembered where a list was asked for, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct RememberedAnswerListResponse {
    pub answers: Vec<RememberedAnswerEntry>,
}

/// Something a yes to the question about a call opens as well: what the call
/// needs that waits for a yes of its own. The question says it, so that the
/// person is asked once, and keeps it in its context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlsoOpens {
    pub resource: Resource,
    /// For a login, how often it had been marked to wait for a yes as the
    /// question was asked. A mark made since ends the yes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub times_marked: Option<u32>,
    /// What the agent could then do and for how long, after "lets it".
    pub words: String,
    /// What the person should know of it before they say yes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl AlsoOpens {
    /// Where a question's context holds them.
    const KEY: &str = "also_opens";

    /// Those the question kept with `context` says.
    pub fn told_in(context: Option<&serde_json::Value>) -> Vec<Self> {
        context
            .and_then(|context| context.get(Self::KEY))
            .and_then(|told| Deserialize::deserialize(told).ok())
            .unwrap_or_default()
    }

    /// The context of a question that says `told`, beside what its asker
    /// gives it.
    pub fn kept_in(told: &[Self], context: Option<serde_json::Value>) -> Option<serde_json::Value> {
        use serde_json::Value;
        if told.is_empty() {
            return context;
        }
        let mut kept = match context {
            Some(Value::Object(fields)) => fields,
            Some(other) => serde_json::Map::from_iter([("context".to_owned(), other)]),
            None => serde_json::Map::new(),
        };
        kept.insert(Self::KEY.to_owned(), serde_json::json!(told));
        Some(Value::Object(kept))
    }

    /// `question`, saying `told` right after what it asks, before anything
    /// it says beneath.
    pub fn said_with(told: &[Self], question: String) -> String {
        if told.is_empty() {
            return question;
        }
        let words: Vec<&str> = told.iter().map(|opens| opens.words.as_str()).collect();
        let words = match words.as_slice() {
            [first @ .., last] if !first.is_empty() => format!("{}, and {last}", first.join(", ")),
            words => words.concat(),
        };
        let (asked, beneath) = match question.split_once("\n\n") {
            Some((asked, beneath)) => (asked, Some(beneath)),
            None => (question.as_str(), None),
        };
        std::iter::once(format!("{asked} A yes also lets it {words}."))
            .chain(told.iter().filter_map(|opens| opens.note.clone()))
            .chain(beneath.map(str::to_owned))
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Whether a yes to a question that said this allows `asked` too.
    pub fn allows(&self, asked: &Self) -> bool {
        self.resource == asked.resource && self.times_marked == asked.times_marked
    }
}

/// Where a limits-change question's context stores the canonical hash of the
/// inspected before-and-after change, so a delayed yes cannot later authorise
/// a different stored-to-proposed change.
pub const REVIEWED_CHANGE_DIGEST_KEY: &str = "reviewed_change_digest";

/// Attach `digest` to `context` under [`REVIEWED_CHANGE_DIGEST_KEY`].
pub fn keep_reviewed_change_digest(
    digest: &str,
    context: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    use serde_json::Value;
    let mut kept = match context {
        Some(Value::Object(fields)) => fields,
        Some(other) => serde_json::Map::from_iter([("context".to_owned(), other)]),
        None => serde_json::Map::new(),
    };
    kept.insert(
        REVIEWED_CHANGE_DIGEST_KEY.to_owned(),
        Value::String(digest.to_owned()),
    );
    Some(Value::Object(kept))
}

/// Read the inspected change digest kept in `context`, if any.
pub fn reviewed_change_digest(context: Option<&serde_json::Value>) -> Option<&str> {
    context?
        .get(REVIEWED_CHANGE_DIGEST_KEY)?
        .as_str()
        .filter(|value| !value.is_empty())
}

/// Where a versioned tool question's context stores the full inspected work
/// description (e.g. inherited schedule script/check or named workflow source)
/// so reopening the refusal still shows the exact work being approved.
pub const REVIEWED_VERSION_NOTE_KEY: &str = "reviewed_version_note";

/// Attach `note` to `context` under [`REVIEWED_VERSION_NOTE_KEY`].
pub fn keep_reviewed_version_note(
    note: &str,
    context: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    use serde_json::Value;
    let trimmed = note.trim();
    if trimmed.is_empty() {
        return context;
    }
    let mut kept = match context {
        Some(Value::Object(fields)) => fields,
        Some(other) => serde_json::Map::from_iter([("context".to_owned(), other)]),
        None => serde_json::Map::new(),
    };
    kept.insert(
        REVIEWED_VERSION_NOTE_KEY.to_owned(),
        Value::String(trimmed.to_owned()),
    );
    Some(Value::Object(kept))
}

/// Read the inspected work description kept in `context`, if any.
pub fn reviewed_version_note(context: Option<&serde_json::Value>) -> Option<&str> {
    context?
        .get(REVIEWED_VERSION_NOTE_KEY)?
        .as_str()
        .filter(|value| !value.trim().is_empty())
}

impl QuestionSubject {
    /// The question whether an agent may use `resource`.
    pub fn for_resource(resource: &Resource) -> Self {
        let Resource { machine, item } = resource;
        match (machine, item) {
            (None, ResourceItem::Folder { path, access }) => Self::Location {
                path: path.clone(),
                access: *access,
            },
            (None, ResourceItem::Tool { name }) => Self::ToolCall {
                tool: name.clone(),
                action: None,
            },
            (None, ResourceItem::Site { host }) => Self::Site { host: host.clone() },
            _ => Self::Resource {
                resource: resource.clone(),
            },
        }
    }

    /// What an answer allowing this lets an agent use: what
    /// [`Self::for_resource`] makes this question from. `None` where the
    /// answer allows one act and no named thing.
    pub fn resource(&self) -> Option<Resource> {
        match self {
            Self::Location { path, access } => Some(Resource::folder(path, *access)),
            Self::ToolCall { tool, action: None } => {
                Some(Resource::here(ResourceItem::Tool { name: tool.clone() }))
            }
            Self::Site { host } => Some(Resource::here(ResourceItem::Site { host: host.clone() })),
            Self::Resource { resource } => Some(resource.clone()),
            Self::ToolCall { .. }
            | Self::ToolVersion { .. }
            | Self::Skill { .. }
            | Self::Secret { .. }
            | Self::ScheduleNeeds { .. }
            | Self::SignIn { .. }
            | Self::Unsandboxed
            | Self::Unrestricted
            | Self::KeepChange { .. } => None,
        }
    }

    /// How long a yes for this once lasts. A hook handles its own answer.
    /// Only places on this machine can be opened to the turn. Questions
    /// about a call, including anything opened beside it, stay with that call.
    pub fn once_duration(
        &self,
        waiting: Option<QuestionOwner>,
        asked_in_turn: Option<Uuid>,
        hook: Option<&str>,
    ) -> Option<OnceDuration> {
        let resource = self.resource()?;
        if hook.is_some() {
            return None;
        }
        match resource.item {
            ResourceItem::Login { .. } => Some(OnceDuration::Command),
            ResourceItem::Folder { .. }
            | ResourceItem::Site { .. }
            | ResourceItem::LocalService { .. }
                if resource.machine.is_none() =>
            {
                match waiting {
                    Some(QuestionOwner::ReplyAction(_)) => Some(OnceDuration::Action),
                    Some(QuestionOwner::Turn(_)) => Some(OnceDuration::Turn),
                    Some(QuestionOwner::Session(_)) | None => {
                        asked_in_turn.map(|_| OnceDuration::ResumedTurn)
                    }
                }
            }
            _ => None,
        }
    }

    /// What a yes to this question allows, each as it is remembered: the
    /// question itself, but for one that asks for several things together.
    pub fn allows(&self) -> Vec<Self> {
        match self {
            Self::ScheduleNeeds { needs, .. } => needs.iter().map(Self::for_resource).collect(),
            _ => vec![self.clone()],
        }
    }

    /// An explicit wider answer keeps each machine and login paired. A
    /// schedule's other needs stay exactly as they were put to the person.
    pub fn alternatives(&self) -> Vec<Self> {
        let mut wider = self.clone();
        let resources = match &mut wider {
            Self::Resource { resource } => std::slice::from_mut(resource),
            Self::ScheduleNeeds { needs, .. } => needs.as_mut_slice(),
            _ => return Vec::new(),
        };
        for resource in resources {
            if let ResourceItem::AdministratorCommand { call } = &mut resource.item {
                call.command.clear();
                call.script = None;
                call.digest = None;
            }
        }
        if &wider == self {
            return Vec::new();
        }
        if let Self::ScheduleNeeds { needs, .. } = &mut wider {
            let mut seen = std::collections::HashSet::new();
            needs.retain(|need| seen.insert(need.clone()));
        }
        vec![wider]
    }

    pub fn kind(&self) -> QuestionKind {
        match self {
            Self::ToolCall { .. }
            | Self::ToolVersion { .. }
            | Self::Skill { .. }
            | Self::Secret { .. }
            | Self::ScheduleNeeds { .. }
            | Self::Resource { .. } => QuestionKind::ToolCall,
            Self::Location { .. } => QuestionKind::Location,
            Self::Site { .. } | Self::SignIn { .. } => QuestionKind::Site,
            Self::Unsandboxed => QuestionKind::Unsandboxed,
            Self::Unrestricted => QuestionKind::Unrestricted,
            Self::KeepChange { .. } => QuestionKind::KeepChange,
        }
    }

    /// The scopes an allowing answer to this question may be given at
    /// `place`, the one a plain yes gives first and then the rest, narrowest
    /// first. A refusal is always open as well and has no scope. The
    /// question is raised with this list, the card shows exactly these, and
    /// the decision route refuses any other.
    ///
    /// A plain yes is the narrowest, but in a schedule's run it is for the
    /// schedule: whoever set work going for every night has not been asked
    /// about one night of it, and is asked once.
    pub fn offered_scopes(&self, place: &QuestionPlace) -> Vec<AnswerScope> {
        const EVERY_SCOPE: &[AnswerScope] = &[
            AnswerScope::Once,
            AnswerScope::Session,
            AnswerScope::Schedule,
            AnswerScope::Task,
            AnswerScope::Topic,
            AnswerScope::Agent,
            AnswerScope::Everywhere,
        ];
        let kind_offers: &[AnswerScope] = match self {
            // Each change to what holds an agent is asked about by itself.
            Self::Resource { resource } if resource.is_the_limits() => &[AnswerScope::Once],
            Self::ToolCall { .. }
            | Self::ToolVersion { .. }
            | Self::Skill { .. }
            | Self::Location { .. }
            | Self::Secret { .. }
            | Self::Resource { .. } => EVERY_SCOPE,
            // A site is asked about once and never per action, so there is
            // no answer for one action. The browser's profile belongs to
            // the install, not to a topic.
            Self::Site { .. } => &[
                AnswerScope::Session,
                AnswerScope::Schedule,
                AnswerScope::Task,
                AnswerScope::Agent,
                AnswerScope::Everywhere,
            ],
            Self::ScheduleNeeds { .. } => &[AnswerScope::Schedule],
            // It is done, or not, this time: there is nothing to remember.
            Self::SignIn { .. } => &[AnswerScope::Once],
            // Asked once and kept for the session. Running a topic or the
            // install without the sandbox is a setting, not an answer.
            Self::Unsandboxed => &[AnswerScope::Session],
            // Confirmed for this switch, or never asked again.
            Self::Unrestricted => &[AnswerScope::Once, AnswerScope::Everywhere],
            Self::KeepChange { .. } => &[AnswerScope::Once],
        };
        let mut offered: Vec<_> = kind_offers
            .iter()
            .copied()
            .filter(|scope| scope.is_once() || place.remembered_for(*scope).is_some())
            .collect();
        if offered.contains(&AnswerScope::Schedule) {
            offered.retain(|scope| *scope != AnswerScope::Session);
            offered.sort_by_key(|scope| *scope != AnswerScope::Schedule);
        }
        offered
    }

    /// Whether a yes given for one time is for one call as it was shown, with
    /// the arguments it was shown with, rather than for the thing the
    /// question names, however the work comes to use it.
    pub fn is_about_the_call(&self) -> bool {
        match self {
            Self::ToolCall { .. } | Self::ToolVersion { .. } | Self::Secret { .. } => true,
            Self::Resource { resource } => {
                resource.is_the_limits()
                    || matches!(
                        resource.item,
                        ResourceItem::Unconfined
                            | ResourceItem::Login { .. }
                            | ResourceItem::AdministratorCommand { .. }
                    )
            }
            Self::Skill { .. }
            | Self::Location { .. }
            | Self::Site { .. }
            | Self::ScheduleNeeds { .. }
            | Self::Unsandboxed
            | Self::SignIn { .. }
            | Self::Unrestricted
            | Self::KeepChange { .. } => false,
        }
    }

    /// Whether an answer in words, spoken, typed or sent from a linked chat,
    /// may allow this. Every question that asks for a yes and nothing more
    /// can be, but for the switch to unrestricted, which is confirmed where it
    /// is made; one that asks the person to do something themselves cannot.
    pub fn allowed_by_word(&self) -> bool {
        match self {
            Self::ToolCall { .. }
            | Self::ToolVersion { .. }
            | Self::Skill { .. }
            | Self::Location { .. }
            | Self::Site { .. }
            | Self::Secret { .. }
            | Self::Resource { .. }
            | Self::KeepChange { .. }
            | Self::ScheduleNeeds { .. }
            | Self::Unsandboxed => true,
            Self::SignIn { .. } | Self::Unrestricted => false,
        }
    }

    /// Whether an answer allowing `self` also allows `asked`. An answer
    /// covers what was asked, with the access that was asked, and never a
    /// question of another kind. Two questions about a tool are the same
    /// question only where they name the same tool and the same action.
    /// A versioned call also binds the arguments and the version exactly.
    pub fn covers(&self, asked: &QuestionSubject) -> bool {
        match (self, asked) {
            // The same tool and the same action, or the whole tool on both
            // sides. An answer for a whole tool allows no action of a tool
            // asked about action by action, and an answer for one action
            // allows neither another action nor the whole tool.
            (
                Self::ToolCall { tool, action },
                Self::ToolCall {
                    tool: asked,
                    action: asked_action,
                },
            ) => tool == asked && action == asked_action,
            (
                Self::Location { path, access },
                Self::Location {
                    path: asked_path,
                    access: asked_access,
                },
            ) => {
                // Whole components: `/srv/data` holds `/srv/data/in` and
                // not `/srv/database`.
                access.includes(*asked_access) && Path::new(asked_path).starts_with(Path::new(path))
            }
            (
                Self::Skill {
                    name, directory, ..
                },
                Self::Skill {
                    name: asked,
                    directory: asked_directory,
                    ..
                },
            ) => name == asked && directory == asked_directory,
            // The secret's name is there to be read, and can be changed.
            (
                Self::Secret {
                    secret_id, site, ..
                },
                Self::Secret {
                    secret_id: asked,
                    site: asked_site,
                    ..
                },
            ) => secret_id == asked && site == asked_site,
            (Self::Site { host }, Self::Site { host: asked }) => host == asked,
            (Self::Resource { resource }, Self::Resource { resource: asked }) => {
                resource.covers(asked)
            }
            // What was done once is not done again by having been.
            (Self::SignIn { .. }, Self::SignIn { .. }) => false,
            (Self::Unsandboxed, Self::Unsandboxed) => true,
            (Self::Unrestricted, Self::Unrestricted) => true,
            (Self::ToolVersion { .. }, Self::ToolVersion { .. })
            | (Self::KeepChange { .. }, Self::KeepChange { .. })
            | (Self::ScheduleNeeds { .. }, Self::ScheduleNeeds { .. }) => self == asked,
            (
                Self::ToolCall { .. }
                | Self::ToolVersion { .. }
                | Self::Skill { .. }
                | Self::Location { .. }
                | Self::Site { .. }
                | Self::Secret { .. }
                | Self::Resource { .. }
                | Self::ScheduleNeeds { .. }
                | Self::SignIn { .. }
                | Self::Unsandboxed
                | Self::Unrestricted
                | Self::KeepChange { .. },
                _,
            ) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location(path: &str, access: LocationAccess) -> QuestionSubject {
        QuestionSubject::Location {
            path: path.to_string(),
            access,
        }
    }

    fn tool(name: &str) -> QuestionSubject {
        QuestionSubject::ToolCall {
            tool: name.to_string(),
            action: None,
        }
    }

    fn action(tool: &str, action: &str) -> QuestionSubject {
        QuestionSubject::ToolCall {
            tool: tool.to_string(),
            action: Some(action.to_string()),
        }
    }

    fn secret(id: u128, site: &str) -> QuestionSubject {
        QuestionSubject::Secret {
            secret_id: Uuid::from_u128(id),
            name: "Example password".to_string(),
            site: site.to_string(),
        }
    }

    fn in_topic() -> QuestionPlace {
        QuestionPlace {
            session_id: Uuid::from_u128(1),
            topic_id: Some(Uuid::from_u128(2)),
            ..Default::default()
        }
    }

    fn without_topic() -> QuestionPlace {
        QuestionPlace {
            session_id: Uuid::from_u128(3),
            topic_id: None,
            ..Default::default()
        }
    }

    #[test]
    fn trust_in_a_skill_outlasts_a_change_to_its_files() {
        let skill = |digest: &str| QuestionSubject::Skill {
            name: "demo".into(),
            directory: "/skills/demo".into(),
            digest: digest.into(),
        };
        assert!(skill("first").covers(&skill("changed")));
    }

    #[test]
    fn an_answer_never_covers_a_question_of_another_kind() {
        let subjects = [
            tool("shell"),
            action("shell", "run"),
            QuestionSubject::Skill {
                name: "demo".into(),
                directory: "/skills/demo".into(),
                digest: "first".into(),
            },
            QuestionSubject::Skill {
                name: "demo".into(),
                directory: "/topic/skills/demo".into(),
                digest: "first".into(),
            },
            location("/srv/data", LocationAccess::Write),
            QuestionSubject::Site {
                host: "example.org".to_string(),
            },
            secret(1, "https://example.org"),
            secret(1, "http://example.org"),
            secret(2, "https://example.org"),
            QuestionSubject::Resource {
                resource: Resource::here(ResourceItem::Administrator),
            },
            QuestionSubject::Unsandboxed,
            QuestionSubject::Unrestricted,
        ];
        for allowed in &subjects {
            for asked in &subjects {
                assert_eq!(
                    allowed.covers(asked),
                    allowed == asked,
                    "{allowed:?} against {asked:?}"
                );
            }
        }
    }

    #[test]
    fn the_question_about_a_resource_names_that_resource() {
        for name in [
            "folder.read:/srv/data",
            "tool:shell",
            "site:example.org",
            "login:Example mail",
            "administrator",
            "desktop::folder:/srv/data",
        ] {
            let resource: Resource = name.parse().unwrap();
            assert_eq!(
                QuestionSubject::for_resource(&resource).resource(),
                Some(resource)
            );
        }
        // The subject the answers remembered before resources had names use.
        assert_eq!(
            QuestionSubject::for_resource(&"folder:/srv/data".parse().unwrap()),
            location("/srv/data", LocationAccess::Write)
        );
    }

    #[test]
    fn a_location_allowed_for_reading_is_not_allowed_for_writing() {
        let read = location("/srv/data", LocationAccess::Read);
        assert!(read.covers(&location("/srv/data", LocationAccess::Read)));
        assert!(!read.covers(&location("/srv/data", LocationAccess::Write)));
    }

    #[test]
    fn a_location_allowed_for_writing_is_allowed_for_reading() {
        let write = location("/srv/data", LocationAccess::Write);
        assert!(write.covers(&location("/srv/data", LocationAccess::Read)));
        assert!(write.covers(&location("/srv/data", LocationAccess::Write)));
    }

    #[test]
    fn a_location_covers_what_lies_inside_it_and_nothing_beside_it() {
        let allowed = location("/srv/data", LocationAccess::Read);
        assert!(allowed.covers(&location("/srv/data/in", LocationAccess::Read)));
        assert!(!allowed.covers(&location("/srv/database", LocationAccess::Read)));
        assert!(!allowed.covers(&location("/srv", LocationAccess::Read)));
    }

    #[test]
    fn a_tool_answer_covers_that_tool_alone() {
        assert!(tool("shell").covers(&tool("shell")));
        assert!(!tool("shell").covers(&tool("file_write")));
    }

    #[test]
    fn an_answer_for_one_action_of_a_tool_covers_that_action_alone() {
        let click = action("page_act", "click");
        assert!(click.covers(&action("page_act", "click")));
        assert!(!click.covers(&action("page_act", "type")));
        assert!(!click.covers(&action("other_act", "click")));
    }

    #[test]
    fn an_answer_for_a_whole_tool_and_one_for_an_action_never_cover_each_other() {
        let whole = tool("page_act");
        let click = action("page_act", "click");
        assert!(!whole.covers(&click));
        assert!(!click.covers(&whole));
    }

    #[test]
    fn an_action_answer_is_remembered_and_offered_as_a_tool_answer_is() {
        let click = action("page_act", "click");
        assert_eq!(click.kind(), QuestionKind::ToolCall);
        assert_eq!(
            click.offered_scopes(&in_topic()),
            tool("page_act").offered_scopes(&in_topic())
        );
        for scope in [
            AnswerScope::Session,
            AnswerScope::Topic,
            AnswerScope::Everywhere,
        ] {
            let remembered = RememberedAnswer::given(click.clone(), scope, &in_topic()).unwrap();
            assert!(
                remembered.covers(&click, &in_topic(), AskingWork::Unread),
                "{scope:?}"
            );
            assert!(
                !remembered.covers(&action("page_act", "type"), &in_topic(), AskingWork::Unread),
                "{scope:?}"
            );
            assert!(
                !remembered.covers(&tool("page_act"), &in_topic(), AskingWork::Unread),
                "{scope:?}"
            );
        }
    }

    #[test]
    fn a_remembered_answer_applies_only_where_it_was_remembered_for() {
        let place = in_topic();
        let asked = tool("shell");
        let elsewhere = QuestionPlace {
            session_id: Uuid::from_u128(9),
            topic_id: Some(Uuid::from_u128(8)),
            ..Default::default()
        };
        let same_topic = QuestionPlace {
            session_id: Uuid::from_u128(9),
            topic_id: place.topic_id,
            ..Default::default()
        };

        let for_session =
            RememberedAnswer::given(asked.clone(), AnswerScope::Session, &place).unwrap();
        assert!(for_session.covers(&asked, &place, AskingWork::Unread));
        assert!(!for_session.covers(&asked, &same_topic, AskingWork::Unread));

        let for_topic = RememberedAnswer::given(asked.clone(), AnswerScope::Topic, &place).unwrap();
        assert!(for_topic.covers(&asked, &same_topic, AskingWork::Unread));
        assert!(!for_topic.covers(&asked, &elsewhere, AskingWork::Unread));
        assert!(!for_topic.covers(&asked, &without_topic(), AskingWork::Unread));

        let everywhere =
            RememberedAnswer::given(asked.clone(), AnswerScope::Everywhere, &place).unwrap();
        assert!(everywhere.covers(&asked, &elsewhere, AskingWork::Unread));
        assert!(everywhere.covers(&asked, &without_topic(), AskingWork::Unread));
    }

    #[test]
    fn an_answer_that_leaves_work_out_applies_to_other_work_alone() {
        let asked = tool("shell");
        let (agent, started_agent) = (Uuid::from_u128(20), Uuid::from_u128(21));
        let everywhere =
            RememberedAnswer::given(asked.clone(), AnswerScope::Everywhere, &in_topic())
                .unwrap()
                .leaving_out(vec![agent, started_agent]);
        let applies = |lineage: &[u128]| {
            let lineage: Vec<Uuid> = lineage.iter().copied().map(Uuid::from_u128).collect();
            everywhere.covers(&asked, &without_topic(), AskingWork::Lineage(&lineage))
        };

        // The agent's own session, the one that started it, one the agent
        // started, and another that the same session started.
        assert!(!applies(&[20, 21]));
        assert!(!applies(&[21]));
        assert!(!applies(&[30, 20, 21]));
        assert!(!applies(&[31, 21]));
        // Work nothing shows to be the agent's is not shown to be another's.
        assert!(!everywhere.covers(&asked, &without_topic(), AskingWork::Unread));
        // A conversation that shares nothing with the agent's, and what it
        // started.
        assert!(applies(&[40]));
        assert!(applies(&[41, 40]));
    }

    #[test]
    fn an_answer_that_leaves_work_out_still_applies_only_where_it_was_remembered_for() {
        let asked = tool("shell");
        let stranger = [Uuid::from_u128(40)];
        let for_topic = RememberedAnswer::given(asked.clone(), AnswerScope::Topic, &in_topic())
            .unwrap()
            .leaving_out(vec![Uuid::from_u128(20)]);

        assert!(for_topic.covers(&asked, &in_topic(), AskingWork::Lineage(&stranger)));
        assert!(!for_topic.covers(&asked, &without_topic(), AskingWork::Lineage(&stranger)));
    }

    #[test]
    fn an_answer_says_what_it_leaves_out_only_where_it_leaves_something_out() {
        let given =
            RememberedAnswer::given(tool("shell"), AnswerScope::Everywhere, &in_topic()).unwrap();
        let whole = serde_json::json!({
            "subject": {"kind": "tool_call", "tool": "shell"},
            "remembered_for": {"scope": "everywhere"},
        });
        assert_eq!(serde_json::to_value(&given).unwrap(), whole);
        assert_eq!(
            serde_json::from_value::<RememberedAnswer>(whole).unwrap(),
            given
        );

        let agent = Uuid::from_u128(20);
        let json = serde_json::to_value(given.leaving_out(vec![agent])).unwrap();
        assert_eq!(json["leaves_out"], serde_json::json!([agent]));
    }

    #[test]
    fn an_answer_given_once_remembers_nothing() {
        assert_eq!(
            RememberedAnswer::given(tool("shell"), AnswerScope::Once, &in_topic()),
            None
        );
    }

    #[test]
    fn a_session_with_no_topic_is_offered_no_answer_for_a_topic() {
        let asked = location("/srv/data", LocationAccess::Read);
        assert_eq!(
            asked.offered_scopes(&in_topic()),
            [
                AnswerScope::Once,
                AnswerScope::Session,
                AnswerScope::Topic,
                AnswerScope::Everywhere
            ]
        );
        assert_eq!(
            asked.offered_scopes(&without_topic()),
            [
                AnswerScope::Once,
                AnswerScope::Session,
                AnswerScope::Everywhere
            ]
        );
        assert_eq!(
            RememberedAnswer::given(asked, AnswerScope::Topic, &without_topic()),
            None
        );
    }

    #[test]
    fn a_plain_yes_in_a_schedules_run_is_for_the_schedule() {
        let scheduled = QuestionPlace {
            schedule_id: Some(Uuid::from_u128(5)),
            agent_id: Some("keeper".into()),
            ..in_topic()
        };
        assert_eq!(
            tool("shell").offered_scopes(&scheduled),
            [
                AnswerScope::Schedule,
                AnswerScope::Once,
                AnswerScope::Topic,
                AnswerScope::Agent,
                AnswerScope::Everywhere
            ]
        );
        let answer =
            RememberedAnswer::given(tool("shell"), AnswerScope::Schedule, &scheduled).unwrap();
        let next_night = QuestionPlace {
            session_id: Uuid::from_u128(6),
            ..scheduled.clone()
        };
        assert!(answer.covers(&tool("shell"), &next_night, AskingWork::Unread));
        assert!(!answer.covers(&tool("shell"), &in_topic(), AskingWork::Unread));
    }

    #[test]
    fn an_answer_for_an_agent_or_a_task_applies_wherever_that_one_works() {
        let place = QuestionPlace {
            task_id: Some("weekly-report".into()),
            agent_id: Some("keeper".into()),
            ..in_topic()
        };
        for (scope, same) in [
            (
                AnswerScope::Agent,
                QuestionPlace {
                    agent_id: Some("keeper".into()),
                    ..without_topic()
                },
            ),
            (
                AnswerScope::Task,
                QuestionPlace {
                    task_id: Some("weekly-report".into()),
                    ..without_topic()
                },
            ),
        ] {
            let answer = RememberedAnswer::given(tool("shell"), scope, &place).unwrap();
            assert_eq!(answer.remembered_for.scope(), scope);
            assert!(answer.covers(&tool("shell"), &same, AskingWork::Unread));
            assert!(!answer.covers(&tool("shell"), &without_topic(), AskingWork::Unread));
        }
    }

    #[test]
    fn a_change_to_the_limits_is_allowed_by_itself_and_never_for_the_next() {
        let change = QuestionSubject::for_resource(&Resource::the_limits());
        let everywhere = QuestionPlace {
            schedule_id: Some(Uuid::from_u128(5)),
            ..in_topic()
        };
        assert_eq!(change.offered_scopes(&everywhere), [AnswerScope::Once]);
    }

    #[test]
    fn every_offered_scope_but_once_remembers_an_answer() {
        let subjects = [
            tool("shell"),
            location("/srv/data", LocationAccess::Write),
            QuestionSubject::Site {
                host: "example.org".to_string(),
            },
            QuestionSubject::Unsandboxed,
        ];
        for place in [in_topic(), without_topic()] {
            for subject in &subjects {
                for scope in subject.offered_scopes(&place) {
                    assert_eq!(
                        RememberedAnswer::given(subject.clone(), scope, &place).is_some(),
                        !scope.is_once(),
                        "{subject:?} with {scope:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_site_and_the_sandbox_choice_are_never_answered_for_one_action() {
        let site = QuestionSubject::Site {
            host: "example.org".to_string(),
        };
        assert_eq!(
            site.offered_scopes(&in_topic()),
            [AnswerScope::Session, AnswerScope::Everywhere]
        );
        assert_eq!(
            QuestionSubject::Unsandboxed.offered_scopes(&in_topic()),
            [AnswerScope::Session]
        );
    }

    #[test]
    fn signing_in_is_asked_about_each_time() {
        let sign_in = QuestionSubject::SignIn {
            site: "https://example.org".to_string(),
            session_id: in_topic().session_id,
        };
        assert_eq!(sign_in.kind(), QuestionKind::Site);
        for place in [in_topic(), without_topic()] {
            assert_eq!(sign_in.offered_scopes(&place), [AnswerScope::Once]);
        }
        assert!(!sign_in.covers(&sign_in));
        assert!(!sign_in.covers(&QuestionSubject::Site {
            host: "example.org".to_string(),
        }));
    }

    #[test]
    fn the_subject_is_tagged_by_its_kind_on_the_wire() {
        let json = serde_json::to_value(location("/srv/data", LocationAccess::Write)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"kind": "location", "path": "/srv/data", "access": "write"})
        );
        let json = serde_json::to_value(RememberedFor::Everywhere).unwrap();
        assert_eq!(json, serde_json::json!({"scope": "everywhere"}));
    }

    #[test]
    fn a_whole_tool_subject_carries_no_action_on_the_wire() {
        let whole = serde_json::json!({"kind": "tool_call", "tool": "shell"});
        assert_eq!(serde_json::to_value(tool("shell")).unwrap(), whole);
        assert_eq!(
            serde_json::from_value::<QuestionSubject>(whole).unwrap(),
            tool("shell")
        );
        assert_eq!(
            serde_json::to_value(action("page_act", "click")).unwrap(),
            serde_json::json!({"kind": "tool_call", "tool": "page_act", "action": "click"})
        );
    }
}
