//! The steps a turn runs before its context program.
//!
//! A turn's context is composed from elements: its instructions, its memory,
//! its history and the rest, each a [`ContextElement`]. The context program
//! composes them into the messages the model is sent. Where the turn graph
//! adds a step before the context program, the step is handed the elements
//! first, as the [`ContextProgramInput`] that [`program_input`] makes of
//! them, and returns that value with its elements as the program is to
//! receive them. [`accept_input`] checks what the step returned and answers
//! those elements.
//!
//! # What holds
//!
//! - **The elements are the step's, and nothing else is.** A step may leave
//!   an element out, change an element's messages or its priority, reorder
//!   the elements and write new ones. The session values, the assembly name
//!   and the budget are settled before the visit and return as given: the
//!   assembly is the one the session drew, and the budget is the operator's
//!   configuration.
//! - **A step changes the messages the model would be shown.** Each element
//!   arrives with its messages twice: `messages`, before its session values
//!   were filled in, and `rendered_messages`, after. The second is the one a
//!   step changes. The first is for reading, and returns as given or not at
//!   all.
//! - **An element returned as it was given stays the element it was.** It
//!   keeps its provenance, its own accounting and its session-value slots, so
//!   a step that touches one element changes nothing about the others, and
//!   the context program composes them as it would have with no step there.
//! - **An element a step changed or wrote holds the returned messages as
//!   they stand.** No session value is filled in a second time, so brace-shaped
//!   text a step returns is never read as a slot. Its provenance names the
//!   step.
//! - **Every body receives the same elements.** [`accept_input`] answers
//!   elements as [`ContextElement`]s, the form the built-in assembly, a named
//!   assembly and a plugin's context program all take, so the step's edits
//!   reach whichever serves. The baseline a named assembly is held to is read
//!   from those elements too: an element a step left out is not restored.
//! - **An element left out is declared.** [`AcceptedElements::left_out`]
//!   names each element the step was given with messages and did not return.
//!   The caller adds them to the report of every assembly made from the
//!   returned elements, so an element missing from the context reads there
//!   as the step's choice.
//! - **One visit for each assembly, the first and each successor's.** Every
//!   assembly is handed its own elements, and the visit runs over those.
//!   Nothing a step returned is carried from one assembly to the next, and
//!   the record later turns are assembled from is not the step's to change.
//! - **A step that fails leaves the elements as it received them.** So does
//!   a step whose return [`accept_input`] refuses, and a refused return is
//!   refused whole. The failure is the step's record, never the turn's
//!   ending.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;
use swage_core::json::all_same;
use swage_core::{ChatMessage, incomplete_tool_round};
use swage_protocol::plugin::{ContextProgramElement, ContextProgramInput};

use crate::assembly::safe_metadata_preview;
use crate::element::ContextElement;
use crate::js_assembly::rendered_content;
use crate::named_element::validate_element_name;
use crate::report::{DeclaredOmission, ElementReport, element_full_text};
use crate::tokeniser::Tokeniser;

/// `elements` as a context program, or a step before it, receives them:
/// each with its messages before and after its session values are filled
/// in from `variables`, and the host's account of it.
pub fn program_elements(
    elements: &[Box<dyn ContextElement>],
    variables: &BTreeMap<String, String>,
    tokeniser: &dyn Tokeniser,
) -> Vec<ContextProgramElement> {
    elements
        .iter()
        .map(|element| {
            let rendered = rendered_content(&**element, variables);
            let source = element.source();
            let report = ElementReport {
                name: element.name().to_owned(),
                source: source.clone(),
                priority: element.priority(),
                token_count: if element.renders_session_values() {
                    tokeniser.count_messages(&rendered)
                } else {
                    element.token_count(tokeniser)
                },
                preview: element
                    .report_preview()
                    .or_else(|| safe_metadata_preview(element.name(), &source)),
                full_text: Some(element_full_text(&rendered)),
                named_assembly: None,
            };
            ContextProgramElement {
                name: element.name().to_owned(),
                priority: element.priority(),
                messages: message_values(&element.content()),
                rendered_messages: message_values(&rendered),
                report,
            }
        })
        .collect()
}

/// The value a step before the context program receives for `elements`.
pub fn program_input(
    elements: &[Box<dyn ContextElement>],
    variables: &BTreeMap<String, String>,
    tokeniser: &dyn Tokeniser,
    assembly_name: &str,
    budget: Option<usize>,
) -> ContextProgramInput {
    ContextProgramInput {
        elements: program_elements(elements, variables, tokeniser),
        variables: variables.clone(),
        assembly_name: assembly_name.to_owned(),
        budget,
    }
}

