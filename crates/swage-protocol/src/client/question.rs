//! What a question to the person is, and what an answer to one is
//! remembered as.
//!
//! A question has a subject: the one thing the person is asked to allow.
//! The subject decides everything else here, so nothing else decides it
//! again:
//!
//! - which scopes an allowing answer may be given
//!   ([`QuestionSubject::offered_scopes`]);
//! - what a remembered answer allows afterwards
//!   ([`QuestionSubject::covers`]);
//! - where a remembered answer applies ([`RememberedFor::includes`]).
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
//! Only an allowing answer is remembered. A refusal settles the one
//! question it was given to.

use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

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
    /// Activation or a direct call to a bundled script. A remembered
    /// answer covers this exact definition and all files in its directory.
    Skill {
        name: String,
        directory: String,
        /// The lowercase hex SHA-384 of the whole bundle, every file's path,
        /// mode and bytes, so that a changed file is asked about again.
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
    /// Running the turn's commands without the sandbox.
    Unsandboxed,
    /// Switching a session to the unrestricted preset, where it asks
    /// nothing and runs its commands without the sandbox.
    Unrestricted,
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
}

impl QuestionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ToolCall => "tool_call",
            Self::Location => "location",
            Self::Site => "site",
            Self::Unsandboxed => "unsandboxed",
            Self::Unrestricted => "unrestricted",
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
    /// Every question it covers in any session of the install.
    Everywhere,
}

impl AnswerScope {
    pub fn is_once(&self) -> bool {
        *self == Self::Once
    }
}

/// Where a question is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct QuestionPlace {
    pub session_id: Uuid,
    /// The topic the session runs under. Absent for a session with no
    /// topic, where no answer can be given for a topic.
    pub topic_id: Option<Uuid>,
}

impl QuestionPlace {
    /// Where an answer of `scope` given here is remembered, or `None` where
    /// that scope remembers nothing here: `Once` anywhere, and `Topic` in a
    /// session with no topic.
    pub fn remembered_for(&self, scope: AnswerScope) -> Option<RememberedFor> {
        match scope {
            AnswerScope::Once => None,
            AnswerScope::Session => Some(RememberedFor::Session {
                session_id: self.session_id,
            }),
            AnswerScope::Topic => self
                .topic_id
                .map(|topic_id| RememberedFor::Topic { topic_id }),
            AnswerScope::Everywhere => Some(RememberedFor::Everywhere),
        }
    }
}

/// The sessions a remembered answer applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum RememberedFor {
    Session { session_id: Uuid },
    Topic { topic_id: Uuid },
    Everywhere,
}

impl RememberedFor {
    pub fn scope(&self) -> AnswerScope {
        match self {
            Self::Session { .. } => AnswerScope::Session,
            Self::Topic { .. } => AnswerScope::Topic,
            Self::Everywhere => AnswerScope::Everywhere,
        }
    }

    /// Whether an answer remembered for `self` applies to a question asked
    /// at `place`.
    pub fn includes(&self, place: &QuestionPlace) -> bool {
        match self {
            Self::Session { session_id } => *session_id == place.session_id,
            Self::Topic { topic_id } => place.topic_id == Some(*topic_id),
            Self::Everywhere => true,
        }
    }
}

/// An allowing answer the person asked to be remembered: what it allows and
/// the sessions it allows it in.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
pub struct RememberedAnswer {
    pub subject: QuestionSubject,
    pub remembered_for: RememberedFor,
}

impl RememberedAnswer {
    /// The answer to remember when the person allows `subject` with `scope`
    /// at `place`; `None` where that scope remembers nothing there.
    pub fn given(
        subject: QuestionSubject,
        scope: AnswerScope,
        place: &QuestionPlace,
    ) -> Option<Self> {
        place.remembered_for(scope).map(|remembered_for| Self {
            subject,
            remembered_for,
        })
    }

    /// Whether this answer already allows `asked` at `place`, so that the
    /// question is not put to the person again.
    pub fn covers(&self, asked: &QuestionSubject, place: &QuestionPlace) -> bool {
        self.remembered_for.includes(place) && self.subject.covers(asked)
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
    /// When it was given, ISO 8601.
    pub remembered_at: String,
}

/// The answers remembered where a list was asked for, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct RememberedAnswerListResponse {
    pub answers: Vec<RememberedAnswerEntry>,
}

