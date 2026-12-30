//! What a model reads of the two tools it looks things up with:
//! `knowledge_search` finds what the session's knowledge base holds, and
//! `reference_read` reads text Swage keeps for the session, which is its own
//! documentation, attached reference material and a tool result that the
//! conversation's history shows shortened. `file_read` goes on reading files.
//!
//! This module holds their text and nothing else. [`definition`] gives a
//! tool's description and parameters for an agent that holds a given set of
//! grants, so that the agent is told of no operation or argument it cannot
//! use, and the functions after it give what a result or a refusal says, by
//! the same grants. A grant is one of the five names a person's rules
//! already use ([`Grant`]).
//!
//! # What the text takes the tools to do
//!
//! The grant a call needs can be read from its arguments, before anything it
//! names is opened:
//!
//! | Tool | Arguments | Grant |
//! |---|---|---|
//! | `knowledge_search` | `search_in` `cards`, with a `query` or without | `knowledge_orient` |
//! | | neither `query` nor `search_in` | `knowledge_orient` |
//! | | `query`, and `search_in` left out or `evidence` | `knowledge_search` |
//! | `reference_read` | no `reference` | `docs_read` |
//! | | `reference` that starts `tool_call:` | `tool_result_read` |
//! | | `reference` that is a UUID | `material_read` |
//! | | any other `reference` | `docs_read` |
//!
//! `search_in` `evidence` with no `query` names nothing to look for and is
//! refused ([`EVIDENCE_NEEDS_A_QUERY`]). A call with no `query` is the
//! overview: the newest cards, up to `limit`. An agent that holds only
//! `knowledge_orient` is given `search_in` as a required argument with the
//! one value `cards`, so that the same arguments select the same operation
//! whatever the caller holds: a `query` it sent alone would be a search of
//! the evidence. Its schema therefore refuses a call with neither argument,
//! which the table makes the overview, and its guidance names `search_in`
//! wherever it says to leave the `query` out. An agent that holds only
//! `knowledge_search` is given no `search_in` and a required `query`.
//!
//! A document's name is never a UUID and never starts `tool_call:`, so the
//! three kinds of reference cannot be taken for one another. A reference
//! that starts `tool_call:` is a stored result's whether or not it is whole,
//! so that a damaged one is answered with [`RESULT_REFERENCE_NOT_WHOLE`]
//! and not as an unknown document.
//!
//! # What the results have to carry
//!
//! The text names these fields, so a result that lacks one leaves the model
//! without what it was told to look for:
//!
//! - **An evidence search**: `results`, each with `observation_id`,
//!   `version`, `source`, `retrieved_at`, `passage` and `citable`, which no
//!   result has today. `citable` is false where the passage's text was
//!   supplied by the agent that recorded the source and true where Swage
//!   derived it from the source it retained, which is what `knowledge_cite`
//!   already decides by. Then `guidance` ([`evidence_guidance`]), left out
//!   where that gives nothing.
//! - **The overview and a card search**: `cards`, each with `card_id`,
//!   `title`, `content`, `authored_by`, `observation_ids` and `created_at`,
//!   and `guidance` ([`cards_guidance`]). No result holds both `results` and
//!   `cards`.
//! - **The listing of documents**: `documents`, each with `name`, `title`
//!   and `description`.
//! - **A read**: `output`. Where the text goes on past it, `total_bytes`
//!   and `follow_up`, a call of `reference_read` whose arguments are the
//!   same `reference`, the `offset_bytes` at which the next part starts and
//!   the `max_output_bytes` the caller asked for, if it asked. The last
//!   part has no `follow_up`. Beside these a document has its `name` and
//!   `title`, a material its `id`, `title` and `mime_type`, and a stored
//!   result its `reference`, `tool` and `status`.
//!
//! # A result that is continued
//!
//! [`definition`] and the passages on cut output in `shell`, the two
//! looking shells and `python_execute` all tell a model one thing: make the
//! call the result gives, as it is given, and work out no place to read
//! from. That holds only where:
//!
//! - every part's result carries the call for the next part, until the last,
//!   which carries none. Where another tool stands in for the one a
//!   continuation named, as a shell does for `file_read` with a `tail` and
//!   `head` command, the stand-in's result has to carry the next call too,
//!   or a model is left moving a byte offset on by hand, which the passages
//!   no longer teach;
//! - the call that continues a shell stream starts where the shown beginning
//!   stops, since the result has already shown the beginning and the end;
//! - a continuation is left out where no tool the agent holds would run it,
//!   which the passages call "no such call";
//! - a result names a kept file only where the output was saved, since the
//!   passages promise the file no further than that.
//!
//! [`edit_text_not_found`], [`edit_section_changed`] and
//! [`edit_heading_not_found`] are what `file_edit` says of an edit that
//! could not be placed. Each takes the tool that would show the agent the
//! file as it now stands, chosen by whoever knows what the agent holds and
//! where the file is.

