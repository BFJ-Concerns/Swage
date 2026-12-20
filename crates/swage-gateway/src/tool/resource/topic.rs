//! Topics, as the sidebar creates and deletes them and a topic's own
//! settings page changes its name, its folders and the surfaces its
//! sessions open with.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const TOPIC: ResourceRoutes = ResourceRoutes {
    resource: configuration::TOPIC,
    about: "Read, create, change or delete this installation's topics. A topic is shared \
        context that sessions are started in: it has its own memory, its own files and \
        configuration, the folders on this machine its sessions work in, and the surfaces \
        each of its new sessions opens with. The general scope, which `list_topics` gives \
        apart from the others, holds every session started in no topic; it cannot be \
        deleted.\n\n\
        It applies when the person asks which topics exist or how one is set up, or asks for \
        a topic to be created, renamed, described, tagged or deleted, for a folder to be \
        attached to a topic, detached from it, trusted, no longer trusted or pointed at the \
        place it has moved to, or for a saved surface to open in every new session of a \
        topic or to stop doing so. A topic's security checks and the preset its sessions \
        start under are `security_settings`'s, and the agents it offers are \
        `agent_definition`'s.\n\n\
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
        it, for the reason given.",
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
