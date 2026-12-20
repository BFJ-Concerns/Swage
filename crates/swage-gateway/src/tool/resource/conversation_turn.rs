//! Messages sent to a conversation and the controls run on its replies, as
//! the person does them in the conversation view: sending, Edit and
//! resend, Ask again, Retry and a plugin's reply control. Each starts a
//! turn that runs with that conversation's own agent and grants, so an
//! agent doing one stands in for the person ([`crate::stand_in`]).

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const CONVERSATION_TURN: ResourceRoutes = ResourceRoutes {
    resource: configuration::CONVERSATION_TURN,
    about: "Send a message to another conversation in the person's place, send one of its \
        earlier messages again, and run a control a plugin offers on one of its replies. Each \
        starts a turn in that conversation, or waits behind the one it is running, and the \
        turn runs with that conversation's own agent, tools and permissions, not yours.\n\n\
        It applies when the person asks you to send something to another conversation, to \
        edit and resend or ask again there, to retry a reply that failed, or to run a reply's \
        control. Send what the person asked to be sent, in their words where they gave them; \
        the conversation's agent reads it as the person's message.\n\n\
        `submit_turn` sends `message` on the branch `thread_id`, or on the conversation's \
        current branch when it is absent, and answers the turn's id; `get_turn` reads \
        whether it is waiting, running or ended, and its reply. The three ways the person \
        sends again are built from it:\n\
        - Edit and resend: take a branch before the message with `conversation`'s \
        `create_conversation_branch` (`before` true), then send the edited text on that branch.\n\
        - Ask again: take a branch before the request the reply answered in the same way, \
        then send that request's text on it, with its attachments.\n\
        - Retry: where the last turn failed, send its request's text again on the same \
        branch with `retry_of` naming the failed turn.\n\
        Read the thread with `conversation`'s `get_thread` first, to find the message, its \
        text and its turn.\n\n\
        `list_reply_controls` lists the controls plugins offer on the conversation's \
        replies; running one runs plugin code against that reply and can start a fresh reply \
        on a branch of its own.\n\n\
        Your own work is not reached from here: this conversation, one that started it, one \
        it started, or one started by the same work. Talk in this conversation by replying. \
        Every message sent and control run here is recorded as yours, not as the person's.",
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
};

#[cfg(test)]
mod tests;
