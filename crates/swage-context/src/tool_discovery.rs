//! What a model reads about finding, reading up on and calling the tools its
//! request does not carry whole, and about finding skills.
//!
//! A session that finds its tools when it needs them is sent its common
//! tools whole, a bounded list of the rest ([`listing`]) and three tools:
//! one searches every tool and skill the session may use
//! ([`SEARCH_TOOL`]), one gives a tool's description and arguments, in
//! parts where the tool is large ([`HELP_TOOL`]), and one calls a tool by
//! name ([`CALL_TOOL`]). The orientation's own paragraph on the two groups
//! is `TOOLS_FOUND_WHEN_NEEDED` in [`crate::orientation`].
//!
//! A session sent every tool whole can still have more skills than its
//! opening has room for. It reads a shortened list of them
//! ([`skill_listing`]), which describes as many as fit, names more and
//! counts the rest. Where the session loads skills itself, the list ends by
//! saying that a skill it does not describe may be the one for the task, and
//! what tells what those are for with the tools that session has
//! ([`SkillAccess`]): the search, which is then of use without the other
//! two, or the pages `skill_activate` returns in place of loading a skill
//! ([`SKILL_ACTIVATE_LISTS`]).
//!
//! Everything here is instruction text, so edits to it are drafting-tier
//! work. What is chosen, measured, searched, projected, decoded and run is
//! the caller's; this module holds the words and the shapes a model sees.
//!
//! # What the results look like
//!
//! Each result is a JSON object, so that a program calling these tools can
//! read it as easily as a model can. The field names repeat the parameter
//! names of the next call: a `tool` and an `arguments_schema` from
//! [`HELP_TOOL`] become the `tool` and `arguments` of [`CALL_TOOL`].
//!
//! [`SEARCH_TOOL`] answers `{"matches": [{"kind", "name", "description"}]}`,
//! best match first, where `kind` is `tool` or `skill` and a skill's
//! `description` is its trigger. With no match it adds `"note"`
//! ([`no_matches`]), and with more matches than it shows, `"more"`
//! ([`more_matches`]). A match may be a tool the request carries whole,
//! which the description tells a model to call by name as it would anyway.
//!
//! [`HELP_TOOL`] answers one of three objects:
//!
//! - a whole definition, for a small tool or where `whole` was asked for:
//!   `{"tool", "description", "arguments_schema"}`;
//! - an overview of a tool that does several jobs: `{"tool", "description",
//!   "operations": [{"name", "summary"}], "next"}`, where `description`
//!   says what the tool is for, a `summary` is left out where the tool's
//!   definition has none for that operation, and `next` is
//!   [`OVERVIEW_NEXT`];
//! - one operation: `{"tool", "operation", "description",
//!   "arguments_schema"}`, whose schema is enough for the call by itself: it
//!   holds the argument that selects the operation, fixed to this one.
//!
//! An `operation` given for a tool that has no parts is answered with the
//! whole definition, since that is what the model was after.
//!
//! [`CALL_TOOL`] answers with the called tool's own result or error, under
//! the called tool's name. Only the mistakes below are its own.
//!
//! `skill_activate` with a `name` answers as it always has. With
//! `list_from` it answers `{"skills": [{"name", "description"}],
//! "remaining", "next": {"list_from"}}`: the skills from that position in
//! the session's list, each `description` its trigger as a list of skills
//! would show it; how many come after the page; and the arguments of the
//! call for the page after it. The last page has `"remaining": 0` and no
//! `next`, and so does a page asked for from past the end, whose `skills`
//! is empty.
//!
//! # Mistakes a model can put right
//!
//! [`CALL_NEEDS_TOOL`], [`arguments_unreadable`], [`no_such_tool`],
//! [`skill_is_no_tool`], [`no_such_operation`], [`SKILL_NAME_AND_LIST`],
//! [`SKILL_NEEDS_NAME`], [`LIST_FROM_IS_A_POSITION`] and [`no_such_skill`]
//! are each the message of an
//! invalid-parameters error, which says what to change and that the call can
//! be made again. None of them is a refusal: whether a tool may be called is
//! decided when it is called, by the rules that decide any call, and said in
//! those rules' own words, which the orientation tells a model not to retry.

use serde_json::{Value, json};

