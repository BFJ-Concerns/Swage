//! Conversations, as the sidebar starts and deletes them and the
//! conversation view branches, stops and attaches material to one.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const CONVERSATION: ResourceRoutes = ResourceRoutes {
    resource: configuration::CONVERSATION,
    about: "Read, start, branch, stop or delete this installation's conversations, this one \
        included, and remove material attached to one. Each conversation is a session in a \
        topic, or in the general scope where it was started in none, and runs on one or more \
        threads: the thread it began on, and each branch taken from an earlier message of it.\n\n\
        It applies when the person asks what conversations they have or what was said in \
        one, or asks for a conversation to be started, branched from a message, a branch to be \
        set aside, a running conversation to be stopped, a conversation to be deleted, or a \
        file or a folder's material to be taken out of a conversation. Starting a conversation \
        here makes an empty one, on the agent, model and effort given or the topic's defaults; \
        nothing here sends a message to it or changes the agent, model, effort or permissions \
        of one already started.\n\n\
        A branch copies its thread's messages up to the message it is taken from, or up to the \
        one before it where `before` is true, and continues separately from there; the thread \
        it came from is unchanged. Setting a branch aside keeps its messages and stops it \
        taking turns. Stopping a conversation ends the turn it is running, as the person's \
        Stop does. Deleting a conversation deletes all of its threads and messages and cannot \
        be undone, so say so to the person before deleting one they have not plainly asked to \
        lose. This conversation cannot be stopped or deleted from here: to stop, end your \
        reply.\n\n\
        Material is reference material attached to a conversation, from a file or a folder, \
        that its turns read. Archiving it takes it out of the conversation's turns from then \
        on; the file or folder it came from is left as it is.",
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
        "list_session_materials",
        "archive_material",
    ],
    admits: &[],
};

#[cfg(test)]
mod tests;
