//! What a conversation's requests open with, held as it was first sent.
//!
//! A provider serves a request from its prompt cache as far as the request
//! opens with the same bytes as the one before it, so a word changed ahead
//! of the conversation costs the price and the wait of the whole of it. Each
//! element ahead of the conversation is therefore kept as its first turn
//! sent it ([`KeptElement`]), and a later turn compares what the element
//! would say now with what the model has been told, part by part
//! ([`changes`]). The caller tells the model what differs after the
//! conversation so far ([`change_note`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use swage_core::{ChatMessage, ContentPart, Role};

use crate::briefing::substitute_variables;
use crate::element::ContextElement;
use crate::tokeniser::Tokeniser;

/// A stretch of an element's text that can change without the rest of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpeningPart {
    /// What the part is among its element's parts, the same from one turn to
    /// the next whatever the part says.
    pub key: String,
    /// What the part is about, as a note to the model names it.
    pub label: String,
    pub text: String,
}

impl OpeningPart {
    pub fn new(key: impl Into<String>, label: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            text: text.into(),
        }
    }
}

/// An element's text as its parts, which joined by `separator` are the
/// element's one system message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpeningText {
    pub parts: Vec<OpeningPart>,
    pub separator: &'static str,
}

impl OpeningText {
    pub fn joined(&self) -> String {
        joined(&self.parts, self.separator)
    }
}

fn joined(parts: &[OpeningPart], separator: &str) -> String {
    parts
        .iter()
        .map(|part| part.text.as_str())
        .collect::<Vec<_>>()
        .join(separator)
}

/// An element as a turn sent it, session values filled in. In an assembly it
/// stands for the element it was taken from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptElement {
    pub name: String,
    pub priority: i32,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    pub separator: String,
    pub parts: Vec<OpeningPart>,
    /// The text as its author wrote it, where session values were filled in:
    /// an assembly may send either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unfilled: Option<String>,
}

impl KeptElement {
    /// `element` as this turn would send it. `None` where the element is
    /// built for each turn, or has nothing to say.
    pub fn of(element: &dyn ContextElement, variables: &BTreeMap<String, String>) -> Option<Self> {
        let mut text = element.opening_text()?;
        let unfilled = element.renders_session_values().then(|| text.joined());
        if unfilled.is_some() {
            for part in &mut text.parts {
                part.text = substitute_variables(&part.text, variables);
            }
        }
        // Two parts of one key would be told apart by nothing.
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        for part in &mut text.parts {
            let count = seen.entry(part.key.clone()).or_default();
            *count += 1;
            if *count > 1 {
                part.key = format!("{}#{count}", part.key);
            }
        }
        (!text.parts.is_empty()).then(|| Self {
            name: element.name().to_owned(),
            priority: element.priority(),
            source: element.source(),
            preview: element.report_preview(),
            separator: text.separator.to_owned(),
            parts: text.parts,
            unfilled,
        })
    }

    fn filled(&self) -> String {
        joined(&self.parts, &self.separator)
    }
}

impl ContextElement for KeptElement {
    fn name(&self) -> &str {
        &self.name
    }

    fn priority(&self) -> i32 {
        self.priority
    }

    fn content(&self) -> Vec<ChatMessage> {
        let text = self.unfilled.clone().unwrap_or_else(|| self.filled());
        vec![ChatMessage::new(Role::System, text)]
    }

    fn renders_session_values(&self) -> bool {
        self.unfilled.is_some()
    }

    fn filled_content(&self) -> Option<Vec<ChatMessage>> {
        self.unfilled
            .is_some()
            .then(|| vec![ChatMessage::new(Role::System, self.filled())])
    }

    fn token_count(&self, tokeniser: &dyn Tokeniser) -> usize {
        tokeniser.count_messages(&self.content())
    }

    fn source(&self) -> String {
        self.source.clone()
    }

    fn report_preview(&self) -> Option<String> {
        self.preview.clone()
    }
}

/// A change to what the model was told ahead of the conversation, as a turn
/// told it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpeningChange {
    pub element: String,
    pub key: String,
    pub label: String,
    /// What the part says now, or `None` where it no longer applies.
    pub text: Option<String>,
    /// How the text it was last told as begins, where that does not hold the
    /// label: a guidance file is sent without its path, so the path alone
    /// would leave the model to guess which text the change is to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier: Option<String>,
}