/// The tool that searches the session's tools and skills.
pub const SEARCH_TOOL: &str = "tool_search";
/// The tool that gives a tool's description and arguments.
pub const HELP_TOOL: &str = "tool_help";
/// The name a call of a tool not sent whole is made under.
pub const CALL_TOOL: &str = "tool_call";

/// What a search can be held to, and what each match says it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Tool,
    Skill,
}

impl Kind {
    /// The word for it in the arguments of a search and in its matches.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Tool => "tool",
            Kind::Skill => "skill",
        }
    }
}

// ── The list in the orientation ───────────────────────────────────────────────

/// What a platform note calls the list when it tells of a change to it. The
/// heading says the same, and so does the orientation's paragraph that sends
/// a model to the list.
pub const LISTING_LABEL: &str = "More tools and skills";

/// One kind of entry in the list, as much of it as there was room for.
#[derive(Debug, Clone, Copy, Default)]
pub struct Listed<'a> {
    /// Each entry given a line: its name, then what it is for in a few
    /// words (for a skill, its trigger).
    pub described: &'a [(&'a str, &'a str)],
    /// Entries there was room for by name alone.
    pub named: &'a [&'a str],
    /// How many more the session may use that the list leaves out.
    pub omitted: usize,
}

/// What the line that counts the entries a list leaves out says of reaching
/// them. It names a tool only where the session has that tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeftOut {
    /// [`SEARCH_TOOL`] finds them, which the line says.
    Searched,
    /// The line only counts them, since the sentence after the list says
    /// what reaches them ([`Listed::beyond_described`]).
    SaidAfter,
    /// Nothing the session has reaches them, and the line says only that
    /// they are not listed.
    Counted,
}

impl Listed<'_> {
    fn is_empty(&self) -> bool {
        self.described.is_empty() && self.named.is_empty() && self.omitted == 0
    }

    /// The entries as list lines: a line each, then the names alone, then
    /// how many are left out and what reaches them.
    fn lines(&self, left_out: LeftOut) -> String {
        let mut lines: Vec<String> = self
            .described
            .iter()
            .map(|(name, description)| format!("- {name} — {description}"))
            .collect();
        if !self.named.is_empty() {
            lines.push(format!("- by name alone: {}", self.named.join(", ")));
        }
        if self.omitted > 0 {
            let alone = lines.is_empty();
            let count = if alone {
                format!("- {} not listed here", self.omitted)
            } else {
                format!("- and {} more", self.omitted)
            };
            lines.push(match left_out {
                LeftOut::Searched => format!("{count}, which `tool_search` finds"),
                LeftOut::Counted if !alone => format!("{count}, not listed here"),
                LeftOut::SaidAfter | LeftOut::Counted => count,
            });
        }
        lines.join("\n")
    }

    /// What a shortened list of skills ends with for a session that loads
    /// skills itself: that a skill the list does not describe may be the one
    /// for the task, and what tells what those skills are for. `None` where
    /// the list describes every skill.
    ///
    /// The list's framing says to load a skill that fits, and a model can
    /// judge the fit only of a skill whose trigger it has read. Without this
    /// a model that knows another way to do the work has no reason to look
    /// past the skills described, and one given a bare name can learn what
    /// the skill is for only by loading it. It is said as what may be so
    /// and not as an order to look, since looking costs a call or several
    /// pages that stay in the conversation, and whether the task is work a
    /// skill would cover is the model's to judge.
    ///
    /// The pages begin at the first skill not described, so they give the
    /// triggers of the skills named alone before those of the skills left
    /// out.
    fn beyond_described(&self, access: SkillAccess) -> Option<String> {
        if self.named.is_empty() && self.omitted == 0 {
            return None;
        }
        let (may_fit, them) = if self.described.is_empty() {
            ("One of these skills may fit the task.", "them")
        } else {
            (
                "When no skill described above fits the task, one of the others may.",
                "the others",
            )
        };
        let reach = match access {
            SkillAccess::LoadsAndSearches => {
                "`tool_search` finds a skill by its name or by what it does, and says what it \
                 is for."
                    .to_owned()
            }
            SkillAccess::Loads => format!(
                "`skill_activate` with `list_from` set to {}, and no `name`, loads nothing and \
                 returns {them} a page at a time, each with what it is for.",
                self.described.len() + 1
            ),
            SkillAccess::OperatorLoads => return None,
        };
        Some(format!("{may_fit} {reach}"))
    }
}

