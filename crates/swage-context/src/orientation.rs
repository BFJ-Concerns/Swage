//! Orientation element — the baseline every session starts from.
//!
//! Built-in content that survives an empty configuration: platform identity
//! (an agent running on Swage), the tools the session's agent definition
//! names that it was not given, place (topic, working directory, session
//! time, channel), what SSH can do from a sandboxed command, and capability
//! (the skills available to activate, or for a session that finds its tools
//! when it needs them, the list of the tools and skills it was not sent
//! whole). Operator instructions layer after it by priority and extend the
//! baseline rather than replacing it.
//!
//! The identity text, the tool preferences, the section on asking the
//! operator, the section on tools not given, the paragraphs on missing
//! workspaces and the SSH guidance are instruction text: they steer every
//! session on the platform, so edits to them are drafting-tier work, not
//! routine maintenance. A preference names a tool, so it is stated only on a
//! turn that offers that tool, and so is the section on asking the operator;
//! the section on tools not given is stated only to a session whose
//! definition names one; the paragraphs on missing workspaces are stated
//! only to a session that has one; the SSH guidance describes the sandbox,
//! so it is stated only to a session whose commands run inside it.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use swage_core::{ChatMessage, Role};
use swage_protocol::client::context::ToolWithoutEffect;

use crate::element::{ContextElement, built_in_first_sentence_preview};
use crate::opening::{OpeningPart, OpeningText};
use crate::tokeniser::Tokeniser;
use crate::tools_without_effect;

// ── Types ─────────────────────────────────────────────────────────────────────

/// What a session knows about where it is running, independent of any
/// operator configuration.
#[derive(Debug, Clone)]
pub struct SessionEnvironment {
    /// The session's topic name, including the general scope's display name.
    pub topic_name: String,
    /// Topic description, when the operator has written one.
    pub topic_description: String,
    /// The directory tool paths resolve against and where that path came from.
    pub tool_root: ToolRoot,
    /// Attached workspaces readable under the resolved turn policy.
    pub workspaces: Vec<ReadableWorkspace>,
    /// Trusted folders attached to the topic that are not at their paths.
    pub missing_workspaces: Vec<MissingWorkspace>,
    /// Session start time. Rendered to the minute — stable across the
    /// session's turns, so the assembled prefix stays cache-friendly.
    pub started_at: DateTime<Utc>,
    /// Present when the session speaks through a channel (Telegram first):
    /// the model should know whose voice it is using and what that surface
    /// can render.
    pub channel: Option<ChannelOrientation>,
    /// Present when the session's commands run inside the sandbox, which
    /// hides the operator's private keys and passes only their SSH agent:
    /// what that agent can do for them, as the gateway last found it.
    /// `None` for a session whose commands run on the host, where `ssh`
    /// behaves as it does for the operator and needs no explaining.
    pub sandboxed_ssh: Option<SshAgentStatus>,
}

/// What the operator's SSH agent offers a sandboxed command. The gateway
/// decides which by looking; the orientation only says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshAgentStatus {
    /// The agent answered and holds at least one identity.
    HoldsIdentities,
    /// The agent answered and holds no identity.
    Empty,
    /// No agent is passed to the session's commands: the gateway has no
    /// agent socket to give them.
    Unavailable,
    /// An agent is passed, and what it holds could not be established —
    /// the check failed or ran out of time.
    Inconclusive,
}

/// A readable workspace and the access granted to this session. Every one
/// listed is a folder the operator trusted: an attachment that is not trusted
/// grants the session nothing and is never listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadableWorkspace {
    pub path: String,
    pub can_write: bool,
}

/// An attached folder that is not at its path, so grants the session nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingWorkspace {
    pub path: String,
    /// The folder the path leads to now, by a link put there since the
    /// operator attached it.
    pub leads_to: Option<String>,
    /// Whether tool paths would resolve in it were it there. The session then
    /// has a scratch directory in its stead.
    pub is_working_directory: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolRoot {
    /// An attached workspace or a directory chosen for a placed worker.
    WorkingDirectory(String),
    /// A scratch directory used when no workspace is attached.
    ManagedScratch(String),
}

/// The channel a session speaks through, described for the model.
#[derive(Debug, Clone)]
pub struct ChannelOrientation {
    /// The channel's name as the operator knows it, e.g. "Telegram".
    pub channel_name: String,
    /// What the surface renders and expects, stated as guidance the model
    /// can act on (message length, formatting support).
    pub constraints: String,
}

/// A skill the session could activate: its name and trigger description.
/// This is the catalogue — distinct from the active skills whose full
/// instructions the skills element carries.
#[derive(Debug, Clone)]
pub struct AvailableSkill {
    pub name: String,
    pub trigger: String,
}

/// The full skills list, also used to measure whether it fits in the opening.
/// Where it does not fit, [`crate::tool_discovery::skill_listing`] writes as
/// much of it as there is room for under the same heading and framing, and
/// says what it leaves out.
pub fn available_skill_list(available: &[AvailableSkill], can_activate: bool) -> String {
    let mut skills = format!("{SKILLS_HEADING}\n");
    skills.push_str(if can_activate {
        SKILL_LOADING
    } else {
        OPERATOR_LOADS_SKILLS
    });
    skills.push('\n');
    for skill in available {
        skills.push_str(&format!("- {} — {}\n", skill.name, skill.trigger));
    }
    skills
}

// ── Element ───────────────────────────────────────────────────────────────────

/// Identity, record coverage and platform notes. Every kind of session reads
/// it, attended or not, so nothing here assumes a person is in the
/// conversation. One more paragraph follows it in the same part: which tools
/// are the session's ([`TOOLS_SENT_WHOLE`] or [`TOOLS_FOUND_WHEN_NEEDED`])
/// and how a call is decided ([`CALLS_DECIDED`]), where an unattended call
/// that needs the person's yes leaves its question with them and does not
/// run.
const IDENTITY: &str = "\
You are an agent running on Swage, a platform that runs agents on its \
operator's own machine. The operator is the person this installation belongs \
to and whose work you are doing, whether they are in this conversation or the \
request reached you from a schedule, a workflow or another agent. A session \
runs either inside a topic, a named body of work with its own memory and \
attached folders, or with no topic, as a general assistant; \"Where you are\" \
below says which.

Everything you do here is recorded on the operator's machine and can be read \
back afterwards: each turn, each tool call with its arguments and its result, \
and the context each reply was built from. The values of secrets the platform \
manages are redacted from that record. Use a registered secret by reference \
wherever a tool resolves one. The \"Registered secrets\" section says which \
tools do. A reply, a file or a brief for another agent carries what you \
wrote, so leave secret values out of them.

Swage may add a platform note to the end of a message, after its sender's \
own words. Where a note says that something you were told here has changed, \
what the note says holds from there on.";

