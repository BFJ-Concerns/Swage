//! The governed secrets the gateway resolves by reference, as the secrets
//! API lists, stores, rotates, revokes, restores and checks them.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const SECRET: ResourceRoutes = ResourceRoutes {
    resource: configuration::SECRET,
    about: "Read, store, rotate, revoke, restore or check this installation's secrets: the \
        credentials the gateway keeps and hands, by reference, to a provider, a plugin or a \
        tool. No reading returns a secret's value; each names it by `id` and by the \
        `reference` (`secret://...`) that stands for it.\n\n\
        A secret you store is a managed one whose value you give (`create_secret`, with \
        `backend_kind` \"managed\") or have generated (`generate_secret`, which returns the \
        value once, in `revealed_value`), and it is owned by \"agent\": give `owner_kind` \
        \"agent\". A secret read from the gateway's environment or from a file on its host is \
        the person's to register. You rotate a managed secret by giving its new value; where \
        an environment or file secret is read from is the person's to change. Revoking a \
        secret stops everything that uses it from reading it until it is restored.\n\n\
        It applies when the person asks which secrets are stored, or asks for a value they \
        give you to be stored, replaced or withdrawn. A provider's key is set with `settings`, \
        and a secret is granted to a plugin with `plugin_package`.",
    operations: &[
        "list_secrets",
        "get_secret",
        "create_secret",
        "generate_secret",
        "rotate_secret",
        "revoke_secret",
        "restore_secret",
        "validate_secret",
    ],
    admits: &[],
};

#[cfg(test)]
mod tests;