use serde_json::{Map, Value, json};

/// A name a person's rules allow, deny or ask about, and what holding it
/// lets an agent look up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant {
    /// `knowledge_search`: search the evidence of the knowledge base.
    Evidence,
    /// `knowledge_orient`: see and search the cards written about it.
    Cards,
    /// `docs_read`: list and read Swage's own documents.
    Documents,
    /// `material_read`: read reference material attached to the session or
    /// its topic.
    Materials,
    /// `tool_result_read`: read a stored tool result of the conversation.
    Results,
}

impl Grant {
    pub const ALL: [Grant; 5] = [
        Grant::Evidence,
        Grant::Cards,
        Grant::Documents,
        Grant::Materials,
        Grant::Results,
    ];

    /// The name rules use for the grant.
    pub const fn name(self) -> &'static str {
        match self {
            Grant::Evidence => "knowledge_search",
            Grant::Cards => "knowledge_orient",
            Grant::Documents => "docs_read",
            Grant::Materials => "material_read",
            Grant::Results => "tool_result_read",
        }
    }

    pub fn named(name: &str) -> Option<Grant> {
        Grant::ALL.into_iter().find(|grant| grant.name() == name)
    }
}

pub const KNOWLEDGE_SEARCH: &str = "knowledge_search";
pub const REFERENCE_READ: &str = "reference_read";

/// The stretch of [`KNOWLEDGE_SEARCH`]'s description that is only about
/// `knowledge_cite`, as `Tool::about_other_tools` takes it.
pub const SEARCH_ABOUT_CITE: &str = " To cite a passage, pass those two to `knowledge_cite` \
     with a quote copied exactly from it.";

/// The stretch of [`REFERENCE_READ`]'s description that is only about
/// `file_read`.
pub const READ_ABOUT_FILE_READ: &str = " A file is read with `file_read`, not with this.";

/// The description and parameters of `tool` for an agent that holds `held`,
/// or nothing where it holds no part of the tool.
pub fn definition(tool: &str, held: &[Grant]) -> Option<(String, Value)> {
    let has = |grant: Grant| held.contains(&grant);
    match tool {
        KNOWLEDGE_SEARCH => (has(Grant::Evidence) || has(Grant::Cards)).then(|| search(&has)),
        REFERENCE_READ => (has(Grant::Documents) || has(Grant::Materials) || has(Grant::Results))
            .then(|| read(&has)),
        _ => None,
    }
}

