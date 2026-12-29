//! The installation's recovery exports, as Settings → Recovery captures
//! and lists them. Reading a bundle back is the person's: it carries every
//! managed secret's value, and where each other secret is read from.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const RECOVERY_EXPORT: ResourceRoutes = ResourceRoutes {
    resource: configuration::RECOVERY_EXPORT,
    about: "Capture a recovery export of this installation, and list the exports captured. An \
        export is a bundle from which a fresh installation can be set up in this one's \
        place. Use it when the person asks for one, for a way to move or restore the \
        installation, or which exports there are.\n\n\
        It holds the topics and their folders, the secrets, linked chats, devices and \
        schedules, and each conversation's topic, agent and settings without what was said \
        in it. You are given a summary and never the bundle, which carries secret values: \
        the person downloads it from Settings → Recovery. The gateway keeps the last \
        twenty in memory and loses them when it restarts, so tell them to download one \
        they want. A secret read from an environment variable or a file is in the bundle \
        by its name or path alone. Where they have such secrets, tell them that the new \
        installation needs that variable or file too.",
    about_other_tools: &[],
    operations: &["list_recovery_exports", "create_recovery_export"],
    admits: &[],
    limits: |_, _| false,
};

#[cfg(test)]
mod tests;
