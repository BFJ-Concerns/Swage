//! The governed secrets the gateway resolves by reference, as the secrets
//! API lists, stores, rotates, revokes, restores and checks them.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const SECRET: ResourceRoutes = ResourceRoutes {
    resource: configuration::SECRET,
    about: "Read, store, generate, rotate, revoke, restore or check this installation's \
        secrets: the credentials the gateway keeps and hands, by reference, to a provider, a \
        plugin or a tool. No reading returns a secret's value. Each returns its `id`, the \
        `reference` (`secret://...`) that stands for it, its `status`, where its value is \
        kept (`backend_kind`: `managed`, held by the gateway, or `env` or `file`, read from \
        the gateway's environment or from a file on its host, which `external_reference` \
        names) and what may use it (`scope_kind` and `scope_id`).\n\n\
        A secret you store is a managed one owned by \"agent\", so give `owner_kind` \
        \"agent\". `create_secret` stores the `value` you give, with `backend_kind` \
        \"managed\". `material_kind` says what the credential is, such as `provider_key`, `token`, \
        `password` or `plugin_secret`, and the scope says what it is for: `scope_kind` \
        `global` for anything in the installation, or `plugin` or `provider` with `scope_id` \
        naming the one plugin or provider. `generate_secret` makes the value itself, for a \
        `token`, `provider_key`, `channel_token`, `device_credential`, `plugin_secret`, \
        `password` or `totp_secret`, and returns it once, in `revealed_value`: no later \
        reading gives it, and the person cannot read it in this conversation, where a stored \
        secret's value is masked, your reply included. A secret read from the gateway's \
        environment or from a file on its host is the person's to register.\n\n\
        `rotate_secret` replaces a managed secret's value with the `value` you give, and \
        whatever uses the secret reads the new value from then on; where an `env` or `file` \
        secret is read from is the person's to change. `revoke_secret` stops everything that \
        uses a secret from reading it until `restore_secret` puts it back, so a provider or \
        a plugin that depends on it fails meanwhile. `validate_secret` reports, as `valid` \
        and `detail`, whether a secret can be read and its value suits its kind.\n\n\
        It applies when the person asks which secrets are stored, asks for a value they give \
        you to be stored or to replace a stored one, or asks for a secret to be generated, \
        withdrawn or put back. A provider's key is set with `settings`, and a stored secret \
        is granted to a plugin with `plugin_package`.",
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