/// Which tools are the session's, for a session sent every one of them whole.
/// It opens the identity's last paragraph, and [`CALLS_DECIDED`] closes it.
const TOOLS_SENT_WHOLE: &str = "\
Your tools are the ones listed with this request, less any that a platform \
note has since withdrawn. Each description says what its tool is for. A \
description may name another tool as the one a neighbouring job belongs to; \
you have that tool only if it is itself one of yours.";

/// The same, for a session sent its common tools whole and the rest as the
/// list [`crate::tool_discovery::listing`] writes. It stands where
/// [`TOOLS_SENT_WHOLE`] would, so a session reads one of the two and never
/// both. It says which tool is called how, since a model can call by name
/// only a tool whose definition its request carries, and it gives the reason
/// for the short list, so that a model reads up on a tool when the work
/// reaches it and not on all of them at the start. A tool the list leaves
/// out is read up and called by its name like one the list holds, so the
/// search is for a job whose tool the model cannot name, and is no step
/// every call has to take. The three tools it names are
/// [`crate::tool_discovery`]'s, which holds their names to this text.
const TOOLS_FOUND_WHEN_NEEDED: &str = "\
Your tools come in two groups, less any that a platform note has since \
withdrawn. The tools listed with this request carry their full descriptions: \
call them by name. Your other tools are kept out of the request so that a \
conversation starts small, and \"More tools and skills\" below names as many \
of them as it has room for. For any of those other tools, on that list or \
not, `tool_help` with its name returns its description and its arguments and \
runs nothing, and `tool_call` calls it; where you already know its \
arguments, go straight to `tool_call`. Where you do not know which tool does \
a job, `tool_search` looks through every tool and skill you may use now, \
including any that the list leaves out or that came after it. A description \
may name another tool as the one a neighbouring job belongs to; you have \
that tool only if it is listed with this request, is on the list below, or \
`tool_help` returns it for that name.";

/// How a call is decided and where its paths resolve, which holds however the
/// session's tools reached it.
const CALLS_DECIDED: &str = "\
A call may be held until the operator approves or rejects it, or refused \
outright because it reaches past what this session is allowed. A rejection \
or a refusal is a decision about that action, not a fault to retry: carry on \
with the task in a way that does not need the action, or say what could not \
be done. Relative paths in tool calls resolve against the directory \"Where \
you are\" names, unless a tool's description says otherwise.";

/// The heading of a session's list of skills, whole or shortened.
pub(crate) const SKILLS_HEADING: &str = "## Skills available in this session";

/// What a session that cannot load a skill is told above the skills its
/// operator can load. It names no tool, since the session has none for them.
pub(crate) const OPERATOR_LOADS_SKILLS: &str =
    "The operator can load a skill by typing a slash and its name.";

/// What a session is told above the skills it can load, where it can load
/// them itself. The full list and the short one both say it, so that a skill
/// is loaded the same way whichever a session was sent.
pub(crate) const SKILL_LOADING: &str = "\
Each line below gives a skill's name and what it is for, not its \
instructions. When a skill fits the task and you cannot see its \
instructions, call `skill_activate` with its name. You already have them \
where text beginning \"Active skill:\" gives that name, or where the result \
of an earlier call holds them; they stay in force for the whole \
conversation, so go on from them. Resolve relative paths in a skill's \
instructions from the directory given with them.";

/// The registered-secrets section: how a secret is used (by reference) and
/// which offered tools resolve one. Stated to every session, so a secret
/// that reaches a tool as literal text is reported as unresolved rather
/// than as used.
const SECRETS_HEADING: &str = "## Registered secrets";
const SECRETS_OPENING: &str = "A registered secret is used by its reference, written \
`secret://<backend>/<id>`, in the place its value would go. Only a tool that \
resolves references exchanges one for the value, and it does so as the call \
runs.";
const SECRETS_CLOSING: &str = "is given a reference as the plain text it is and resolves nothing: a \
call that passed it one did not use the secret, whatever the call returned. \
Where that happens, say that the secret was not used.";

