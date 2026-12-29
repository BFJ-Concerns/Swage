//! The install's Settings document, as Settings → Providers, Generation,
//! Voice, Tools, Appearance and Accessibility read and change it.

use swage_tool::configuration;

use super::ResourceRoutes;

pub(super) const SETTINGS: ResourceRoutes = ResourceRoutes {
    resource: configuration::SETTINGS,
    about: "Read or change this installation's settings: the model providers and the models each \
        one serves, the default model, the generation presets, the speech models, and the \
        settings the Settings pages save for tools, memory, context and sessions, such as web \
        search, which tools agents are offered, how many seconds a shell command may run when \
        its call sets no limit (`tools.shell_timeout_secs`), how long a question waits for an \
        answer, and after how many days a session is archived. They include the choices under \
        Appearance and Accessibility, which decide how Swage looks in every browser the person uses: \
        light or dark theme, spacing, text size and spacing, contrast, movement, underlined \
        links, the background pattern, whether replies are drawn from their Markdown, and \
        which messages name their model.\n\n\
        `get_settings` returns every setting under the section and name that `change_settings` \
        takes. An address, such as a provider's or the search backend's `base_url`, reads as \
        its origin alone, so name one only to change it. Some of what it returns is reported \
        and cannot be set: `revision`, `listed_model_counts`, `model_effort_choices`, \
        `agent_set_addresses`, `provider_problems`, `sandbox`, `restart_required`, `can_restart`, a provider's \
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
         sign-in directory, and the Python interpreter and the browser executable the gateway \
         runs, are theirs to set in `config.toml`: no page sets them, except Claude Code's \
         program, which the Providers page sets. The sites the browser opens \
        without asking, which `get_settings` shows as `tools.browser.allow_hosts`, are \
        `security_settings`'s to change, as `browser_hosts`. An address given to a provider or \
        the search backend is public, or one the person has already given such a service. A \
        change is checked as the Settings page checks a save, and one that is refused says \
        which setting and why.\n\n\
        The wrappers around provider calls are a list of their own, outside `get_settings`. A \
        wrapper is a plugin's: every request the gateway sends a model provider passes through \
        each one in the list's order, the reply passes back in reverse, and a wrapper can \
        change or stop either. A conversation that runs in a maker's installed program, such as \
        Codex, passes through none.\n\n\
        Before changing the list, call `get_provider_wrappers`. It returns the list in `saved` \
        and the choices for additions and updates in `offered`. Check for a top-level `problem` \
        before treating `saved: []` as an empty list.\n\n\
        `save_provider_wrappers` requires both arrays in `body`, even if `explain` marks \
        `replaces` optional. In `wrappers` send the complete desired list in request order, \
        including every entry to keep. In `replaces` send every entry from `saved` in its \
        original order. In both arrays send only `plugin`, `wrapper` and `revision` per entry. \
        For a valid empty list send `replaces: []` and omit `replace_unreadable`.\n\n\
        A top-level `problem` means Swage could not read the list. The file may still hold \
        wrappers. Explain the problem and that saving will overwrite the file. Only if the \
        person chooses to replace that file, copy `unreadable_revision` from this reading \
        into `body.replace_unreadable` alongside `replaces: []` and `wrappers`. This opaque \
        string identifies the bytes Swage read. Without it the file cannot be replaced here.\n\n\
        Swage refuses a save if the list has changed or become unreadable, or if someone \
        has edited or repaired the unreadable file. A conflict can also mean Swage could \
        not check whether the write took effect. In that case Swage records the outcome \
        as uncertain. Tell the person the save is unconfirmed.\n\n\
        After a conflict, call `get_provider_wrappers` again. If the file is readable, \
        compare the requested change with `saved`, including revisions and order. If the \
        change is already there, report what the file holds without saving again. Otherwise \
        use the fresh list for `replaces` and build `wrappers` from it with only the changes \
        still needed. If that would undo someone else's edit, ask the person which to keep. \
        Ask again before replacing a different unreadable revision.\n\n\
        Changing the list or replacing an unreadable file leaves a `configuration_change` \
        in this session. Saving an identical list leaves no such entry.\n\n\
        A saved entry's `evidence` lists the sources the gateway reads for it. A `problem` on \
        the entry means the wrapper cannot run, for instance after a plugin update, and \
        blocks every provider call while in force. A save refuses to add such a wrapper but \
        can keep one already saved. Only switch to an offered revision or remove the wrapper \
        if the person chooses, since removing it lets calls go without what it was there to do.\n\n\
        Most changes apply to the next turn, and one to `display` at once. A change to \
        `default_model` or `voice` takes effect, but Swage asks the person to keep it and puts \
        back what was there after ten minutes unless they do, so tell them it is on trial until \
        they say \"keep it\", and do not report it as settled. One that needs \
        the gateway restarted, as a changed list of wrappers does, says so in \
        `restart_required`, and until the restart the gateway goes on as it was; restart it \
        only when the person agrees, since a restart ends every running turn, this one \
        included.\n\n\
        It applies when the person asks what a setting is, or asks to add or change a \
        provider or its models, choose the default model, change a preset, choose a speech \
        model, change how tools and sessions behave, add, move or take out a wrapper around \
        provider calls, or change how Swage looks or moves on \
        their screen, such as larger text, more contrast or a dark theme. The security \
        checks, the sandbox and what an agent must ask before doing are \
        `security_settings`'s; installing the plugin that offers a wrapper is \
        `plugin_package`'s; a plugin's own settings are `plugin_settings`'s; which \
        skills are switched on is `skill`'s.",
    about_other_tools: &[],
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
