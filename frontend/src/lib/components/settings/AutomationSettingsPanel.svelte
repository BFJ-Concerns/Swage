<script module lang="ts">
  import type { RuntimeFieldPath } from "../../runtime-settings";

  /** A field whose value the Settings page refuses to send. */
  export type RefusedField = RuntimeFieldPath | "generation_presets";
</script>

<script lang="ts">
  import RuntimeSettingsFields from "./RuntimeSettingsFields.svelte";
  import AgentSetAddressNote from "./AgentSetAddressNote.svelte";
  import { trustServiceAddress } from "../../api/settings";
  import { searchProviders } from "../../runtime-settings";
  import { settingsLabels } from "../../protocol/settings-labels";
  import type { SettingsResponse } from "../../types";
  // bundlesDraft is Tool bundles text that does not parse: the page holds it
  // so its save state counts it, and the editor shows it until it parses.
  // savedSearch is the web search the gateway holds, apart from the draft.
  interface Props { refusals?: Partial<Record<RefusedField, string>>; settings: SettingsResponse; savedSearch?: SettingsResponse["tools"]["search"]; bundlesDraft?: string | null; onNavigate?: (path: string) => void; }
  let { refusals = {}, settings = $bindable(), savedSearch = null, bundlesDraft = $bindable(null), onNavigate }: Props = $props();
  const BUNDLES_SHAPE_MESSAGE = "Tool bundles must be a JSON object of string arrays.";
  const id = $props.id();
  const bundlesError = $derived(bundlesDraft == null ? null : describeBundlesError(bundlesDraft));
  function changed(): void { settings = { ...settings }; }

  // An address an agent set, still saved as the agent left it.
  const agentSetSearchAddress = $derived(
    !!savedSearch && savedSearch.base_url === settings.tools.search?.base_url
      && (settings.agent_set_addresses ?? []).includes("tools.search.base_url"),
  );

  // Trusts the address the gateway holds and calls, and saves no draft.
  async function trustSearchAddress(): Promise<void> {
    if (!savedSearch) return;
    const answer = await trustServiceAddress({ tools: { search: { base_url: savedSearch.base_url } } });
    settings.agent_set_addresses = answer.agent_set_addresses ?? [];
  }
  // A kind of question with a timer of its own keeps it when the timer for
  // every kind is cleared, so the person is told which kinds still time out.
  const kindsKeepingTimers = $derived([
    { timer: settings.hitl.tool_call, name: "a tool's call" },
    { timer: settings.hitl.location, name: "a location outside the granted ones" },
    { timer: settings.hitl.site, name: "an unfamiliar site" },
    { timer: settings.hitl.unsandboxed, name: "running without the sandbox" },
  ].filter(({ timer }) => timer?.timeout != null).map(({ name }) => name));
  function lines(values: string[]): string { return values.join("\n"); }
  function parseLines(value: string): string[] { return value.split("\n").map((line) => line.trim()).filter(Boolean); }
  function parseBundles(value: string): Record<string, string[]> {
    const parsed = JSON.parse(value) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) throw new Error(BUNDLES_SHAPE_MESSAGE);
    const bundles: Record<string, string[]> = {};
    for (const [name, tools] of Object.entries(parsed)) { if (!Array.isArray(tools) || tools.some((tool) => typeof tool !== "string")) throw new Error(BUNDLES_SHAPE_MESSAGE); bundles[name] = tools; }
    // The declaration refuses a blank bundle name or entry and with it the
    // whole save, so the editor holds such a draft.
    if (Object.keys(bundles).some((name) => !name.trim())) throw new Error("Tool bundle names must not be empty.");
    if (Object.values(bundles).some((tools) => tools.some((tool) => !tool.trim()))) throw new Error("Tool bundle entries must not be empty.");
    return bundles;
  }
  // A bundles draft reaches the settings only once it parses; until then the
  // editor keeps it and says where it fails.
  function updateBundles(value: string): void {
    try {
      settings.tools.bundles = parseBundles(value); bundlesDraft = null; changed();
    } catch {
      bundlesDraft = value;
    }
  }
  function describeBundlesError(value: string): string | null {
    try {
      parseBundles(value);
      return null;
    } catch (error) {
      const message = error instanceof Error ? error.message : "";
      const location = message.match(/line (\d+) column (\d+)/);
      const position = message.match(/position (\d+)/);
      let suffix = "";
      if (location) {
        suffix = ` at line ${location[1]}, column ${location[2]}`;
      } else if (position || !value.trim()) {
        const prefix = value.slice(0, position ? Number(position[1]) : value.length);
        const lines = prefix.split("\n");
        suffix = ` at line ${lines.length}, column ${lines.at(-1)!.length + 1}`;
      }
      return error instanceof SyntaxError
        ? `Tool bundles: invalid JSON${suffix}. Use an object mapping bundle names to arrays of tool names.`
        : `Tool bundles: ${message || "Use an object mapping bundle names to arrays of tool names."}`;
    }
  }
</script>