/// The sentence naming which offered tools resolve a reference and in which
/// parameters, then the tools that do not — `shell` by name when offered,
/// since a shell command is where the literal reference is most often
/// mistaken for use.
fn secret_resolution_sentence(
    offered_tools: &BTreeSet<String>,
    secret_reference_parameters: &BTreeMap<String, Vec<String>>,
) -> String {
    let others =
        if offered_tools.contains("shell") && !secret_reference_parameters.contains_key("shell") {
            "Every other tool, `shell` included,"
        } else {
            "Every other tool"
        };
    if secret_reference_parameters.is_empty() {
        return format!("None of your tools resolves a reference, so every tool {SECRETS_CLOSING}");
    }
    let resolvers = secret_reference_parameters
        .iter()
        .map(|(tool, parameters)| {
            let parameters = parameters
                .iter()
                .map(|parameter| format!("`{parameter}`"))
                .collect::<Vec<_>>()
                .join(" and ");
            format!("`{tool}` resolves one in {parameters}")
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!("Of your tools, {resolvers}. {others} {SECRETS_CLOSING}")
}

/// A preference between overlapping tools. It is stated only on a turn that
/// offers the tool it names, so a session without the tool is never told to
/// use it.
struct ToolPreference {
    /// The tool's wire name, as the request's tool list carries it.
    tool: &'static str,
    sentence: &'static str,
}

const PREFERENCES_OPENING: &str =
    "Where two of your tools could do a job, use the one built for it.";

/// The preferences in reading order, one tool each. The gateway holds every
/// name here to a registered tool, so a renamed tool fails that test rather
/// than silently losing its sentence.
const TOOL_PREFERENCES: &[ToolPreference] = &[
    ToolPreference {
        tool: "web_search",
        sentence: "`web_search` finds pages on the web.",
    },
    ToolPreference {
        tool: "url_fetch",
        sentence: "`url_fetch` reads a page whose address you already have.",
    },
    ToolPreference {
        tool: "surface_library",
        sentence: "`surface_library` lists the work surfaces saved on this installation, which is where to look for one to reuse.",
    },
    ToolPreference {
        tool: "workflow_run",
        sentence: "`workflow_run` runs a scripted job of many agent calls, journalled so that it resumes after an interruption.",
    },
    ToolPreference {
        tool: "delegate",
        sentence: "`delegate` hands one self-contained task to a child agent.",
    },
    ToolPreference {
        tool: "python_execute",
        sentence: "`python_execute` is for computation; reading, writing and searching files and \
running commands belong to the file and shell tools where you have them.",
    },
];

/// The tool [`ASKING_THE_OPERATOR`] names, by its wire name. The section is
/// stated only on a turn that offers it.
pub const QUESTION_TOOL: &str = "ask_person";

/// When to put a question to the operator, for a session that has the tool
/// to ask with; a session without it is told nothing here, and returns what
/// it needs to know to whoever sent it the work. The tool's own description
/// says what a call does. This says what is the agent's to decide and what
/// is the operator's, so that an agent neither guesses for them nor asks
/// what it could settle, and it says that the tool is how a question is put,
/// because the working norms that follow speak of asking, and of stopping
/// for a decision, as a model does that has no such tool. The second
/// paragraph is the choice the tool's `wait` asks for: what going on without
/// the answer would cost.
const ASKING_THE_OPERATOR_HEADING: &str = "## Asking the operator";
const ASKING_THE_OPERATOR: &str = "\
Most choices in a piece of work are yours to make. Make them as the request, \
the project and good practice suggest, and say in your reply which way you \
went where the operator would want to know. A question is for what only they \
can settle and the work turns on: what they want, where the request leaves \
it open and the alternatives lead to different work, or a fact only they \
have. Put it to them with `ask_person` when it arises, where you would \
otherwise stop for a decision or end a reply on questions for them to answer \
in prose.

Wait for the answer where going on without it would waste the work or take a \
step that is hard to undo. Otherwise ask without waiting and go on by the \
answer you think likeliest, saying in your reply what you assumed, so that a \
different answer costs a correction and not the work.";

/// The section on asking the operator, for a session offered
/// [`QUESTION_TOOL`].
fn asking_the_operator_section() -> String {
    format!("{ASKING_THE_OPERATOR_HEADING}\n{ASKING_THE_OPERATOR}")
}

/// The section for a session whose agent's definition names tools the
/// session was not given, so that the agent neither counts on such a tool
/// nor leaves the operator to find out it is missing. Between the opening
/// and the closing go the lines of [`tools_without_effect::lines`]: the
/// names, why each gives the agent nothing, and where that is changed.
///
/// The opening settles the names against the definition's own instructions,
/// which may rely on a tool the session lacks. The closing reads for a
/// delegated agent as it does for one the operator is talking to: what it
/// says in its reply reaches the operator through whoever sent the work. It
/// asks for what every line that lists a tool says, since a tool under
/// several rules is on a line for each and is given only when all of them
/// change.
const TOOLS_NOT_GIVEN_HEADING: &str = "## Tools your definition names that you were not given";
const TOOLS_NOT_GIVEN_OPENING: &str = "\
You are running as a saved agent, and its definition names tools for you \
that this session was not given. A tool missing from the starting list can \
still be requested by name. A denied tool stays unavailable even if your \
instructions rely on it:";
const TOOLS_NOT_GIVEN_CLOSING: &str = "\
Whether you are given one of these tools is the operator's decision, and \
the lines say where it is changed. When the work needs one of them, say in \
your reply which tool you were not given and, from every line that lists \
it, why and where that is changed, so that the operator learns of it: from \
you where they are in this conversation, and otherwise through whoever sent \
you this work.";

/// The section on tools not given, for a definition that names any.
fn tools_not_given_section(tools: &[ToolWithoutEffect]) -> String {
    format!(
        "{TOOLS_NOT_GIVEN_HEADING}\n{TOOLS_NOT_GIVEN_OPENING}\n{}\n\n{TOOLS_NOT_GIVEN_CLOSING}",
        tools_without_effect::lines(tools)
    )
}

/// The SSH section: what a sandboxed command can and cannot do over SSH, so
/// that a failure is read as the sandbox's doing and reported to the
/// operator with the remedy that is theirs. Three parts in reading order:
/// the keys, the agent as last found, the known hosts. The parts that hold
/// whatever the agent's state are constants; the middle one is the status's.
const SSH_HEADING: &str = "## SSH from your commands";

/// Keys are withheld and the agent stands in for them. The last sentence is
/// the misreading this section exists to prevent: ssh reports a hidden key
/// file exactly as it reports an absent one.
const SSH_KEYS: &str = "\
Commands you run in this session cannot read the private keys under \
`~/.ssh`: Swage hides key files from them, so that no command ever holds the \
operator's keys. `ssh`, and whatever connects through it, Git over SSH \
included, authenticates through the operator's SSH agent instead, with the \
keys the operator has loaded into it. So when `ssh` reports a key file as \
missing (`no such identity`, `No such file or directory`), the file is hidden \
from the command, which says nothing about whether the operator has that key.";

/// A host's key cannot be recorded from inside, and whose decision trusting
/// a new host is. The exception sits in the rule, so an operator who has
/// said to connect unchecked is not refused.
const SSH_KNOWN_HOSTS: &str = "\
Your commands cannot write `~/.ssh/known_hosts` either, so the key of a host \
that is not already listed there cannot be recorded from a command, and a \
first connection to such a host normally stops at host key verification. \
Trusting a new host is the operator's decision, which they make by \
connecting to it once from their own shell. Unless they have told you to \
connect without the check, tell them which host needs recording rather than \
switching the check off.";

impl SshAgentStatus {
    /// What the agent can do for this session's commands, and where it can
    /// do nothing, what the operator does about it. "When last checked"
    /// holds however often the gateway looks.
    fn sentence(self) -> &'static str {
        match self {
            Self::HoldsIdentities => {
                "When last checked, the agent was running and held at least one key. \
                 `ssh-add -l` in a command lists what it holds."
            }
            Self::Empty => {
                "When last checked, the agent was running and held no key, so a host that \
                 asks for one refuses the connection. Only the operator can change that, by \
                 loading a key with `ssh-add` from their own shell; where the work needs \
                 SSH, that is what to tell them. `ssh-add -l` in a command shows whether \
                 the agent holds a key now."
            }
            Self::Unavailable => {
                "No SSH agent reaches your commands: Swage was started without \
                 `SSH_AUTH_SOCK` set, or the agent it named has stopped. A host that asks \
                 for a key refuses the connection until the operator has an agent running \
                 with their key loaded and starts Swage again with `SSH_AUTH_SOCK` naming \
                 it; where the work needs SSH, that is what to tell them."
            }
            Self::Inconclusive => {
                "Whether the agent holds a key could not be checked. `ssh-add -l` in a \
                 command tells you: a list of keys means SSH can authenticate with them; \
                 `The agent has no identities` means the operator has to load one with \
                 `ssh-add` from their own shell, since no command of yours can read a key \
                 file to load it; an error reaching the agent means your commands have \
                 none."
            }
        }
    }
}

/// The SSH section for a session whose commands run inside the sandbox.
fn sandboxed_ssh_section(agent: SshAgentStatus) -> String {
    format!(
        "{SSH_HEADING}\n{SSH_KEYS} {}\n\n{SSH_KNOWN_HOSTS}",
        agent.sentence()
    )
}

/// Where a session's own working files go, said once in whichever place line
/// names the directory tool paths resolve against. "It" is that directory.
const WORKING_FILES: &str = "Temporary and scratch files go under it rather than in /tmp, so that they stay with this work.";

/// What a missing workspace is, said whenever one is listed. An absent
/// folder reads most easily as an empty or a deleted project, so this says
/// what its absence does and does not show.
const MISSING_WORKSPACES: &str = "\
A workspace listed as missing is a folder the operator attached that is not \
at its path now. Most likely it has been moved or renamed, or is on a drive \
that is not connected. You cannot reach it or see what it holds, so do not \
take it for empty. Work that does not need it goes on as usual.";

/// What a session does when the missing folder is the one it would work in.
/// The ban on starting the project again carries its exception, so an
/// operator who has lost the folder for good can still ask for a new one.
/// The report is worded for a delegated or unattended agent too.
const MISSING_WORKING_DIRECTORY: &str = "\
The missing working directory is where this session's project is kept; the \
scratch directory stands in for it and is not a copy of it. Do not start the \
project again, in the scratch directory or at the missing path, unless the \
operator asks for that knowing the folder is missing: a new copy would pass \
for the real project and split their work between the two. A part of the \
work that can be done without the project's files may be done in the scratch \
directory. Before you do it, tell the operator that the folder is missing, \
giving its path, and where the work is going instead; once is enough while \
nothing changes. Where they are not in this conversation, say in the reply \
you return that the folder is missing, what you put elsewhere and what was \
not done for want of it, so that it reaches them through whoever sent you \
this work. The operator can put the folder back, or give its new place under \
Folders in the topic's settings, and it is the working directory again from \
the next turn.";

/// The tool `MISSING_WORKING_DIRECTORY_RELINK` and
/// `WORKSPACE_LEADS_ELSEWHERE_RELINK` name. The gateway holds it to a
/// registered tool, as it does the preferences' tools.
pub const WORKSPACE_RELINK_TOOL: &str = "topic";

/// How an agent with the `topic` tool finds the folder and points the topic
/// at it. The listing shows names alone and a relinked folder keeps its
/// trust, so a doubtful match goes to the operator. The files are within
/// reach from the next call, before the working directory follows, so the
/// agent need not end its turn to go on with the work.
const MISSING_WORKING_DIRECTORY_RELINK: &str = "\
You can also put this right with the `topic` tool: `list_directories` lists \
the folders inside any one folder on this machine, for finding where it \
went, and `relink_topic_workspace` points the topic at the place it is in \
now. Each waits for the operator's yes, except in a session that runs \
unrestricted, where nobody is asked. A relinked folder keeps \
the trust and access it had at the old path, and the listing shows no files, \
so relink when the name, or what you have been told, settles that it is the \
same folder; where that is in doubt, put the likely folders to the operator, \
or name them to whoever sent you this work. Once it is relinked you can go \
on with the work straight away, giving full paths, since relative ones \
resolve in the scratch directory until the next turn.";

/// What a path that now leads somewhere else means, said whenever a
/// workspace line gives such a place. [`MISSING_WORKSPACES`] offers a move as
/// the likely reason a folder is gone; a link left by a move looks the same
/// as one put there to widen what agents reach, so this says that neither is
/// shown and that the place is the operator's to accept.
const WORKSPACE_LEADS_ELSEWHERE: &str = "\
Where the line of a missing workspace says that its path now leads somewhere, \
a link has been put into the path since the operator attached the folder. \
The folder may have been moved there and the link left behind, or the link \
may lead to something they never meant you to have; nothing in the link shows \
which. They gave access to the folder and have not been asked about that \
place, so this attachment gives you no access to it. Do not work there by \
any other route unless they ask you to or another workspace listed above \
covers the place. Tell the operator that the path now leads there, giving the \
path and the place, or say it in the reply you return where they are not in \
this conversation; once is enough while nothing changes. If the place is the \
right one, they can accept it with \"Use this path\" under Folders in the \
topic's settings. If the folder itself is put back at its path, it is in use \
again from the next turn.";

/// How an agent with the `topic` tool has the new place accepted. It stands
/// in for [`MISSING_WORKING_DIRECTORY_RELINK`], under which a matching name
/// is enough to relink. The operator's word is asked for because the call
/// alone does not ask them in an unrestricted session, or where they have
/// questions skipped.
const WORKSPACE_LEADS_ELSEWHERE_RELINK: &str = "\
With the `topic` tool, a workspace whose path now leads somewhere else can be \
relinked to that place: give the place to `relink_topic_workspace` as the \
path. The trust and access the workspace had then apply there. The call waits \
for the operator's yes, except in a session that runs unrestricted, where \
nobody is asked, so make it only when they have said, to you or through \
whoever sent you this work, that the place is the one they mean. A matching \
name does not settle it. Once it is relinked \
you can work there straight away, giving full paths.";

/// The paragraphs on missing workspaces, for a session that has any. They
/// name no path, since the workspace lines above them do.
fn missing_workspaces_guidance(
    missing: &[MissingWorkspace],
    offered_tools: &BTreeSet<String>,
) -> String {
    let can_relink = offered_tools.contains(WORKSPACE_RELINK_TOOL);
    let leads_elsewhere = missing.iter().any(|workspace| workspace.leads_to.is_some());
    let mut paragraphs = vec![MISSING_WORKSPACES];
    if leads_elsewhere {
        paragraphs.push(WORKSPACE_LEADS_ELSEWHERE);
    }
    if let Some(working_directory) = missing
        .iter()
        .find(|workspace| workspace.is_working_directory)
    {
        paragraphs.push(MISSING_WORKING_DIRECTORY);
        if can_relink && working_directory.leads_to.is_none() {
            paragraphs.push(MISSING_WORKING_DIRECTORY_RELINK);
        }
    }
    if leads_elsewhere && can_relink {
        paragraphs.push(WORKSPACE_LEADS_ELSEWHERE_RELINK);
    }
    paragraphs.join("\n\n")
}

/// The wire names the tool preferences depend on.
pub fn tools_named_in_preferences() -> impl Iterator<Item = &'static str> {
    TOOL_PREFERENCES.iter().map(|preference| preference.tool)
}