/// The list of what the session may use and was not sent whole: its other
/// tools, then its skills. `None` where there is nothing of either, and the
/// session then reads the orientation written for tools sent whole.
///
/// The orientation has already said how a listed tool is read up and called,
/// so the tools take one line of framing. The skills take the guidance a full
/// list of skills gives, since loading a skill works the same way here. That
/// guidance sends a model to `skill_activate`, so `skills` is empty for a
/// session that cannot call it, as the catalogue leaves it.
pub fn listing(tools: &Listed<'_>, skills: &Listed<'_>) -> Option<String> {
    let mut groups = Vec::new();
    if !tools.is_empty() {
        groups.push(format!(
            "Tools you call through `tool_call`:\n{}",
            tools.lines(LeftOut::Searched)
        ));
    }
    if !skills.is_empty() {
        groups.push(format!(
            "Skills. {}\n{}",
            crate::orientation::SKILL_LOADING,
            skills.lines(LeftOut::Searched)
        ));
    }
    (!groups.is_empty()).then(|| format!("## {LISTING_LABEL}\n{}", groups.join("\n\n")))
}

/// How a session comes by its skills: who loads one, and what tells what
/// the skills its list does not describe are for. Each is a session the
/// wording differs for, told apart by the tools the request carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillAccess {
    /// The session has `skill_activate` and [`SEARCH_TOOL`]: it loads a
    /// skill itself and searches for one the list does not describe.
    LoadsAndSearches,
    /// The session has `skill_activate` and no [`SEARCH_TOOL`]: it loads a
    /// skill itself and reads the ones the list does not describe a page at
    /// a time, through `skill_activate` ([`SKILL_ACTIVATE_LISTS`]).
    Loads,
    /// The session has no `skill_activate`. Its operator loads a skill, and
    /// the session is sent to no tool for one.
    OperatorLoads,
}

/// The list of a session's skills where there are more than its opening has
/// room for and its tools were sent whole, so that no "More tools and
/// skills" list holds them. It stands where the full list
/// ([`crate::orientation::available_skill_list`]) would, under the same
/// heading and framing, and counts what it leaves out. Where the session
/// loads skills itself and the list does not describe them all, a sentence
/// after the list says what tells what the rest are for. `None` where there
/// is no skill.
///
/// Under [`SkillAccess::Loads`] that sentence sends a model to the position
/// after the last skill described. So `skills` holds the first skills in the
/// order `skill_activate` lists them in, with none passed over: those
/// described, then those named alone. Where the session also has a tool that
/// manages the installation's skills, the wording is the same: that tool
/// lists what is installed and switched on, which is not what this session
/// can load.
pub fn skill_listing(skills: &Listed<'_>, access: SkillAccess) -> Option<String> {
    use crate::orientation::{OPERATOR_LOADS_SKILLS, SKILL_LOADING, SKILLS_HEADING};
    if skills.is_empty() {
        return None;
    }
    let (framing, left_out) = match access {
        SkillAccess::LoadsAndSearches | SkillAccess::Loads => (SKILL_LOADING, LeftOut::SaidAfter),
        SkillAccess::OperatorLoads => (OPERATOR_LOADS_SKILLS, LeftOut::Counted),
    };
    let mut text = format!("{SKILLS_HEADING}\n{framing}\n{}", skills.lines(left_out));
    if let Some(beyond) = skills.beyond_described(access) {
        text.push_str("\n\n");
        text.push_str(&beyond);
    }
    Some(text)
}

// ── Searching ─────────────────────────────────────────────────────────────────