/// The elements a step before the context program returned, as the context
/// program receives them.
pub struct AcceptedElements {
    /// In the order the step returned them.
    pub elements: Vec<Box<dyn ContextElement>>,
    /// One entry for each element the step was given with messages and did
    /// not return, in the order they were given. They join the declared
    /// omissions of every assembly made from `elements`.
    pub left_out: Vec<DeclaredOmission>,
}

/// Check the value a step `returned` for the value it was `given`, and
/// answer the elements the context program composes.
///
/// `given` is the value the step was handed, which [`program_input`] made
/// of `held`. It is that very value and not a second making of it: a
/// message is given an identity when an element produces it, so two makings
/// never compare equal. `step` is the step's id in the turn graph, which the
/// report names it by.
///
/// The session values, the assembly name and the budget return as given. No
/// two elements share a name, and an element the step wrote takes a name an
/// operator's own element could: lowercase letters, digits and hyphens, and
/// no built-in element's. An element's `messages` return as given or not at
/// all. A changed or written element's `rendered_messages` are each a
/// message in the conversation's shape or text under a conversational role,
/// and hold every tool round whole, as a provider requires of the context
/// they join. At least one element holds a message.
///
/// An element whose `rendered_messages` return as given, compared as JSON
/// ([`swage_core::json::same`], since a script writes `1.0` back as `1`),
/// is `held`'s own element under the priority returned. The `report` a step
/// returns is not read.
pub fn accept_input(
    held: &[Box<dyn ContextElement>],
    given: &ContextProgramInput,
    returned: ContextProgramInput,
    tokeniser: &dyn Tokeniser,
    step: &str,
) -> Result<AcceptedElements, String> {
    for (settled, changed) in [
        ("session values", returned.variables != given.variables),
        (
            "assembly name",
            returned.assembly_name != given.assembly_name,
        ),
        ("budget", returned.budget != given.budget),
    ] {
        if changed {
            return Err(format!(
                "the step changed the {settled}: only the elements are a step's to change"
            ));
        }
    }

    let before: HashMap<&str, (&dyn ContextElement, &ContextProgramElement)> = held
        .iter()
        .zip(&given.elements)
        .map(|(held, given)| (given.name.as_str(), (&**held, given)))
        .collect();

    let mut names = HashSet::new();
    let mut elements: Vec<Box<dyn ContextElement>> = Vec::with_capacity(returned.elements.len());
    let mut holds_a_message = false;
    for element in returned.elements {
        let name = element.name;
        if names.contains(&name) {
            return Err(format!("the step returned two elements named '{name}'"));
        }
        let was = before.get(name.as_str()).copied();
        if was.is_none() {
            validate_element_name(&name)
                .map_err(|reason| format!("the step wrote an element: {reason}"))?;
        }
        let unrendered = was.map_or(&[][..], |(_, given)| &given.messages[..]);
        if !element.messages.is_empty() && !all_same(&element.messages, unrendered) {
            return Err(format!(
                "element '{name}': `messages` is the element before its session values were \
                 filled in, and returns as given or not at all; change `rendered_messages`"
            ));
        }
        holds_a_message |= !element.rendered_messages.is_empty();

        let accepted = match was {
            Some((held, given))
                if all_same(&element.rendered_messages, &given.rendered_messages) =>
            {
                AcceptedElement {
                    priority: element.priority,
                    content: held.content(),
                    renders_session_values: held.renders_session_values(),
                    filled: held.filled_content(),
                    token_count: held.token_count(tokeniser),
                    source: held.source(),
                    preview: held.report_preview(),
                    name: name.clone(),
                }
            }
            _ => {
                let content = element
                    .rendered_messages
                    .iter()
                    .enumerate()
                    .map(|(position, message)| {
                        swage_core::step_message_value(message).map_err(|reason| {
                            format!("element '{name}': message {position} {reason}")
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                if let Some(incomplete) = incomplete_tool_round(&content) {
                    return Err(format!(
                        "element '{name}' holds messages a provider would refuse: {incomplete}"
                    ));
                }
                AcceptedElement {
                    priority: element.priority,
                    token_count: tokeniser.count_messages(&content),
                    content,
                    renders_session_values: false,
                    filled: None,
                    // A preview is derived from how a source opens
                    // (`safe_metadata_preview`), so the step leads it: what
                    // the element came from is never previewed as what it
                    // now holds.
                    source: match was {
                        Some((held, _)) => format!("step '{step}', from {}", held.source()),
                        None => format!("step '{step}'"),
                    },
                    preview: None,
                    name: name.clone(),
                }
            }
        };
        elements.push(Box::new(accepted));
        names.insert(name);
    }
    if !holds_a_message {
        return Err("the step returned no messages".into());
    }

    let left_out = given
        .elements
        .iter()
        .filter(|given| !given.rendered_messages.is_empty() && !names.contains(&given.name))
        .map(|given| DeclaredOmission {
            element: given.name.clone(),
            reason: format!("step '{step}' left it out before context assembly"),
        })
        .collect();
    Ok(AcceptedElements { elements, left_out })
}

/// An element as a step before the context program left it.
struct AcceptedElement {
    name: String,
    priority: i32,
    content: Vec<ChatMessage>,
    renders_session_values: bool,
    filled: Option<Vec<ChatMessage>>,
    /// Counted when the step returned: by the element itself where it
    /// returned as given, so its own accounting stands.
    token_count: usize,
    source: String,
    preview: Option<String>,
}

impl ContextElement for AcceptedElement {
    fn name(&self) -> &str {
        &self.name
    }

    fn priority(&self) -> i32 {
        self.priority
    }

    fn content(&self) -> Vec<ChatMessage> {
        self.content.clone()
    }

    fn renders_session_values(&self) -> bool {
        self.renders_session_values
    }

    fn filled_content(&self) -> Option<Vec<ChatMessage>> {
        self.filled.clone()
    }

    fn token_count(&self, _tokeniser: &dyn Tokeniser) -> usize {
        self.token_count
    }

    fn source(&self) -> String {
        self.source.clone()
    }

    fn report_preview(&self) -> Option<String> {
        self.preview.clone()
    }
}

fn message_values(messages: &[ChatMessage]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| serde_json::to_value(message).expect("a message is JSON"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assembly::default_assembly_with_variables;
    use crate::briefing::BriefingElement;
    use crate::history::HistoryElement;
    use crate::named_element::ResolvedNamedElement;
    use crate::tokeniser::TiktokenTokeniser;
    use serde_json::json;
    use swage_config::HierarchyLevel;
    use swage_config::model::ContextConfig;
    use swage_core::Role;
    use swage_core::{ToolCall, ToolResult, build_tool_round_messages};

    const STEP: &str = "trim";

    fn briefing(name: &str, content: &str) -> Box<dyn ContextElement> {
        Box::new(BriefingElement::new(ResolvedNamedElement {
            name: name.into(),
            level: HierarchyLevel::Global,
            path: format!("/config/elements/{name}.md").into(),
            content: content.into(),
        }))
    }

    /// Two briefings, the first with a session-value slot, and a history
    /// that holds one tool round.
    fn held() -> Vec<Box<dyn ContextElement>> {
        let mut history = vec![ChatMessage::new(Role::User, "What does the file say?")];
        history.extend(build_tool_round_messages(
            &[ToolCall {
                call_id: "read-1".into(),
                name: "read".into(),
                arguments: json!({ "path": "notes.md" }),
            }],
            &[ToolResult {
                call_id: "read-1".into(),
                content: "a long file".into(),
                is_error: false,
            }],
            "Reading it.",
        ));
        vec![
            briefing("layout", "The project is {{project}}."),
            briefing("conventions", "Tabs, never spaces."),
            Box::new(HistoryElement::new(history)),
        ]
    }

    fn variables() -> BTreeMap<String, String> {
        BTreeMap::from([("project".to_owned(), "Swage".to_owned())])
    }

    fn tokeniser() -> TiktokenTokeniser {
        TiktokenTokeniser::new("gpt-4")
    }

    fn given(held: &[Box<dyn ContextElement>]) -> ContextProgramInput {
        program_input(held, &variables(), &tokeniser(), "default", Some(8_000))
    }

    /// One visit as its caller makes it: the value is made once, handed to
    /// the step as JSON, read back from the JSON the step returned (here
    /// the same JSON after `edit`) and checked against the value handed.
    fn visit(
        held: &[Box<dyn ContextElement>],
        edit: impl FnOnce(&mut Value),
    ) -> Result<AcceptedElements, String> {
        let given = given(held);
        let mut returned = serde_json::to_value(&given).expect("a context program input");
        edit(&mut returned);
        let returned = serde_json::from_value(returned).map_err(|error| error.to_string())?;
        accept_input(held, &given, returned, &tokeniser(), STEP)
    }

    fn refusal(held: &[Box<dyn ContextElement>], edit: impl FnOnce(&mut Value)) -> String {
        visit(held, edit)
            .err()
            .expect("the step's return is refused")
    }

    fn elements(input: &mut Value) -> &mut Vec<Value> {
        input["elements"].as_array_mut().expect("elements")
    }

    /// The messages of the history, the third element `held` gives.
    fn history(input: &mut Value) -> &mut Vec<Value> {
        elements(input)[2]["rendered_messages"]
            .as_array_mut()
            .expect("messages")
    }

    fn texts(messages: &[ChatMessage]) -> Vec<String> {
        messages.iter().map(ChatMessage::text_content).collect()
    }

    /// The text of each message the built-in assembly composes.
    fn assembled(elements: &[Box<dyn ContextElement>]) -> Vec<String> {
        texts(
            &default_assembly_with_variables(
                elements,
                &ContextConfig::default(),
                &tokeniser(),
                &variables(),
            )
            .messages,
        )
    }

    #[test]
    fn elements_returned_as_given_are_the_elements_the_step_was_handed() {
        let held = held();
        let accepted = visit(&held, |_| {}).expect("the input as given");

        assert!(accepted.left_out.is_empty());
        for (was, is) in held.iter().zip(&accepted.elements) {
            assert_eq!(is.name(), was.name());
            assert_eq!(is.priority(), was.priority());
            assert_eq!(texts(&is.content()), texts(&was.content()));
            assert_eq!(is.renders_session_values(), was.renders_session_values());
            assert_eq!(is.source(), was.source());
            assert_eq!(is.token_count(&tokeniser()), was.token_count(&tokeniser()));
        }
        assert_eq!(assembled(&accepted.elements), assembled(&held));
        // The briefing still holds its slot: the context program fills it.
        assert_eq!(
            texts(&accepted.elements[0].content()),
            ["The project is {{project}}."]
        );
    }

    /// A script writes the number `1.0` back as `1`, in the messages it
    /// reads and in those it may change alike.
    #[test]
    fn a_number_written_another_way_leaves_an_element_as_it_was() {
        let mut round = vec![ChatMessage::new(Role::User, "Zoom in.")];
        round.extend(build_tool_round_messages(
            &[ToolCall {
                call_id: "zoom-1".into(),
                name: "zoom".into(),
                arguments: json!({ "scale": 1.0 }),
            }],
            &[ToolResult {
                call_id: "zoom-1".into(),
                content: "zoomed".into(),
                is_error: false,
            }],
            "",
        ));
        let held: Vec<Box<dyn ContextElement>> = vec![Box::new(HistoryElement::new(round))];
        let accepted = visit(&held, |input| {
            let written = input.to_string();
            assert!(written.contains(r#""scale":1.0"#), "{written}");
            *input = serde_json::from_str(&written.replace(r#""scale":1.0"#, r#""scale":1"#))
                .expect("JSON");
        })
        .expect("the input as given");
        assert_eq!(accepted.elements[0].source(), held[0].source());
    }

    /// The whole of what a step may do, in one return: leave an element
    /// out, change one's messages, move one and write one.
    #[test]
    fn a_step_leaves_out_changes_moves_and_writes_elements() {
        let held = held();
        let accepted = visit(&held, |input| {
            let elements = elements(input);
            // Leave the conventions out.
            elements.remove(1);
            // Move the layout below the history, untouched otherwise.
            elements[0]["priority"] = json!(-1);
            // Shorten the tool result the history holds, its round kept whole.
            let history = elements[1]["rendered_messages"]
                .as_array_mut()
                .expect("messages");
            let result = history.last_mut().expect("the round's results");
            let shortened = result.to_string().replace("a long file", "(cleared)");
            *result = serde_json::from_str(&shortened).expect("a message");
            // Write an element: a name, a place and its text are all it needs.
            elements.push(json!({
                "name": "house-rules",
                "priority": 90,
                "rendered_messages": [{ "role": "system", "content": "Answer in {{language}}." }],
            }));
        })
        .expect("a step's edits");

        let names: Vec<_> = accepted.elements.iter().map(|e| e.name()).collect();
        assert_eq!(names, ["layout", "history", "house-rules"]);
        assert_eq!(accepted.left_out.len(), 1);
        assert_eq!(accepted.left_out[0].element, "conventions");
        assert_eq!(
            accepted.left_out[0].reason,
            "step 'trim' left it out before context assembly"
        );

        let [layout, history, written] = &accepted.elements[..] else {
            panic!("three elements");
        };
        // Returned as given: still the briefing, slot and provenance intact.
        assert!(layout.renders_session_values());
        assert_eq!(layout.source(), held[0].source());
        assert_eq!(layout.priority(), -1);
        // Changed: the returned messages, under provenance naming the step.
        assert_eq!(history.source(), "step 'trim', from thread history");
        assert!(element_full_text(&history.content()).contains("(cleared)"));
        assert_eq!(history.content().len(), held[2].content().len());
        // Written: literal text, whatever braces it holds.
        assert!(!written.renders_session_values());
        assert_eq!(written.source(), "step 'trim'");

        let context = assembled(&accepted.elements);
        assert_eq!(context[0], "Answer in {{language}}.");
        assert_eq!(context.last().unwrap(), "The project is Swage.");
        assert!(!context.iter().any(|text| text.contains("Tabs")));
    }

    #[test]
    fn what_is_settled_before_the_step_returns_as_given() {
        let held = held();
        let refused = refusal(&held, |input| {
            input["variables"]["project"] = json!("Other")
        });
        assert!(refused.contains("session values"), "{refused}");
        let refused = refusal(&held, |input| input["assembly_name"] = json!("focus"));
        assert!(refused.contains("assembly name"), "{refused}");
        let refused = refusal(&held, |input| input["budget"] = Value::Null);
        assert!(refused.contains("budget"), "{refused}");
    }

    #[test]
    fn an_element_is_named_once_and_a_written_one_like_an_operators_own() {
        let held = held();
        let refused = refusal(&held, |input| {
            let elements = elements(input);
            elements.push(elements[0].clone());
        });
        assert!(refused.contains("two elements named 'layout'"), "{refused}");

        for name in ["memory", "House Rules", ""] {
            let refused = refusal(&held, |input| {
                elements(input).push(json!({
                    "name": name,
                    "priority": 90,
                    "rendered_messages": [{ "role": "system", "content": "Be brief." }],
                }));
            });
            assert!(
                refused.starts_with("the step wrote an element: "),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_change_is_made_to_the_rendered_messages() {
        let held = held();
        let refused = refusal(&held, |input| {
            elements(input)[0]["messages"] = json!([{ "role": "system", "content": "Other." }]);
        });
        assert!(
            refused.starts_with("element 'layout': `messages`"),
            "{refused}"
        );

        // Rendered text a step changed is what the element holds, and its
        // unrendered messages may be left out with it.
        let accepted = visit(&held, |input| {
            let layout = elements(input)[0].as_object_mut().expect("an element");
            layout.remove("messages");
            layout.remove("report");
            layout["rendered_messages"] =
                json!([{ "role": "system", "content": "The project is {{project}}, renamed." }]);
        })
        .expect("a changed element");
        assert!(!accepted.elements[0].renders_session_values());
        assert_eq!(
            assembled(&accepted.elements)[0],
            "The project is {{project}}, renamed."
        );
        // A changed element's provenance yields no preview of what the
        // element held before the change.
        assert_eq!(accepted.elements[0].report_preview(), None);
        assert_eq!(
            safe_metadata_preview(
                "skills",
                "step 'trim', from skills: review (agent, ~9 tokens)"
            ),
            None
        );
    }

    #[test]
    fn returned_messages_are_ones_a_provider_would_take() {
        let held = held();
        let refused = refusal(&held, |input| {
            history(input).pop();
        });
        assert!(refused.contains("element 'history'"), "{refused}");
        assert!(refused.contains("read-1"), "{refused}");

        let refused = refusal(&held, |input| {
            history(input).push(json!({ "role": "tool", "content": "a result" }));
        });
        assert!(
            refused.starts_with("element 'history': message 3 is a tool result"),
            "{refused}"
        );

        let refused = refusal(&held, |input| {
            history(input).push(json!({ "role": "user", "text": "Go on." }));
        });
        assert!(refused.contains("{ role, content }"), "{refused}");

        let refused = refusal(&held, |input| elements(input).clear());
        assert_eq!(refused, "the step returned no messages");
    }
}