/// The context element carrying baseline orientation.
///
/// Priority 110 places it above operator prompts (100): the baseline comes
/// first and operator instructions extend it. Unlike most elements it never
/// produces an empty message list — a fresh install with no configuration is
/// exactly the case it exists for.
pub struct OrientationElement {
    environment: SessionEnvironment,
    available_skills: Vec<AvailableSkill>,
    /// The tools this turn offers the model, by wire name — the request's
    /// own tool list, so a preference never names a tool the model lacks.
    offered_tools: BTreeSet<String>,
    /// By offered tool, the parameters that resolve a `secret://` reference,
    /// from the tools' own declarations; empty when none does.
    secret_reference_parameters: BTreeMap<String, Vec<String>>,
    /// The tools the session's agent definition names that the session was
    /// not given, each with why; empty for a session under no definition,
    /// and for one whose definition names nothing to no effect.
    tools_without_effect: Vec<ToolWithoutEffect>,
    /// The list of the tools and skills the session was not sent whole, for
    /// a session that finds them when it needs them; `None` for one sent
    /// every tool whole.
    tool_listing: Option<String>,
    skill_listing: Option<String>,
}

impl OrientationElement {
    pub fn new(
        environment: SessionEnvironment,
        available_skills: Vec<AvailableSkill>,
        offered_tools: BTreeSet<String>,
        secret_reference_parameters: BTreeMap<String, Vec<String>>,
    ) -> Self {
        Self {
            environment,
            available_skills,
            offered_tools,
            secret_reference_parameters,
            tools_without_effect: Vec::new(),
            tool_listing: None,
            skill_listing: None,
        }
    }

