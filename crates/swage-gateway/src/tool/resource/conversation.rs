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
        included, choose the model, the effort and the freedom one works with, and attach \
        reference material to one. Use it when the person asks for any of these or about \
        them, as when they want an agent, you or another conversation's, to work more \
        freely or more strictly. Sending a message to one, and running a plugin's control \
        on a reply, are `conversation_turn`'s.\n\n\
        A conversation belongs to a topic or to the general scope, and has one or more \
        threads: the one it began on, and each branch taken from an earlier message. One \
        you start is empty, takes its topic's defaults for what you leave out, and can be \
        no freer than this one.\n\n\
        How freely a conversation's agent works is its permission preset. From the \
        strictest, each with the name the person sees: `workspace` (“Only what you gave \
        it”), `takes_what_it_needs` (“Gets what it needs”), `unrestricted_but_asks` (“No \
        limits, but asks about the short list”) and `unrestricted` (“No limits”). That \
        list, and the preset new conversations start on, are changed with \
        `security_settings`. Switch a preset only when the person asks for it, and never \
        offer a freer one as a way past a question or a refusal. Send `ask_before_changes` \
        as it stands unless they asked to change it: left out, it is turned off.\n\n\
        A new model, effort or preset applies from the conversation's next turn, and a \
        stricter preset stops the turn another conversation is running. Another model, and \
        on some models another effort, loses the provider's prompt cache, so that turn \
        pays for the whole conversation again. Tell the person where they may not expect \
        it. For a change of effort, get their agreement first unless you know that the \
        model's cache survives one. `model_provider` lists that for each model as \
        `effort_change_costs_cache`, true where the cache is lost. For this \
        conversation's own effort use `session_effort`; `get_conversation_effort` and \
        `set_conversation_effort` here are for another conversation's. A new model for \
        this conversation, or for one the person reaches from a linked chat, is on trial: \
        Swage puts the old one back after ten minutes unless they say \"keep it\". Tell \
        them so, and do not report it as settled.\n\n\
        Deleting a conversation deletes its threads and messages, and the folder Swage \
        made for its files unless something else uses it, and cannot be undone. Say so \
        first, unless the person has plainly asked to lose them. This conversation cannot \
        be stopped or deleted from here: to stop, end your reply.",
    about_other_tools: &[
        AboutOtherTools {
            tools: &["conversation_turn"],
            text: " Sending a message to one, and running a plugin's control on a reply, are \
                `conversation_turn`'s.",
        },
        AboutOtherTools {
            tools: &["security_settings"],
            text: " That list, and the preset new conversations start on, are changed with \
                `security_settings`.",
        },
        AboutOtherTools {
            tools: &["model_provider"],
            text: " `model_provider` lists that for each model as `effort_change_costs_cache`, \
                true where the cache is lost.",
        },
        AboutOtherTools {
            tools: &["session_effort"],
            text: " For this conversation's own effort use `session_effort`; \
                `get_conversation_effort` and `set_conversation_effort` here are for another \
                conversation's.",
        },
    ],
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