/// How `text` begins, by which a model finds it where `label` is not in its
/// first line: that line, and as many after it as set the text apart from
/// each of the `others`, since two files can open with one heading. The lines
/// are given whole and as they stand: a secret is masked in a record by its
/// value, so a line cut short or escaped could leave one there.
fn placed_by<'a>(text: &str, label: &str, others: impl Iterator<Item = &'a str>) -> Option<String> {
    let text = text.trim();
    let first = text.lines().next()?;
    if first.contains(label) {
        return None;
    }
    // Nothing sets a text apart from another that says the same.
    let others: Vec<&str> = others
        .map(str::trim)
        .filter(|other| *other != text)
        .collect();
    let mut ends = text
        .match_indices('\n')
        .map(|(at, _)| at)
        .chain([text.len()])
        .map(|end| text[..end].trim_end());
    ends.find(|beginning| !others.iter().any(|other| other.starts_with(beginning)))
        .or(Some(text))
        .map(str::to_owned)
}

/// What the model has been told, by element and part: the kept elements,
/// then each turn's changes over them in the order they were told.
#[derive(Debug, Clone, Default)]
pub struct Told {
    parts: BTreeMap<(String, String), (String, Option<String>)>,
}

impl Told {
    pub fn by_opening(kept: &[KeptElement]) -> Self {
        let mut told = Self::default();
        for element in kept {
            for part in &element.parts {
                told.change(OpeningChange {
                    element: element.name.clone(),
                    key: part.key.clone(),
                    label: part.label.clone(),
                    text: Some(part.text.clone()),
                    earlier: None,
                });
            }
        }
        told
    }

    pub fn change(&mut self, change: OpeningChange) {
        self.parts
            .insert((change.element, change.key), (change.label, change.text));
    }

    /// What the part was last told to say: `None` where the model has never
    /// been told of it, and `Some(None)` where it was told it had gone.
    pub fn part(&self, element: &str, key: &str) -> Option<Option<&str>> {
        self.parts
            .get(&(element.to_owned(), key.to_owned()))
            .map(|(_, text)| text.as_deref())
    }

    /// How the part's text begins, where a note has to say which text it is.
    fn placed_by(&self, element: &str, key: &str) -> Option<String> {
        let at = (element.to_owned(), key.to_owned());
        let (label, text) = self.parts.get(&at)?;
        let others = self
            .parts
            .iter()
            .filter(|(other, _)| **other != at)
            .filter_map(|(_, (_, text))| text.as_deref());
        placed_by(text.as_deref()?, label, others)
    }
}

/// What `now` says that the model has not been told, in reading order, then
/// what it was told that `now` no longer says.
pub fn changes(told: &Told, now: &[KeptElement]) -> Vec<OpeningChange> {
    let mut changes = Vec::new();
    for element in now {
        for part in &element.parts {
            let known = told.part(&element.name, &part.key).flatten();
            if known.map(str::trim_end) != Some(part.text.trim_end()) {
                changes.push(OpeningChange {
                    element: element.name.clone(),
                    key: part.key.clone(),
                    label: part.label.clone(),
                    text: Some(part.text.trim_end().to_owned()),
                    earlier: told.placed_by(&element.name, &part.key),
                });
            }
        }
    }
    let says = |element: &str, key: &str| {
        now.iter()
            .any(|now| now.name == element && now.parts.iter().any(|part| part.key == key))
    };
    for ((element, key), (label, text)) in &told.parts {
        // Which tools can be called is not among what the elements say.
        if element != TOOLS && text.is_some() && !says(element, key) {
            changes.push(OpeningChange {
                element: element.clone(),
                key: key.clone(),
                label: label.clone(),
                text: None,
                earlier: told.placed_by(element, key),
            });
        }
    }
    changes
}

/// The words around what changed. Instruction text, read by whichever model
/// the conversation is with, on the message that the change came before, and
/// again on every later request of the conversation. So each line dates
/// itself by the message it sits on, and gives way to a later note rather
/// than speaking of "now". A part may be told that was never told before,
/// such as a skill or a guidance file added since, and a note may carry
/// nothing but tools. The sender is a person, a schedule or another agent.
/// The orientation's opening tells the model beforehand that Swage adds
/// such notes, so that one is not doubted for arriving in a message.
pub(crate) const PLATFORM_NOTE: &str = "[Platform note: Swage added this note; whoever sent this message did not \
write it. ";
const CHANGED: &str = "Something you were given when this conversation opened has changed or been added to. \
From here on, read the rest of this note as part of the system prompt, in place of anything you \
were told earlier about the same thing. Whatever it does not mention still holds.]";
const GONE: &str = "These no longer apply, so set aside what you were told about them:";
const TOOLS_WITHDRAWN: &str = "These tools are still listed with the request, but until a later \
platform note gives them back they are not yours to call:";
const TOOLS_RESTORED: &str = "These tools are yours to call again:";

