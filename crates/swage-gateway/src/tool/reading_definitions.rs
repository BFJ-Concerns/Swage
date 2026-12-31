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
//! What a search matches is what the text says of it, so a change to the
//! search is a change to make here too:
//!
//! - **Evidence** is matched over the whole of the text kept for a source,
//!   never over the source itself: the newest text of each observation of
//!   the topic, which Swage derived from what it retained or the recording
//!   agent supplied, leaving out an observation whose latest judgement is
//!   duplicate, superseded or stale. Those that hold every word are
//!   returned, best first. Only where none of them does are those that hold
//!   at least one returned, which is also what happens where every text that
//!   holds them all has been judged out. The result does not say which of
//!   the two searches answered.
//! - **A `passage`** is one excerpt of at most 24 words from the matched
//!   text, so it can lack words the text holds elsewhere, and each
//!   observation gives one result. Searching for a single word returns an
//!   excerpt that holds it.
//! - **Cards** are matched over `title` and `content` together and are
//!   returned only where they hold every word. No card search falls back to
//!   any word.
//! - **A word** matches as a whole word in the form given, whatever its
//!   case. Each word of a `query` is searched for as it stands, so `OR`, a
//!   leading `-` and a trailing `*` are not operators.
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
//!   `version`, `source`, `retrieved_at`, `passage` and `citable`. `citable` is false where the passage's text was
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
//!
//! [`picture_read`] and the functions after it are what `file_read` says of
//! a picture or a PDF. A picture travels beside that text, and a model that
//! is not shown it is told so by `swage_tool::result_images`.

use serde_json::{Map, Value, json};

use swage_tool::operation::Operation;

pub(super) fn full(name: &str) -> &'static (String, Value) {
    use std::sync::LazyLock;
    static SEARCH: LazyLock<(String, Value)> = LazyLock::new(|| search(&|_| true));
    static READ: LazyLock<(String, Value)> = LazyLock::new(|| read(&|_| true));
    match name {
        KNOWLEDGE_SEARCH => &SEARCH,
        REFERENCE_READ => &READ,
        _ => unreachable!("unknown reading tool"),
    }
}

pub(super) fn project(name: &str, ops: &[&Operation]) -> Option<(String, Value)> {
    let held: Vec<_> = ops
        .iter()
        .filter_map(|op| Grant::named(op.grant.name))
        .collect();
    definition(name, &held)
}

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

