//! What a model reads when it asks the person a question: the tool's
//! definition, what a call returns, why a call was refused, the message an
//! answer arrives as, and the request an agent gets when it finishes with
//! questions open.
//!
//! Every string here is instruction text, read by whichever model the
//! conversation is with. The person never reads any of it: the conversation
//! shows them the question and the answer from the record. So each text is
//! written for the model alone, and says of every word in it whether the
//! person wrote it or Swage did.
//!
//! The model is shown a question's id and its wording, never its revision
//! number. An answer is paired with the wording the person saw by showing
//! that wording, which is the only thing about a revision the model can use.
//!
//! When to ask at all is said once, in the orientation
//! (`swage_context::orientation`), to a session that has the tool. The
//! description here says what the tool does and what each choice of `wait`
//! brings about, and the texts for the rarer outcomes say what to do at the
//! moment they happen, so that the description need not.

use serde_json::{Value, json};
use swage_protocol::client::agent_question::{PersonAnswer, QuestionWording};

/// The tool's wire name, which the orientation's section on asking is
/// stated by and names too, so the two are one definition.
pub(crate) use swage_context::orientation::QUESTION_TOOL as TOOL;

/// The description sent with every request of a conversation that has the
/// tool. It gives what a caller has to know before the call: what the tool
/// is for, what waiting and not waiting each bring about, that a wait can
/// end with no answer, that a question asked in work nobody attends is still
/// worth asking, what becomes of a question left open, and that an answer
/// opens nothing Swage holds for the person's yes. It speaks of a time limit
/// the person may have set, because it is sent whether or not they have set
/// one and is not told which.
pub(crate) const DESCRIPTION: &str = "\
Ask the person questions, with answers to pick from where you can offer \
some, and get their answers without ending your turn. It is for what only \
they can settle and the work turns on.\n\n\
Each question says whether it waits. Where it waits, the call stays for the \
person's answer. It returns without one only if they send a message instead, \
or if they have set a time limit on an agent's wait and it runs out, and the \
result says which. Where it does not wait, the call returns at once, the \
question stays in front of them while you work, and the answer reaches you \
later as a message that names it. Where nobody attends the work, as in a \
schedule's run, a waiting question does not hold the call: it stays with the \
conversation, your turn can end, and the answer, or the end of such a time \
limit, starts you again.\n\n\
While a question is open you can change or withdraw it by the id the result \
gives it. If any that do not wait are still open when you finish, you are \
shown them once and can make them wait; those you leave are removed.\n\n\
An answer tells you what the person wants or knows. It is never a \
permission: a call that needs their yes still asks them for it.";

/// The parameter schema. New questions, changes and withdrawals are three
/// plain lists, so that a new question cannot carry an id and each kind of
/// entry declares what it needs without a conditional schema, which not
/// every provider accepts. Code checks what the schema cannot say and
/// answers with a [`Refusal`].
pub(crate) fn parameters() -> Value {
    // The two lists share the shape of an option. `ask` says what goes in
    // each part, and `change` leaves that unsaid, so that it is sent once.
    let options = |description: &str, label: Value, meaning: Value| {
        json!({
            "type": "array",
            "description": description,
            "items": {
                "type": "object",
                "properties": {"label": label, "description": meaning},
                "required": ["label", "description"]
            }
        })
    };
    json!({
        "type": "object",
        "properties": {
            "ask": {
                "type": "array",
                "description": "New questions.",
                "items": {
                    "type": "object",
                    "properties": {
                        "question": {
                            "type": "string",
                            "description": "One thing to settle, put so that someone who reads it alone can answer it: it is also shown away from the conversation."
                        },
                        "wait": {
                            "type": "boolean",
                            "description": "true where you cannot go on without the answer. false where you can go on and take the answer when it comes."
                        },
                        "options": options(
                            "Answers to pick from, the one you advise first. Leave out where the answer is theirs to write. The person can always write their own answer or leave the question to you, so offer neither as an option.",
                            json!({
                                "type": "string",
                                "description": "A few words, unlike the other labels."
                            }),
                            json!({
                                "type": "string",
                                "description": "What picking it would mean for the work, in a sentence."
                            }),
                        ),
                        "multiple": {
                            "type": "boolean",
                            "description": "true where the person may pick several options."
                        }
                    },
                    "required": ["question", "wait"]
                }
            },
            "change": {
                "type": "array",
                "description": "Changes to open questions. Give what changes; the rest stays as it is.",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {
                            "type": "string",
                            "description": "The id this tool gave the question."
                        },
                        "question": {
                            "type": "string",
                            "description": "The new wording."
                        },
                        "wait": {
                            "type": "boolean",
                            "description": "Whether it waits from now on."
                        },
                        "options": options(
                            "The answers to pick from now, in place of the earlier ones.",
                            json!({"type": "string"}),
                            json!({"type": "string"}),
                        ),
                        "multiple": {"type": "boolean"}
                    },
                    "required": ["id"]
                }
            },
            "withdraw": {
                "type": "array",
                "description": "Ids of open questions to take back.",
                "items": {"type": "string"}
            }
        }
    })
}

