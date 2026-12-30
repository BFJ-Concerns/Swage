<!--
  Installed plugins: install a package and enable it in the same act, see
  what each plugin provides with its grants, secrets, variant and revisions
  and where it places itself in the turn, enable it for the install or for
  the topic selected in Settings, and edit the settings sections it
  declares.
-->
<script lang="ts">
  import { previewPluginControls } from "../protocol/client";
  import type { PluginControlPreview } from "../protocol/PluginControlPreview";
  import type { ProvidedReplyControl } from "../protocol/ProvidedReplyControl";
  import type { ProvidedWebAction } from "../protocol/ProvidedWebAction";
  import DirectoryPicker from "./DirectoryPicker.svelte";
  import "./settings/catalogue.css";
  import { offeredModelKeys } from "./settings/offered-models";
  import { ApiError } from "../api/error";
  import { installPlugin, listPlugins, setPluginEnablement, setPluginSecretBinding } from "../api/plugins";
  import { choiceValues, type SettingsChoicesResponse } from "../settings-choices";
  import type { PluginInstallEnablement } from "../protocol/PluginInstallEnablement";
  import type { PluginPlacement } from "../protocol/PluginPlacement";
  import type { SettingsResponse } from "../protocol/SettingsResponse";
  import type { PluginSummary } from "../protocol/PluginSummary";
  import type { SetPluginSecretBinding } from "../protocol/SetPluginSecretBinding";
  import PluginSecretBindings from "./PluginSecretBindings.svelte";
  import ScopedPluginSettings from "./ScopedPluginSettings.svelte";
  import PluginSettingsSectionForm from "./PluginSettingsSectionForm.svelte";

  interface Props {
    topicId: string | null;
    models?: SettingsResponse["models"];
    choices?: SettingsChoicesResponse | null;
    choicesProblem?: string | null;
    readChoices?: () => void;
  }

  let { topicId, models = {}, choices = null, choicesProblem, readChoices }: Props = $props();
  let plugins = $state<PluginSummary[]>([]);
  let listedTopic = $state<string | null>(null);
  let selectedName = $state("");
  let loading = $state(false);
  let error = $state<string | null>(null);
  /** Set while the list could not be re-read after a change, so other plugins' outcomes may be out of date. */
  let refreshError = $state<string | null>(null);
  let sourcePath = $state("");
  let preview = $state<PluginControlPreview | null>(null);
  /** The topic chosen on the page when the preview was asked for. */
  let previewTopic = $state<string | null>(null);
  let previewError = $state<string | null>(null);
  let retryPreview = $state(0);

  // Ignore answers for a previous directory, enablement scope or topic.
  $effect(() => {
    const path = sourcePath.trim();
    const enable = installEnablement();
    const shownTopic = topicId;
    void retryPreview;
    preview = null;
    previewError = null;
    if (!path) return;
    let current = true;
    const timer = setTimeout(async () => {
      try {
        const result = await previewPluginControls({ source_path: path, enable, shown_topic_id: shownTopic });
        if (current) {
          preview = result;
          previewTopic = shownTopic;
        }
      } catch (err) {
        if (current) previewError = err instanceof Error ? err.message : "Could not read the package.";
      }
    }, 200);
    return () => {
      current = false;
      clearTimeout(timer);
    };
  });

  /** Where the install enables the package: the whole install unless the person picks otherwise. */
  let enableIn = $state<"install" | "topic" | "unchanged">("install");
  let installing = $state(false);
  let changing = $state<string | null>(null);
  let bindingError = $state<{ plugin: string; message: string } | null>(null);
  let loadGeneration = 0;

  const modelKeys = $derived(choiceValues(choices, "offered_model")?.sort() ?? offeredModelKeys(models));
  /** Whether a plugin has a settings field chosen from what the installation offers. */
  function choosesFromCatalogue(plugin: PluginSummary): boolean {
    return plugin.provides.settings_sections?.some((section) => section.varies_by === "model" || Object.values(section.fields).some((field) => field.selector)) ?? false;
  }
  const selected = $derived(plugins.find((plugin) => plugin.name === selectedName) ?? null);

  $effect(() => {
    const generation = ++loadGeneration;
    loading = true;
    listedTopic = null;
    refreshError = null;
    error = null;
    void listPlugins(topicId)
      .then((loaded) => {
        if (generation === loadGeneration) show(loaded);
      })
      .catch((err: unknown) => {
        if (generation !== loadGeneration) return;
        error = err instanceof Error ? err.message : "Could not load plugins.";
      })
      .finally(() => {
        if (generation === loadGeneration) loading = false;
      });
  });

  // The topic choice goes with the topic selected in Settings.
  $effect(() => {
    if (!topicId && enableIn === "topic") enableIn = "install";
  });

  function installEnablement(): PluginInstallEnablement {
    if (enableIn === "topic" && topicId) return { scope: "topic", topic_id: topicId };
    if (enableIn === "unchanged") return { scope: "unchanged" };
    return { scope: "install" };
  }

  /** Show a list read from the gateway, keeping the selection on a plugin it holds. */
  function show(loaded: PluginSummary[]) {
    listedTopic = topicId;
    plugins = loaded;
    if (!loaded.some((plugin) => plugin.name === selectedName)) {
      selectedName = loaded[0]?.name ?? "";
    }
  }

  function replace(updated: PluginSummary) {
    const index = plugins.findIndex((plugin) => plugin.name === updated.name);
    plugins = index === -1 ? [...plugins, updated] : plugins.map((plugin, i) => (i === index ? updated : plugin));
  }

  /**
   * Re-read every plugin after a change that can alter the turn's
   * composition: one plugin's install or enablement can place or refuse
   * another's steps. The list read after the change is the newest answer,
   * so it replaces every earlier one, the first load included. Where it
   * cannot be read, `updated` — the gateway's answer for the changed
   * plugin — still shows, and the panel says the rest may be out of date.
   */
  async function reload(updated?: PluginSummary, updatedTopic: string | null = null) {
    readChoices?.();
    const generation = ++loadGeneration;
    try {
      const loaded = await listPlugins(topicId);
      if (generation !== loadGeneration) return;
      show(loaded);
      refreshError = null;
    } catch {
      if (generation !== loadGeneration) return;
      refreshError = "Could not refresh the plugin list after this change; other plugins may show stale status. Reopen Plugins to refresh.";
      if (updated) {
        // A response for a previous topic cannot describe the one now shown.
        if (updatedTopic !== topicId) {
          for (const action of updated.provides.web_actions ?? []) action.topic_choice = null;
          for (const button of updated.provides.reply_controls ?? []) button.topic_choice = null;
        }
        replace(updated);
      }
    } finally {
      if (generation === loadGeneration) loading = false;
    }
  }

  async function install() {
    const path = sourcePath.trim();
    if (!path || !preview || installing || changing) return;
    installing = true;
    error = null;
    try {
      const enable = installEnablement();
      // The package is read again as it is installed. Sending what was
      // shown lets the gateway hold back one that would now change hands
      // differently.
      const installed = await installPlugin(path, enable, previewTopic, preview);
      await reload(installed, enable.scope === "topic" ? enable.topic_id : null);
      selectedName = installed.name;
      sourcePath = "";
    } catch (err: unknown) {
      error = err instanceof Error ? err.message : "Could not install the plugin.";
      // Even a validation failure may mean the directory has changed.
      preview = null;
      retryPreview++;
      // A refused enablement can follow an install that stands.
      await reload();
    } finally {
      installing = false;
    }
  }

  /**
   * Ask the gateway to change the enablement; the box shows the gateway's
   * answer, so a refused change puts the box back where it was.
   */
  async function setEnabled(plugin: PluginSummary, scope: string | null, input: HTMLInputElement) {
    const enabled = input.checked;
    changing = plugin.name;
    error = null;
    try {
      await reload(await setPluginEnablement(plugin.name, scope, enabled), scope);
    } catch (err: unknown) {
      error = err instanceof Error ? err.message : "Could not update plugin enablement.";
      input.checked = !enabled;
    } finally {
      changing = null;
    }
  }

  async function changeSecret(plugin: PluginSummary, binding: SetPluginSecretBinding) {
    if (installing || changing) return;
    changing = plugin.name;
    bindingError = null;
    try {
      const updated = await setPluginSecretBinding(plugin.name, binding);
      if (topicId && (updated.provides.web_actions?.length || updated.provides.reply_controls?.length)) await reload(updated);
      else replace(updated);
    } catch (err: unknown) {
      bindingError = { plugin: plugin.name, message: err instanceof Error ? err.message : "Could not update the secret grant." };
      if (err instanceof ApiError && err.status === 409) {
        try {
          const generation = loadGeneration;
          const loaded = await listPlugins(topicId);
          if (generation !== loadGeneration) return;
          show(loaded);
          refreshError = null;
        } catch {
          bindingError = { plugin: plugin.name, message: "The plugin revision changed and could not be reloaded. Reopen Plugins to try again." };
        }
      }
    } finally {
      changing = null;
    }
  }

  /** The topic's effective answer: its own where it gave one, the install's otherwise. */
  function enabledInTopic(plugin: PluginSummary, topic: string): boolean {
    if (plugin.enabled_topics.includes(topic)) return true;
    if (plugin.disabled_topics.includes(topic)) return false;
    return plugin.enabled_for_install;
  }

  function topicAnswer(plugin: PluginSummary | PluginControlPreview, topic: string): string {
    if (plugin.enabled_topics.includes(topic)) return "enabled by this topic";
    if (plugin.disabled_topics.includes(topic)) return "disabled by this topic";
    return plugin.enabled_for_install ? "enabled by this installation" : "not enabled";
  }

  function placementLabel(placement: PluginPlacement): string {
    const where = placement.placement;
    return where.kind === "step" ? `step ${where.id} ${where.position} ${where.slot}` : `hook at ${where.point} — ${where.mode}`;
  }

  /** What became of a declared placement against the turn graph that serves. */
  function placementOutcome(plugin: PluginSummary, placement: PluginPlacement): string {
    switch (placement.outcome?.status) {
      case undefined:
        return plugin.service.state === "failed"
          ? "Inactive: the plugin does not load"
          : "Inactive: the plugin is enabled nowhere";
      case "placed":
        return "Placed";
      case "taken_by_revision":
        return "Already placed by the turn graph";
      case "declined":
        return "Declined by the turn graph";
      case "refused":
        return `Refused: ${placement.outcome.reason}`;
    }
  }

  /** How the plugin runs, and for a process plugin which sessions have one. */
  // The one thing that tells a shipped part from an installed plugin.
  function provenanceLabel(plugin: PluginSummary): string {
    return plugin.provenance === "shipped" ? "Shipped with Swage" : "Installed";
  }

  function runsAs(plugin: PluginSummary): string {
    if (plugin.profile === "process") {
      const count = plugin.sessions.length;
      return count === 0
        ? "Process per session (started on first call; none running)"
        : `Process per session (${count} active ${count === 1 ? "session" : "sessions"})`;
    }
    return "Isolated script";
  }

  function revisionLabel(plugin: PluginSummary): string {
    const label = plugin.service.state === "inactive" ? "last saved revision" : "revision";
    return `v${plugin.version} · ${label} ${plugin.revision}`;
  }

  // An active revision can serve calls even while its turn functions are off.
  // Provider wrappers are placed separately and have no enablement switch.
  function serviceLabel(plugin: PluginSummary, topic: string | null): string {
    const service = runtimeLabel(plugin);
    if (plugin.provides.provider_wrappers?.length) return service;
    const subject = plugin.provides.web_actions?.length ? "Plugin" : "Turn functions";
    if (topic) {
      return `${subject} ${enabledInTopic(plugin, topic) ? "on" : "off"} in this topic · ${service}`;
    }
    const state = plugin.enabled_for_install ? "on" : "off";
    const exceptions = plugin.enabled_for_install ? plugin.disabled_topics : plugin.enabled_topics;
    const overrides = exceptions.length
      ? `, ${plugin.enabled_for_install ? "off" : "on"} in ${exceptions.length} ${exceptions.length === 1 ? "topic" : "topics"}`
      : "";
    return `${subject} ${state} for the install${overrides} · ${service}`;
  }

  function runtimeLabel(plugin: PluginSummary): string {
    switch (plugin.service.state) {
      case "inactive":
        return "No active revision";
      case "serving":
        return "Ready for calls";
      case "terminated":
        return `Terminated: ${plugin.service.reason}; restarts on its next call`;
      case "failed":
        return `Failed to load: ${plugin.service.reason}`;
    }
  }
