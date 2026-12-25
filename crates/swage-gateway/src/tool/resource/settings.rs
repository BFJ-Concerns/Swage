//! The install's Settings document, as Settings → Providers, Generation,
//! Voice, Tools, Appearance and Accessibility read and change it.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const SETTINGS: ResourceRoutes = ResourceRoutes {
    resource: configuration::SETTINGS,
    about: "Read or change this installation's settings: the model providers and the models each \
        one serves, the default model, the generation presets, the speech models, and the \
        settings the Settings pages save for tools, memory, context and sessions, such as web \
        search, which tools agents are offered, how long a question waits for an answer, and \
        after how many days a session is archived. They include the choices under Appearance \
        and Accessibility, which decide how Swage looks in every browser the person uses: \
        light or dark theme, spacing, text size and spacing, contrast, movement, underlined \
        links, the background pattern, whether replies are drawn from their Markdown, and \
        which messages name their model.\n\n\
        `get_settings` returns every setting under the section and name that `change_settings` \
        takes. An address, such as a provider's or the search backend's `base_url`, reads as \
        its origin alone, so name one only to change it. Some of what it returns is reported \
        and cannot be set: `revision`, `listed_model_counts`, `model_effort_choices`, \
        `agent_set_addresses`, `sandbox`, `restart_required`, `can_restart`, a provider's \
        `has_credential`, and a model's `listed`, `missing_from_listing` and `from_listing`. A \
        change naming one of those to set it, or a name that is no setting, is refused. \
        `change_settings` changes only what its body names and keeps everything else as it \
        stands: the body is `{\"change\": {...}}`, where a setting given a value takes it, an \
        object is merged into the object it names, `null` removes an entry such as a preset or \
        a provider or clears a setting that can be unset, and a list replaces the list. So \
        `{\"change\": {\"sessions\": {\"archive_after_days\": 30}}}` changes that one setting. \
        Choosing `default_model` makes the provider that serves it the default provider too. \
        The Appearance and Accessibility choices are in the `display` section. One that is \
        unset or `null` there leaves each browser to its own choice, which cannot be read here. \
        A provider's key is given as `api_key` in that provider's entry; it is stored as a \
        secret and never read back. A stored secret the install already holds is the person's \
        to attach on the Providers page, and a key in an environment variable is theirs to name \
        in `config.toml`; a provider holding either keeps its endpoint and its \
        `plaintext_credentials` policy unless they change them. A provider's program and \
        sign-in directory, the Python interpreter and the browser executable the gateway runs, \
        and the hosts its browser may reach beyond the defaults, are theirs to set in \
        `config.toml`: no page sets them. An address given to a provider or the search backend \
        is public, or one the person has already given such a service. A change is checked as \
        the Settings page checks a save, and one that is refused says which setting and \
        why.\n\n\
        Most changes apply to the next turn, and one to `display` at once. One that needs \
        the gateway restarted says so in `restart_required`; restart it only when the \
        person agrees, since a restart ends every running turn, this one included.\n\n\
        It applies when the person asks what a setting is, or asks to add or change a \
        provider or its models, choose the default model, change a preset, choose a speech \
        model, change how tools and sessions behave, or change how Swage looks or moves on \
        their screen, such as larger text, more contrast or a dark theme. The security \
        checks, the sandbox and what an agent must ask before doing are \
        `security_settings`'s; a plugin's own settings are `plugin_settings`'s; which \
        skills are switched on is `skill`'s.",
    operations: &[
        "get_settings",
        "change_settings",
        "discover_provider_models",
        "describe_provider_capabilities",
        "get_restart_status",
        "restart_gateway",
    ],
    admits: &[],
    limits: |operation, call| {
        operation == "change_settings" && changes_what_holds_agents(&call["body"]["change"])
    },
};

/// Whether `change` touches the settings that hold agents: which tools they
/// may call and are asked about, when a question gives up waiting, and what
/// answers where nobody can be asked.
fn changes_what_holds_agents(change: &serde_json::Value) -> bool {
    let touches = |section: &str, fields: &[&str]| {
        change[section]
            .as_object()
            .is_some_and(|given| fields.is_empty() || fields.iter().any(|f| given.contains_key(*f)))
    };
    touches("tools", &["allow", "deny", "bundles", "require_approval"])
        || touches("hitl", &[])
        || touches("judge", &[])
}