/// A question as the model reads it back: its id, its text, and its options
/// numbered as the person sees them, so that an answer in the person's own
/// words that gives a number can be read against them.
fn shown(id: &str, wording: &QuestionWording) -> String {
    let mut lines = vec![format!("{id}: {}", wording.question.trim())];
    for (index, option) in wording.suggestions.iter().enumerate() {
        lines.push(format!(
            "  {}. {} — {}",
            index + 1,
            option.label.trim(),
            option.explanation.trim()
        ));
    }
    if wording.multiple && !wording.suggestions.is_empty() {
        lines.push("  The person may pick several.".to_owned());
    }
    lines.join("\n")
}

/// The options the person picked, numbered as [`shown`] numbers them.
/// `indices` count from zero in the wording the person saw.
fn picked(seen: &QuestionWording, indices: &[u32]) -> Vec<String> {
    indices
        .iter()
        .filter_map(|&index| {
            let option = seen.suggestions.get(index as usize)?;
            Some(format!("{}. {}", index + 1, option.label.trim()))
        })
        .collect()
}

/// What stands between the person's own words and the rest of a text, where
/// those words are quoted inside one Swage wrote.
const PERSON_ANSWER: &str = "person_answer";

// ── What a call returns ──────────────────────────────────────────────────────

/// What became of one question a call touched.
pub(crate) enum Outcome<'a> {
    /// Open and not waiting, as asked or as changed.
    Open,
    /// Waiting with the conversation, in work nobody attends: the call
    /// returned at once.
    WaitsUnattended,
    /// Waiting with the conversation, chosen after the agent was shown its
    /// open questions ([`open_questions`]): the call returned at once.
    WaitsAfterFinishing,
    /// The person answered while the call waited. `seen` is the wording
    /// they answered, where that is not the question's current wording.
    Answered {
        answer: &'a PersonAnswer,
        seen: Option<&'a QuestionWording>,
    },
    /// The call waited until the person's time limit ran out.
    TimeRanOut,
    /// The call waited until the person sent a message of their own.
    MessageInstead,
    Withdrawn,
}

/// One question a call touched, with its current wording.
pub(crate) struct Touched<'a> {
    pub(crate) id: &'a str,
    pub(crate) wording: &'a QuestionWording,
    pub(crate) outcome: Outcome<'a>,
}

const LEFT_TO_YOU: &str = "\
Where the person left a question to you, decide it as you judge best for \
their work, and say in your reply what you chose.";

const ANSWERED_EARLIER_WORDING: &str = "\
Where the person answered a question as it read before your change, judge \
whether their answer still settles it as you last put it, and ask again if \
it does not.";

