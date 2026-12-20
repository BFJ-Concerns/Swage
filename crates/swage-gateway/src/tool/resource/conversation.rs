//! Conversations, as the sidebar starts and deletes them, and the
//! conversation view and its composer branch, stop, move to another model,
//! attach material to and run a reply's controls on one.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const CONVERSATION: ResourceRoutes = ResourceRoutes {
    resource: configuration::CONVERSATION,
    about: "Read, start, branch, stop or delete this installation's conversations, this one \
        included, choose the model one runs on, attach reference material to one or remove \
        it, and run a plugin's control on a reply. Each conversation is a session in a topic, \
        or in the general scope where it was started in none, and runs on one or more \
        threads: the thread it began on, and each branch taken from an earlier message of \
        it.\n\n\
        It applies when the person asks what conversations they have or what was said in \
        one, or asks for a conversation to be started, branched from a message, a branch to \
        be set aside, a running conversation to be stopped, a conversation to be deleted or \
        moved to another model, text to be attached to one or taken out of it, or a control a \
        plugin offers on a reply to be run. Starting a conversation here makes an empty one, \
        on the agent, model and effort given or the topic's defaults; nothing here sends a \
        message to one. Its effort is `session_effort`'s and its permissions \
        `security_settings`'s.\n\n\
        A branch copies its thread's messages up to the message it is taken from, or up to \
        the one before it where `before` is true, and continues separately from there; the \
        thread it came from is unchanged. Setting a branch aside keeps its messages and stops \
        it taking turns. Stopping a conversation ends the turn it is running, as the person's \
        Stop does. Deleting a conversation deletes all of its threads and messages and cannot \
        be undone, so say so to the person before deleting one they have not plainly asked \
        to lose. This conversation cannot be stopped or deleted from here, and its replies' \
        controls are the person's to run: to stop, end your reply.\n\n\
        A conversation's model applies from its next turn; a turn already running keeps its \
        own. The next request on another model cannot reuse what a provider cached for the \
        last one, so it can cost more; say so where the person may not expect it. Reference material is text attached to a conversation \
        or a topic that its turns read; attaching it takes the text itself, so read a file \
        first to attach what it holds. Archiving material takes it out of the turns from then \
        on; the file or folder it came from is left as it is. A reply control runs plugin \
        code against a recorded reply, with the text given where it takes one, and can start \
        a fresh reply in that conversation.",
    operations: &[
        "list_recent_sessions",
        "list_conversations",
        "list_topic_sessions",
        "get_conversation",
        "create_conversation",
        "create_topic_session",
        "list_conversation_branches",
        "get_thread",
        "create_conversation_branch",
        "abandon_thread",
        "cancel_conversation_turn",
        "delete_conversation",
        "set_conversation_model",
        "list_session_materials",
        "create_material",
        "archive_material",
        "list_reply_controls",
        "invoke_offered_reply_control",
        "invoke_reply_control",
    ],
    admits: &[],
};

#[cfg(test)]
mod tests;
