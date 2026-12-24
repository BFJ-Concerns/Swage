//! The governed secrets the gateway resolves by reference, as the secrets
//! API lists, stores, changes, rotates, revokes, restores, removes and checks
//! them.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const SECRET: ResourceRoutes = ResourceRoutes {
    resource: configuration::SECRET,
    about: "Read, store, generate, change, rotate, revoke, restore, remove or check this \
        installation's secrets: \
        the credentials the gateway keeps and hands, by reference, to a provider, a plugin or a \
        tool. No answer from this tool gives you a secret's value: `revealed_value` is always \
        null for you, including where you have just stored, generated or rotated the secret. A \
        secret is used without its value: by its `id`, which this tool's other operations and \
        `plugin_package`'s `grant_secret` take, or by its `reference` (`secret://...`), written \
        where the value would go in a parameter of a tool that resolves references. Each reading \
        returns a secret's `id`, its `reference`, its `status`, where its value is kept \
        (`backend_kind`: `managed`, held by the gateway, or `env`, `file` or `command`, read \
        from the gateway's environment, from a file on its host or from what a command prints \
        there, which `external_reference` names), \
        whose it is (`owner_kind`) and what may use it (`scope_kind` and `scope_id`).\n\n\
        A secret you store is a managed one owned by \"agent\", so give `owner_kind` \"agent\", \
        which only an agent's own call can write. `create_secret` stores the `value` you give, \
        with `backend_kind` \"managed\". `material_kind` says what the credential is, such as \
        `provider_key`, `token`, `password` or `plugin_secret`, and the scope says what it is \
        for: `scope_kind` `global` for anything in the installation, `plugin` or `provider` with \
        `scope_id` naming the one plugin or provider, or `site` with `scope_id` giving the \
        address of one website. `generate_secret` makes the value itself, for a `token`, \
        `provider_key`, `channel_token`, `device_credential`, `plugin_secret`, `password` or \
        `totp_secret`. The value it makes is shown to no one, neither you nor the person, so \
        generate a secret for something that takes one by reference or by grant, and not where \
        the person needs to know the value. A secret read from the gateway's environment or from \
        a file on its host is the person's to register.\n\n\
        To store or generate a password for one website, give `material_kind` `password`, \
        `scope_kind` `site` and, as `scope_id`, the site's address alone: its scheme, host and \
        any port, such as `https://example.org`. An address with a page in it is refused. The \
        password is typed on that site and no other, not even a subdomain of it, so name the \
        site whose page asks for it. Where a secret may be typed depends on its kind as well as \
        its scope. A `provider_key`, `channel_token`, `device_credential`, `shared_token`, \
        `plugin_secret`, `oauth_access_token` or `oauth_refresh_token` is typed on no website, \
        whatever its scope, because the gateway or a plugin uses it directly. A secret of any \
        other kind is typed on any website if its scope is `global`, on its own site alone if \
        it is `site`, and on none otherwise.\n\n\
        `rotate_secret` replaces a managed secret's value with the `value` you give, and \
        whatever uses the secret reads the new value from then on. The `value` must suit the \
        secret's kind: with none, an empty one or a malformed one the call is refused and the \
        stored value stays. Where an `env`, `file` or `command` secret is read from is the person's to \
        change. A secret an agent stored stays an agent's when an agent rotates it. Once the \
        person gives it a value themselves it is theirs: its `owner_kind` becomes `operator`, \
        every grant an agent made of it to a plugin is taken back at the same moment, you can no \
        longer grant it to a plugin, and rotating it again does not make it an agent's. \
        `revoke_secret` stops everything that uses a secret from reading it until \
        `restore_secret` puts it back, so a provider or a plugin that depends on it fails \
        meanwhile. `validate_secret` reports, as `valid` and `detail`, whether a secret can be \
        read and its value suits its kind.\n\n\
        It applies when the person asks which secrets are stored, asks for a value they give you \
        to be stored or to replace a stored one, or asks for a secret to be generated, withdrawn \
        or put back. A provider's key is set with `settings`, and a stored secret is granted to \
        a plugin with `plugin_package`.",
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
    admits: &[],
};

#[cfg(test)]
mod tests;