</script>

{#snippet served(control: ProvidedWebAction | ProvidedReplyControl, showTopic: boolean)}
  installation setting: {control.installation_choice ?? "unknown"}
  {#if showTopic}
    <div>This topic: {control.topic_choice ?? "could not read settings"}</div>
  {/if}
{/snippet}

{#snippet controls(name: string, actions: ProvidedWebAction[], buttons: ProvidedReplyControl[], showTopic: boolean, removed = false)}
  <div class="controls">
    {#if actions.length}
      <p><strong>{name}</strong> {removed ? "will stop offering these browser controls." : "can replace these browser controls when enabled and selected."}</p>
      <ul class="plain">
        {#each actions as action (action.name)}
          <li><strong>{action.label}</strong> — {@render served(action, showTopic)}</li>
        {/each}
      </ul>
    {/if}
    {#if buttons.length}
      <p><strong>{name}</strong> {removed ? "will stop offering these reply buttons." : "puts these buttons under a reply."} A private button belongs to one plugin. For a shared button, one of the plugins serves it.</p>
      <ul class="plain">
        {#each buttons as button (button.name)}
          <li><strong>{button.label}</strong> ({button.shared ? "shared" : "private"}{button.text_label ? `, text field “${button.text_label}”` : ""}) — {@render served(button, showTopic)}</li>
        {/each}
      </ul>
    {/if}
    <p class="catalogue-meta">{showTopic ? "Agents can have their own settings." : "Topic and agent settings can differ."} Conversations keep their previous choices.</p>
  </div>
{/snippet}

<section class="plugins" aria-label="Installed plugins">
  {#if error}
    <p class="notice error" role="alert"><span>{error}</span></p>
  {/if}
  {#if refreshError}
    <p class="notice error" role="alert"><span>{refreshError}</span></p>
  {/if}

  {#if loading}
    <p class="catalogue-state" role="status">Loading plugins…</p>
  {/if}
  {#if plugins.length === 0 && !loading && !error}
    <p class="catalogue-state">No plugins installed.</p>
  {/if}
  {#if plugins.length > 0}
    <div class="catalogue">
      <div class="catalogue-list" role="list" aria-label="Installed plugins">
        {#each plugins as plugin (plugin.name)}
          <button
            type="button"
            aria-pressed={plugin.name === selectedName}
            onclick={() => (selectedName = plugin.name)}
          >
            <span class="catalogue-name">{plugin.name}</span>
            <span class="catalogue-meta">{revisionLabel(plugin)} · {provenanceLabel(plugin)}</span>
            <span class="catalogue-meta" class:warn={plugin.service.state !== "serving"}>{serviceLabel(plugin, topicId)}</span>
            {#if plugin.description}<span class="catalogue-about">{plugin.description}</span>{/if}
          </button>
        {/each}
      </div>

      {#if selected}
        <article class="catalogue-detail" aria-label={`${selected.name} details`}>
          <header>
            <div>
              <h2>{selected.name}</h2>
              <p>{revisionLabel(selected)}</p>
            </div>
          </header>

          {#if selected.provides.web_actions?.length || selected.provides.reply_controls?.length}
            {@render controls(selected.name, selected.provides.web_actions ?? [], selected.provides.reply_controls ?? [], !!topicId && listedTopic === topicId)}
          {/if}
          {#if !selected.provides.provider_wrappers?.length}
          <div class="enablement" aria-label="Where the plugin is enabled">
            <label class="check">
              <input
                type="checkbox"
                checked={selected.enabled_for_install}
                disabled={installing || changing !== null}
                onchange={(event) => void setEnabled(selected, null, event.currentTarget as HTMLInputElement)}
              />
              <span>Enable for this installation</span>
            </label>
            {#if topicId}
              <label class="check">
                <input
                  type="checkbox"
                  checked={enabledInTopic(selected, topicId)}
                  disabled={installing || changing !== null}
                  onchange={(event) => void setEnabled(selected, topicId, event.currentTarget as HTMLInputElement)}
                />
                <span>Enabled in this topic <em class="catalogue-meta">({topicAnswer(selected, topicId)})</em></span>
              </label>
            {:else}
              <p class="catalogue-meta">To override this per topic, select a topic under “Showing” above.</p>
            {/if}
          </div>

          {/if}
          {#if choicesProblem && choosesFromCatalogue(selected)}
            <p class="notice warning" role="status"><span>Could not load available options, so option lists show {choices ? "their last loaded values" : "nothing"}. {choicesProblem}</span><button type="button" class="btn small" onclick={readChoices}>Reload</button></p>
          {/if}
          {#each selected.provides.settings_sections ?? [] as section (`${selected.name}:${selected.revision}:${section.name}`)}
            {#if section.varies_by === "model"}
              <ScopedPluginSettings plugin={selected.name} {section} {choices} keys={modelKeys} />
            {:else}
              <PluginSettingsSectionForm plugin={selected.name} {section} {choices} />
            {/if}
          {/each}

          <dl class="facts">
            <div><dt>What it is for</dt><dd>{selected.description || "No description"}</dd></div>
            <div><dt>Where it comes from</dt><dd>{provenanceLabel(selected)}</dd></div>
            {#if selected.profile}<div><dt>Runs as</dt><dd>{runsAs(selected)}</dd></div>{/if}
            <div><dt>Service</dt><dd>{serviceLabel(selected, topicId)}</dd></div>
            <div>
              <dt>Tools</dt>
              <dd>
                {#if selected.provides.tools.length === 0}
                  None
                {:else}
                  <ul class="plain">
                    {#each selected.provides.tools as tool (tool.name)}
                      <li><code>{tool.name}</code> — {tool.description}</li>
                    {/each}
                  </ul>
                {/if}
              </dd>
            </div>
            <div>
              <dt>Turn steps</dt>
              <dd>
                {#if !selected.provides.slots?.length}
                  None
                {:else}
                  <ul class="plain">
                    {#each selected.provides.slots as slot (slot)}
                      <li><code>{slot}</code></li>
                    {/each}
                  </ul>
                {/if}
              </dd>
            </div>
            <div>
              <dt>Hooks</dt>
              <dd>
                {#if !selected.provides.hooks?.length}
                  None
                {:else}
                  <ul class="plain">
                    {#each selected.provides.hooks as hook (hook.point)}
                      <li><code>{hook.point}</code> — {hook.mode}</li>
                    {/each}
                  </ul>
                {/if}
              </dd>
            </div>
            {#if selected.provides.provider_wrappers?.length}
              <div>
                <dt>Provider call wrappers</dt>
                <dd>
                  <ul class="plain" aria-label="Provider call wrappers">
                    {#each selected.provides.provider_wrappers as wrapper (wrapper)}
                      <li><code>{wrapper}</code></li>
                    {/each}
                  </ul>
                  <span class="catalogue-meta">Active only when listed under Provider call wrappers on the Providers page.</span>
                </dd>
              </div>
            {/if}
            <div>
              <dt>Places in the turn</dt>
              <dd>
                {#if selected.placements.length === 0}
                  None
                {:else}
                  <ul class="plain" aria-label="Placements in the turn">
                    {#each selected.placements as placement, index (index)}
                      <li>
                        <code>{placementLabel(placement)}</code>
                        <span class="catalogue-meta" class:warn={placement.outcome?.status === "refused"}>{placementOutcome(selected, placement)}</span>
                      </li>
                    {/each}
                  </ul>
                {/if}
              </dd>
            </div>
            <div>
              <dt>Reply controls</dt>
              <dd>
                {#if !selected.provides.reply_controls?.length}
                  None
                {:else}
                  <ul class="plain">
                    {#each selected.provides.reply_controls as control (control.name)}
                      <li>{control.label}{#if control.text_label}<span class="catalogue-meta">&nbsp;· text field: {control.text_label}</span>{/if}</li>
                    {/each}
                  </ul>
                {/if}
              </dd>
            </div>
            <div><dt>Grants</dt><dd>{selected.grants.length ? selected.grants.join(", ") : "None"}</dd></div>
            <div>
              <dt>Secrets</dt>
              <dd>
                {#if bindingError?.plugin === selected.name}
                  <p class="notice error" role="alert">{bindingError.message}</p>
                {/if}
                {#if selected.secrets.length === 0}
                  None
                {:else}
                  {#key `${selected.name}:${selected.revision}`}
                    <PluginSecretBindings
                      plugin={selected}
                      disabled={installing || changing !== null}
                      onchange={changeSecret}
                    />
                  {/key}
                {/if}
              </dd>
            </div>
            <div><dt>Variant of</dt><dd>{selected.variant_of.join(", ") || "None"}</dd></div>
            <div>
              <dt>Revisions</dt>
              <dd>
                <ul class="plain">
                  {#each selected.revisions as revision (revision.revision)}
                    <li>
                      revision {revision.revision} · v{revision.version} · {revision.installed_at}
                      {#if revision.active}<span class="tag">Active</span>{/if}
                      <span class="catalogue-meta">{revision.provenance === "shipped" ? "shipped with Swage" : `from ${revision.installed_from}`}</span>
                    </li>
                  {/each}
                </ul>
              </dd>
            </div>
          </dl>
        </article>
      {/if}
    </div>
  {/if}

  <form
    class="settings-group install"
    aria-label="Install a plugin"
    onsubmit={(event) => {
      event.preventDefault();
      void install();
    }}
  >
    <div class="settings-group-head"><h2>Install a plugin</h2></div>
    <p class="settings-group-lead">Path to a plugin directory containing <code>plugin.toml</code> on the gateway machine. Installing an existing plugin adds a new revision.</p>
    <div class="setting">
      <label class="setting-text" for="plugin-source">Package directory</label>
      <div class="setting-control">
        <DirectoryPicker id="plugin-source" bind:value={sourcePath} placeholder="/path/to/plugin" disabled={installing} />
      </div>
    </div>
    {#if !preview?.provider_wrappers.length}
      <div class="setting">
        <label class="setting-text" for="plugin-enable">Enable plugin for</label>
        <div class="setting-control">
          <select id="plugin-enable" class="input" bind:value={enableIn} disabled={installing}>
            <option value="install">This installation</option>
            {#if topicId}<option value="topic">This topic</option>{/if}
            <option value="unchanged">Do not change</option>
          </select>
        </div>
      </div>
    {/if}
    <div role="status">
      {#if previewError}
        <p class="notice warning">{previewError} <button type="button" class="btn small" onclick={() => retryPreview++}>Retry</button></p>
      {:else if preview}
        {@const showTopic = !!previewTopic && previewTopic === topicId}
        <p><strong>{preview.name}</strong> v{preview.version}{preview.replaced_revision ? ` replaces revision ${preview.replaced_revision}` : " is a new plugin"}.</p>
        {#if preview.provider_call_effects.length}
          <div class="notice warning" role="status">
            <strong>Swage’s provider calls</strong>
            {#each preview.provider_call_effects as effect}
              <p>{effect}</p>
            {/each}
          </div>
        {/if}
        {#if preview.grants.length}
          <p>Host grants requested: {preview.grants.join(", ")}.</p>
        {/if}
        {#if preview.provider_wrappers.length}
          <p>Provider call wrappers: {preview.provider_wrappers.join(", ")}. Enablement stays unchanged.</p>
        {:else}
          <p>{preview.enabled_for_install ? "Enabled for this installation." : "Off for this installation."}
            {#if showTopic && topicId}This topic is {topicAnswer(preview, topicId)}.{/if}
          </p>
          {#if preview.enabled_topics.length || preview.disabled_topics.length}
            <details>
              <summary>Topic overrides after installation</summary>
              {#if preview.enabled_topics.length}<p>Enabled in {preview.enabled_topics.join(", ")}.</p>{/if}
              {#if preview.disabled_topics.length}<p>Off in {preview.disabled_topics.join(", ")}.</p>{/if}
            </details>
          {/if}
        {/if}
        {#if preview.removed_web_actions.length || preview.removed_reply_controls.length}
          {@render controls(preview.name, preview.removed_web_actions, preview.removed_reply_controls, showTopic, true)}
        {/if}
        {#if preview.web_actions.length || preview.reply_controls.length}
          {@render controls(preview.name, preview.web_actions, preview.reply_controls, showTopic)}
        {/if}
      {:else if sourcePath.trim() && !preview}
        Reading package…
      {/if}
    </div>
    <button type="submit" class="btn primary reactive" disabled={installing || changing !== null || !preview}>
      {installing ? "Installing…" : "Install"}
    </button>
  </form>
</section>

<style>
  .plugins {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: var(--space-4);
  }

  .controls {
    display: grid;
    gap: var(--space-2);
    padding: var(--space-3) 0;
    overflow-wrap: anywhere;
  }

  .enablement {
    display: grid;
    gap: var(--space-2);
    padding: var(--space-3) 0;
    border-bottom: var(--rule);
  }

  .enablement em {
    font-style: normal;
  }

  .warn {
    color: var(--warning);
  }

  .plain {
    display: grid;
    gap: 0.35rem;
    list-style: none;
  }

  .install .btn {
    justify-self: start;
    margin-top: var(--space-3);
  }

  .install code {
    font-family: var(--font-mono);
    font-size: 0.92em;
  }
</style>