{#snippet kindTimersNote(path: string)}
  {#if path === "hitl.timeout" && settings.hitl.timeout == null && kindsKeepingTimers.length > 0}<small class="setting-note kind-timers">With this empty, questions about {kindsKeepingTimers.join(", ")} still time out on their own timer from the configuration file; other questions wait until answered.</small>{/if}
{/snippet}

<section class="settings-group">
  <h2>{settingsLabels["tools.search"]}</h2>
  <div class="setting">
    <span class="setting-text" id={`${id}-search`}>
      Let agents search the web
      <small>Searches go to a SearXNG server you name. A change applies from the next turn.</small>
    </span>
    <div class="setting-control stack">
      <label class="check"><input type="checkbox" aria-label="Enable web search" checked={settings.tools.search != null} onchange={(event) => {
        settings.tools.search = event.currentTarget.checked ? { provider_type: searchProviders[0], base_url: "" } : null;
        changed();
      }}/> Enable web search</label>
      {#if settings.tools.search}
        <label class="under">Search provider<select class="input" aria-label="Search provider type" bind:value={settings.tools.search.provider_type} onchange={changed}>
          {#each searchProviders as provider}<option value={provider}>{provider}</option>{/each}
        </select></label>
        <label class="under">{settingsLabels["tools.search.base_url"]}<input type="url" class="input mono" aria-label="Search base URL" bind:value={settings.tools.search.base_url} oninput={changed} autocomplete="off" placeholder="https://search.example.org" required/></label>
        <small class="setting-note">Search is saved once the address is filled in. Other settings save as usual.</small>
        {#if agentSetSearchAddress}<AgentSetAddressNote ontrust={trustSearchAddress} />{/if}
      {/if}
    </div>
  </div>
</section>

<section class="settings-group">
  <h2>Tools agents are offered</h2>
  <p class="settings-group-lead">
    Which tools an agent can see at all. Whether a tool must ask before it acts, and the sandbox it runs in, are set under
    <a href="/settings/security" onclick={(event) => { if (!onNavigate || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return; event.preventDefault(); onNavigate("/settings/security"); }}>Security</a>.
  </p>
  <div class="setting">
    <div class="setting-text"><label for={`${id}-allow`}>{settingsLabels["tools.allow"]}</label><small>One tool or bundle name to a line. A * offers every tool but the few that change what Swage allows or act in your place, such as settings and channel. An agent gets one of those only where it is named here and, if the agent lists its own tools, there too.</small></div>
    <div class="setting-control"><textarea class="input mono" rows="4" id={`${id}-allow`} value={lines(settings.tools.allow)} oninput={(event)=>{settings.tools.allow=parseLines(event.currentTarget.value);changed();}}></textarea></div>
  </div>
  <div class="setting">
    <div class="setting-text"><label for={`${id}-deny`}>{settingsLabels["tools.deny"]}</label><small>One tool name or pattern to a line. A tool named here is never offered, whatever is allowed above.</small></div>
    <div class="setting-control"><textarea class="input mono" rows="4" id={`${id}-deny`} value={lines(settings.tools.deny)} oninput={(event)=>{settings.tools.deny=parseLines(event.currentTarget.value);changed();}}></textarea></div>
  </div>
  <div class="setting">
    <div class="setting-text"><label for={`${id}-bundles`}>{settingsLabels["tools.bundles"]}</label><small>Named sets of tools, written as JSON: each name with the list of tools it stands for.</small></div>
    <div class="setting-control stack"><textarea class="input mono code" rows="7" id={`${id}-bundles`} value={bundlesDraft ?? JSON.stringify(settings.tools.bundles,null,2)} spellcheck="false" aria-label={settingsLabels["tools.bundles"]} aria-invalid={bundlesError ? "true" : undefined} aria-describedby={bundlesError ? "tool-bundles-error" : undefined} oninput={(event)=>updateBundles(event.currentTarget.value)}></textarea>{#if bundlesError}<small class="setting-error" id="tool-bundles-error" role="alert">{bundlesError}</small>{/if}</div>
  </div>
  <RuntimeSettingsFields panel="automation" sections={["tools"]} bind:settings {refusals} />
</section>

<section class="settings-group">
  <h2>Questions an agent asks you</h2>
  <RuntimeSettingsFields panel="automation" sections={["hitl", "judge"]} bind:settings {refusals} fieldNote={kindTimersNote} />
</section>

<section class="settings-group">
  <h2>Sessions and memory</h2>
  <RuntimeSettingsFields panel="automation" sections={["sessions", "memory"]} bind:settings {refusals} />
</section>

<section class="settings-group">
  <h2>What a turn is given</h2>
  <RuntimeSettingsFields panel="automation" sections={["context", "attachments"]} bind:settings {refusals} />
</section>

<section class="settings-group">
  <h2>Connections to other servers</h2>
  <RuntimeSettingsFields panel="automation" sections={["connections"]} bind:settings {refusals} />
</section>

<style>
  .input {
    width: 100%;
    max-width: 30rem;
  }

  textarea.input {
    resize: vertical;
  }

  .under {
    display: grid;
    gap: var(--space-1);
    color: var(--ink-soft);
    font-size: var(--font-label-md);
  }

  a {
    color: var(--accent-text);
    text-decoration: underline;
    text-underline-offset: 0.15em;
  }
</style>
