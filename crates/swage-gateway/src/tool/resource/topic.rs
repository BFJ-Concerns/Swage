//! Topics, as the sidebar creates and deletes them and a topic's own
//! settings page changes its name, its folders and the surfaces its
//! sessions open with.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const TOPIC: ResourceRoutes = ResourceRoutes {
    resource: configuration::TOPIC,
    about: "Read, create, change or delete this installation's topics. A topic is shared \
        context that sessions are started in: it has its own memory, its own files and \
        configuration, the folders on this machine its sessions work in, the surfaces each \
        of its new sessions opens with, and the agent its new sessions start with. The \
        general scope, which `list_topics` gives apart from the others, holds every session \
        started in no topic; it cannot be deleted.\n\n\
        It applies when the person asks which topics exist or how one is set up, or asks for \
        a topic to be created, renamed, described, tagged or deleted, for a folder to be \
        attached to a topic, detached from it, trusted, no longer trusted or pointed at the \
        place it has moved to, for a saved surface to open in every new session of a topic \
        or to stop doing so, or for new sessions in a topic, or in the whole installation, \
        to start with another agent. A topic's security checks and the preset its sessions \
        start under are `security_settings`'s, and an agent is made, changed or deleted with \
        `agent_definition`.\n\n\
        A rename changes the name people see and nothing else: the topic's memory, files and \
        configuration stay in the directory named by its `slug`, which never changes. \
        Deleting a topic deletes every session in it, and cannot be undone, so say so to the \
        person before deleting one whose sessions they have not plainly asked to lose. The \
        topic this session is in cannot be deleted from here.\n\n\
        A folder attached to a topic is one its sessions may read, and change where its \
        permissions include `write`; a trusted folder's instruction files are also read into \
        every session's context. Attaching, trusting or relinking a folder therefore widens \
        what later sessions can reach, and the person may be asked to approve it. Detaching \
        a folder leaves the folder and its files as they are. A folder listed with \
        `is_missing` true and a `path_error` may well exist: the gateway could not look at \
        it, for the reason given.\n\n\
        `set_default_agent` chooses the agent that new sessions start with where none is \
        named for them. Its body gives `topic_id` and `agent_id`. With a topic's id the \
        choice is that topic's own, and takes an agent that can be selected in that topic. \
        With `topic_id` null it is the installation's, which every topic without a choice of \
        its own follows, and takes a global agent or the built-in assistant. Null as \
        `agent_id` clears the choice, so that a topic follows the installation's again, and \
        the installation starts its sessions with the built-in assistant.\n\n\
        Two readings give the agents to choose from and the choice that stands: \
        `list_topic_agent_definitions` for any topic, whichever one this session is in, and \
        `list_general_agent_definitions` for the installation, whose choice sessions started \
        in no topic follow. `agent_id` is the `id` of an agent listed there as `selectable`, \
        and `display_name` is the name the person knows it by. `is_default` marks the agent \
        new sessions there start with now, by a topic's own choice or by following the \
        installation's. `default_agent` is the choice made there, absent where none has \
        been; where it names an agent that `is_default` does not mark, that agent has been \
        deleted or can no longer be selected, and sessions start with the built-in assistant \
        until another is chosen.\n\n\
        Sessions already started keep their agent. A session started afterwards with no \
        agent named runs under the chosen agent's instructions and tool grants, so the \
        person may be asked to approve the change.",
    operations: &[
        "list_topics",
        "get_topic",
        "create_topic",
        "update_topic",
        "delete_topic",
        "list_topic_workspaces",
        "attach_topic_workspace",
        "update_topic_workspace_trust",
        "relink_topic_workspace",
        "detach_topic_workspace",
        "list_topic_default_surfaces",
        "add_topic_default_surface",
        "remove_topic_default_surface",
        "list_general_agent_definitions",
        "list_topic_agent_definitions",
        "set_default_agent",
    ],
    admits: &[
        "set_default_agent",
        "attach_topic_workspace",
        "update_topic_workspace_trust",
        "relink_topic_workspace",
    ],
};

#[cfg(test)]
mod tests;