/// What `query` says of a word, which holds for evidence and for cards alike.
const HOW_A_WORD_MATCHES: &str = "Each matches only as a whole word in the form given, without \
     regard to capitals, so a plural or another tense is a different word. There are no \
     operators or wildcards: `OR` is a word to find like any other.";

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
            "\n\nGive a `query` to find evidence. The search reads the whole of the text \
             kept for each gathered source: what Swage took from it, or what an agent \
             supplied in recording it, either of which can be less than the source \
             holds. Sources marked as a duplicate, superseded or stale are not searched. \
             The search returns the sources whose text holds every word of the `query`, \
             in any order and any distance apart, best match first. Only where no text \
             holds every word does it return those whose text holds at least one. Each \
             result is one source: where it came from (`source`), when it was retrieved, \
             a `passage` from its text, and the `observation_id` and `version` which \
             identify that text.",
        );
        text.push_str(SEARCH_ABOUT_CITE);
        text.push_str(
            " The `passage` is a short excerpt, two dozen words at most, so it need not \
             show every word of the `query`: a missing word may be elsewhere in the \
             source's text or, where the search found no text with every word, not in \
             it at all. To see the text around one word, search for that word alone. \
             `citable` is false for text that an agent supplied when it recorded a \
             source. Such a passage can be found and can never support a citation: only \
             text Swage took from a source it retained can.",
        );
    }
    if cards {
        text.push_str(if evidence {
            "\n\nCall with neither `query` nor `search_in` for an overview, which helps \
             when you do not yet know what the knowledge base covers or which words it \
             uses. It returns the \
             newest cards: short signposts that agents have written from the evidence, \
             each saying what part of the knowledge base it covers and which words find \
             it. To search the cards, give a `query` with `search_in` `cards`. It returns \
             the cards that hold every word, and no card at all where none does. A \
             result holds passages or cards, never both. A card points the way and is \
             not evidence: nothing can be cited from one, and a search for evidence \
             needs no card first."
        } else {
            "\n\nA card is a short signpost that an agent has written from the gathered \
             material, saying what part of the knowledge base it covers and which words \
             it uses. Call with `search_in` `cards` alone for an overview, which returns \
             the newest cards, and add a `query` to search them, which returns the cards \
             that hold every word of it. A card points the way and is not evidence: \
             nothing can be quoted or cited from one as a source."
        });
    }

    let mut properties = Map::new();
    properties.insert(
        "query".into(),
        json!({
            "type": "string",
            "description": match (evidence, cards) {
                (true, true) => format!("The words to find. {HOW_A_WORD_MATCHES} Omit it and `search_in` for the overview."),
                (true, false) => format!("The words to find. {HOW_A_WORD_MATCHES}"),
                _ => format!("The words to find in the cards. {HOW_A_WORD_MATCHES} Omit for the overview."),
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
            "The text kept for the sources searched holds none of those words in the \
             form given. The material may be here in other words or in another form of \
             these, may be in a source that is left out because it was marked as a \
             duplicate, superseded or stale, or may not have been gathered, so this is \
             no sign that it does not exist.",
        );
        if held.contains(&Grant::Cards) {
            text.push_str(
                " A call with neither `query` nor `search_in` returns the newest cards, \
                 which signpost some of what it holds and the words that find it.",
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
            "No card holds all of those words in the form given. Cards cover only what \
             an agent chose to signpost, so this says nothing of the evidence: search it \
             with a `query` and no `search_in`."
        }
        (false, true, false) => {
            "No card holds all of those words in the form given. `search_in` `cards` \
             with no `query` returns the newest cards there are."
        }
        (false, false, true) => {
            "No card has been written for this knowledge base, which says nothing of \
             what evidence it holds: search it with a `query` and no `search_in`."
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

// ── A picture or a PDF read with `file_read` ─────────────────────────────────
//
// A refusal ends without a full stop: what reports it to the model adds one,
// and a closing sentence of its own.

/// What a picture is, beside the picture itself: its format, its size in
/// pixels where its header gives it, and the size of its file.
pub fn picture_read(path: &str, kind: &swage_core::ImageKind, bytes: u64) -> String {
    let format = match kind.media_type {
        "image/png" => "PNG",
        "image/jpeg" => "JPEG",
        "image/gif" => "GIF",
        _ => "WebP",
    };
    let pixels = kind
        .dimensions
        .map(|(width, height)| format!(", {width} × {height} pixels"))
        .unwrap_or_default();
    format!("{path} is a {format} picture{pixels}, {bytes} bytes.")
}

/// What follows [`picture_read`] where a copy is returned in the picture's
/// place, since no model is sent one as large. `original` is the picture as
/// its file stores it and `copy` what is returned.
///
/// The copy differs from the picture in up to three ways, and a model is
/// told of each only where it holds: fewer pixels, which lose fine detail
/// and move every position; being `turned`, where the file says the picture
/// is seen another way up than it is stored; and a single frame, where the
/// format can hold an animation.
pub fn picture_shown_smaller(
    original: &swage_core::ImageKind,
    copy: &swage_core::ImageKind,
    turned: bool,
) -> String {
    let longer = |(width, height): (u32, u32)| width.max(height);
    let shorter = |(width, height): (u32, u32)| width.min(height);
    let sizes = original.dimensions.zip(copy.dimensions);
    // A file can be too large in bytes alone, and its copy the same size in
    // pixels.
    let same_pixels =
        sizes.is_some_and(|(from, to)| longer(from) == longer(to) && shorter(from) == shorter(to));
    let frame = if matches!(original.media_type, "image/gif" | "image/webp") {
        " If the file is an animation, the copy is its first frame alone."
    } else {
        ""
    };
    let turned = if turned {
        " The copy is turned the way up the file says the picture is to be seen, which is \
         not how its pixels are stored. A program that does not apply the file's orientation \
         sees the original another way up, and a position taken from the copy holds in the \
         original only once that orientation is applied."
    } else {
        ""
    };
    if same_pixels {
        return format!(
            " The file is too large to send as it is, so the image attached is a copy of the \
             same size in pixels, saved again to take fewer bytes, which can soften only the \
             very finest detail.{frame}{turned} The original is unchanged, and the file that \
             `images` names is the copy."
        );
    }
    let size = copy
        .dimensions
        .map(|(width, height)| format!(", to {width} × {height} pixels"))
        .unwrap_or_default();
    let scale = match sizes {
        Some((from, to)) => format!(
            ": multiply by about {:.2} for the original's",
            f64::from(longer(from)) / f64::from(longer(to))
        ),
        None => ", not the original's".to_owned(),
    };
    format!(
        " It is too large to send as it is, so the image attached is a copy of the whole \
         picture made smaller{size}.{frame} Small print and fine lines that are clear in the \
         original can be blurred or lost in the copy, so small print read off the copy can \
         be wrong, and what cannot be made out in it may still be in the original. A \
         position or a length measured on the copy is in the copy's pixels{scale}.{turned} \
         A part of the original saved as a file of its own can be read for a closer look: \
         a part no larger than the copy, in pixels, is attached without being made smaller. \
         The original is unchanged, and the file that `images` names is the copy."
    )
}

/// What follows [`picture_read`] where neither the picture nor a copy is
/// returned. `most_bytes` is the largest file a copy is made of, where the
/// picture's is larger; without it a copy was tried and could not be made.
pub fn picture_not_shown(most_bytes: Option<u64>) -> String {
    let why = match most_bytes {
        Some(most_bytes) => format!(
            " The file is larger than the {} MiB that can be opened",
            most_bytes / (1024 * 1024)
        ),
        None => " It is too large to send as it is, and no smaller copy of it could be made: \
                 the file is damaged, or opening it would take more memory than is allowed"
            .to_owned(),
    };
    format!(
        "{why}. So no image is attached, and this result says what kind of file it is and \
         nothing of what the picture shows. A smaller version of the picture, or a part of \
         it, saved as a file of its own by a program that can open it, can be read."
    )
}

/// The argument that picks a part of a picture, or of one page of a PDF, to
/// look at. Each edge is a percentage of the whole as it is seen, so it can be
/// read off any copy of it whatever its size.
pub fn part_schema() -> Value {
    let edge = |from: &str, of: &str| {
        json!({
            "type": "number", "minimum": 0, "maximum": 100,
            "description": format!("Percent of the whole {of}, counted from the {from}.")
        })
    };
    json!({
        "type": "object",
        "description": "A part of a picture, or of one page of a PDF, to see closer: it comes as sharp as the file has it. Omit for the whole.",
        "properties": {
            "left": edge("left", "width"),
            "top": edge("top", "height"),
            "right": edge("left", "width"),
            "bottom": edge("top", "height")
        },
        // A small model now and then adds a key of its own beside these, and
        // means nothing by it.
        "required": ["left", "top", "right", "bottom"]
    })
}

/// What follows [`picture_read`] where the picture is attached as it is and is
/// larger than most models are shown one: whoever runs the model may make it
/// smaller on the way, and says nothing of it.
pub const PICTURE_MAY_BE_READ_SMALLER: &str = " It is attached as it is, but a picture of this \
    size can be made smaller on its way to you, so small print read off it can be wrong. Use \
    `part` to see a part of it closer.";

/// What follows [`picture_read`] where the file is broken inside. A request
/// that carries it is refused whole.
pub const PICTURE_DAMAGED: &str = " The file is damaged and cannot be opened, so no image is \
    attached, and this result says nothing of what the picture shows.";

/// What follows [`picture_read`] where the part asked for could not be cut
/// out: the picture takes more memory than is allowed, or is stored in a way
/// that cannot be opened here.
pub const PICTURE_PART_NOT_SHOWN: &str = " The part asked for could not be taken out of it, so no \
    image is attached: opening the picture would take more memory than is allowed, or it is \
    stored in a way this tool does not read.";

/// What follows [`picture_read`] where a part of the picture is returned.
/// Sizes and places are in pixels of the picture as it is seen, `whole` its
/// size, `at` where the part begins from the left and the top, and `size` the
/// part's. `shown` is the size the part is returned in, smaller than `size`
/// where the part is itself too large to be shown pixel for pixel.
pub fn picture_part_shown(
    whole: (u32, u32),
    at: (u32, u32),
    size: (u32, u32),
    shown: (u32, u32),
) -> String {
    let part = format!(
        " The image attached is a part of it, {} × {} pixels, that begins {} from the left and {} \
         from the top of the whole {} × {}",
        size.0, size.1, at.0, at.1, whole.0, whole.1
    );
    if shown == size {
        format!("{part}, as sharp as the file has it.")
    } else {
        format!(
            "{part}, made smaller to {} × {}. A smaller part comes sharper.",
            shown.0, shown.1
        )
    }
}

/// What stands above the text of a page of a PDF.
pub fn pdf_page(page: usize, has_text: bool) -> String {
    if has_text {
        format!("[Page {page}]")
    } else {
        format!("[Page {page}: no text that can be read]")
    }
}

/// What pages returned as pictures are. `no_text` is whether they came as
/// pictures because the pages the call named hold no text.
///
/// It says what the result returns, and never that a picture is attached or
/// shown: which of a result's images reach a model is settled after this is
/// written, and changes from one request to the next
/// (`swage_core::carry_result_images`). A model told that the image saved at
/// some path is not shown finds which page that is by the order of `images`
/// alone, so the text names that order.
///
/// Pages asked for as pictures are not read for text first, so it says how
/// any text they hold is read and promises none: a scan asked for again
/// without `as_pictures` comes back as a picture.
pub fn pdf_pages_drawn(first: usize, last: usize, of: usize, no_text: bool) -> String {
    let (pages, text) = if first == last {
        (
            format!("Page {first} of {of} is returned as a picture."),
            "Any text it holds is read with `as_pictures` left out.",
        )
    } else {
        (
            format!(
                "Pages {first} to {last} of {of} are returned as pictures, listed in `images` \
                 in page order."
            ),
            "Any text they hold is read with `as_pictures` left out.",
        )
    };
    if no_text {
        format!(
            "The pages asked for hold no text that can be read, so they come as pictures. \
             {pages}"
        )
    } else {
        format!("{pages} {text}")
    }
}

/// What a part of a page returned as a picture is.
pub fn pdf_page_part_drawn(page: usize, of: usize) -> String {
    format!("The part asked for of page {page} of {of} is returned as a picture.")
}

/// The refusal of a page a PDF does not have.
pub fn pdf_has_no_such_page(path: &str, page: usize, pages: usize) -> String {
    format!("{path} has no page {page}: its last page is {pages}")
}

/// The refusal of a page of a file that has none.
pub fn has_no_pages(path: &str) -> String {
    format!(
        "{path} is a text file, not a PDF, so it has no pages. Leave out `page` and \
         `as_pictures`: `start_line` and `line_count` choose a passage of it"
    )
}

/// The refusal of a page, a picture or a part of an answer that is text.
pub fn address_has_no_pages(url: &str) -> String {
    format!(
        "{url} answers with text, not a PDF or a picture, so it has no pages. Leave out `page`, \
         `as_pictures` and `part`"
    )
}

/// The refusal of a PDF that opens with a password.
pub fn pdf_locked(path: &str) -> String {
    format!(
        "{path} is a PDF that opens only with a password, which this tool has no way to \
         give, so none of it was read. A copy saved without the password can be read"
    )
}

/// The refusal of a file that says it is a PDF and cannot be read as one.
pub fn pdf_unreadable(path: &str) -> String {
    format!(
        "{path} is a PDF that could not be read: it is damaged, or made in a way this \
         tool does not read. A copy saved afresh by a program that opens it may be readable"
    )
}

/// The refusal of a PDF larger than is opened.
pub fn pdf_too_large(path: &str, bytes: u64, most_bytes: u64) -> String {
    format!(
        "{path} is a PDF of {bytes} bytes, more than the {} MiB that can be opened, \
         whichever pages are asked for. A copy holding fewer of its pages, under that size, \
         can be read",
        most_bytes / (1024 * 1024)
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
}
