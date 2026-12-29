//! The governed secrets the gateway resolves by reference, as the secrets
//! API lists, stores, changes, rotates, revokes, restores, removes and checks
//! them.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const SECRET: ResourceRoutes = ResourceRoutes {
    resource: configuration::SECRET,
    about: "Read, store, generate, change, rotate, revoke, restore, remove or check this \
        installation's secrets: the credentials the gateway keeps and hands to a provider, \
        a plugin, a tool or a program. No answer gives you a value, even one you have just \
        stored: `revealed_value` is always null for you. A secret is used by its `id`, \
        which `plugin_package`'s `grant_secret` takes, by its `reference` \
        (`secret://...`), written where the value would go in a parameter that resolves \
        references, or by its name, with which a program fetches it through `swage-login`.\n\n\
        Use it when the person asks which secrets are stored, gives you a value to store \
        or to replace one, or asks for one to be generated, changed, withdrawn, put back \
        or removed. Where you lack a login yourself, ask for it with `login`, which has \
        the person enter it where you do not see it, and never for its value in the \
        conversation. A provider's key is set with `settings`.\n\n\
        What you store or generate is owned by \"agent\" (`owner_kind`), and only such a \
        secret can be removed here or granted by you to a plugin. Once the person gives it \
        a value themselves it is theirs, and grants an agent made of it end. One of theirs \
        can be revoked: whatever uses it fails until `restore_secret` puts it back. A \
        generated value is shown to nobody, the person included, so generate one only for \
        something that takes it by reference or by grant.\n\n\
        Where a secret can be used follows from its kind and its scope, which `explain` \
        for `create_secret` sets out. For one website's password, that is `material_kind` \
        `password`, `scope_kind` `site` and the site's address as `scope_id`. \
        `change_secret` replaces all of `details`, so read the secret first and send the \
        rest as it stands.",
    about_other_tools: &[],
    operations: &[
        "list_secrets",
        "get_secret",
        "create_secret",
        "generate_secret",
        "change_secret",
        "rotate_secret",
        "revoke_secret",
        "restore_secret",
        "validate_secret",
        "remove_secret",
    ],
    // Either can change whose account a service is used on.
    admits: &["restore_secret", "rotate_secret"],
    limits: |_, _| false,
};

#[cfg(test)]
mod tests;