    /// Tell the session that it was sent its common tools whole and finds
    /// the rest when it needs them. `listing` is what
    /// [`crate::tool_discovery::listing`] wrote of the rest, and it stands
    /// in place of the list of available skills, whose skills it holds.
    pub fn with_tool_listing(mut self, listing: String) -> Self {
        self.tool_listing = Some(listing);
        self
    }

    /// Use a bounded list in the same opening part as the full skill
    /// catalogue, without changing how the session calls its tools.
    pub fn with_skill_listing(mut self, listing: String) -> Self {
        self.skill_listing = Some(listing);
        self
    }

    /// Tell the session which tools its agent's definition names that it was
    /// not given: the turn's resolved `tools_without_effect`, as it stands
    /// for this session. An empty list says nothing.
    pub fn with_tools_without_effect(mut self, tools: Vec<ToolWithoutEffect>) -> Self {
        self.tools_without_effect = tools;
        self
    }

    /// The blocks in reading order, each a part a conversation can be told
    /// of alone when it changes.
    fn blocks(&self) -> Vec<OpeningPart> {
        let tools = if self.tool_listing.is_some() {
            TOOLS_FOUND_WHEN_NEEDED
        } else {
            TOOLS_SENT_WHOLE
        };
        let mut blocks = vec![OpeningPart::new(
            "identity",
            "What Swage is and how your tools work",
            format!("{IDENTITY}\n\n{tools} {CALLS_DECIDED}"),
        )];

        let mut preferences = vec![PREFERENCES_OPENING];
        preferences.extend(
            TOOL_PREFERENCES
                .iter()
                .filter(|preference| self.offered_tools.contains(preference.tool))
                .map(|preference| preference.sentence),
        );
        blocks.push(OpeningPart::new(
            "tool_preferences",
            "Choosing between your tools",
            preferences.join(" "),
        ));

        if self.offered_tools.contains(QUESTION_TOOL) {
            blocks.push(OpeningPart::new(
                "asking_the_operator",
                "Asking the operator",
                asking_the_operator_section(),
            ));
        }

        if !self.tools_without_effect.is_empty() {
            blocks.push(OpeningPart::new(
                "tools_not_given",
                "Tools your definition names that you were not given",
                tools_not_given_section(&self.tools_without_effect),
            ));
        }

        blocks.push(OpeningPart::new(
            "registered_secrets",
            "Registered secrets",
            format!(
                "{SECRETS_HEADING}\n{SECRETS_OPENING} {}",
                secret_resolution_sentence(&self.offered_tools, &self.secret_reference_parameters)
            ),
        ));

        let mut place = String::from("## Where you are\n");
        place.push_str(&format!("Topic: {}", self.environment.topic_name));
        if !self.environment.topic_description.is_empty() {
            place.push_str(&format!(" — {}", self.environment.topic_description));
        }
        place.push('\n');
        match &self.environment.tool_root {
            ToolRoot::WorkingDirectory(dir) => {
                place.push_str(&format!("Working directory: {dir}. {WORKING_FILES}\n"));
            }
            ToolRoot::ManagedScratch(dir) => {
                let missing = &self.environment.missing_workspaces;
                if missing
                    .iter()
                    .any(|workspace| workspace.is_working_directory)
                {
                    place.push_str(&format!(
                        "Tool paths resolve at {dir}, a scratch directory for this work, because the working directory is missing. {WORKING_FILES}\n"
                    ));
                } else if self.environment.workspaces.is_empty() && missing.is_empty() {
                    place.push_str(&format!(
                        "No workspace is attached. Tool paths resolve at {dir}, a scratch directory for this work. {WORKING_FILES}\n"
                    ));
                } else if self.environment.workspaces.is_empty() {
                    place.push_str(&format!(
                        "Tool paths resolve at {dir}, a scratch directory for this work. {WORKING_FILES}\n"
                    ));
                } else {
                    place.push_str(&format!(
                        "Tool paths resolve at {dir}, a scratch directory for this work; none of the attached workspaces is the working directory. {WORKING_FILES} The workspaces below are reached at their own paths.\n"
                    ));
                }
            }
        }
        for workspace in &self.environment.workspaces {
            let access = if workspace.can_write {
                "writable"
            } else {
                "read-only"
            };
            place.push_str(&format!("Workspace: {} — {access}\n", workspace.path));
        }
        for workspace in &self.environment.missing_workspaces {
            let role = if workspace.is_working_directory {
                "missing; the working directory when it is there"
            } else {
                "missing"
            };
            let leads_to = workspace
                .leads_to
                .as_ref()
                .map(|place| format!("; the path now leads to {place}"))
                .unwrap_or_default();
            place.push_str(&format!(
                "Workspace: {} — {role}{leads_to}\n",
                workspace.path
            ));
        }
        place.push_str(&format!(
            "Session started: {}\n",
            self.environment.started_at.format("%Y-%m-%d %H:%M UTC")
        ));
        if let Some(channel) = &self.environment.channel {
            place.push_str(&format!(
                "You are speaking with your operator over {}. {}\n",
                channel.channel_name, channel.constraints
            ));
        }
        blocks.push(OpeningPart::new("place", "Where you are", place.trim_end()));

        if !self.environment.missing_workspaces.is_empty() {
            blocks.push(OpeningPart::new(
                "missing_workspaces",
                "Missing workspaces",
                missing_workspaces_guidance(
                    &self.environment.missing_workspaces,
                    &self.offered_tools,
                ),
            ));
        }

        if let Some(agent) = self.environment.sandboxed_ssh {
            blocks.push(OpeningPart::new(
                "ssh",
                "SSH from your commands",
                sandboxed_ssh_section(agent),
            ));
        }

        if let Some(listing) = &self.tool_listing {
            blocks.push(OpeningPart::new(
                "tool_listing",
                crate::tool_discovery::LISTING_LABEL,
                listing.as_str(),
            ));
        } else if !self.available_skills.is_empty() {
            let skills = self.skill_listing.clone().unwrap_or_else(|| {
                available_skill_list(
                    &self.available_skills,
                    self.offered_tools.contains("skill_activate"),
                )
            });
            blocks.push(OpeningPart::new(
                "available_skills",
                "Skills available in this session",
                skills.trim_end(),
            ));
        }

        blocks
    }

