//! The governed secrets the gateway resolves by reference, as the secrets
//! API lists, stores, changes, rotates, revokes, restores, removes and checks
//! them.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const SECRET: ResourceRoutes = ResourceRoutes {
    resource: configuration::SECRET,
    about: "Read, store, generate, change, rotate, revoke, restore, remove or check this \
        installation's secrets: \
        the credentials the gateway keeps and hands to a provider, a plugin, a tool or a \
        program. No answer from this tool gives you a secret's value: `revealed_value` is always \
        null for you, including where you have just stored, generated or rotated the secret. A \
        secret is used without its value: by its `id`, which this tool's other operations and \
        `plugin_package`'s `grant_secret` take, by its `reference` (`secret://...`), written \
        where the value would go in a parameter of a tool that resolves references, or by its \
        name, with which a program fetches it through `swage-login`, as `shell` describes. Each \
        reading returns a secret's `id`, its `reference`, its `status`, where its value is kept \
        (`backend_kind`: `managed`, held by the gateway, or `env`, `file` or `command`, read \
        from the gateway's environment, from a file on its host or from what a command prints \
        there, which `external_reference` names), \
        whose it is (`owner_kind`) and what it is for (`scope_kind` and `scope_id`).\n\n\
        A secret you store is owned by \"agent\", so give `owner_kind` \"agent\", \
        which only an agent's own call can write. `create_secret` stores the `value` you give, \
        with `backend_kind` \"managed\", which can become `command` for a login saved in the \
        person's password store. `material_kind` says what the credential is, such as \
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
        site whose page asks for it. Where a secret may be used depends on its kind as well as \
        its scope. A `provider_key`, `channel_token`, `device_credential`, `shared_token`, \
        `plugin_secret`, `oauth_access_token` or `oauth_refresh_token` is typed on no website \
        and fetched by no program, whatever its scope, because the gateway or a plugin uses it \
        directly. A secret of any other kind is a login. If its scope is `global`, it can be \
        typed on any website and fetched by a program. If it is `site`, it is typed on its own \
        site alone and fetched by no program. Otherwise it is neither typed nor fetched. A \
        `totp_secret` is given to a site or a program as the code valid at that moment, and \
        never as the key. No two logins can have the same name, however it is capitalised, so \
        storing or renaming one under a name already taken is refused.\n\n\
        `change_secret` changes a secret's `name` and, in `details`, its `purpose` and \
        `username`. It replaces all of `details`, so read the secret first and send the rest of \
        them as they stand. Which agents may use a login (`agents`), whether it waits for the \
        person's yes (`waits_for_yes`) and how long it is kept (`kept_until`) can be given as you \
        store it. After that they are the person's to change, in Settings under Logins, and a \
        change you make to them is refused. Programs that fetch a login by its old name stop \
        finding it once it is renamed. `remove_secret` deletes a secret from Swage, reports where \
        a value may remain, \
        and works only on one whose `owner_kind` is `agent`. One of the person's own can be \
        revoked instead.\n\n\
        `rotate_secret` replaces the value of a managed secret or a login with `in_own_store` \
        true with the `value` you give, and \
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
        to be stored or to replace a stored one, or asks for a secret to be generated, changed, \
        withdrawn, put back or removed. Where you need a login you do not have, ask for it with \
        `login`, which has the person enter it where you do not see it, and not for its value in \
        the conversation. A provider's key is set with `settings`, and a stored secret is granted to \
        a plugin with `plugin_package`.",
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