fn object(properties: Map<String, Value>, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

// ── knowledge_search ─────────────────────────────────────────────────────────

fn search(has: &dyn Fn(Grant) -> bool) -> (String, Value) {
    let (evidence, cards) = (has(Grant::Evidence), has(Grant::Cards));
    let mut text = String::from(match (evidence, cards) {
        (true, true) => "Search this session's knowledge base, or get an overview of it.",
        (true, false) => "Search this session's knowledge base for evidence.",
        _ => "See the cards that signpost this session's knowledge base.",
    });
    text.push_str(
        " The knowledge base is material gathered from outside sources for the session's \
         topic, or the general knowledge base when no topic is selected. What the person \
         has told you about themselves or the topic is memory, and is not kept here.",
    );
    if evidence {
        text.push_str(
            "\n\nGive a `query` to find evidence: passages of the gathered material that \
             match it, best first. Each result has the `passage`, the `source` it came \
             from, when it was retrieved, and the `observation_id` and `version` that \
             identify the text it was found in.",
        );
        text.push_str(SEARCH_ABOUT_CITE);
        text.push_str(
            " `citable` is false for text that an agent supplied when it recorded a \
             source. Such a passage can be found and can never support a citation: only \
             text Swage took from a source it retained can. A search that finds nothing \
             means that no gathered passage holds any of the words: the material may be \
             here in other words or may not have been gathered, and neither says that it \
             does not exist.",
        );
    }
    if cards {
        text.push_str(if evidence {
            "\n\nCall with no `query` for an overview, which helps when you do not yet \
             know what the knowledge base covers or which words it uses. It returns the \
             newest cards: short signposts that agents have written from the evidence, \
             each saying what part of the knowledge base it covers and which words find \
             it. To search the cards, give a `query` with `search_in` `cards`. A result \
             holds passages or cards, never both. A card points the way and is not \
             evidence: nothing can be cited from one, and a search for evidence needs no \
             card first."
        } else {
            "\n\nA card is a short signpost that an agent has written from the gathered \
             material, saying what part of the knowledge base it covers and which words \
             it uses. Call with `search_in` `cards` alone for an overview, which returns \
             the newest cards, and add a `query` to search them. A card points the way \
             and is not evidence: nothing can be quoted or cited from one as a source."
        });
    }

    let mut properties = Map::new();
    properties.insert(
        "query".into(),
        json!({
            "type": "string",
            "description": match (evidence, cards) {
                (true, true) => "Words to find. A passage returned holds every word, in any order, or, where no passage holds them all, at least one of them. Omit for the overview.",
                (true, false) => "Words to find. A passage returned holds every word, in any order, or, where no passage holds them all, at least one of them.",
                _ => "Words to find in the cards. Omit for the overview.",
            }
        }),
    );
    if cards {
        properties.insert(
            "search_in".into(),
            if evidence {
                json!({
                    "type": "string",
                    "enum": ["evidence", "cards"],
                    "description": "What a `query` searches: `evidence`, the gathered material, which is also what it searches when this is left out, or `cards`, the signposts written about it."
                })
            } else {
                json!({
                    "type": "string",
                    "enum": ["cards"],
                    "description": "Always `cards`: the cards are the part of the knowledge base this session looks at."
                })
            },
        );
    }
    properties.insert(
        "limit".into(),
        json!({
            "type": "integer",
            "minimum": 1,
            "maximum": 50,
            "description": match (evidence, cards) {
                (true, true) => "Most passages or cards to return. Omit for 10 passages or 20 cards.",
                (true, false) => "Most passages to return. Omit for 10.",
                _ => "Most cards to return. Omit for 20.",
            }
        }),
    );
    let required: &[&str] = match (evidence, cards) {
        (true, true) => &[],
        (true, false) => &["query"],
        _ => &["search_in"],
    };
    (text, object(properties, required))
}

/// The `guidance` of an evidence search, or nothing where the results speak
/// for themselves. `found` is whether any passage came back, `all_citable`
/// whether every one of them has `citable` true, and `cites` whether the
/// agent is told of `knowledge_cite`.
pub fn evidence_guidance(
    held: &[Grant],
    found: bool,
    all_citable: bool,
    cites: bool,
) -> Option<String> {
    if !found {
        let mut text = String::from(
            "No passage gathered into this knowledge base holds any of those words. The \
             material may be here in other words, or may not have been gathered, and \
             neither says that it does not exist.",
        );
        if held.contains(&Grant::Cards) {
            text.push_str(
                " A call with no `query` returns the newest cards, which signpost some of \
                 what it holds and the words that find it.",
            );
        }
        return Some(text);
    }
    let mut text = String::new();
    if cites {
        text.push_str(
            "To cite a passage, pass its `observation_id` and `version` to \
             `knowledge_cite` with a quote copied exactly from it.",
        );
    }
    if !all_citable {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(
            "A passage whose `citable` is false is text an agent supplied when it \
             recorded the source, not the source's own words",
        );
        text.push_str(if cites {
            ", and `knowledge_cite` refuses it."
        } else {
            "."
        });
    }
    (!text.is_empty()).then_some(text)
}

/// The `guidance` of the overview or of a card search. `searched` is whether
/// the call gave a `query`, and `found` whether any card came back.
pub fn cards_guidance(held: &[Grant], searched: bool, found: bool) -> String {
    let evidence = held.contains(&Grant::Evidence);
    let text = match (found, searched, evidence) {
        (true, _, true) => {
            "Cards are signposts written by agents, not evidence. To find the passages \
             themselves, search with a `query` and no `search_in`."
        }
        (true, _, false) => {
            "Cards are signposts written by agents, not evidence: quote nothing from one \
             as a source."
        }
        (false, true, true) => {
            "No card matches. Cards cover only what an agent chose to signpost, so this \
             says nothing of the evidence: search it with a `query` and no `search_in`."
        }
        (false, true, false) => {
            "No card matches. `search_in` `cards` with no `query` returns the newest \
             cards there are."
        }
        (false, false, true) => {
            "No card has been written for this knowledge base, which says nothing of \
             what evidence it holds: search it with a `query`."
        }
        (false, false, false) => {
            "No card has been written for this knowledge base, which says nothing of \
             what has been gathered into it."
        }
    };
    text.to_owned()
}

/// The refusal of `search_in` `evidence` with no `query`.
pub const EVIDENCE_NEEDS_A_QUERY: &str =
    "A search of the evidence needs a `query`: the words to find.";

/// The refusal of a call that asks for the part of `knowledge_search` the
/// agent does not hold, for an agent that holds the other part.
pub fn search_not_offered(held: &[Grant]) -> &'static str {
    if held.contains(&Grant::Evidence) {
        "This session searches the evidence of its knowledge base and has no view of its \
         cards. Give a `query`, and leave `search_in` out."
    } else {
        "This session sees the cards of its knowledge base and cannot search its \
         evidence. Give `search_in` `cards`, with a `query` to search the cards or \
         without one for the overview."
    }
}

