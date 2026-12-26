<!--
  Installed plugins: install a package and enable it in the same act, see
  what each plugin provides with its grants, secrets, variant and revisions
  and where it places itself in the turn, enable it for the install or for
  the topic selected in Settings, and edit the settings sections it
  declares.
-->
<script lang="ts">
  import DirectoryPicker from "./DirectoryPicker.svelte";
  import "./settings/catalogue.css";
  import { offeredModelKeys } from "./settings/offered-models";
  import { ApiError } from "../api/error";
  import { installPlugin, listPlugins, setPluginEnablement, setPluginSecretBinding } from "../api/plugins";
  import { fetchSettingsChoices } from "../api/settings";
  import type { SettingsChoicesResponse } from "../settings-choices";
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
  }

  let { topicId, models = {} }: Props = $props();
  let plugins = $state<PluginSummary[]>([]);
  let selectedName = $state("");
  let loading = $state(false);
  let error = $state<string | null>(null);
  /** Set while the list could not be re-read after a change, so other plugins' outcomes may be out of date. */
  let refreshError = $state<string | null>(null);
  let sourcePath = $state("");
  /** Where the install enables the package: the whole install unless the person picks otherwise. */
  let enableIn = $state<"install" | "topic" | "unchanged">("install");
  let installing = $state(false);
  let changing = $state<string | null>(null);
  let bindingError = $state<{ plugin: string; message: string } | null>(null);
  let loadGeneration = 0;

  const modelKeys = $derived(offeredModelKeys(models));
  // What the installation offers for a settings field chosen from one of
  // its catalogues. It is read each time the plugin list is, since a plugin
  // installed or enabled brings tools of its own, and only while some plugin
  // has such a field. A reading that fails leaves the fields offering what
  // the last one held, and they say so.
  let choices = $state<SettingsChoicesResponse | null>(null);
  let choicesProblem = $state<string | null>(null);
  let choicesReading = 0;
  function readChoices(): void {
    const reading = ++choicesReading;
    void fetchSettingsChoices().then((offered) => {
      if (reading !== choicesReading) return;
      choices = offered;
      choicesProblem = null;
    }).catch((err: unknown) => {
      if (reading !== choicesReading) return;
      choicesProblem = err instanceof Error ? err.message : "The gateway did not answer.";
    });
  }
  /** Whether a plugin has a settings field chosen from what the installation offers. */
  function choosesFromCatalogue(plugin: PluginSummary): boolean {
    return plugin.provides.settings_sections?.some((section) => Object.values(section.fields).some((field) => field.selector)) ?? false;
  }
  const selected = $derived(plugins.find((plugin) => plugin.name === selectedName) ?? null);

  $effect(() => {
    const generation = ++loadGeneration;
    loading = true;
    error = null;
    void listPlugins()
      .then((loaded) => {
        if (generation === loadGeneration) show(loaded);
      })
      .catch((err: unknown) => {
        if (generation !== loadGeneration) return;
        error = err instanceof Error ? err.message : "Failed to load plugins.";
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
    plugins = loaded;
    if (loaded.some(choosesFromCatalogue)) readChoices();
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
  async function reload(updated?: PluginSummary) {
    const generation = ++loadGeneration;
    try {
      const loaded = await listPlugins();
      if (generation !== loadGeneration) return;
      show(loaded);
      refreshError = null;
    } catch {
      if (generation !== loadGeneration) return;
      refreshError = "The plugin list could not be read again after the change, so other plugins may show out-of-date outcomes. Reopen Plugins to read it again.";
      if (updated) replace(updated);
    } finally {
      if (generation === loadGeneration) loading = false;
    }
  }

  async function install() {
    const path = sourcePath.trim();
    if (!path || installing || changing) return;
    installing = true;
    error = null;
    try {
      const installed = await installPlugin(path, installEnablement());
      await reload(installed);
      selectedName = installed.name;
      sourcePath = "";
    } catch (err: unknown) {
      error = err instanceof Error ? err.message : "Failed to install the plugin.";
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
      await reload(await setPluginEnablement(plugin.name, scope, enabled));
    } catch (err: unknown) {
      error = err instanceof Error ? err.message : "Failed to change the plugin's enablement.";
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
      replace(await setPluginSecretBinding(plugin.name, binding));
    } catch (err: unknown) {
      bindingError = { plugin: plugin.name, message: err instanceof Error ? err.message : "Failed to change the secret grant." };
      if (err instanceof ApiError && err.status === 409) {
        try {
          show(await listPlugins());
          refreshError = null;
        } catch {
          bindingError = { plugin: plugin.name, message: "The revision changed and could not be reloaded. Reopen Plugins to try again." };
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

  function topicAnswer(plugin: PluginSummary, topic: string): string {
    if (plugin.enabled_topics.includes(topic)) return "enabled by this topic";
    if (plugin.disabled_topics.includes(topic)) return "disabled by this topic";
    return plugin.enabled_for_install ? "enabled by the install" : "not enabled";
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
        return "The turn graph places it itself";
      case "declined":
        return "Declined by the turn graph";
      case "refused":
        return `Refused: ${placement.outcome.reason}`;
    }
  }

  /** How the plugin runs, and for a process plugin which sessions have one. */
  // The one thing that tells a shipped part from an installed plugin.
  function provenanceLabel(plugin: PluginSummary): string {
    return plugin.provenance === "shipped" ? "Shipped with the gateway" : "Installed";
  }

  function runsAs(plugin: PluginSummary): string {
    if (plugin.profile === "process") {
      const count = plugin.sessions.length;
      return count === 0
        ? "A process per session, started on the session's first call; none serving now"
        : `A process per session; serving ${count} ${count === 1 ? "session" : "sessions"}`;
    }
    return "A script in its own isolate";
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
    if (topic) {
      return `Turn functions ${enabledInTopic(plugin, topic) ? "on" : "off"} in this topic · ${service}`;
    }
    const state = plugin.enabled_for_install ? "on" : "off";
    const exceptions = plugin.enabled_for_install ? plugin.disabled_topics : plugin.enabled_topics;
    const overrides = exceptions.length
      ? `, ${plugin.enabled_for_install ? "off" : "on"} in ${exceptions.length} ${exceptions.length === 1 ? "topic" : "topics"}`
      : "";
    return `Turn functions ${state} for the install${overrides} · ${service}`;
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

<section class="plugins" aria-label="Installed plugins">
  {#if error}
    <p class="notice error" role="alert"><span>{error}</span></p>
  {/if}
  {#if refreshError}
    <p class="notice error" role="alert"><span>{refreshError}</span></p>
  {/if}

  {#if loading}
    <p class="catalogue-state" role="status">Loading plugins…</p>
  {:else if plugins.length === 0}
    <p class="catalogue-state">No plugins are installed.</p>
  {:else}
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

          {#if !selected.provides.provider_wrappers?.length}
          <div class="enablement" aria-label="Where the plugin is enabled">
            <label class="check">
              <input
                type="checkbox"
                checked={selected.enabled_for_install}
                disabled={installing || changing !== null}
                onchange={(event) => void setEnabled(selected, null, event.currentTarget as HTMLInputElement)}
              />
              <span>Enable for the install</span>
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
              <p class="catalogue-meta">A topic can switch this plugin on or off for itself. Choose the topic under “Showing” above and its switch appears here.</p>
            {/if}
          </div>

          {/if}
          {#if choicesProblem && choosesFromCatalogue(selected)}
            <p class="notice warning" role="status"><span>What this installation offers could not be read, so the settings chosen from it list {choices ? "what they last held" : "nothing"}. {choicesProblem}</span><button type="button" class="btn small" onclick={readChoices}>Try again</button></p>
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
                  <span class="catalogue-meta">Stands around provider calls only where provider-calls.toml in the data root places it.</span>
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
                      <span class="catalogue-meta">{revision.provenance === "shipped" ? "shipped with the gateway" : `from ${revision.installed_from}`}</span>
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
    <p class="settings-group-lead">A plugin is a package directory on the machine the gateway runs on, holding a <code>plugin.toml</code>. Installing the same package again installs a new revision of it.</p>
    <div class="setting">
      <label class="setting-text" for="plugin-source">Package directory</label>
      <div class="setting-control">
        <DirectoryPicker id="plugin-source" bind:value={sourcePath} placeholder="/path/to/plugin" disabled={installing} />
      </div>
    </div>
    <div class="setting">
      <label class="setting-text" for="plugin-enable">Enable turn functions for</label>
      <div class="setting-control">
        <select id="plugin-enable" class="input" bind:value={enableIn}>
          <option value="install">The whole install</option>
          {#if topicId}<option value="topic">This topic</option>{/if}
          <option value="unchanged">Leave it as it is</option>
        </select>
      </div>
    </div>
    <button type="submit" class="btn primary reactive" disabled={installing || changing !== null || !sourcePath.trim()}>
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