/// What [`SEARCH_TOOL`] is for and what comes back. A match is something
/// found and not something to do, so the description says how each kind is
/// used and leaves the choosing to the task: a tool the request carries whole
/// is called as the orientation says, and a skill is loaded on the terms the
/// list of skills gives.
///
/// The search is of use to a session that has neither [`HELP_TOOL`] nor
/// [`CALL_TOOL`], whose tools are all listed with its request and whose
/// skills are too many to list. So the description names no list by its
/// heading, since that session's list is not "More tools and skills", and
/// its last two sentences each go where the session lacks a tool they send
/// it to: [`SEARCH_READS_AND_CALLS`] and [`SEARCH_LOADS_SKILLS`].
pub const SEARCH_DESCRIPTION: &str = "\
Find tools and skills by what they do. It searches every tool and skill this \
session may use now, including any that a list you were given leaves out and \
any that came after that list. Returns `matches`, best first, each with its \
`kind` (`tool` or `skill`), its `name` and a short `description`. A search \
runs nothing. A tool it finds that is listed with this request is called by \
name. Any other tool it finds is read up with `tool_help` and called with \
`tool_call`. Where a skill it finds fits the task and you do not already \
have its instructions, `skill_activate` with its name loads them.";

/// The stretch of [`SEARCH_DESCRIPTION`] about [`HELP_TOOL`] and
/// [`CALL_TOOL`], with the space before it. It goes where the request
/// carries either without the other, or neither: every tool such a session
/// has is listed with its request.
pub const SEARCH_READS_AND_CALLS: &str = " Any other tool it finds is read up with `tool_help` \
and called with `tool_call`.";

/// The stretch of [`SEARCH_DESCRIPTION`] about `skill_activate`, with the
/// space before it.
pub const SEARCH_LOADS_SKILLS: &str = " Where a skill it finds fits the task and you do not \
already have its instructions, `skill_activate` with its name loads them.";

/// The arguments of [`SEARCH_TOOL`]. A query is plain words, so the search
/// has to match them against names and descriptions in any order.
pub fn search_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": {
                "type": "string",
                "description": "A few plain words for the job to be done, or part of a name."
            },
            "kind": {
                "type": "string",
                "enum": [Kind::Tool.name(), Kind::Skill.name()],
                "description": "Search tools alone or skills alone. Leave out to search both."
            }
        },
        "required": ["query"],
        "additionalProperties": false
    })
}

/// The `note` of a search that matched nothing, where `kind` is the one
/// kind the search was held to, if it was. It ends the looking after one
/// more try, so that a model neither gives up on the first wording nor goes
/// on searching. It speaks of what the search found and not of what the
/// session has: words that match nothing do not show that nothing does the
/// job, and a search of one kind shows nothing of the other, so a model is
/// left to say that it found none and not that the work cannot be done.
pub fn no_matches(query: &str, kind: Option<Kind>) -> String {
    let (nothing, widen, none) = match kind {
        None => ("Nothing", "", "no tool or skill"),
        Some(Kind::Tool) => (
            "No tool",
            ", or leave out `kind` to search skills as well",
            "no tool",
        ),
        Some(Kind::Skill) => (
            "No skill",
            ", or leave out `kind` to search tools as well",
            "no skill",
        ),
    };
    format!(
        "{nothing} matched \"{query}\". Try once more with other words for the job, or fewer \
         of them{widen}. If that finds nothing either, stop searching: go on with the tools \
         you have, or say that you found {none} for it."
    )
}

/// The `more` of a search that matched more than it shows.
pub fn more_matches(count: usize) -> String {
    format!("{count} more matched and are not shown. Add a word to narrow the search.")
}

// ── Reading up on a tool ──────────────────────────────────────────────────────

/// What [`HELP_TOOL`] is for and what comes back.
pub const HELP_DESCRIPTION: &str = "\
Read how to use a tool that is not listed with this request. Returns its \
full `description` and its `arguments_schema`, the JSON Schema of its \
arguments. Reading runs nothing. A tool that does several jobs answers with \
an overview first, naming its `operations`: ask again with `operation` set \
to one of them for the arguments of that one. Then call the tool with \
`tool_call`.";

/// The arguments of [`HELP_TOOL`]. A name is asked for as the list and the
/// search give it, and the list is named, so that a session whose program
/// shows its own tools under longer names is pointed at the form these take.
pub fn help_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "tool": {
                "type": "string",
                "description": format!("The tool's name, as \"{LISTING_LABEL}\" or `tool_search` gives it.")
            },
            "operation": {
                "type": "string",
                "description": "One name from the tool's overview, for the description and arguments of that operation alone."
            },
            "whole": {
                "type": "boolean",
                "description": "True for the tool's whole definition, every operation at once. It is the longest answer, so ask for it only where the work needs several operations."
            }
        },
        "required": ["tool"],
        "additionalProperties": false
    })
}

