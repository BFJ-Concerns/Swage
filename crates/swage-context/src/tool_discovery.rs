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
//! # Mistakes a model can put right
//!
//! [`CALL_NEEDS_TOOL`], [`arguments_unreadable`], [`no_such_tool`],
//! [`skill_is_no_tool`] and [`no_such_operation`] are each the message of an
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

impl Listed<'_> {
    fn is_empty(&self) -> bool {
        self.described.is_empty() && self.named.is_empty() && self.omitted == 0
    }

    /// The entries as list lines: a line each, then the names alone, then
    /// how many are left out and what finds them.
    fn lines(&self) -> String {
        let mut lines: Vec<String> = self
            .described
            .iter()
            .map(|(name, description)| format!("- {name} — {description}"))
            .collect();
        if !self.named.is_empty() {
            lines.push(format!("- by name alone: {}", self.named.join(", ")));
        }
        if self.omitted > 0 {
            lines.push(if lines.is_empty() {
                format!(
                    "- {} not listed here, which `tool_search` finds",
                    self.omitted
                )
            } else {
                format!("- and {} more, which `tool_search` finds", self.omitted)
            });
        }
        lines.join("\n")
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
            tools.lines()
        ));
    }
    if !skills.is_empty() {
        groups.push(format!(
            "Skills. {}\n{}",
            crate::orientation::SKILL_LOADING,
            skills.lines()
        ));
    }
    (!groups.is_empty()).then(|| format!("## {LISTING_LABEL}\n{}", groups.join("\n\n")))
}

// ── Searching ─────────────────────────────────────────────────────────────────

/// What [`SEARCH_TOOL`] is for and what comes back. A match is something
/// found and not something to do, so the description says how each kind is
/// used and leaves the choosing to the task: a tool the request carries whole
/// is called as the orientation says, and a skill is loaded on the terms the
/// list of skills gives. The last sentence is [`SEARCH_LOADS_SKILLS`], which
/// goes where the session cannot load a skill.
pub const SEARCH_DESCRIPTION: &str = "\
Find tools and skills by what they do. It searches every tool and skill this \
session may use now, including any that the \"More tools and skills\" list \
leaves out or that came after it. Returns `matches`, best first, each with \
its `kind` (`tool` or `skill`), its `name` and a short `description`. A \
search runs nothing. To use a tool it finds: one listed with this request is \
called by name, and any other is read up with `tool_help` and called with \
`tool_call`. Where a skill it finds fits the task and you do not already \
have its instructions, `skill_activate` with its name loads them.";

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
    /// where the session cannot load one. The stretch has to be in the
    /// description to be taken out, and what is left has to send a model to
    /// no tool that such a session lacks.
    #[test]
    fn the_search_description_holds_its_stretch_on_loading_skills() {
        assert!(SEARCH_DESCRIPTION.contains(SEARCH_LOADS_SKILLS));
        let without = SEARCH_DESCRIPTION.replacen(SEARCH_LOADS_SKILLS, "", 1);
        assert!(!without.contains("skill_activate"), "{without}");
    }
}
