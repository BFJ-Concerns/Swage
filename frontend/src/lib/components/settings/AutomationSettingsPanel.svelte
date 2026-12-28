<script module lang="ts">
  import type { RuntimeFieldPath } from "../../runtime-settings";

  /** A field whose value the Settings page refuses to send. */
  export type RefusedField = RuntimeFieldPath | "generation_presets";
</script>

<script lang="ts">
  import { bundleToolNames, keepsOwnRule, renamedRules, type BundleOrigins } from "../../bundle-renames";
  import RuntimeSettingsFields from "./RuntimeSettingsFields.svelte";
  import AgentSetAddressNote from "./AgentSetAddressNote.svelte";
  import ToolBundles from "./ToolBundles.svelte";
  import ChoiceList from "../choices/ChoiceList.svelte";
  import { choicesOf, type SettingsChoice, type SettingsChoicesResponse } from "../../settings-choices";
  import { trustServiceAddress } from "../../api/settings";
  import { searchProviders } from "../../runtime-settings";
  import { settingsLabels } from "../../protocol/settings-labels";
  import type { SettingsResponse } from "../../types";
  // savedSearch is the web search the gateway holds, apart from the draft.
  // choices is what the installation offers for the settings that name one
  // of its own things, and null until that has been read.
  interface Props { refusals?: Partial<Record<RefusedField, string>>; settings: SettingsResponse; savedTools?: SettingsResponse["tools"]; saveFailed?: boolean; bundleNames?: BundleOrigins; savedSearch?: SettingsResponse["tools"]["search"]; choices?: SettingsChoicesResponse | null; choicesCurrent?: boolean; onNavigate?: (path: string) => void; }
  let { refusals = {}, settings = $bindable(), savedTools, saveFailed = false, bundleNames = new Map(), savedSearch = null, choices = null, choicesCurrent = true, onNavigate }: Props = $props();
  const id = $props.id();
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
  const tools = $derived(choicesOf(choices, "tool"));
  // A plugin that cannot serve still owns its name in existing rules.
  // Keep these names out of the picker while protecting both ends of a rename.
  const toolNames = $derived(bundleToolNames(choices));
  // A shared name selects both the tool and the bundle in a single rule.
  const ruleChoices = $derived.by(() => {
    const byName = new Map(tools.map((tool) => [tool.value, tool]));
    const choices: SettingsChoice[] = [];
    for (const [value, members] of Object.entries(settings.tools.bundles).sort(([a], [b]) => a.localeCompare(b))) {
      const tool = byName.get(value);
      const bundle = members.length ? `Stands for ${members.join(", ")}.` : "Stands for no tool yet.";
      const meaning = tool ? tool.description || "Names a tool." : toolNames.has(value) ? "Names a tool that is currently unavailable." : null;
      const description = meaning ? `${meaning} Also a bundle. ${bundle}` : bundle;
      choices.push({ value, description, group: "Bundles" });
      byName.delete(value);
    }
    return [...choices, ...byName.values()];
  });
  const allowChoices = $derived<SettingsChoice[]>([
    { value: "*", description: "All standard tools (excludes sensitive tools, which must be granted by name or through a bundle).", group: "Everything" },
    ...ruleChoices,
  ]);

  function savedName(name: string): string | undefined {
    const origin = bundleNames.get(name);
    if (origin !== undefined) return typeof origin === "string" ? origin : undefined;
    return Object.hasOwn(savedTools?.bundles ?? {}, name) ? name : undefined;
  }

  function changeBundles(bundles: SettingsResponse["tools"]["bundles"], renamed?: { from: string; to: string }): void {
    const removed = Object.keys(settings.tools.bundles).find(name => !Object.hasOwn(bundles, name));
    if (removed) {
      const original = savedName(removed);
      const origin = bundleNames.get(removed) ?? original;
      bundleNames.delete(removed);
      const undo = original && original !== removed && (!renamed || renamed.to === original);
      const to = undo ? original : renamed?.to;
      if (to) {
        if (!undo) bundleNames.set(to, origin ?? Symbol());
        // Removing a draft name undoes its rule moves too. An entry
        // already present at the destination belongs there independently.
        for (const list of ["allow", "deny"] as const) {
          const independent = original !== removed && savedTools?.[list].includes(removed);
          if (independent && original && !savedTools?.[list].includes(original)) continue;
          const keep = independent || (!undo && keepsOwnRule(removed, toolNames));
          const moved = renamedRules(settings.tools[list], removed, to, keep);
          const saved = savedTools?.[list];
          // Splitting one entry back into two can otherwise cause a
          // save just to change the order of an unchanged list.
          settings.tools[list] = undo && saved && saved.length === moved.length && saved.every(entry => moved.includes(entry))
            ? [...saved] : moved;
        }
      }
    } else {
      for (const name of Object.keys(bundles)) {
        if (!Object.hasOwn(settings.tools.bundles, name) && !savedName(name)) bundleNames.set(name, Symbol());
      }
    }
    settings.tools.bundles = bundles;
    changed();
  }

  // The bundles an approval rule names. Security keeps that list and saves
  // it apart from this page, so a change of name here could not take the
  // rule with it, and the bundle's tools would stop waiting for a yes.
  const bundlesWaitingForYes = $derived(
    (settings.tools.require_approval ?? [])
      .map((entry) => typeof entry === "string" ? entry : entry.tool),
  );
  // Only describe the simple wildcards unconditionally. The gateway checks
  // the full glob syntax on save. Older files can contain rejected patterns.
  function denyPattern(entry: string): string | null {
    if (!/[*?[]/.test(entry)) return null;
    if (entry.includes("**") || entry.includes("[")) {
      return "Check this pattern. Invalid patterns withhold nothing. Use * for any text or ? for one character.";
    }
    return "A pattern: every tool whose name it matches is withheld.";
  }
</script>

{#snippet kindTimersNote(path: string)}
  {#if path === "hitl.timeout" && settings.hitl.timeout == null && kindsKeepingTimers.length > 0}<small class="setting-note kind-timers">When blank, questions wait until answered, except {kindsKeepingTimers.join(", ")}, which keep their own timers from config.toml.</small>{/if}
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
    <div class="setting-text"><label for={`${id}-allow`}>{settingsLabels["tools.allow"]}</label><small id={`${id}-allow-hint`}>Tools and bundles offered to agents. * excludes sensitive tools that change permissions or act on your behalf (such as settings and channel): grant them by name or through a bundle, and in the agent's own tool list if it has one.</small></div>
    <div class="setting-control">
      <ChoiceList id={`${id}-allow`} label={settingsLabels["tools.allow"]} values={settings.tools.allow} choices={allowChoices} known={choices !== null}
        allowOther emptyWords="Agents are offered no tool." addWords="Find a tool or bundle to offer…" describedBy={`${id}-allow-hint`}
        onchange={(values) => { settings.tools.allow = values; changed(); }} />
    </div>
  </div>
  <div class="setting">
    <div class="setting-text"><label for={`${id}-deny`}>{settingsLabels["tools.deny"]}</label><small id={`${id}-deny-hint`}>A tool listed here is never offered, whatever is allowed above. A pattern, such as browser_*, withholds every tool whose name it matches.</small></div>
    <div class="setting-control">
      <ChoiceList id={`${id}-deny`} label={settingsLabels["tools.deny"]} values={settings.tools.deny} choices={ruleChoices} known={choices !== null}
        allowOther describeOther={denyPattern} emptyWords="No tool is withheld." addWords="Find a tool or bundle to withhold, or type a pattern…" describedBy={`${id}-deny-hint`}
        onchange={(values) => { settings.tools.deny = values; changed(); }} />
    </div>
  </div>
  <div class="setting">
    <div class="setting-text"><span id={`${id}-bundles-label`}>{settingsLabels["tools.bundles"]}</span><small>Named sets of tools. A bundle's name in the rules above stands for every tool in it.</small></div>
    <div class="setting-control">
      <ToolBundles id={`${id}-bundles`} labelledBy={`${id}-bundles-label`} bundles={settings.tools.bundles} savedBundles={savedTools?.bundles ?? settings.tools.bundles} {savedName} {saveFailed} {tools} {toolNames} known={choices !== null && choicesCurrent} waitingForYes={bundlesWaitingForYes} rules={{ allow: settings.tools.allow, deny: settings.tools.deny }}
        onchange={changeBundles} />
    </div>
  </div>
  <RuntimeSettingsFields panel="automation" sections={["tools"]} bind:settings {refusals} />
</section>

<section class="settings-group">
  <h2>Questions an agent asks you</h2>
  <RuntimeSettingsFields panel="automation" sections={["hitl", "judge"]} bind:settings {refusals} {choices} fieldNote={kindTimersNote} />
</section>

<section class="settings-group">
  <h2>Sessions and memory</h2>
  <RuntimeSettingsFields panel="automation" sections={["sessions", "memory"]} bind:settings {refusals} />
</section>

<section class="settings-group">
  <h2>What a turn is given</h2>
  <RuntimeSettingsFields panel="automation" sections={["context", "attachments"]} bind:settings {refusals} {choices} />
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
