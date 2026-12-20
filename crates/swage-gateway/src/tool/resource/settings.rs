//! The install's Settings document, as Settings → Providers, Generation,
//! Voice and Tools read and change it.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const SETTINGS: ResourceRoutes = ResourceRoutes {
    resource: configuration::SETTINGS,
    about: "Read or change this installation's settings: the model providers and the models each \
        one serves, the account a provider is signed in to, the default model, the generation \
        presets, the speech models, and the \
        settings the Settings pages save for tools, memory, context and sessions, such as web \
        search, which tools agents are offered, how long a question waits for an answer, and \
        after how many days a session is archived.\n\n\
        `get_settings` returns every setting under the section and name that `change_settings` \
        takes, except that an address, such as a provider's or the search backend's `base_url`, \
        reads as its origin alone and a provider's key only as `has_credential`, so name an \
        address only to change it. `change_settings` changes only what its body names and keeps \
        everything else as it stands: the body is `{\"change\": {...}}`, where a setting given a value takes it, an \
        object is merged into the object it names, `null` removes an entry such as a preset or \
        a provider or clears a setting that can be unset, and a list replaces the list. So \
        `{\"change\": {\"sessions\": {\"archive_after_days\": 30}}}` changes that one setting. \
        A provider's key is given as `api_key` in that provider's entry; it is stored as a \
        secret and never read back. A key the install already holds, in an environment variable, \
        a stored secret or a sign-in, is the person's to attach on the Providers page, and a \
        provider holding one keeps its endpoint and its `plaintext_credentials` policy unless \
        they change them. The Python interpreter and the browser executable the gateway runs, \
        and the hosts its browser may reach beyond the defaults, are the person's to choose. An \
        address given to a provider or the search backend is public, or one the person has \
        already given such a service. A \
        change is checked as the Settings page checks a save, \
        and one that is refused says which setting and why.\n\n\
        Most changes apply to the next turn. One that needs the gateway restarted says so in \
        `restart_required`; restart it only when the person agrees, since a restart ends every \
        running turn, this one included.\n\n\
        A provider whose `protocol` is `codex` takes a ChatGPT sign-in in place of a key. The \
        three sign-in operations name such a provider by its id, in `path`, and refuse any \
        other. `get_provider_sign_in_state` returns `status` (`signed_out`, `signing_in`, \
        `signed_in` or `expired`) and, where one is signed in, the `account`. \
        `start_provider_sign_in` starts a sign-in that only the person can finish. With \
        `method` `browser`, which is the default, it returns an `auth_url` for them to open. \
        With `device_code` it returns a `verification_url` and a `user_code` for them to \
        enter there, which they can do on any device. Give the person the address, and the \
        code where there is one, and read the state afterwards to see whether they have \
        signed in. `sign_out_provider` signs the provider out, and its models cannot be \
        called until someone signs in again.\n\n\
        It applies when the person asks what a setting is, or asks to add or change a provider \
        or its models, sign a provider in or out, choose the default model, change a preset, \
        choose a speech model, or change how tools and sessions behave. The security checks, \
        the sandbox and what an agent \
        must ask before doing are `security_settings`'s; a plugin's own settings are \
        `plugin_settings`'s; which skills are switched on is `skill`'s.",
    operations: &[
        "get_settings",
        "change_settings",
        "discover_provider_models",
        "describe_provider_capabilities",
        "get_provider_sign_in_state",
        "start_provider_sign_in",
        "sign_out_provider",
        "get_restart_status",
        "restart_gateway",
    ],
    admits: &[],
};