// ── reference_read ───────────────────────────────────────────────────────────

fn read(has: &dyn Fn(Grant) -> bool) -> (String, Value) {
    let (documents, materials, results) = (
        has(Grant::Documents),
        has(Grant::Materials),
        has(Grant::Results),
    );
    let mut kinds = Vec::new();
    if documents {
        kinds.push("one of Swage's own documents");
    }
    if materials {
        kinds.push("a reference material attached to this session or its topic");
    }
    if results {
        kinds.push("an earlier tool result that this conversation's history shows shortened");
    }
    let mut text = format!(
        "Read text that Swage keeps for this session, by the reference it is shown with: {}.",
        in_a_sentence(&kinds, "or")
    );
    if documents {
        text.push_str(
            "\n\nSwage's documents say how its sessions, topics, agents, permissions, \
             tools and workflows behave on this installation, which knowledge of other \
             systems does not. Call with no `reference` to list them, each with its \
             `name`, its `title` and a `description` of what it covers, and read one by \
             that `name`.",
        );
    }
    if materials {
        text.push_str(
            "\n\nA reference material is read by the id it is listed with under Reference \
             material in your context. Only material that is still attached to this \
             session or its topic can be read.",
        );
    }
    if results {
        text.push_str(
            "\n\nA shortened tool result shows its opening characters and a \
             `full_result_ref`. Pass that, copied whole, to get the result as the tool \
             returned it, with the `tool` that made it and the call's `status`. Only a \
             finished call of this conversation can be read.",
        );
    }
    text.push_str(
        "\n\nThe text comes back as `output`. Where it is too long for one result, \
         `output` is the first part, `total_bytes` is the length of the whole, and \
         `follow_up` is the call that reads the next part. When you need more of the \
         text, make that call as it is given. The last part has no `follow_up`. Reading \
         changes nothing.",
    );
    text.push_str(READ_ABOUT_FILE_READ);

    let mut forms = Vec::new();
    if documents {
        forms.push("a document's `name` from the listing");
    }
    if materials {
        forms.push("a reference material's id");
    }
    if results {
        forms.push(
            "the `full_result_ref` of a shortened tool result, all of it from \
             `tool_call:` to `:result`",
        );
    }
    let mut reference = format!(
        "What to read, copied exactly as it was shown: {}.",
        in_a_sentence(&forms, "or")
    );
    if documents {
        reference.push_str(" Omit to list the documents.");
    }
    let mut properties = Map::new();
    properties.insert(
        "reference".into(),
        json!({"type": "string", "description": reference}),
    );
    properties.insert(
        "offset_bytes".into(),
        json!({
            "type": "integer",
            "minimum": 0,
            "description": if results {
                "Where in the text to start, counted in bytes: the value a `follow_up` gives. Omit to start at the beginning, as for a shortened result, whose preview is measured in characters and gives no place to start from."
            } else {
                "Where in the text to start, counted in bytes: the value a `follow_up` gives. Omit to start at the beginning."
            }
        }),
    );
    properties.insert(
        "max_output_bytes".into(),
        json!({
            "type": "integer",
            "minimum": 1,
            "description": "Most bytes of text to return in one part. Omit for the installation's limit, which this cannot raise."
        }),
    );
    let required: &[&str] = if documents { &[] } else { &["reference"] };
    (text, object(properties, required))
}