/// The `next` of an overview: how to get from it to something callable.
pub const OVERVIEW_NEXT: &str = "This is an overview. For the arguments of one operation, call \
`tool_help` again with `operation` set to its name.";

// ── Calling a tool by name ────────────────────────────────────────────────────

/// What [`CALL_TOOL`] is for. The last sentence ties the call to what the
/// orientation says of every call, so that a hold or a refusal is read as
/// the named tool's and not as a fault in the way the call was made.
pub const CALL_DESCRIPTION: &str = "\
Call a tool that is not listed with this request. Name the tool in `tool` \
and give its own arguments in `arguments`, as `tool_help` describes them. \
The result is that tool's own result. The call counts as a call of the \
named tool: it can wait for the operator's approval or be refused exactly as \
it would if the tool were listed with this request.";

/// The arguments of [`CALL_TOOL`]: one tool, and that tool's arguments.
pub fn call_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "tool": {
                "type": "string",
                "description": format!("The name of the one tool to call, as \"{LISTING_LABEL}\", `tool_search` or `tool_help` gives it.")
            },
            "arguments": {
                "type": "object",
                "description": "The named tool's own arguments, as a JSON object that fits the `arguments_schema` from `tool_help`. `{}` where it takes none."
            }
        },
        "required": ["tool", "arguments"],
        "additionalProperties": false
    })
}

/// For a call that names no tool, or names [`CALL_TOOL`] itself.
pub const CALL_NEEDS_TOOL: &str = "Nothing ran, because `tool` does not name a tool to call. Put \
the tool's name in `tool` and that tool's own arguments in `arguments`, then call again.";

/// For a call whose `arguments` cannot be read as a JSON object: text that
/// is not JSON, a list, a number. Arguments left out are `{}`, and text that
/// holds a JSON object is that object, so neither needs this.
pub fn arguments_unreadable(tool: &str) -> String {
    format!(
        "Nothing ran, because `arguments` is not a JSON object. Give the arguments of \
         `{tool}` as an object, written between braces and not as text in quotes, or `{{}}` \
         where it takes none, then call again."
    )
}

/// For a call the named tool turned down for its arguments, where the call
/// came through [`CALL_TOOL`]: said after the tool's own message, which
/// keeps the tool's name.
pub fn arguments_are_in_help(tool: &str) -> String {
    format!("`tool_help` with the tool `{tool}` gives the arguments it takes.")
}

// ── Names that are not a tool's ───────────────────────────────────────────────

/// For a name that is not a tool the session may use, in [`HELP_TOOL`] or
/// [`CALL_TOOL`]. `close` holds the names nearest to it, nearest first, and
/// may be empty. A tool the session can neither have nor ask for reads the
/// same as one that does not exist.
pub fn no_such_tool(name: &str, close: &[&str]) -> String {
    let close = if close.is_empty() {
        String::new()
    } else {
        format!(" Names close to it: {}.", ticked(close))
    };
    format!(
        "No tool named `{name}` is among the tools you can use.{close} Check the name against \
         \"{LISTING_LABEL}\", or find the tool with `tool_search`."
    )
}

/// For a name that is a skill's and no tool's, in [`HELP_TOOL`] or
/// [`CALL_TOOL`]. Where a tool and a skill share the name, the tool is
/// meant and nothing is said.
pub fn skill_is_no_tool(name: &str) -> String {
    format!(
        "`{name}` is a skill and not a tool, so it has no arguments to read or call. \
         `skill_activate` with the name `{name}` loads its instructions."
    )
}

/// For an `operation` the tool does not have. `operations` holds the ones
/// it has, as the overview names them.
pub fn no_such_operation(tool: &str, operation: &str, operations: &[&str]) -> String {
    format!(
        "`{tool}` has no operation `{operation}`. Its operations are: {}. Ask again with one \
         of those, or leave `operation` out for the overview.",
        ticked(operations)
    )
}

// ── Reading the list of skills through `skill_activate` ───────────────────────