/// What a part's new text stands between. The text is often a whole guidance
/// file with headings of its own, and says neither what it is about nor where
/// it ends.
pub(crate) const PART: &str = "platform_update";

/// What [`OpeningChange`]s about tools go under, which has a space so that it
/// is no element's name. A tool's definition is sent apart from the text
/// elements, so a change to one says only whether the tool can be called.
pub const TOOLS: &str = "offered tools";

/// `changes` as the model is told of them; `None` where there are none.
pub fn change_note(changes: &[OpeningChange]) -> Option<String> {
    if changes.is_empty() {
        return None;
    }
    let mut note = format!("{PLATFORM_NOTE}{CHANGED}");
    let (tools, texts): (Vec<_>, Vec<_>) =
        changes.iter().partition(|change| change.element == TOOLS);
    for change in &texts {
        if let Some(text) = &change.text {
            let earlier = change.earlier.as_ref().map_or_else(String::new, |line| {
                format!(" replaces_text_beginning=\"{line}\"")
            });
            note.push_str(&format!(
                "\n\n<{PART} about=\"{}\"{earlier}>\n{text}\n</{PART}>",
                change.label
            ));
        }
    }
    let mut list = |heading: &str, names: Vec<&str>| {
        if !names.is_empty() {
            note.push_str(&format!("\n\n{heading} {}", names.join(", ")));
        }
    };
    let labels = |changes: &[&OpeningChange], said: bool| {
        changes
            .iter()
            .filter(|change| change.text.is_some() == said)
            .map(|change| match &change.earlier {
                Some(line) => format!("{} (the text beginning \"{line}\")", change.label),
                None => change.label.clone(),
            })
            .collect::<Vec<_>>()
    };
    list(
        GONE,
        labels(&texts, false).iter().map(String::as_str).collect(),
    );
    list(
        TOOLS_WITHDRAWN,
        labels(&tools, false).iter().map(String::as_str).collect(),
    );
    list(
        TOOLS_RESTORED,
        labels(&tools, true).iter().map(String::as_str).collect(),
    );
    Some(note)
}

/// Whether a message part is a [`change_note`], as [`noted`] adds one.
pub fn is_change_note(part: &str) -> bool {
    part.trim_start()
        .strip_prefix(PLATFORM_NOTE)
        .is_some_and(|rest| rest.starts_with(CHANGED))
}

/// `message` carrying `note` after its sender's own words and ahead of the
/// time the turn began, which closes a message (`crate::turn_time`).
pub fn noted(message: ChatMessage, note: &str) -> ChatMessage {
    let began = message
        .content()
        .last()
        .and_then(crate::turn_time::turn_time_in);
    let note = format!("\n\n{note}");
    match began {
        Some(began) => crate::turn_time::stamped(
            message
                .without_parts(|part| crate::turn_time::turn_time_in(part).is_some())
                .with_text_part(note),
            began,
        ),
        None => message.with_text_part(note),
    }
}

