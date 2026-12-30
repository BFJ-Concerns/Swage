//! Topics, as the sidebar creates and deletes them and a topic's own
//! settings page changes its name, its folders and the surfaces its
//! sessions open with.

use swage_tool::configuration;
use swage_tool::tool::AboutOtherTools;

use super::ResourceRoutes;

pub(super) const AGENT_ROUTES: &[&str] = &[
    "list_general_agent_definitions",
    "list_topic_agent_definitions",
    "set_default_agent",
];

pub(super) const TOPIC: ResourceRoutes = ResourceRoutes {
    resource: configuration::TOPIC,
    about: "Read, create, change or delete this installation's topics. A topic is shared \
        context that sessions are started in: its own memory, files and configuration, the \
        folders on this machine its sessions work in, and the surfaces each new session \
        opens with. Sessions started in no topic are in the general scope, which cannot be \
        deleted.\n\n\
        Use it when the person asks about a topic, or for one to be created, renamed, \
        described, tagged or deleted, a folder to be attached to it, detached, trusted or \
        pointed at the place it has moved to, or a saved surface to open in its new \
        sessions. A topic's security checks, and the preset its new sessions start under, \
        are read and changed with `security_settings`. The agent its new sessions start \
        with is chosen with `agent_definition`, as the installation's is.\n\n\
        Deleting a topic deletes every session in it, with the folder Swage made for each \
        one's files unless something else uses it, and cannot be undone. The topic this \
        session is in cannot be deleted from here. Before you delete one, warn the person \
        of the loss unless they have plainly asked for it, and tell them what stays: the \
        topic's settings, agents and memory under `topics/<slug>` in Swage's data folder, \
        any files from schedules or earlier work under `scratch/topics/<slug>/sessions`, \
        and the attached folders, untouched. Afterwards tell them what was deleted and \
        stopped, and the `path` and reason (`because`) of each of `folders_kept`.\n\n\
        Sessions may read an attached folder, and change it where its `permissions` \
        include `write`. A trusted folder's instruction files are also read into every \
        session. Use `list_directories` to find the full path of a folder the person \
        names, or one that has gone missing: with `nearest` true it starts from the \
        nearest folder above `path` that can be opened. A folder listed with `path_error` \
        may well exist, since that is only why the gateway could not look. One listed with \
        `leads_to` has had a link put into its path since it was attached, and gives \
        agents no access until it is relinked. Tell the person where it leads, and relink \
        it there only once they say that is the folder they mean.",
    about_other_tools: &[
        AboutOtherTools {
            tools: &["security_settings"],
            text: " A topic's security checks, and the preset its new sessions start under, \
                are read and changed with `security_settings`.",
        },
        AboutOtherTools {
            tools: &["agent_definition"],
            text: " The agent its new sessions start with is chosen with `agent_definition`, as \
                the installation's is.",
        },
    ],
    operations: &[
        "list_topics",
        "get_topic",
        "create_topic",
        "update_topic",
        "delete_topic",
        "list_topic_workspaces",
        "list_directories",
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
        "list_directories",
        "set_default_agent",
        "attach_topic_workspace",
        "update_topic_workspace_trust",
        "relink_topic_workspace",
    ],
    limits: |_, _| false,
};

/// The operations whose body names, as `path`, a folder the topic's agents
/// are then given.
pub(super) const GIVE_A_FOLDER: &[&str] = &["attach_topic_workspace", "relink_topic_workspace"];

#[cfg(test)]
mod tests;