/// The paragraph `skill_activate`'s description ends with, with the break
/// before it: the call that lists the session's skills and loads none.
///
/// A session whose list of skills is shortened has to reach the rest
/// whatever else it was given, and one let use `skill_activate` by name is
/// let use nothing new under another name. So the pages come from the tool
/// every such session has, and they hold what the list in its opening would
/// have shown had there been room: names and triggers, in that list's
/// order, with no words to match and nothing loaded. They are also where
/// such a session reads the trigger of a skill its list had room to name
/// and not to describe, which it could otherwise learn only by loading the
/// skill. Every session with `skill_activate` reads the paragraph, so it
/// names no other tool.
pub const SKILL_ACTIVATE_LISTS: &str = "\n\n\
With `list_from` in place of `name`, the call loads nothing and returns a \
page of the skills this session can load: `skills`, each with its `name` and \
a `description` of what it is for; `remaining`, how many come after the \
page; and `next`, the arguments of the call for the page after it, which the \
last page leaves out. It is for the skills that a list you were given \
leaves out or names without saying what they are for.";

/// The arguments of `skill_activate`: the name of the skill to load, or the
/// position to list skills from. Neither is required by the schema, since a
/// call gives exactly one, which [`SKILL_NAME_AND_LIST`] and
/// [`SKILL_NEEDS_NAME`] say where it gives both or neither. A model that
/// fills every argument sends an empty `name` or a `list_from` of 0 for the
/// one it does not mean, so those count as not given.
pub fn skill_activate_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "description": "The skill's name as this session lists or finds it, without a slash.",
                "pattern": "^[a-z0-9-]+$"
            },
            "list_from": {
                "type": "integer",
                "minimum": 1,
                "description": "Give this in place of `name` to list skills and load none. It is the position, counting from 1, of the first skill to return in this session's list of skills."
            }
        },
        "additionalProperties": false
    })
}

/// For a call of `skill_activate` that gives a name and a position.
pub const SKILL_NAME_AND_LIST: &str = "Nothing was loaded or listed, because the call gave both \
`name` and `list_from`. Give `name` alone to load that skill, or `list_from` alone to list \
skills, then call again.";

/// For a call of `skill_activate` that gives neither a name nor a position.
pub const SKILL_NEEDS_NAME: &str = "Nothing was loaded, because the call gave no `name`. Put \
the skill's name in `name` and call again. To read the skills this session can load, give \
`list_from` in its place, starting at 1.";

/// For a call of `skill_activate` with no name whose `list_from` is given
/// and is not a whole number from 1.
pub const LIST_FROM_IS_A_POSITION: &str = "Nothing was listed, because `list_from` is not a \
whole number from 1. It is the position of the first skill to return: 1 for the start of the \
list, or the number that a list of skills or the `next` of an earlier page gave. Call again \
with that number.";

/// For a name in `skill_activate` that is no skill the session can load.
/// `close` holds the names nearest to it, nearest first, and may be empty. A
/// skill the session cannot load reads the same as one that does not exist.
/// The way to the right name is the tool's own, so the message stands
/// whatever else the session has.
pub fn no_such_skill(name: &str, close: &[&str]) -> String {
    let close = if close.is_empty() {
        String::new()
    } else {
        format!(" Names close to it: {}.", ticked(close))
    };
    format!(
        "No skill named `{name}` is among the skills this session can load.{close} Check the \
         name against the list of skills you were given, or read that list from the start \
         with `list_from` set to 1 in place of `name`."
    )
}

