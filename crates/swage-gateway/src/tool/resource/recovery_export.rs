//! The installation's recovery exports, as Settings → Recovery captures
//! and lists them. Reading a bundle back is the person's: it carries every
//! managed secret's value, and where each other secret is read from.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const RECOVERY_EXPORT: ResourceRoutes = ResourceRoutes {
    resource: configuration::RECOVERY_EXPORT,
    about: "Capture a recovery export of this installation, and list the exports captured. An \
        export is a bundle from which a fresh installation can be set up in this one's place. \
        It holds the installation's topics and their folders, its secrets, linked chats, \
        devices and schedules, and a record of each conversation: its topic, its agent and \
        its settings, without what was said in it.\n\n\
        `create_recovery_export` captures one and returns its summary: its `id`, when it was \
        made, its size and a count of each kind of thing it holds. `list_recovery_exports` \
        returns the same summaries, newest first. Neither returns the bundle, which carries \
        the value of every secret the gateway stores itself: the person downloads it, from \
        Settings → Recovery. A secret read from an environment variable or a file is in the \
        bundle by the name of the variable or the file's path, without its value, so the \
        installation set up from it needs that variable or file there too; tell the person \
        so where they have such secrets. Capturing an export saves no file. The gateway keeps the last \
        twenty in memory and loses them when it restarts, so one that is wanted is \
        downloaded before then.\n\n\
        It applies when the person asks for a recovery export or a way to move or restore \
        the installation, or asks which exports there are.",
    about_other_tools: &[],
    operations: &["list_recovery_exports", "create_recovery_export"],
    admits: &[],
    limits: |_, _| false,
};

#[cfg(test)]
mod tests;