    fn text(&self) -> OpeningText {
        OpeningText {
            parts: self.blocks(),
            separator: "\n\n",
        }
    }
}

impl ContextElement for OrientationElement {
    fn name(&self) -> &str {
        "orientation"
    }

    /// Priority 110: baseline orientation precedes operator prompts (100) so
    /// operator instructions extend the baseline rather than replace it.
    fn priority(&self) -> i32 {
        110
    }

    fn content(&self) -> Vec<ChatMessage> {
        vec![ChatMessage::new(Role::System, self.text().joined())]
    }

    fn opening_text(&self) -> Option<OpeningText> {
        Some(self.text())
    }

    fn token_count(&self, tokeniser: &dyn Tokeniser) -> usize {
        tokeniser.count_messages(&self.content())
    }

    fn source(&self) -> String {
        let mut parts = vec!["built-in identity".to_string()];
        if !self.tools_without_effect.is_empty() {
            parts.push("tools not given".to_string());
        }
        if self.environment.channel.is_some() {
            parts.push("channel orientation".to_string());
        }
        if self.environment.sandboxed_ssh.is_some() {
            parts.push("SSH access".to_string());
        }
        if self.tool_listing.is_some() {
            parts.push("more tools and skills".to_string());
        } else if !self.available_skills.is_empty() {
            parts.push(format!("{} available skills", self.available_skills.len()));
        }
        parts.join(", ")
    }

    fn report_preview(&self) -> Option<String> {
        Some(built_in_first_sentence_preview(IDENTITY))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_protocol::client::context::ToolWithoutEffectReason;

    fn bare_environment() -> SessionEnvironment {
        SessionEnvironment {
            topic_name: "General".into(),
            topic_description: String::new(),
            tool_root: ToolRoot::ManagedScratch("/scratch/general/sessions/example".into()),
            started_at: DateTime::parse_from_rfc3339("2026-08-09T18:30:00Z")
                .unwrap()
                .with_timezone(&Utc),
            workspaces: vec![],
            missing_workspaces: vec![],
            channel: None,
            sandboxed_ssh: None,
        }
    }

    /// A session whose commands run on the host hears nothing about SSH.
    /// One whose commands are sandboxed hears the same account of the keys
    /// and the known hosts whatever the agent holds, and between them the
    /// one sentence for the agent as the gateway found it.
    #[test]
    fn ssh_guidance_follows_the_agent_a_sandboxed_session_was_given() {
        let on_host =
            OrientationElement::new(bare_environment(), vec![], BTreeSet::new(), BTreeMap::new());
        assert!(!on_host.content()[0].text_content().contains(SSH_HEADING));
        assert_eq!(on_host.source(), "built-in identity");

        let statuses = [
            SshAgentStatus::HoldsIdentities,
            SshAgentStatus::Empty,
            SshAgentStatus::Unavailable,
            SshAgentStatus::Inconclusive,
        ];
        for status in statuses {
            let mut environment = bare_environment();
            environment.sandboxed_ssh = Some(status);
            let element =
                OrientationElement::new(environment, vec![], BTreeSet::new(), BTreeMap::new());
            let text = element.content()[0].text_content();
            assert!(
                text.contains(&format!("{SSH_HEADING}\n{SSH_KEYS} {}", status.sentence())),
                "{status:?}: {text}"
            );
            assert!(text.contains(SSH_KNOWN_HOSTS), "{status:?}: {text}");
            for other in statuses.into_iter().filter(|other| *other != status) {
                assert!(!text.contains(other.sentence()), "{status:?}: {text}");
            }
            assert_eq!(element.source(), "built-in identity, SSH access");
        }
    }

    /// The fresh-install case this element exists for: no configuration at
    /// all still produces a system message with identity and place.
    #[test]
    fn empty_configuration_still_orients() {
        let element =
            OrientationElement::new(bare_environment(), vec![], BTreeSet::new(), BTreeMap::new());

        let content = element.content();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0].role(), Role::System);