fn ticked(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever the list had room for, a model can tell from it what it may
    /// use: every entry it was given is there, by name and with what it is
    /// for where that was given, and what it leaves out is counted. Each
    /// count goes with its own kind, and a kind the list had room for none
    /// of still has its count, since the count is then all that tells a
    /// model there is more to find. A kind with nothing to list sends a
    /// model to no tool for it, so a session that cannot load a skill,
    /// whose list holds none, is not told to load one. With nothing of
    /// either kind there is no list.
    #[test]
    fn the_list_names_what_it_holds_and_counts_what_it_leaves_out() {
        assert_eq!(listing(&Listed::default(), &Listed::default()), None);

        let tools = Listed {
            described: &[("schedule", "Create and manage standing schedules.")],
            named: &["model_list", "plugin_package"],
            omitted: 12,
        };
        let skills = Listed {
            described: &[("release-notes", "drafting release notes for a tagged build")],
            omitted: 37,
            ..Listed::default()
        };
        let text = listing(&tools, &skills).unwrap();
        for said in [
            "schedule",
            "Create and manage standing schedules.",
            "model_list",
            "plugin_package",
            "12",
            "release-notes",
            "drafting release notes for a tagged build",
            "37",
        ] {
            assert!(text.contains(said), "{said}: {text}");
        }

        let tools_alone = listing(&tools, &Listed::default()).unwrap();
        assert!(tools_alone.contains("12"), "{tools_alone}");
        assert!(!tools_alone.contains("37"), "{tools_alone}");
        assert!(!tools_alone.contains("skill_activate"), "{tools_alone}");
        let skills_alone = listing(&Listed::default(), &skills).unwrap();
        assert!(skills_alone.contains("37"), "{skills_alone}");
        assert!(!skills_alone.contains("12"), "{skills_alone}");
        assert!(!skills_alone.contains(CALL_TOOL), "{skills_alone}");

        let counted_alone = Listed {
            omitted: 64,
            ..Listed::default()
        };
        for text in [
            listing(&counted_alone, &Listed::default()),
            listing(&Listed::default(), &counted_alone),
            listing(&counted_alone, &skills),
            listing(&tools, &counted_alone),
        ] {
            let text = text.expect("a count alone is something to list");
            assert!(text.contains("64"), "{text}");
        }
    }

    /// A search that matched nothing is answered for the search that was
    /// made: the note gives the words searched for, and a search held to
    /// tools, one held to skills and one of both each read differently,
    /// since what a search of one kind missed says nothing of the other.
    #[test]
    fn a_search_that_matched_nothing_is_answered_for_the_kind_it_was_held_to() {
        let notes = [None, Some(Kind::Tool), Some(Kind::Skill)].map(|kind| {
            let note = no_matches("send a fax", kind);
            assert!(note.contains("send a fax"), "{note}");
            note
        });
        assert_ne!(notes[0], notes[1]);
        assert_ne!(notes[0], notes[2]);
        assert_ne!(notes[1], notes[2]);
    }

    /// The description of the search loses its stretch on loading a skill
    /// where the session cannot load one, and its stretch on reading up and
    /// calling where the session lacks the tools for that. Each stretch has
    /// to be in the description to be taken out, and what is left has to
    /// send a model to no tool that such a session lacks. A session with
    /// the search alone is left a description that names no other tool.
    #[test]
    fn the_search_description_sends_a_session_only_to_tools_it_has() {
        assert!(SEARCH_DESCRIPTION.contains(SEARCH_LOADS_SKILLS));
        assert!(SEARCH_DESCRIPTION.contains(SEARCH_READS_AND_CALLS));

        let cannot_load = SEARCH_DESCRIPTION.replacen(SEARCH_LOADS_SKILLS, "", 1);
        assert!(!cannot_load.contains("skill_activate"), "{cannot_load}");

        let tools_whole = SEARCH_DESCRIPTION.replacen(SEARCH_READS_AND_CALLS, "", 1);
        assert!(tools_whole.contains("skill_activate"), "{tools_whole}");
        for lacked in [HELP_TOOL, CALL_TOOL, LISTING_LABEL] {
            assert!(!tools_whole.contains(lacked), "{lacked}: {tools_whole}");
        }

        let search_alone = tools_whole.replacen(SEARCH_LOADS_SKILLS, "", 1);
        for lacked in [HELP_TOOL, CALL_TOOL, "skill_activate"] {
            assert!(!search_alone.contains(lacked), "{lacked}: {search_alone}");
        }
    }

    /// A session sent its tools whole and more skills than fit is told how
    /// many its list leaves out. One that loads skills itself is also told
    /// what gives the purpose of every skill the list does not describe,
    /// and only with a tool it has: the search where it has that, and
    /// otherwise the pages of `skill_activate`, from the first skill the
    /// list does not describe, so that a skill named alone need not be
    /// loaded to learn what it is for. One that cannot load a skill is
    /// sent to no tool at all.
    #[test]
    fn a_shortened_skill_list_sends_a_session_after_the_rest_with_what_it_has() {
        let skills = Listed {
            described: &[
                ("release-notes", "drafting release notes for a tagged build"),
                ("stock-take", "counting what the warehouse holds"),
            ],
            named: &["tax-return"],
            omitted: 317,
        };
        let text = |skills: &Listed<'_>, access| skill_listing(skills, access).unwrap();
        let gives_position = |text: &str, position: &str| {
            text.contains("list_from")
                && text
                    .split(|c: char| !c.is_ascii_digit())
                    .any(|n| n == position)
        };

        let searches = text(&skills, SkillAccess::LoadsAndSearches);
        let pages = text(&skills, SkillAccess::Loads);
        let operator = text(&skills, SkillAccess::OperatorLoads);
        for text in [&searches, &pages, &operator] {
            for said in ["release-notes", "stock-take", "tax-return", "317"] {
                assert!(text.contains(said), "{said}: {text}");
            }
            for lacked in [HELP_TOOL, CALL_TOOL] {
                assert!(!text.contains(lacked), "{lacked}: {text}");
            }
        }
        assert!(searches.contains(SEARCH_TOOL), "{searches}");
        assert!(searches.contains("skill_activate"), "{searches}");
        assert!(!searches.contains("list_from"), "{searches}");

        assert!(!pages.contains(SEARCH_TOOL), "{pages}");
        assert!(gives_position(&pages, "3"), "{pages}");

        assert!(!operator.contains(SEARCH_TOOL), "{operator}");
        assert!(!operator.contains("skill_activate"), "{operator}");
        assert!(!operator.contains("list_from"), "{operator}");

        // With room for none, the count is all the list holds, and the
        // pages start at the first skill.
        let counted_alone = Listed {
            omitted: 320,
            ..Listed::default()
        };
        let pages = text(&counted_alone, SkillAccess::Loads);
        assert!(pages.contains("320"), "{pages}");
        assert!(gives_position(&pages, "1"), "{pages}");

        // With room for every name and not every trigger, nothing is left
        // out, and a session that loads skills is still sent to what says
        // what the named ones are for.
        let all_named = Listed {
            omitted: 0,
            ..skills
        };
        let searches = text(&all_named, SkillAccess::LoadsAndSearches);
        assert!(searches.contains(SEARCH_TOOL), "{searches}");
        let pages = text(&all_named, SkillAccess::Loads);
        assert!(gives_position(&pages, "3"), "{pages}");
        let operator = text(&all_named, SkillAccess::OperatorLoads);
        assert!(!operator.contains("list_from"), "{operator}");

        // With every skill described, no session is sent after anything.
        let whole = Listed {
            named: &[],
            ..all_named
        };
        for access in [
            SkillAccess::LoadsAndSearches,
            SkillAccess::Loads,
            SkillAccess::OperatorLoads,
        ] {
            let text = text(&whole, access);
            assert!(!text.contains(SEARCH_TOOL), "{text}");
            assert!(!text.contains("list_from"), "{text}");
        }
        assert_eq!(skill_listing(&Listed::default(), SkillAccess::Loads), None);
    }

    /// Every session that can load a skill reads what `skill_activate` says
    /// of listing them, and any of them may lack the search, the help and
    /// the call by name. So neither the paragraph, the arguments nor a
    /// mistake's message sends a model to one of those, and a wrong name is
    /// answered with the names near it and the way to read the list.
    #[test]
    fn listing_skills_through_skill_activate_names_no_tool_a_session_may_lack() {
        let wrong_name = no_such_skill("relese-notes", &["release-notes"]);
        assert!(wrong_name.contains("relese-notes"), "{wrong_name}");
        assert!(wrong_name.contains("release-notes"), "{wrong_name}");
        assert!(wrong_name.contains("list_from"), "{wrong_name}");

        let parameters = skill_activate_parameters().to_string();
        for text in [
            SKILL_ACTIVATE_LISTS,
            SKILL_NAME_AND_LIST,
            SKILL_NEEDS_NAME,
            LIST_FROM_IS_A_POSITION,
            wrong_name.as_str(),
            no_such_skill("fax", &[]).as_str(),
            parameters.as_str(),
        ] {
            for lacked in [SEARCH_TOOL, HELP_TOOL, CALL_TOOL] {
                assert!(!text.contains(lacked), "{lacked}: {text}");
            }
        }
    }
}
