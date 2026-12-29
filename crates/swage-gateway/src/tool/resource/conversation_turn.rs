//! Messages sent to a conversation and the controls run on its replies, as
//! the person does them in the conversation view: sending, Edit and
//! resend, Ask again, Retry and a plugin's reply control. Each starts a
//! turn that runs with that conversation's own agent and grants, held to the
//! limits of an agent that sent it, which stands in for the person
//! ([`crate::stand_in`]).

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const CONVERSATION_TURN: ResourceRoutes = ResourceRoutes {
    resource: configuration::CONVERSATION_TURN,
    about: "Send a message to another conversation in the person's place, send one of its \
        earlier messages again, or run a control a plugin offers on one of its replies. \
        Each starts a turn there, or waits behind the one running, and that turn has that \
        conversation's agent and tools and is held to your limits as well as its own. Use \
        it when the person asks for one of these. Send what they asked to be sent, in \
        their words where they gave them, since the agent there reads it as theirs. It is \
        recorded as yours.\n\n\
        `submit_turn` answers with the turn's id, and `get_turn` reads what became of it. \
        Where `conversation`'s `list_conversation_branches` shows more than one branch, \
        name the one meant in `thread_id`: without it the message goes on the first, which \
        need not be the one the person is reading.\n\n\
        To edit and resend a message, ask again, or retry a turn that failed, read \
        `explain` for `submit_turn` first, which says how the earlier request is put \
        together. A request the person did not type, such as a schedule's run, a \
        workflow's prompt or a delegated brief, cannot be sent again, nor can one with no \
        message of theirs in the thread. Tell them so, and send nothing else in its place.\n\n\
        Your own work is not reached from here: this conversation, where you talk by \
        replying, one that started it, one it started, or one started by the same work. A \
        conversation you opened with `conversation` is reached like any other.",
    about_other_tools: &[],
    operations: &[
        "submit_turn",
        "get_turn",
        "list_reply_controls",
        "invoke_offered_reply_control",
        "invoke_reply_control",
    ],
    admits: &[
        "submit_turn",
        "invoke_offered_reply_control",
        "invoke_reply_control",
    ],
    limits: |_, _| false,
};

#[cfg(test)]
mod tests;