/// `items` as a list in running prose, the last joined by `word`. Three or
/// more take a comma before it, since each item here is a clause.
fn in_a_sentence(items: &[&str], word: &str) -> String {
    match items {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [first, last] => format!("{first} {word} {last}"),
        [rest @ .., last] => format!("{}, {word} {last}", rest.join(", ")),
    }
}

/// The refusal of a `reference` that this agent's `reference_read` does not
/// read: one of a kind the agent does not hold, or of no kind at all.
pub fn reference_not_read(held: &[Grant]) -> String {
    let has = |grant: Grant| held.contains(&grant);
    let mut forms = Vec::new();
    if has(Grant::Documents) {
        forms
            .push("the `name` of one of Swage's documents, which a call with no `reference` lists");
    }
    if has(Grant::Materials) {
        forms.push("the id of a reference material listed in your context");
    }
    if has(Grant::Results) {
        forms.push("the `full_result_ref` of a shortened tool result");
    }
    format!(
        "`reference` is nothing this tool reads in this session. It takes {}, copied \
         exactly as shown.",
        in_a_sentence(&forms, "or")
    )
}

/// The refusal of a document name the listing does not have, where `names`
/// are the names it does have.
pub fn no_such_document<'a>(name: &str, names: impl IntoIterator<Item = &'a str>) -> String {
    format!(
        "No document is named {name:?}. The documents are: {}.",
        names.into_iter().collect::<Vec<_>>().join(", ")
    )
}

/// The refusal of an id that is no active material of the session or its
/// topic.
pub fn no_such_material(id: &str) -> String {
    format!(
        "No reference material with the id {id} is attached to this session or its \
         topic. The ones that are attached are listed under Reference material in your \
         context."
    )
}

/// The refusal of a `reference` that starts `tool_call:` and is not a whole
/// `full_result_ref`.
pub const RESULT_REFERENCE_NOT_WHOLE: &str = "`reference` is not a whole `full_result_ref`. \
     Copy it exactly as the shortened result shows it, from `tool_call:` to `:result`.";