/// What an agent is told when a question's wait ran past the person's time
/// limit while its turn was running: in the result of the call that stayed
/// for the answer, and in [`time_limit_after_reply`] where no call stayed.
/// The turn is still running, so the question is still in front of the
/// person, and an answer they send before the turn ends joins it. At the
/// turn's end the question is removed, unless they have begun an answer by
/// then: that one stays until they send or drop it, and sending it starts
/// the agent again. The reply is therefore the one place sure to show the
/// person what still needs them, which is why the text asks for that. It
/// says what the limit is for, because the orientation tells an agent to
/// wait where going on would waste the work, and one told only that this
/// question cannot wait again asks the same thing as a new one and waits the
/// limit out a second time.
const TIME_RAN_OUT: &str = "\
The person has set a time limit on how long an agent waits for them, so that \
work goes on without them, and it passed with no answer. That is no answer, \
and no agreement to anything the question proposed. Work round it without \
asking the same thing again: go on by your own judgement, leave undone what \
only they can decide, and say in your reply what you went by and what still \
needs them. A question past the time limit cannot be made to wait again. It \
stays in front of the person while this turn runs, and after it only if they \
have begun an answer by then. An answer they send reaches you as a message, \
in this turn or as the start of your next.";

/// What a call is told when the person wrote a message in place of an
/// answer. Most such messages join the running turn and follow this result.
/// One that cannot join a running turn waits in the queue and starts the
/// next turn, and nothing follows the result. Which of the two it is, is not
/// always known as the call returns, so the text holds for both and the agent
/// tells them apart by whether a message is there. Where none is, the agent
/// can only get the message by ending its turn, and it settles its open
/// questions, as every finishing agent does, before it has read it.
const MESSAGE_INSTEAD: &str = "\
If the person's message follows this result, read it before you go on: it \
may answer a question in other words, or change the work. If no message \
follows, they have written something you cannot see yet: it is held until \
this turn ends, and starts your next one. Do not guess at what it says, \
leave undone what depended on the answer, and end this turn soon so that it \
reaches you. The open questions are shown to you as you finish, as usual, \
and one you leave there is removed: make one wait if its answer will still \
matter once you have the message. In either case, withdraw a question the \
message settles.";

/// What a question that waits with the conversation does, said in both of
/// the texts below. The person's time limit, where they have set one, counts
/// from when the question began to wait, so it can run out while the turn
/// that asked is still at work as well as after it. The text is not told
/// whether a limit is set, and holds with one and without: it promises no
/// wait of any length, and says only what ends the wait and how the agent
/// hears of each. Of the limit it promises word that it ran out only where
/// no answer has come: where the turn is still at work, that word is kept
/// until the turn comes to its end, and an answer the person sends before
/// then takes its place. It says both ways the word comes, because an agent
/// told only that it is started again does not expect the word inside its
/// turn, after a reply it took to be its last.
const WAITS_WITH_CONVERSATION: &str = "\
A question that waits with the conversation waits whether or not your turn \
is running, until the person answers it or a time limit they may have set on \
an agent's wait runs out. Their answer reaches you as a message, which \
starts you again where it cannot join a running turn. If the time limit runs \
out and no answer has come, you are told that instead: before your turn ends \
where it is still running, and otherwise by being started again.";

const UNATTENDED: &str = "\
Nobody is attending this work, so no call is held for an answer.";

const FINISH_THE_REST: &str = "\
Finish what does not depend on the answer, then end your turn and say in \
your reply what is waiting for the person.";

const AFTER_FINISHING: &str = "\
Your reply stands as the person read it, so there is nothing more to write.";

