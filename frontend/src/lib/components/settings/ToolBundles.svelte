<!--
  The named sets of tools: each bundle with the tools it stands for, a way
  to rename or remove it, and a way to start another. A bundle's tools are
  picked from the tools the installation has, each with what it does.
-->
<script lang="ts">
  import { getContext } from "svelte";
  import { ROW_EDITS, type RowEdits } from "./row-edits";
  import ChoiceList from "../choices/ChoiceList.svelte";
  import type { SettingsChoice } from "../../settings-choices";

  interface Props {
    id: string;
    /** The id of the words that name the whole set of bundles. */
    labelledBy: string;
    bundles: Record<string, string[]>;
    /** A failed or pending save still owns the names in the last reading. */
    savedName: (name: string) => string | undefined;
    savedBundles: Record<string, string[]>;
    /** Whether the last save was refused, so that what it removed is still there. */
    saveFailed?: boolean;
    tools: readonly SettingsChoice[];
    /** Names protected during a rename, including unavailable plugin tools. */
    toolNames: ReadonlySet<string>;
    /** Whether the installation's tools have been read. */
    known: boolean;
    /**
     * The bundles a rule elsewhere names, whose tools wait for the person's
     * yes because of it. Such a rule follows no change of name made here,
     * so a bundle it names keeps its name and stays until the rule lets go.
     */
    waitingForYes?: readonly string[];
    /** Lists that would follow a rename onto a tool of the same name. */
    rules?: { allow: readonly string[]; deny: readonly string[] };
    /** The bundles as changed, and the renaming where the change was one. */
    onchange: (bundles: Record<string, string[]>, renamed?: { from: string; to: string }) => void;
  }

  let { id, labelledBy, bundles, savedName, savedBundles, saveFailed = false, tools, toolNames, known, waitingForYes = [], rules = { allow: [], deny: [] }, onchange }: Props = $props();

  const edits = getContext<RowEdits | undefined>(ROW_EDITS);
  const names = $derived(Object.keys(bundles).sort());
  let adding = $state("");
  // Why the last name given was not taken, and for which bundle; "" is the new one.
  let attempted = $state<{ bundle: string; name: string } | null>(null);
  // A save can free the requested name while the page is still open.
  const refused = $derived.by(() => {
    if (!attempted) return null;
    const { bundle, name } = attempted;
    if (bundle && !Object.hasOwn(bundles, bundle)) return null;
    const message = nameProblem(name, bundle || undefined);
    return message ? { bundle, message } : null;
  });

  function stillSaved(name: string): boolean {
    return Object.hasOwn(savedBundles, name) && !Object.hasOwn(bundles, name);
  }

  // Restore a removal only once the bundle is no longer in the draft,
  // even under another name. Unrelated additions can stay in place.
  function canRestore(name: string): boolean {
    return stillSaved(name) && !names.some(key => savedName(key) === name);
  }

  const notRemoved = $derived(saveFailed ? Object.keys(savedBundles).filter(canRestore).sort() : []);

  function restore(name: string): void {
    if (!canRestore(name)) return;
    adding = "";
    attempted = null;
    onchange({ ...bundles, [name]: [...savedBundles[name]] });
  }

  function nameProblem(name: string, renaming?: string): string | null {
    if (name === "") return "A bundle needs a name.";
    if (/[*?[]/.test(name)) return "Choose a bundle name without pattern characters (*, ? or [).";
    if (stillSaved(name)) {
      // Returning the original tools to their name undoes the rename.
      // Anything else would turn it into a membership edit in the draft.
      const undo = renaming && savedName(renaming) === name
        && bundles[renaming].length === savedBundles[name].length
        && savedBundles[name].every(tool => bundles[renaming].includes(tool));
      if (!undo) return `${name} is still a saved bundle. Save its rename or removal before reusing the name.`;
    }
    if (renaming && !known && Object.values(rules).some((list) => list.includes(renaming))) {
      return "Wait for the tool list or try loading it again before renaming this bundle. A tool may share either name.";
    }
    if (renaming) {
      for (const [rule, entries] of Object.entries(rules)) {
        if (toolNames.has(name) && entries.includes(renaming) && !entries.includes(name)) {
          return `Choose another name. Moving the ${rule} rule for ${renaming} to ${name} would change access to the tool called ${name}.`;
        }
        if (!entries.includes(name) || entries.includes(renaming)) continue;
        if (toolNames.has(name)) return `The ${rule} rule for the tool ${name} would also cover this bundle. Choose another name.`;
        // A denial written ahead of the name only withholds more, so it may
        // take hold. A grant has to be meant for this bundle.
        if (rule === "allow") {
          return `The allow rule for ${name} would also cover this bundle. If it is meant to, put ${renaming} in Tool allow rules in place of ${name}, and the rename will change it. If not, take ${name} out. Then rename the bundle.`;
        }
      }
    }
    // An approval arriving during a rename already protects the saved
    // bundle. The exact undo checked above returns it to that rule.
    if (waitingForYes.includes(name) && !stillSaved(name)) {
      if (toolNames.has(name)) return `An approval rule already names ${name}, which is a tool. Choose another name.`;
      const held = renaming ? bundles[renaming].join(", ") : "";
      return held
        ? `An approval rule already names ${name}, which is no bundle yet, so it asks about none of these tools. In Settings → Security, name each of them in that rule in place of ${name}: ${held}. If you don't want to be asked, take ${name} out of it. Then rename the bundle.`
        : `An approval rule already names ${name}. Take it out of that rule in Settings → Security, or choose another name.`;
    }
    if (name !== renaming && name in bundles) return `There is already a bundle called ${name}.`;
    return null;
  }

  function add(): void {
    if (!adding.trim()) return;
    const name = adding.trim();
    const problem = nameProblem(name);
    attempted = problem ? { bundle: "", name } : null;
    if (problem) return;
    adding = "";
    onchange({ ...bundles, [name]: [] });
  }

  // The original disappeared while the name was being typed. Saving the
  // tools under a fresh name must leave the replacement and its rules alone.
  function saveAs(from: string, name: string): void {
    if (!edits?.bundleHeld(from) || nameProblem(name)) return;
    attempted = null;
    onchange({ ...bundles, [name]: [...bundles[from]] });
    edits.discardBundle(from);
  }

  function rename(from: string, field: HTMLInputElement): void {
    if (edits?.bundleHeld(from)) return;
    if (edits) delete edits.bundleNames[from];
    const to = field.value.trim();
    if (to === from || keptByApproval(from)) {
      field.value = from;
      attempted = null;
      return;
    }
    const problem = nameProblem(to, from);
    attempted = problem ? { bundle: from, name: to } : null;
    if (problem) {
      field.value = from;
      return;
    }
    if (adding.trim() === to) adding = "";
    onchange(Object.fromEntries(Object.entries(bundles).map(([name, held]) => [name === from ? to : name, held])), { from, to });
  }

  // A rule learned on refresh can prevent saving a draft name, but
  // must still let the person discard it.
  function keptByApproval(name: string): boolean {
    return waitingForYes.includes(name) && Object.hasOwn(savedBundles, name);
  }

  function remove(name: string): void {
    if (edits?.bundleHeld(name)) {
      edits.discardBundle(name);
      return;
    }
    if (keptByApproval(name)) return;
    attempted = null;
    onchange(Object.fromEntries(Object.entries(bundles).filter(([other]) => other !== name)));
  }
</script>

<div class="bundles" role="group" aria-labelledby={labelledBy}>
  {#each names as name, index (name)}
    {@const held = edits?.bundleHeld(name)}
    {@const kept = keptByApproval(name) && !held}
    {@const typed = edits?.bundleNames[name] ?? name}
    {@const copy = held && typed.trim() !== name}
    {@const problem = copy && nameProblem(typed.trim())}
    <div class="bundle" data-bundle={name} role="group" aria-label={`Bundle ${name}`}>
      <div class="head">
        <input
          class="input mono"
          type="text"
          autocomplete="off"
          autocapitalize="none"
          spellcheck="false"
          aria-label={`Name of the bundle ${name}`}
          aria-invalid={problem || refused?.bundle === name ? "true" : undefined}
          aria-describedby={problem ? `${id}-copy-${index}` : refused?.bundle === name ? `${id}-refused` : kept ? `${id}-kept-${index}` : undefined}
          readonly={kept}
          data-taken-on-leave
          value={typed}
          oninput={event => { if (edits) edits.bundleNames[name] = event.currentTarget.value; }}
          onchange={(event) => rename(name, event.currentTarget)}
        />
        <button type="button" class="btn small" disabled={kept} aria-label={`Remove the bundle ${name}`} aria-describedby={kept ? `${id}-kept-${index}` : undefined} onclick={() => remove(name)}>Remove bundle</button>
      </div>
      {#if copy}
        {#if problem}<small id={`${id}-copy-${index}`} class="setting-error" role="alert">{problem}</small>
        {:else}
          <small>Save these tools as a new bundle. Rules for {name} stay with that name.</small>
          <button type="button" class="btn small" onclick={() => saveAs(name, typed.trim())}>Save as {typed.trim()}</button>
        {/if}
      {/if}
      {#if kept}<small class="setting-note" id={`${id}-kept-${index}`}>An approval rule in Settings → Security names this bundle. To go on being asked about its tools, first name each of them in that rule in place of the bundle. You can then rename or remove it here.</small>{/if}
      {#if refused?.bundle === name}<small class="setting-error" id={`${id}-refused`} role="alert">{refused.message}</small>{/if}
      <ChoiceList
        id={`${id}-tools-${index}`}
        label={`Tools in ${name}`}
        values={bundles[name]}
        choices={tools}
        {known}
        allowOther
        emptyWords="No tools in this bundle."
        addWords="Find a tool to add…"
        onchange={(held) => onchange({ ...bundles, [name]: held })}
      />
    </div>
  {:else}
    {#if notRemoved.length === 0}<p class="setting-note">No bundles yet.</p>{/if}
  {/each}
  {#each notRemoved as name (name)}
    <div class="bundle" role="group" aria-label={`Bundle ${name}`}>
      <div class="head">
        <span class="kept mono">{name}</span>
        <button type="button" class="btn small" aria-label={`Keep the bundle ${name}`} onclick={() => restore(name)}>Keep bundle</button>
      </div>
      <small class="setting-note">Not removed, because the change could not be saved. {savedBundles[name].length ? `It still holds ${savedBundles[name].join(", ")}.` : "It holds no tools."}</small>
    </div>
  {/each}
  <form class="head" onsubmit={(event) => { event.preventDefault(); add(); }}>
    <input
      id={`${id}-new`}
      class="input mono"
      type="text"
      autocomplete="off"
      autocapitalize="none"
      spellcheck="false"
      aria-label="Name for a new bundle"
      aria-invalid={refused?.bundle === "" ? "true" : undefined}
      aria-describedby={refused?.bundle === "" ? `${id}-refused` : undefined}
      placeholder="Name for a new bundle"
      data-taken-on-leave
      onchange={add}
      bind:value={adding}
    />
    <button type="submit" class="btn small" disabled={adding.trim() === ""}>Add bundle</button>
  </form>
  {#if refused?.bundle === ""}
    <small class="setting-error" id={`${id}-refused`} role="alert">{refused.message}</small>
    {#if canRestore(adding.trim())}
      <button type="button" class="btn small" onclick={() => restore(adding.trim())}>Restore saved bundle {adding.trim()}</button>
    {/if}
  {/if}
</div>

<style>
  .bundles {
    display: grid;
    gap: var(--space-4);
    width: 100%;
    max-width: 30rem;
  }

  .bundle {
    display: grid;
    gap: var(--space-2);
    padding-bottom: var(--space-4);
    border-bottom: var(--border);
  }

  .head {
    display: flex;
    align-items: center;
    gap: var(--space-2);
  }

  .head .btn {
    flex: none;
  }

  .kept {
    flex: 1;
    min-width: 0;
    overflow-wrap: anywhere;
  }
</style>