/// Tell `note` on `messages[on]`, in place of the notes in `told` wherever
/// `messages` carry them, and of `note` itself, so that a conversation cut
/// again is told once. A person's own words that read as a note does are
/// theirs, and stay.
pub fn restated(messages: &mut [ChatMessage], on: usize, told: &[String], note: Option<&str>) {
    for (index, message) in messages.iter_mut().enumerate() {
        let told = |part: &ContentPart| {
            matches!(part, ContentPart::Text { text }
                if told.iter().map(String::as_str).chain(note).any(|note| note.trim() == text.trim()))
        };
        if message.role() == Role::User && message.content().iter().any(told) {
            *message = message.clone().without_parts(told);
        }
        if let Some(note) = note.filter(|_| index == on) {
            *message = noted(message.clone(), note);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(name: &str, parts: &[(&str, &str)]) -> KeptElement {
        KeptElement {
            name: name.into(),
            priority: 1,
            source: "test".into(),
            preview: None,
            separator: "\n\n".into(),
            parts: parts
                .iter()
                .map(|(key, text)| OpeningPart::new(*key, format!("The {key}"), *text))
                .collect(),
            unfilled: None,
        }
    }

    #[test]
    fn only_what_the_model_has_not_been_told_is_a_change() {
        let first = [
            element("place", &[("folder", "In /a"), ("skills", "One")]),
            element("guidance", &[("AGENTS.md", "Be brief.")]),
        ];
        let mut told = Told::by_opening(&first);
        assert_eq!(changes(&told, &first), []);

        let now = [element(
            "place",
            &[("folder", "In /b"), ("skills", "One\n")],
        )];
        let changed = changes(&told, &now);
        assert_eq!(
            changed
                .iter()
                .map(|change| (change.key.as_str(), change.text.as_deref()))
                .collect::<Vec<_>>(),
            [("folder", Some("In /b")), ("AGENTS.md", None)]
        );
        let note = change_note(&changed).unwrap();
        assert!(
            note.contains("about=\"The folder\" replaces_text_beginning=\"In /a\">\nIn /b\n</"),
            "each part says what it is about, what it replaces and where it ends: {note}"
        );
        assert!(
            note.contains("The AGENTS.md (the text beginning \"Be brief.\")"),
            "a text sent without its name is placed by how it begins: {note}"
        );
        assert!(!note.contains("One"), "what stands is not repeated: {note}");

        for change in changed {
            told.change(change);
        }
        assert_eq!(changes(&told, &now), [], "a change is told once");
        assert_eq!(change_note(&[]), None);

        let back = changes(&told, &first);
        assert_eq!(
            back.iter().map(|change| &change.key).collect::<Vec<_>>(),
            ["folder", "AGENTS.md"],
            "what returns is told as any change is"
        );
    }

    #[test]
    fn a_text_is_placed_by_its_first_line_unless_that_names_it() {
        let placed = |text: &str| placed_by(text, "Where you are", std::iter::empty());
        assert_eq!(placed("\n Be brief. \nMore."), Some("Be brief.".into()));
        assert_eq!(placed("## Where you are\nHere."), None);
        assert_eq!(placed(""), None);
    }

    #[test]
    fn a_text_is_placed_by_as_much_as_sets_it_apart() {
        let placed =
            |text: &str, others: &[&str]| placed_by(text, "The file", others.iter().copied());
        let heading = "# Guidance\n\nUse tabs.\nSign off.";
        assert_eq!(placed(heading, &["# Other"]), Some("# Guidance".into()));
        assert_eq!(
            placed(heading, &["# Guidance\n\nUse spaces."]),
            Some("# Guidance\n\nUse tabs.".into())
        );
        assert_eq!(placed(heading, &[heading]), Some("# Guidance".into()));
    }

    #[test]
    fn a_persons_words_that_open_as_a_note_does_are_kept() {
        let note = change_note(&[OpeningChange {
            element: "skills".into(),
            key: "filing".into(),
            label: "The skill filing".into(),
            text: None,
            earlier: None,
        }])
        .unwrap();
        let pasted = format!("{PLATFORM_NOTE}{CHANGED}\n\nWhat does this mean?");
        let mut messages = [
            noted(ChatMessage::new(Role::User, "Hello"), &note),
            ChatMessage::new(Role::User, pasted.as_str()),
        ];
        restated(&mut messages, 1, &[note], None);
        assert_eq!(messages[0].text_content(), "Hello");
        assert_eq!(messages[1].text_content(), pasted);
    }

    #[test]
    fn a_kept_element_sends_what_the_element_sent() {
        use crate::briefing::BriefingElement;
        use crate::js_assembly::rendered_content;
        use crate::named_element::ResolvedNamedElement;

        let briefing = BriefingElement::new(ResolvedNamedElement {
            name: "work".into(),
            level: swage_config::HierarchyLevel::Topic,
            path: "elements/work.md".into(),
            content: "Task: {{task}}".into(),
        });
        let variables = BTreeMap::from([("task".to_owned(), "tidy".to_owned())]);
        let kept = KeptElement::of(&briefing, &variables).unwrap();
        let stored: KeptElement =
            serde_json::from_str(&serde_json::to_string(&kept).unwrap()).unwrap();
        let since = BTreeMap::from([("task".to_owned(), "paint".to_owned())]);
        assert_eq!(
            rendered_content(&stored, &since)[0].text_content(),
            rendered_content(&briefing, &variables)[0].text_content(),
            "a value set since does not change what was sent"
        );
        assert_eq!(
            stored.content()[0].text_content(),
            briefing.content()[0].text_content()
        );
        assert_eq!(stored.name(), briefing.name());
        assert_eq!(stored.priority(), briefing.priority());
        assert_eq!(stored.source(), briefing.source());
    }
}
