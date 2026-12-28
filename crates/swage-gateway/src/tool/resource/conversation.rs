//! Conversations, as the sidebar starts and deletes them, and the
//! conversation view and its composer branch, stop, move to another model
//! and attach material to one. Sending a message, and running a reply's
//! controls, are `conversation_turn`'s.

use swage_tool::configuration;
use swage_tool::tool::AboutOtherTools;

use super::ResourceRoutes;

pub(super) const CONVERSATION: ResourceRoutes = ResourceRoutes {
    resource: configuration::CONVERSATION,
    about: "Read, start, branch, stop or delete this installation's conversations, this one \
        included, choose the model one runs on and the reasoning effort it asks for, and \
        attach reference material to one or remove it. Each conversation is a session in a \
        topic, \
        or in the general scope where it was started in none, and runs on one or more \
        threads: the thread it began on, and each branch taken from an earlier message of \
        it.\n\n\
        It applies when the person asks what conversations they have or what was said in \
        one, or asks for a conversation to be started, branched from a message, a branch to \
        be set aside, a running conversation to be stopped, a conversation to be deleted, \
        moved to another model or run with more or less reasoning, or text to be attached to \
        one or taken out of it. Starting a \
        conversation here makes an empty one, on the agent, model, effort and way of running \
        given or the topic's defaults. You can give one no freer than this conversation's. \
        Sending a message to one, and running a plugin's control on a \
        reply, are `conversation_turn`'s. It applies too when they \
        ask for an agent, you or another conversation's, to work more freely or more \
        strictly.\n\n\
        How freely a conversation's agent works is its permission preset, which \
        `get_permission_preset` reads. From the strictest, each with the name the person \
        sees:\n\
        - `workspace`, “Only what you gave it”: it has what the person gave it, and asks for \
        anything else.\n\
        - `takes_what_it_needs`, “Gets what it needs”: it has anything else for a turn as soon \
        as it names it, and asks for what is on the person's list of things that wait for their \
        yes.\n\
        - `unrestricted_but_asks`, “No limits, but asks about the short list”: it has \
        everything, and asks for what is on that list.\n\
        - `unrestricted`, “No limits”: it runs commands outside the sandbox and asks nothing, \
        even before changing the limits or the list. Swage tells the person afterwards what \
        changed. The other presets ask before changing limits unless questions are skipped.\n\
        With any preset, `ask_before_changes` separately makes each change wait for the \
        person's yes.\n\n\
        Use `switch_permission_preset` only when the person asks for a change. Do not suggest \
        a freer way past a question or a refusal. Send both `preset` and `ask_before_changes`, \
        keeping whichever they did not ask to change. Omitting `ask_before_changes` turns it \
        off. Swage asks for any permission the calling turn needs, so you need not ask first. \
        A change applies from the conversation's next turn, and making another \
        conversation stricter stops the turn it is running. The list, and the way new \
        conversations run, are changed with `security_settings`.\n\n\
        A branch copies its thread's messages up to the message it is taken from, or up to \
        the one before it where `before` is true, and continues separately from there; the \
        thread it came from is unchanged. Setting a branch aside keeps its messages and stops \
        it taking turns. Stopping a conversation ends the turn it is running, as the person's \
        Stop does. Deleting a conversation deletes all of its threads and messages, and the \
        folder Swage made for its agent's files unless something else uses that folder, and cannot \
        be undone, so say so to the person before deleting one they have not plainly asked \
        to lose. This conversation cannot be stopped or deleted from here: to stop, end your \
        reply.\n\n\
        A conversation's model applies from its next turn; a turn already running keeps its \
        own. The next request on another model cannot reuse what a provider cached for the \
        last one, so it can cost more; say so where the person may not expect it. When you \
        change the model of this conversation, or of one the person reaches from a linked \
        chat, Swage asks them to keep it and puts the old model back after ten minutes unless \
        they do, so tell them it is on trial until they say \"keep it\", and do not report it \
        as settled.\n\n\
        A conversation's effort is how hard its model is asked to reason on each turn. \
        `get_conversation_effort` returns the level chosen for it as `effort` and nothing else, \
        and leaves `effort` out where none is chosen and each turn takes its model's default. \
        `set_conversation_effort` chooses a level, or with `effort` null clears the choice. A \
        change applies from the conversation's next turn; a turn already running keeps its own. \
        The levels a model is served at are in `model_list`, where you have that tool. On some \
        models a request at a different effort from the request before it loses the provider's \
        prompt cache, and the conversation's next turn then pays for the whole conversation \
        again where it would have read most of it from the cache. That is so where the \
        conversation's model has `effort_change_costs_cache` true in `model_provider`, and \
        where nothing describes the model or you do not have that tool, since the loss cannot \
        then be ruled out. The person's Effort menu asks them before it makes a change that \
        costs the cache, and `set_conversation_effort` makes the change as given. So where a \
        change costs the cache and the person has asked for a different effort without showing \
        that they know of the cost, say what it costs and make the change once they agree. For \
        this conversation, `session_effort`, where you have it, reads the effort together with \
        the levels on offer and whether a change costs the cache.\n\n\
        Reference material is text attached to a conversation or a topic that its turns \
        read; attaching it takes the text itself, so read a file first to attach what it \
        holds. Archiving material takes it out of the turns from then on; the file or folder \
        it came from is left as it is.",
    about_other_tools: &[AboutOtherTools {
        tools: &["conversation_turn"],
        text: " Sending a message to one, and running a plugin's control on a \
        reply, are `conversation_turn`'s.",
    }],
    operations: &[
        "list_recent_sessions",
        "list_conversations",
        "search_conversations",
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
        "get_conversation_effort",
        "set_conversation_effort",
        "get_permission_preset",
        "switch_permission_preset",
        "list_session_materials",
        "create_material",
        "archive_material",
    ],
    admits: &[],
    limits: |operation, _| operation == "switch_permission_preset",
};

#[cfg(test)]
mod tests;