/// What a call returns: a line or two for each question it touched, in the
/// order given, then one paragraph for each kind of outcome that asks
/// something of the agent, said once however many questions share it. The
/// call and this result stay in the conversation's history, so a question
/// is named by its id and its text and needs nothing else to be read.
pub(crate) fn result(touched: &[Touched<'_>]) -> String {
    let mut blocks = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut note = |text: String| {
        if !notes.contains(&text) {
            notes.push(text);
        }
    };
    for question in touched {
        let mut lines = vec![format!(
            "{}: {}",
            question.id,
            question.wording.question.trim()
        )];
        match &question.outcome {
            Outcome::Open => lines.push("  Open, not waiting.".to_owned()),
            Outcome::WaitsUnattended => {
                lines.push("  Waiting with the conversation.".to_owned());
                note(format!(
                    "{UNATTENDED} {WAITS_WITH_CONVERSATION} {FINISH_THE_REST}"
                ));
            }
            Outcome::WaitsAfterFinishing => {
                lines.push("  Waiting with the conversation.".to_owned());
                note(format!("{WAITS_WITH_CONVERSATION} {AFTER_FINISHING}"));
            }
            Outcome::Answered { answer, seen } => {
                if let Some(seen) = seen {
                    lines.push(
                        "  The person answered it as it read before your change reached them:"
                            .to_owned(),
                    );
                    lines.push(format!(
                        "<question_as_they_saw_it>\n{}\n</question_as_they_saw_it>",
                        shown(question.id, seen)
                    ));
                    note(ANSWERED_EARLIER_WORDING.to_owned());
                }
                let seen = seen.unwrap_or(question.wording);
                match answer {
                    PersonAnswer::Choices { indices } => {
                        lines.push("  The person picked:".to_owned());
                        lines.extend(
                            picked(seen, indices)
                                .into_iter()
                                .map(|option| format!("  {option}")),
                        );
                    }
                    PersonAnswer::Text { text } => {
                        lines.push("  The person wrote their own answer:".to_owned());
                        lines.push(format!(
                            "<{PERSON_ANSWER}>\n{}\n</{PERSON_ANSWER}>",
                            text.trim()
                        ));
                    }
                    PersonAnswer::UseJudgement => {
                        lines.push("  The person left this to you.".to_owned());
                        note(LEFT_TO_YOU.to_owned());
                    }
                }
            }
            Outcome::TimeRanOut => {
                lines.push("  No answer: the person's time limit ran out.".to_owned());
                note(TIME_RAN_OUT.to_owned());
            }
            Outcome::MessageInstead => {
                lines.push(
                    "  No answer yet: the person sent a message instead. Open, no longer waiting."
                        .to_owned(),
                );
                note(MESSAGE_INSTEAD.to_owned());
            }
            Outcome::Withdrawn => lines.push("  Withdrawn.".to_owned()),
        }
        blocks.push(lines.join("\n"));
    }
    blocks.extend(notes);
    blocks.join("\n\n")
}

// ── Refusals ─────────────────────────────────────────────────────────────────

/// The entry of a call that a refusal is about.
pub(crate) enum Entry<'a> {
    /// A new question, by its place in `ask`, counted from one.
    New(usize),
    /// A change to an open question, by the question's id.
    Change(&'a str),
}

impl std::fmt::Display for Entry<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::New(place) => write!(f, "Question {place} in `ask`"),
            Self::Change(id) => write!(f, "The change to {id}"),
        }
    }
}

