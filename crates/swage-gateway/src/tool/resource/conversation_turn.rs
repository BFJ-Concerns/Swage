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
        earlier messages again, and run a control a plugin offers on one of its replies. Each \
        starts a turn in that conversation, or waits behind the one it is running, and the \
        turn runs with that conversation's own agent and tools, held to your limits as well as \
        its own: what you would have to ask the person for, it has to ask for, and what you \
        cannot have, it cannot.\n\n\
        It applies when the person asks you to send something to another conversation, to \
        edit and resend or ask again there, to retry a reply that failed, or to run a reply's \
        control. Send what the person asked to be sent, in their words where they gave them; \
        the conversation's agent reads it as the person's message.\n\n\
        `submit_turn` sends `message`, with any `attachments`, on the branch `thread_id`, \
        and answers the turn's id; `get_turn` reads whether it is waiting, running or ended, \
        and its reply. Without `thread_id` the message goes on the conversation's first \
        branch, the one it began on, which need not be the one the person is reading or the \
        latest. So where `conversation`'s `list_conversation_branches` shows more than one, \
        name the branch.\n\n\
        The person's three ways of sending again are built from `conversation`'s `get_thread`, \
        whose messages give each one's `turn_id`, its `attachments` and, where its recorded \
        `content` was rewritten when it was admitted, the text as it was sent in \
        `submitted_content`. Use `submitted_content` where it is present and `content` \
        otherwise. A turn's request is every message of the person's (`origin` `user`) that \
        carries the turn's `turn_id`, in order: several messages sent while a reply was running \
        are one request. Its text is their texts joined with a blank line (two newlines), and \
        its attachments are all of theirs, in order. Attachments go with every one of the \
        three:\n\
        - Edit and resend: take a branch before that message with `conversation`'s \
        `create_conversation_branch` (`before` true), then send the edited text on the new \
        branch with that message's attachments.\n\
        - Ask again: take a branch the same way before the first message of the turn's \
        request, then send the whole request, text and attachments, on the new branch.\n\
        - Retry, for a turn that failed: send the whole request again on the branch it failed \
        on, with `retry_of` naming the failed turn. It is taken as a retry only where the text \
        and the attachments are exactly the request's as built above; with any other text or \
        attachments, it is sent as a new request and nothing says so.\n\
        A request the person did not type, such as a schedule's run, a workflow's prompt or a \
        delegated brief, cannot be sent again from here; nor can a turn whose request has no \
        message of the person's in the thread. Tell the person so, and do not send something \
        else in its place.\n\n\
        `list_reply_controls` lists the controls plugins offer on the conversation's \
        replies; running one runs plugin code against that reply and can start a fresh reply \
        on a branch of its own.\n\n\
        Your own work is not reached from here: this conversation, one that started it, one \
        it started, or one started by the same work. A conversation you opened with \
        `conversation` is reached like any other. Talk in this conversation by replying. \
        Every message sent and control run here is recorded as yours, not as the person's.",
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