impl QuestionSubject {
    pub fn kind(&self) -> QuestionKind {
        match self {
            Self::ToolCall { .. } | Self::Skill { .. } => QuestionKind::ToolCall,
            Self::Location { .. } => QuestionKind::Location,
            Self::Site { .. } => QuestionKind::Site,
            Self::Unsandboxed => QuestionKind::Unsandboxed,
            Self::Unrestricted => QuestionKind::Unrestricted,
        }
    }

    /// The scopes an allowing answer to this question may be given at
    /// `place`, narrowest first. A refusal is always open as well and has
    /// no scope. The question is raised with this list, the card shows
    /// exactly these, and the decision route refuses any other.
    pub fn offered_scopes(&self, place: &QuestionPlace) -> Vec<AnswerScope> {
        let kind_offers: &[AnswerScope] = match self {
            Self::ToolCall { .. } | Self::Skill { .. } | Self::Location { .. } => &[
                AnswerScope::Once,
                AnswerScope::Session,
                AnswerScope::Topic,
                AnswerScope::Everywhere,
            ],
            // A site is asked about once and never per action, so there is
            // no answer for one action. The browser's profile belongs to
            // the install, not to a topic.
            Self::Site { .. } => &[AnswerScope::Session, AnswerScope::Everywhere],
            // Asked once and kept for the session. Running a topic or the
            // install without the sandbox is a setting, not an answer.
            Self::Unsandboxed => &[AnswerScope::Session],
            // Confirmed for this switch, or never asked again.
            Self::Unrestricted => &[AnswerScope::Once, AnswerScope::Everywhere],
        };
        kind_offers
            .iter()
            .copied()
            .filter(|scope| scope.is_once() || place.remembered_for(*scope).is_some())
            .collect()
    }

    /// Whether an answer allowing `self` also allows `asked`. An answer
    /// covers what was asked, with the access that was asked, and never a
    /// question of another kind. Two questions about a tool are the same
    /// question only where they name the same tool and the same action.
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
            (Self::Skill { .. }, Self::Skill { .. }) => self == asked,
            (Self::Site { host }, Self::Site { host: asked }) => host == asked,
            (Self::Unsandboxed, Self::Unsandboxed) => true,
            (Self::Unrestricted, Self::Unrestricted) => true,
            (
                Self::ToolCall { .. }
                | Self::Skill { .. }
                | Self::Location { .. }
                | Self::Site { .. }
                | Self::Unsandboxed
                | Self::Unrestricted,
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

    fn in_topic() -> QuestionPlace {
        QuestionPlace {
            session_id: Uuid::from_u128(1),
            topic_id: Some(Uuid::from_u128(2)),
        }
    }

    fn without_topic() -> QuestionPlace {
        QuestionPlace {
            session_id: Uuid::from_u128(3),
            topic_id: None,
        }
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
                directory: "/skills/demo".into(),
                digest: "changed".into(),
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
            assert!(remembered.covers(&click, &in_topic()), "{scope:?}");
            assert!(
                !remembered.covers(&action("page_act", "type"), &in_topic()),
                "{scope:?}"
            );
            assert!(
                !remembered.covers(&tool("page_act"), &in_topic()),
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
        };
        let same_topic = QuestionPlace {
            session_id: Uuid::from_u128(9),
            topic_id: place.topic_id,
        };

        let for_session =
            RememberedAnswer::given(asked.clone(), AnswerScope::Session, &place).unwrap();
        assert!(for_session.covers(&asked, &place));
        assert!(!for_session.covers(&asked, &same_topic));

        let for_topic = RememberedAnswer::given(asked.clone(), AnswerScope::Topic, &place).unwrap();
        assert!(for_topic.covers(&asked, &same_topic));
        assert!(!for_topic.covers(&asked, &elsewhere));
        assert!(!for_topic.covers(&asked, &without_topic()));

        let everywhere =
            RememberedAnswer::given(asked.clone(), AnswerScope::Everywhere, &place).unwrap();
        assert!(everywhere.covers(&asked, &elsewhere));
        assert!(everywhere.covers(&asked, &without_topic()));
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