/// Why a call was refused. A call is applied whole or not at all, so every
/// refusal says first that nothing was applied, then what was wrong, then
/// what to send.
///
/// A refusal reaches the agent as the detail of a tool error, which is cut
/// to its first line and to
/// [`swage_agent::agent::MAX_MODEL_TOOL_ERROR_DETAIL_CHARS`] characters
/// before a model reads it. So each is one line, and fits whole within that
/// for an id as long as `q9999`: what to send comes last, and is what a
/// longer one loses. "Correct the arguments and retry." follows every
/// refusal, outside that count, so each ends by saying what the correction
/// is.
pub(crate) enum Refusal<'a> {
    /// The call holds no entry in any of its three lists.
    NothingAsked,
    /// The question text is empty or blank.
    NoQuestionText(Entry<'a>),
    /// An option, by its place counted from one, lacks its label or its
    /// description.
    OptionIncomplete(Entry<'a>, usize),
    /// Two options of one question have this label.
    LabelsAlike(Entry<'a>, &'a str),
    /// One question is named by two entries of the call.
    NamedTwice(&'a str),
    /// No question the agent may change has this id.
    UnknownId(&'a str),
    /// The person answered before the change reached the question. The
    /// answer is delivered apart from this refusal, once.
    AlreadyAnswered(&'a str),
    AlreadyWithdrawn(&'a str),
    /// The question was removed: its turn ended, or its work was stopped.
    Closed(&'a str),
    /// The question was removed after the person's time limit on it had
    /// passed with no answer. It parts from [`Self::Closed`] where that one
    /// sends the agent to ask again, because the same question asked anew
    /// waits the limit out a second time. It has room for what to do and
    /// none for why: the texts that tell an agent of the limit as it passes
    /// ([`TIME_RAN_OUT`], [`time_limit_message`]) say what the limit is for.
    /// What it asks holds where the work no longer turns on the answer too,
    /// as when the call withdraws a question the person has since settled in
    /// a message: nothing is then left for them to decide.
    RanOut(&'a str),
    /// The question's time limit has run out once, and the call asks it to
    /// wait. The question is still open, which is what this text says that
    /// [`Self::RanOut`]'s does not: it can be reworded or withdrawn, and an
    /// answer can still come. So it forbids the same thing "as a new
    /// question", where [`Self::RanOut`]'s forbids asking it again: rewording
    /// this one is still allowed, and a new question would wait the limit
    /// out a second time.
    CannotWaitAgain(&'a str),
    /// The turn is being stopped.
    BeingStopped,
}

const NOTHING_APPLIED: &str = "Nothing in this call was applied.";
const CORRECT_AND_RESEND: &str = "Correct that and send the whole call again.";
const RESEND_WITHOUT: &str = "Resend the call without it if the rest is still wanted.";

/// The refusal as the agent reads it.
pub(crate) fn refusal(why: &Refusal<'_>) -> String {
    let (what, next) = match why {
        Refusal::NothingAsked => (
            "It named no question.".to_owned(),
            "Give at least one entry in `ask`, `change` or `withdraw`.",
        ),
        Refusal::NoQuestionText(entry @ Entry::New(_)) => (
            format!("{entry} has no text in `question`."),
            CORRECT_AND_RESEND,
        ),
        Refusal::NoQuestionText(entry @ Entry::Change(_)) => (
            format!(
                "{entry} has an empty `question`. Leave `question` out to keep the wording as it is."
            ),
            CORRECT_AND_RESEND,
        ),
        Refusal::OptionIncomplete(entry, place) => (
            format!("{entry}: option {place} needs both a `label` and a `description`."),
            CORRECT_AND_RESEND,
        ),
        Refusal::LabelsAlike(entry, label) => (
            format!(
                "{entry}: two options have the label \"{label}\", and the person could not tell them apart."
            ),
            CORRECT_AND_RESEND,
        ),
        Refusal::NamedTwice(id) => (
            format!(
                "{id} is named by more than one entry. Put everything for one question in a single entry."
            ),
            CORRECT_AND_RESEND,
        ),
        Refusal::UnknownId(id) => (
            format!(
                "No question of yours has the id {id}. A question's id is the one this tool's result gave it when you asked; a new question goes in `ask`, which takes no id."
            ),
            CORRECT_AND_RESEND,
        ),
        Refusal::AlreadyAnswered(id) => (
            format!(
                "{id} has been answered, so it can no longer be changed or withdrawn. If you have not read the answer yet, it reaches you as a message of its own."
            ),
            RESEND_WITHOUT,
        ),
        Refusal::AlreadyWithdrawn(id) => (
            format!(
                "{id} was withdrawn. If its answer is needed after all, ask it as a new question."
            ),
            RESEND_WITHOUT,
        ),
        Refusal::Closed(id) => (
            format!(
                "{id} is closed and no longer in front of the person. If the work still needs its answer, ask it as a new question."
            ),
            RESEND_WITHOUT,
        ),
        Refusal::RanOut(id) => (
            format!(
                "{id} is closed: the person's time limit passed with no answer, which is not agreement. Do not ask the same thing again: go on by your judgement, leave undone what only they can decide, and say in your reply what still needs them."
            ),
            RESEND_WITHOUT,
        ),
        Refusal::CannotWaitAgain(id) => (
            format!(
                "{id} is open but cannot wait again: the person's time limit has passed once. Go on without the answer, and do not ask the same thing as a new question. You can still reword or withdraw it, and any answer reaches you as a message."
            ),
            RESEND_WITHOUT,
        ),
        Refusal::BeingStopped => {
            return format!(
                "{NOTHING_APPLIED} The person is stopping this work, so no question can be put to them now."
            );
        }
    };
    format!("{NOTHING_APPLIED} {what} {next}")
}

// ── An answer that arrives as a message ──────────────────────────────────────

/// What an answer message says of work that waited for it. The same message
/// may join the running turn or open a new one, and is written before that
/// is known, so the sentence holds either way.
const GO_ON: &str = "\
If your turn had ended to wait for this answer, the answer has started you \
again: go on with that work from where it stands.";

/// The wording the person answered, where the agent has changed the
/// question since.
fn changed_since(id: &str, now: Option<&QuestionWording>) -> String {
    now.map_or_else(String::new, |now| {
        format!(
            "\n\nYou changed the question after the person had it before them, and they did not \
             answer this wording. Judge whether their answer still settles it, and ask again if \
             it does not.\n\n\
             <question_as_you_changed_it>\n{}\n</question_as_you_changed_it>",
            shown(id, now)
        )
    })
}

/// The message an answer arrives as when no call is waiting for it: with a
/// later request of the running turn, or as the opening message of the turn
/// the answer starts. It is a message from the person, so their own words,
/// where they wrote any, come first and bare, as in any message of theirs.
/// Everything Swage adds follows in a platform note, which the orientation
/// has told the model to expect after a sender's words. Where the person
/// picked from the options or left the question to the agent, they wrote
/// nothing, and the note says so.
///
/// `seen` is the wording the person answered. `now` is the question's
/// current wording where it differs. The message is read again turns later
/// and may outlast the call that asked, so it carries the whole question.
pub(crate) fn answer_message(
    id: &str,
    seen: &QuestionWording,
    now: Option<&QuestionWording>,
    answer: &PersonAnswer,
) -> String {
    let question = format!(
        "<question_answered>\n{}\n</question_answered>",
        shown(id, seen)
    );
    let changed = changed_since(id, now);
    match answer {
        PersonAnswer::Text { text } => format!(
            "{}\n\n\
             [Platform note: Swage added what follows. The words above are the person's own, \
             written in answer to a question you put to them with `{TOOL}`, which is below as \
             they saw it. {GO_ON}]\n\n\
             {question}{changed}",
            text.trim()
        ),
        PersonAnswer::Choices { indices } => format!(
            "[Platform note: Swage wrote this message, and the person typed none of it. It brings \
             their answer to a question you put to them with `{TOOL}`: they picked from the \
             answers you offered. The question is below as they saw it, and then what they \
             picked. {GO_ON}]\n\n\
             {question}\n\n\
             <picked>\n{}\n</picked>{changed}",
            picked(seen, indices).join("\n")
        ),
        PersonAnswer::UseJudgement => format!(
            "[Platform note: Swage wrote this message, and the person typed none of it. They \
             read a question you put to them with `{TOOL}`, which is below as they saw it, and \
             left it to you. Decide it as you judge best for their work, and say in your reply \
             what you chose. {GO_ON}]\n\n\
             {question}{changed}"
        ),
    }
}

/// The message that starts the agent again when a question it left waiting
/// with the conversation ran past the person's time limit and the turn that
/// asked is over. A turn still at work is told as it comes to its end, by
/// [`time_limit_after_reply`]. This is for a turn that had ended before the
/// limit ran out, or that ended before it could be told. It is from the
/// platform and arrives on the person's side of the conversation, so it says
/// first who it is from. It is written once that turn is over and read at
/// the start of a later one. Where the turn had ended before the limit ran
/// out, the question went with the limit. Where it ended after, the question
/// went with the turn, unless the person had begun an answer by then. An
/// answer they send before this message is delivered takes its place, so one
/// that comes late all the same is queued after it. The writer cannot know
/// which of these the reader will find, so the text says nothing of where
/// the question now stands. It says that no answer is to be counted on and
/// that one which came late all the same is the thing to go by. It says why
/// the limit is there, because an agent that is not told asks the same thing
/// again and waits the limit out a second time.
pub(crate) fn time_limit_message(id: &str, wording: &QuestionWording) -> String {
    format!(
        "This is from Swage, not the person. A question you left waiting for them has had no \
         answer within the time they allow an agent to wait:\n\n\
         <question_unanswered>\n{}\n</question_unanswered>\n\n\
         That is no answer, and no agreement to anything the question proposed. The question \
         waits no longer, and no answer to it is to be counted on. If the person answered late \
         all the same, their answer is a message of its own after this one: go by it. If there \
         is none, do not hold the work for one or ask the question again: the person set the \
         time limit so that work goes on without them. Take up the work that waited and work \
         round the gap: go on by your own judgement, leave undone what only they can decide, \
         and say in your reply what you went by and what still needs them.",
        shown(id, wording)
    )
}

/// What follows [`TIME_RAN_OUT`] where an agent reads it after a reply it
/// took to be its last. Nothing in what the agent is shown tells this moment
/// from the start of a later turn: in both, a message from the platform
/// follows its own reply. So the text says which it is. The turn's reply is
/// the text of all its rounds, and this round's is already the person's to
/// read, so what the agent writes next is added to it. An agent that is not
/// told writes its whole reply a second time, or answers Swage where the
/// person reads it.
const REPLY_GOES_ON: &str = "\
This turn has not ended. The reply you have just given stands, and what you \
write now is added to the end of it, so go on from it without repeating it.";

/// What an agent is told of the questions whose wait ran past the person's
/// time limit while its turn was at work and no call stayed for them, as in
/// work nobody attends. It follows the reply the agent has just given, as a
/// user-role message, before the turn ends, so it says first who it is from.
/// The agent is where a call that waited the limit out is, with the turn
/// running and the question still in front of the person, so it is told the
/// same thing, once for all the questions, and then that its reply goes on.
/// A question the person answers before this is given is left out of it:
/// their answer reaches the agent in its place.
///
/// Each entry is a question's id and the wording that ran out.
pub(crate) fn time_limit_after_reply(unanswered: &[(&str, &QuestionWording)]) -> String {
    let questions = unanswered
        .iter()
        .map(|(id, wording)| shown(id, wording))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "This is from Swage, not the person. It is about what you left waiting for them while \
         you worked:\n\n\
         <questions_unanswered>\n{questions}\n</questions_unanswered>\n\n\
         {TIME_RAN_OUT}\n\n\
         {REPLY_GOES_ON}"
    )
}

// ── Finishing with questions open ────────────────────────────────────────────

/// A question the agent is shown as it finishes.
pub(crate) struct Listed<'a> {
    pub(crate) id: &'a str,
    pub(crate) wording: &'a QuestionWording,
    /// Whether the person has begun an answer and not yet sent or dropped
    /// it.
    pub(crate) answer_begun: bool,
}

/// The one request an agent gets when it has given a reply with no calls
/// while questions it does not wait for are open. It follows the agent's own
/// reply as a user-role message, so it says first who it is from. The
/// judgement is the agent's: whether its finished work can do without each
/// answer. The request gives it what that takes: the questions as they
/// stand, what each choice brings about, and that nothing it writes now
/// reaches the person, so that it neither repeats its reply nor explains
/// itself to nobody.
pub(crate) fn open_questions(listed: &[Listed<'_>]) -> String {
    let questions = listed
        .iter()
        .map(|question| {
            let mut text = shown(question.id, question.wording);
            if question.answer_begun {
                text.push_str("\n  The person has begun an answer.");
            }
            text
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "This is from Swage, not the person. Your reply is finished and they have read it. Still \
         open, of the questions you asked without waiting:\n\n\
         <open_questions>\n{questions}\n</open_questions>\n\n\
         Decide what becomes of each. Where the work still needs an answer, or the answer could \
         change what you did, make the question wait: give it `wait: true` in the `change` \
         list of `{TOOL}`, and reword it there if what you have learned since changes what to \
         ask. It then waits on after you stop, until the person answers or a time limit they \
         may have set on an agent's wait runs out, and either starts you again: with their \
         answer, or with word that the time ran out. A question you leave as it is, is removed \
         when you stop, and one you withdraw is removed at once. One the person has begun to \
         answer stays until they send the answer or drop it, and an answer they send starts \
         you again.\n\n\
         Your reply stands as they read it. Nothing you write now is shown to them unless you \
         take the work up again with your other tools, so write nothing: call `{TOOL}`, or \
         stop."
    )
}