/// The refusal of a `full_result_ref` that names no call of the
/// conversation, which says the same of one from another conversation.
pub const RESULT_NOT_IN_THIS_CONVERSATION: &str = "No tool result of this conversation has \
     that `full_result_ref`. A result is read back only in the conversation whose history \
     shows it.";

/// The refusal of a `full_result_ref` whose call has not finished.
pub const RESULT_NOT_FINISHED: &str =
    "That call has not finished, so it has no result to read yet.";

// ── An edit that could not be placed ─────────────────────────────────────────

/// What follows the account of a failed edit: how to see the file as it now
/// stands. `read_with` is the tool that shows it to this agent, `file_read`
/// or a shell that reads files, or nothing where the agent holds none.
/// `rewrites` is what the edit replaces, where sending it again unaltered
/// would undo what someone has written there meanwhile.
fn look_again(read_with: Option<&str>, what: &str, then: &str, rewrites: Option<&str>) -> String {
    match read_with {
        Some(tool) => {
            let mut text = format!("Read {what} with `{tool}`, then {then}.");
            if let Some(rewritten) = rewrites {
                text.push_str(&format!(
                    " Where {rewritten} has changed since you last read it, make your \
                     change to what is there now, so that nothing written since is lost."
                ));
            }
            text
        }
        None => "None of your tools shows what the file holds now, so this edit cannot be \
                 put right from here: say so, and what you were changing."
            .to_owned(),
    }
}

/// `file_edit`'s account of a `replace` whose `old_text` the file does not
/// hold.
pub fn edit_text_not_found(read_with: Option<&str>) -> String {
    format!(
        "`old_text` is not in the file as it now stands. {}",
        look_again(
            read_with,
            "the passage",
            "send the edit again with `old_text` copied from what it shows",
            Some("the passage"),
        )
    )
}

/// `file_edit`'s account of a section edit whose `old_text` is not the
/// section as the file holds it.
pub fn edit_section_changed(heading: &str, read_with: Option<&str>) -> String {
    format!(
        "`old_text` is not the section '{heading}' as the file now holds it. {}",
        look_again(
            read_with,
            "the section",
            "send the edit again with the whole of it as `old_text`",
            Some("the section"),
        )
    )
}