        let text = content[0].text_content();
        assert!(text.contains("agent running on Swage"));
        assert!(text.contains("Topic: General"));
        assert!(text.contains("No workspace is attached."));
        assert!(text.contains("Tool paths resolve at /scratch/general/sessions/example"));
        assert!(text.contains("a scratch directory for this work"));
        assert!(text.contains("2026-08-09 18:30 UTC"));
    }

    /// The session is told what the record covers and that registered
    /// secret values are redacted from it — so it neither over- nor
    /// under-shares on a guess about where secrets go.
    /// A tool preference is stated only to a session whose turn offers the
    /// tool: a file-only turn hears of none, and a turn offering one tool
    /// hears that one alone. Memory guidance is the memory element's.
    #[test]
    fn tool_preferences_follow_the_tools_the_turn_offers() {
        let file_only =
            OrientationElement::new(bare_environment(), vec![], BTreeSet::new(), BTreeMap::new());
        let text = file_only.content()[0].text_content();
        assert!(text.contains(PREFERENCES_OPENING));
        for tool in tools_named_in_preferences() {
            assert!(
                !text.contains(&format!("`{tool}`")),
                "{tool} named without being offered: {text}"
            );
        }
        assert!(!text.contains("memory_read"), "{text}");

        let with_search = OrientationElement::new(
            bare_environment(),
            vec![],
            BTreeSet::from(["web_search".to_string()]),
            BTreeMap::new(),
        );
        let text = with_search.content()[0].text_content();
        let web_search = TOOL_PREFERENCES
            .iter()
            .find(|preference| preference.tool == "web_search")
            .expect("a preference for web_search");
        assert!(text.contains(web_search.sentence));
        assert!(!text.contains("`url_fetch`"), "{text}");
    }

    /// The secrets section follows the tools' own declarations: a turn whose
    /// `browser` resolves a reference in `text` hears that and that `shell`
    /// gets literal text; a turn with no resolving tool hears that none
    /// does. Neither names a tool the turn does not offer.
    #[test]
    fn secret_resolution_follows_the_tools_declarations() {
        let with_browser = OrientationElement::new(
            bare_environment(),
            vec![],
            BTreeSet::from(["browser".to_string(), "shell".to_string()]),
            BTreeMap::from([("browser".to_string(), vec!["text".to_string()])]),
        );
        let text = with_browser.content()[0].text_content();
        assert!(text.contains("## Registered secrets"), "{text}");
        assert!(text.contains(SECRETS_OPENING), "{text}");
        assert!(
            text.contains("Of your tools, `browser` resolves one in `text`."),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "Every other tool, `shell` included, {SECRETS_CLOSING}"
            )),
            "{text}"
        );

        let none = OrientationElement::new(
            bare_environment(),
            vec![],
            BTreeSet::from(["file_read".to_string()]),
            BTreeMap::new(),
        );
        let text = none.content()[0].text_content();
        assert!(
            text.contains(&format!(
                "None of your tools resolves a reference, so every tool {SECRETS_CLOSING}"
            )),
            "{text}"
        );
        assert!(!text.contains("`shell`"), "{text}");
        assert!(!text.contains("`browser`"), "{text}");
    }

    #[test]
    fn identity_states_record_coverage_and_secret_redaction() {
        let element =
            OrientationElement::new(bare_environment(), vec![], BTreeSet::new(), BTreeMap::new());
        let text = element.content()[0].text_content();
        assert!(text.starts_with(IDENTITY), "every session opens on it");
        // The coverage is stated by what it holds, so a reworded identity
        // that dropped a kind of record fails here.
        for covered in ["turn", "tool call", "result", "context", "redacted"] {
            assert!(IDENTITY.contains(covered), "{covered}");
        }
    }

    /// Only a session with tools its definition names and it was not given
    /// hears of them, and it hears each by name between the account of what
    /// that means and what to say of it.
    #[test]
    fn tools_not_given_are_stated_only_to_a_session_that_lacks_one() {
        let element =
            OrientationElement::new(bare_environment(), vec![], BTreeSet::new(), BTreeMap::new());
        assert!(
            !element.content()[0]
                .text_content()
                .contains(TOOLS_NOT_GIVEN_HEADING)
        );

        let tools = vec![ToolWithoutEffect {
            name: "channel".into(),
            reason: ToolWithoutEffectReason::NotAllowed,
        }];
        let lines = tools_without_effect::lines(&tools);
        let element = element.with_tools_without_effect(tools);
        let text = element.content()[0].text_content();
        assert!(
            text.contains(&format!(
                "{TOOLS_NOT_GIVEN_HEADING}\n{TOOLS_NOT_GIVEN_OPENING}\n{lines}\n\n{TOOLS_NOT_GIVEN_CLOSING}"
            )),
            "{text}"
        );
        assert_eq!(element.source(), "built-in identity, tools not given");
    }

    #[test]
    fn report_preview_is_a_static_excerpt_not_session_environment() {
        let element =
            OrientationElement::new(bare_environment(), vec![], BTreeSet::new(), BTreeMap::new());
        let content = element.content()[0].text_content();
        let preview = element.report_preview().expect("built-in preview");
        let opening_sentence = built_in_first_sentence_preview(&content);

        assert!(!preview.is_empty());
        assert_eq!(preview, opening_sentence);
        assert!(!preview.contains("Session started:"));
    }

    #[test]
    fn priority_places_orientation_before_operator_prompts() {
        let element =
            OrientationElement::new(bare_environment(), vec![], BTreeSet::new(), BTreeMap::new());
        // PromptsElement sits at 100; the baseline must sort ahead of it.
        assert!(element.priority() > 100);
    }

    #[test]
    fn channel_block_renders_only_for_channel_sessions() {
        let plain =
            OrientationElement::new(bare_environment(), vec![], BTreeSet::new(), BTreeMap::new());
        assert!(!plain.content()[0].text_content().contains("speaking with"));

        let mut environment = bare_environment();
        environment.channel = Some(ChannelOrientation {
            channel_name: "Telegram".into(),
            constraints: "Replies render as plain text messages; keep them \
                          short and use no markdown tables."
                .into(),
        });
        let with_channel =
            OrientationElement::new(environment, vec![], BTreeSet::new(), BTreeMap::new());
        let text = with_channel.content()[0].text_content();
        assert!(text.contains("speaking with your operator over Telegram"));
        assert!(text.contains("plain text messages"));
    }

    #[test]
    fn skills_catalogue_lists_names_and_triggers_not_instructions() {
        let element = OrientationElement::new(
            bare_environment(),
            vec![AvailableSkill {
                name: "release-notes".into(),
                trigger: "drafting release notes for a tagged build".into(),
            }],
            BTreeSet::new(),
            BTreeMap::new(),
        );

        let text = element.content()[0].text_content();
        assert!(text.contains("release-notes — drafting release notes"));
        assert!(!text.contains("skill_activate"));
        let offered = OrientationElement::new(
            bare_environment(),
            element.available_skills,
            BTreeSet::from(["skill_activate".into()]),
            BTreeMap::new(),
        );
        let text = offered.content()[0].text_content();
        assert!(text.contains("call `skill_activate`"));
        assert!(!text.contains("operator can load"));
    }

    /// A session reads of its tools the way they were sent. Sent every tool
    /// whole, it reads its skills, and nothing of the tools that find, read
    /// up and call the rest, which it was not given. Given a list of the
    /// rest, it reads that list as it was handed over, and its skills are
    /// not written out a second time beside the list that holds them.
    #[test]
    fn a_session_is_told_of_its_tools_the_way_they_were_sent() {
        use crate::tool_discovery::{CALL_TOOL, HELP_TOOL, SEARCH_TOOL};
        let skills = || {
            vec![AvailableSkill {
                name: "release-notes".into(),
                trigger: "drafting release notes for a tagged build".into(),
            }]
        };
        let offered = || BTreeSet::from(["skill_activate".to_string()]);

        let whole =
            OrientationElement::new(bare_environment(), skills(), offered(), BTreeMap::new());
        let text = whole.content()[0].text_content();
        assert!(text.contains("release-notes"), "{text}");
        for name in [SEARCH_TOOL, HELP_TOOL, CALL_TOOL] {
            assert!(!text.contains(name), "{name}: {text}");
        }

        let listing = "schedule, which runs work on a clock, and 4 more".to_string();
        let found =
            OrientationElement::new(bare_environment(), skills(), offered(), BTreeMap::new())
                .with_tool_listing(listing.clone());
        let text = found.content()[0].text_content();
        assert!(text.contains(&listing), "{text}");
        assert!(!text.contains("release-notes"), "{text}");
    }

    #[test]
    fn shipped_provenance_is_not_exposed_in_the_model_catalogue() {
        let element = OrientationElement::new(
            bare_environment(),
            vec![AvailableSkill {
                name: "research".into(),
                trigger: "answer from gathered sources".into(),
            }],
            BTreeSet::new(),
            BTreeMap::new(),
        );

        let text = element.content()[0].text_content();
        assert!(text.contains("research — answer from gathered sources"));
        assert!(!text.contains("(shipped)"));
    }

    #[test]
    fn topic_and_workspace_render_when_present() {
        let mut environment = bare_environment();
        environment.topic_name = "research".into();
        environment.topic_description = "material science digging".into();
        environment.tool_root = ToolRoot::WorkingDirectory("/data/projects/alloys".into());

        let element =
            OrientationElement::new(environment, vec![], BTreeSet::new(), BTreeMap::new());
        let text = element.content()[0].text_content();
        assert!(text.contains("Topic: research — material science digging"));
        assert!(text.contains("Working directory: /data/projects/alloys"));
        assert!(!text.contains("No workspace is attached"));
    }

    #[test]
    fn topic_without_workspace_names_its_scratch_root() {
        let mut environment = bare_environment();
        environment.topic_name = "research".into();
        environment.tool_root =
            ToolRoot::ManagedScratch("/scratch/topics/research/sessions/42".into());

        let text = OrientationElement::new(environment, vec![], BTreeSet::new(), BTreeMap::new())
            .content()[0]
            .text_content();
        assert!(text.contains("Topic: research"));
        assert!(text.contains("No workspace is attached."));
        assert!(text.contains("Tool paths resolve at /scratch/topics/research/sessions/42"));
        assert!(!text.contains("Working directory:"));
    }

    #[test]
    fn scratch_root_beside_attached_workspaces_does_not_deny_them() {
        let mut environment = bare_environment();
        environment.topic_name = "research".into();
        environment.tool_root =
            ToolRoot::ManagedScratch("/scratch/topics/research/sessions/42".into());
        environment.workspaces = vec![ReadableWorkspace {
            path: "/references/pack".into(),
            can_write: false,
        }];

        let text = OrientationElement::new(environment, vec![], BTreeSet::new(), BTreeMap::new())
            .content()[0]
            .text_content();
        assert!(!text.contains("No workspace is attached"), "{text}");
        assert!(
            text.contains("Tool paths resolve at /scratch/topics/research/sessions/42"),
            "{text}"
        );
        assert!(
            text.contains("Workspace: /references/pack — read-only\n"),
            "{text}"
        );
    }

    /// Each paragraph on missing workspaces is stated in its own case: the
    /// first for any missing folder, the next where it is the one the
    /// session works in, the last where the agent can also relink it.
    #[test]
    fn missing_workspace_guidance_follows_the_folder_and_the_tools() {
        const TOOL: Option<&str> = Some(WORKSPACE_RELINK_TOOL);
        const PLACE: Option<&str> = Some("/private");
        // The missing folder, as whether it was the working one and where its
        // path leads now; then the paragraphs stated, in the order below.
        for (folder, tool, expected) in [
            (None, TOOL, [false, false, false, false, false]),
            (
                Some((false, None)),
                TOOL,
                [true, false, false, false, false],
            ),
            (Some((true, None)), None, [true, false, true, false, false]),
            (Some((true, None)), TOOL, [true, false, true, true, false]),
            (
                Some((false, PLACE)),
                None,
                [true, true, false, false, false],
            ),
            (Some((false, PLACE)), TOOL, [true, true, false, false, true]),
            (Some((true, PLACE)), None, [true, true, true, false, false]),
            (Some((true, PLACE)), TOOL, [true, true, true, false, true]),
        ] {
            let mut environment = bare_environment();
            environment.missing_workspaces.extend(folder.map(
                |(is_working_directory, leads_to)| MissingWorkspace {
                    path: "/projects/allotment".into(),
                    leads_to: leads_to.map(str::to_owned),
                    is_working_directory,
                },
            ));
            let text = OrientationElement::new(
                environment,
                vec![],
                tool.into_iter().map(str::to_owned).collect(),
                BTreeMap::new(),
            )
            .content()[0]
                .text_content();
            let stated = [
                MISSING_WORKSPACES,
                WORKSPACE_LEADS_ELSEWHERE,
                MISSING_WORKING_DIRECTORY,
                MISSING_WORKING_DIRECTORY_RELINK,
                WORKSPACE_LEADS_ELSEWHERE_RELINK,
            ]
            .map(|paragraph| text.contains(paragraph));
            assert_eq!(stated, expected, "{text}");
            let is_missing = folder.is_some();
            assert_eq!(
                text.contains("Workspace: /projects/allotment — missing"),
                is_missing,
                "{text}"
            );
            assert_eq!(
                text.contains("; the path now leads to /private\n"),
                folder.is_some_and(|(_, leads_to)| leads_to.is_some()),
                "{text}"
            );
            assert_eq!(
                text.contains("No workspace is attached"),
                !is_missing,
                "{text}"
            );
            assert!(
                !text.contains("The workspaces below are reached at their own paths"),
                "no workspace listed can be reached: {text}"
            );
        }
    }

    #[test]
    fn source_names_function_not_mechanism() {
        let element =
            OrientationElement::new(bare_environment(), vec![], BTreeSet::new(), BTreeMap::new());
        assert_eq!(element.source(), "built-in identity");
    }
    #[test]
    fn orientation_readable_workspaces_render_paths_access_and_trust() {
        let mut environment = bare_environment();
        environment.workspaces = vec![
            ReadableWorkspace {
                path: "/projects/source".into(),
                can_write: true,
            },
            ReadableWorkspace {
                path: "/references/pack".into(),
                can_write: false,
            },
        ];
        let text = OrientationElement::new(environment, vec![], BTreeSet::new(), BTreeMap::new())
            .content()[0]
            .text_content();
        assert!(
            text.contains("Workspace: /projects/source — writable\n"),
            "{text}"
        );
        assert!(
            text.contains("Workspace: /references/pack — read-only\n"),
            "{text}"
        );
    }

    #[test]
    fn orientation_session_start_and_current_time_are_distinct() {
        let environment = bare_environment();
        let now = DateTime::parse_from_rfc3339("2026-10-15T13:42:57Z")
            .unwrap()
            .with_timezone(&Utc);
        let elements: Vec<Box<dyn ContextElement>> = vec![
            Box::new(OrientationElement::new(
                environment,
                vec![],
                BTreeSet::new(),
                BTreeMap::new(),
            )),
            Box::new(crate::history::HistoryElement::new(vec![
                crate::turn_time::stamped(ChatMessage::new(swage_core::Role::User, "Hello"), now),
            ])),
        ];
        let output = crate::assembly::assemble(
            &elements,
            &swage_config::model::ContextConfig::default(),
            &crate::tokeniser::TiktokenTokeniser::new("test"),
        );
        let text = output
            .messages
            .iter()
            .map(ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("Session started: 2026-08-09 18:30 UTC"),
            "{text}"
        );
        assert!(
            text.contains(&crate::turn_time::turn_time_text(now)),
            "{text}"
        );
    }
}
