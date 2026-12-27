//! Topics, as the sidebar creates and deletes them and a topic's own
//! settings page changes its name, its folders and the surfaces its
//! sessions open with.

use swage_tool::configuration;
use swage_tool::tool::AboutOtherTools;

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
        to start with another agent. A topic's security checks, and the preset its new \
        sessions start under, are read and changed with `security_settings`. An agent is made, \
        changed or deleted with `agent_definition`.\n\n\
        A rename changes the name people see and nothing else: the topic's memory, files and \
        configuration stay in the directory named by its `slug`, which never changes.\n\n\
        The topic this session is in cannot be deleted from here. Before calling `delete_topic`, \
        tell the person what stays. The topic's settings, agents and memory stay under \
        `topics/<slug>` in Swage's data folder. Files from schedules or earlier work may \
        remain under `scratch/topics/<slug>/sessions`. Attached folders and their files stay \
        untouched. Give both paths using the topic's `slug` from `list_topics` or `get_topic`.\n\n\
        Deleting a topic deletes every session in it and cannot be undone. Swage also removes \
        the folder it made for each session's files unless something else uses that folder. \
        Warn the person of these losses before deletion unless they have plainly asked to \
        lose the sessions.\n\n\
        After deletion, tell the person what was deleted and what was stopped. For each entry \
        in `folders_kept`, give the person its `path` and the reason in `because`.\n\n\
        `list_directories` finds the full path of a folder to attach or relink, so that the \
        person need not type it out. Use it when they name a folder without its full path, \
        and when a folder attached to a topic has gone missing and has to be pointed at the \
        place it is in now. It gives the names of the folders inside one folder on the \
        gateway's machine, hidden ones included, and never a file. `path`, given in `query`, \
        is the absolute path of the folder to look in; left out, the home directory is \
        listed. The answer gives that folder as `path`, the folders inside it as \
        `directories`, and the folder above it as `parent`, which the topmost folder lacks. \
        A listed folder's path is `path` joined with its name; list `parent` to look further \
        up. A name in the listing may be a link to another folder. A `path` that cannot \
        be opened is refused with the reason. With `nearest` true in `query`, the nearest \
        folder above it that can be opened is listed instead and the answer's `path` says \
        which one that is, so a search for a missing folder can start from the path it had. \
        The listing reads the gateway's machine outside this session's own folders, so the \
        person may be asked to approve a call, and a read-only session refuses it.\n\n\
        A folder attached to a topic is one its sessions may read, and change where its \
        permissions include `write`; a trusted folder's instruction files are also read into \
        every session's context. Attaching, trusting or relinking a folder therefore widens \
        what later sessions can reach, so it waits for the person's yes, except in a session \
        that runs unrestricted, where nobody is asked. Detaching \
        a folder leaves the folder and its files as they are.\n\n\
        `attach_topic_workspace` and `relink_topic_workspace` take the folder's own path. \
        One that leads to another folder by a link, at its end or anywhere above, is refused \
        before the person is asked, and the refusal names the place it leads to: give that \
        path instead if that is the folder meant.\n\n\
        A folder listed with `is_missing` true and a `path_error` may well exist: the \
        gateway could not look at it, for the reason given. One listed with `is_missing` \
        true and `leads_to` has had a link put into its path since it was attached. The path \
        now leads to the place `leads_to` gives, and the attachment gives agents no access \
        there until it is relinked to that place. The link does not show that the folder \
        was moved there, and the person has not been asked about the place, so tell them \
        where the path leads and relink to it only when they have said it is the one they \
        mean, above all in an unrestricted session, where the call itself asks nobody.\n\n\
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
    about_other_tools: &[
        AboutOtherTools {
            tools: &["security_settings"],
            text: " A topic's security checks, and the preset its new sessions start under, \
                are read and changed with `security_settings`.",
        },
        AboutOtherTools {
            tools: &["agent_definition"],
            text: " An agent is made, changed or deleted with `agent_definition`.",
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
