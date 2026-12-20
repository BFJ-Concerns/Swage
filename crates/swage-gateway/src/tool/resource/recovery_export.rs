//! The installation's recovery exports, as Settings → Recovery captures
//! and lists them. Reading a bundle back is the person's: it carries every
//! managed secret's value.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const RECOVERY_EXPORT: ResourceRoutes = ResourceRoutes {
    resource: configuration::RECOVERY_EXPORT,
    about: "Capture a recovery export of this installation, and list the exports captured. An \
        export holds what a new installation needs to take this one's place: its topics, \
        their folders and conversations, its secrets, linked chats, devices and schedules. \
        The gateway keeps the last twenty while it runs, and a restart loses them.\n\n\
        Each export is answered by a summary that counts what it holds. The export itself \
        carries the value of every stored secret, so no agent reads it: the person downloads \
        it from Settings → Recovery.\n\n\
        It applies when the person asks for a recovery export or a backup of the \
        installation's records, or asks which exports there are.",
    operations: &["list_recovery_exports", "create_recovery_export"],
    admits: &[],
};

#[cfg(test)]
mod tests;