/// `file_edit`'s account of a section edit whose heading the file does not
/// have.
pub fn edit_heading_not_found(heading: &str, read_with: Option<&str>) -> String {
    format!(
        "The file has no heading '{heading}'. {}",
        look_again(
            read_with,
            "the file's headings",
            "give `heading` as one of them stands, without its `#` marks",
            None,
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_set_of_grants() -> impl Iterator<Item = Vec<Grant>> {
        (0u32..1 << Grant::ALL.len()).map(|bits| {
            Grant::ALL
                .into_iter()
                .enumerate()
                .filter(|(place, _)| bits & (1 << place) != 0)
                .map(|(_, grant)| grant)
                .collect()
        })
    }

    fn all_text(held: &[Grant], tool: &str) -> Option<String> {
        definition(tool, held)
            .map(|(description, parameters)| format!("{description}\n{parameters}"))
    }

    /// An agent is given a tool exactly where it holds a part of it.
    #[test]
    fn a_tool_is_defined_only_for_an_agent_that_holds_part_of_it() {
        for held in every_set_of_grants() {
            let has = |grant| held.contains(&grant);
            assert_eq!(
                definition(KNOWLEDGE_SEARCH, &held).is_some(),
                has(Grant::Evidence) || has(Grant::Cards),
                "{held:?}"
            );
            assert_eq!(
                definition(REFERENCE_READ, &held).is_some(),
                has(Grant::Documents) || has(Grant::Materials) || has(Grant::Results),
                "{held:?}"
            );
        }
    }

    /// The writer of the shipped research sweep searches evidence and is
    /// told of no cards, no overview and no way to ask for either.
    #[test]
    fn an_agent_without_the_cards_is_told_nothing_of_them() {
        for held in every_set_of_grants().filter(|held| !held.contains(&Grant::Cards)) {
            let Some((description, parameters)) = definition(KNOWLEDGE_SEARCH, &held) else {
                continue;
            };
            assert!(!description.contains("card"), "{held:?}: {description}");
            assert!(!description.contains("overview"), "{held:?}: {description}");
            assert!(parameters["properties"]["search_in"].is_null(), "{held:?}");
            assert_eq!(parameters["required"], json!(["query"]), "{held:?}");
            for found in [true, false] {
                let guidance = evidence_guidance(&held, found, false, true).unwrap_or_default();
                assert!(!guidance.contains("no `query`"), "{held:?}: {guidance}");
            }
        }
    }

    /// An agent that sees only the cards can make no call that searches
    /// evidence, and is sent to none.
    #[test]
    fn an_agent_without_the_evidence_can_only_ask_for_cards() {
        for held in every_set_of_grants().filter(|held| !held.contains(&Grant::Evidence)) {
            let Some((description, parameters)) = definition(KNOWLEDGE_SEARCH, &held) else {
                continue;
            };
            assert_eq!(
                parameters["properties"]["search_in"]["enum"],
                json!(["cards"])
            );
            assert_eq!(parameters["required"], json!(["search_in"]), "{held:?}");
            assert!(!description.contains("knowledge_cite"), "{held:?}");
            assert!(!description.contains("`passage`"), "{held:?}");
            for (searched, found) in [(true, true), (true, false), (false, true), (false, false)] {
                let guidance = cards_guidance(&held, searched, found);
                assert!(!guidance.contains("search it"), "{held:?}: {guidance}");
                assert!(!guidance.contains("no `search_in`"), "{held:?}: {guidance}");
            }
        }
    }

    /// The reader names a kind of reference only to an agent that may read
    /// that kind, and lists documents only for one that may read them.
    #[test]
    fn the_reader_names_only_the_references_an_agent_may_read() {
        for held in every_set_of_grants() {
            let Some(text) = all_text(&held, REFERENCE_READ) else {
                continue;
            };
            let has = |grant| held.contains(&grant);
            let refusal = reference_not_read(&held);
            for (grant, words) in [
                (Grant::Documents, "document"),
                (Grant::Materials, "reference material"),
                (Grant::Results, "full_result_ref"),
            ] {
                assert_eq!(text.contains(words), has(grant), "{held:?}: {words}");
                assert_eq!(refusal.contains(words), has(grant), "{held:?}: {words}");
            }
            let (_, parameters) = definition(REFERENCE_READ, &held).expect("defined");
            let required = parameters["required"].as_array().expect("required");
            assert_eq!(required.is_empty(), has(Grant::Documents), "{held:?}");
        }
    }

    /// The stretches a tool declares as being about other tools are in its
    /// description word for word, so that they can be taken out of it.
    #[test]
    fn the_stretches_about_other_tools_stand_in_the_descriptions() {
        let (search, _) = definition(KNOWLEDGE_SEARCH, &Grant::ALL).expect("defined");
        assert!(search.contains(SEARCH_ABOUT_CITE));
        for held in every_set_of_grants() {
            if let Some((read, _)) = definition(REFERENCE_READ, &held) {
                assert!(read.contains(READ_ABOUT_FILE_READ), "{held:?}");
            }
        }
    }

    /// A failed edit names a tool to look with only where the caller gave
    /// one, and never invents one.
    #[test]
    fn a_failed_edit_names_only_the_tool_it_was_given() {
        for message in [
            edit_text_not_found(None),
            edit_section_changed("Plan", None),
            edit_heading_not_found("Plan", None),
        ] {
            assert!(!message.contains("file_read"), "{message}");
            assert!(message.contains("None of your tools"), "{message}");
        }
        for message in [
            edit_text_not_found(Some("looking_shell")),
            edit_section_changed("Plan", Some("looking_shell")),
            edit_heading_not_found("Plan", Some("looking_shell")),
        ] {
            assert!(message.contains("with `looking_shell`"), "{message}");
            assert!(!message.contains("file_read"), "{message}");
        }
    }
}
