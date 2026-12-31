//! The install's Settings document, as Settings → Providers, Generation,
//! Voice, Tools, Messages, Appearance and Accessibility read and change it.

use swage_tool::configuration;
use swage_tool::tool::AboutOtherTools;

use super::ResourceRoutes;

pub(super) const SETTINGS: ResourceRoutes = ResourceRoutes {
    resource: configuration::SETTINGS,
    about: "Read or change this installation's settings: the model providers and their models, \
        the default model, generation presets, speech models, how tools, memory, context \
        and sessions behave, and how Swage looks. Use it when the person asks what a \
        setting is or wants one changed, such as web search, which tools agents are \
        offered, how long a shell command may run or a question may wait, when a session \
        is archived, whether a message sent while an agent is working steers it or waits for \
        a later turn, the wrappers around provider calls, or larger text, more contrast or \
        a dark theme on their screen. The security checks, the sandbox, what agents must \
        ask about and the sites the browser opens without asking are \
        `security_settings`'s, a plugin's own settings `plugin_settings`'s, installing a \
        plugin `plugin_package`'s, and switching a skill on or off `skill`'s. Where one \
        configured model's settings are all that changes, or one model is made the default \
        or the Light work model, use `model_provider`. Adding, removing and switching \
        providers and models on or off are done here, as are changes to several models, or \
        to a model and other settings, in one call.\n\n\
        `get_settings` returns every setting under the section and name that \
        `change_settings` takes, with how Swage looks under `display`. `change_settings` \
        merges its `change` into the saved settings, so name only what changes.\n\n\
        `busy_send`, at the top level of the reading and of a `change`, is what the Send \
        button and the Enter key do with a message the person writes while an agent is \
        working. `steer`, which an installation starts with, gives the message to the \
        agent with its next model request where the turn can take it, and queues it where \
        it cannot. `queue` holds it for a later turn. The person sees it in Settings → \
        Messages as \"Send and Enter while the agent is working\", with the buttons Steer \
        and Queue. When you change it, put the value you read at the top level of \
        `expecting` too: Swage then changes nothing if the person has chosen again there \
        since, and says so. Whichever is saved, the other stays a choice on any one \
        message, as does Interrupt and send, which stops the turn and sends that message \
        ahead of anything queued and can never be the saved choice.\n\n\
        Most changes apply to the next turn, and those to `display` at once. A new \
        `busy_send` governs each message sent after it, in this turn too and without a \
        page being reloaded, and leaves alone one already sent or queued. A new \
        `default_model` or `voice` is on trial: Swage puts the old one back after ten \
        minutes unless the person says \"keep it\". Tell them so, and do not report it as \
        settled. A change that waits for a restart says so in `restart_required`. \
        `restart_gateway` ends every running turn, this one included, so call it only when \
        the person agrees.\n\n\
        A wrapper is a plugin's code that every request to a model provider passes \
        through, and that can change or stop it. The list of them is kept apart from the \
        other settings: read `get_provider_wrappers` before you change it. A `problem` at \
        the top of that reading means the list could not be read, not that it is empty. A \
        `problem` on an entry means that wrapper cannot run, and blocks every provider \
        call while it is in force.",
    about_other_tools: &[
        AboutOtherTools {
            tools: &[
                "security_settings",
                "plugin_settings",
                "plugin_package",
                "skill",
            ],
            text: " The security checks, the sandbox, what agents must \
                ask about and the sites the browser opens without asking are \
                `security_settings`'s, a plugin's own settings `plugin_settings`'s, installing a \
                plugin `plugin_package`'s, and switching a skill on or off `skill`'s.",
        },
        AboutOtherTools {
            tools: &["model_provider"],
            text: " Where one configured model's settings are all that changes, or one model is \
            made the default or the Light work model, use `model_provider`. Adding, removing \
            and switching providers and models on or off are done here, as are changes to \
            several models, or to a model and other settings, in one call.",
        },
    ],
    operations: &[
        "get_settings",
        "change_settings",
        "discover_provider_models",
        "check_provider_model",
        "describe_provider_capabilities",
        "get_provider_wrappers",
        "save_provider_wrappers",
        "get_restart_status",
        "restart_gateway",
    ],
    // A wrapper is a plugin's code, which runs outside the sandbox around
    // every later provider call, whether or not the plugin is enabled.
    admits: &["save_provider_wrappers"],
    limits: |operation, call| {
        let change = &call["body"]["change"];
        operation == "change_settings"
            && (changes_what_holds_agents(change) || changes_what_turns_are_billed_to(change))
    },
};

/// Whether `change` says if a provider's program may work on whatever it is
/// set up with, such as a key or a cloud account.
fn changes_what_turns_are_billed_to(change: &serde_json::Value) -> bool {
    (change["providers"].as_object().into_iter().flatten())
        .any(|(_, provider)| provider.get("program_setup").is_some())
}

/// Whether `change` touches the settings that hold agents: which tools they
/// may call and are asked about, and when a question gives up waiting.
fn changes_what_holds_agents(change: &serde_json::Value) -> bool {
    let touches = |section: &str, fields: &[&str]| {
        change[section]
            .as_object()
            .is_some_and(|given| fields.is_empty() || fields.iter().any(|f| given.contains_key(*f)))
    };
    touches("tools", &["allow", "deny", "bundles", "require_approval"]) || touches("hitl", &[])
}
