<!--
  The plugins every provider call passes through, shown so a person knows
  something stands between Swage and their provider, and the saved list of
  them, which the gateway takes up when it starts.
-->
<script lang="ts">
  import { ApiError } from "../../api/error";
  import { untrack } from "svelte";
  import { fetchProviderWrappers, saveProviderWrappers } from "../../api/settings";
  import type { ProviderCallPlacement } from "../../protocol/ProviderCallPlacement";
  import type { ProviderWrapperChoice } from "../../protocol/ProviderWrapperChoice";
  import type { ProviderWrapperSettings } from "../../protocol/ProviderWrapperSettings";

  interface Props {
    /** The wrappers in force, as the gateway started with them. */
    placement: ProviderCallPlacement;
    canRestart: boolean;
    restarting: boolean;
    /** Counts the page's readings of the settings: the list is read with each. */
    readings: number;
    onrestart: () => void;
  }

  let { placement, canRestart, restarting, readings, onrestart }: Props = $props();

  // The last reading supplies the restart status and the saved list.
  let held = $state<ProviderWrapperSettings | null>(null);
  let edit = $state<{ original: ProviderWrapperChoice[]; choices: ProviderWrapperChoice[] } | null>(null);
  let adding = $state("");
  let busy = $state(false);
  let problem = $state("");

  const nameOf = (choice: ProviderWrapperChoice) => `${choice.wrapper} · ${choice.plugin}`;
  const keyOf = (choice: ProviderWrapperChoice) => JSON.stringify([choice.plugin, choice.wrapper, choice.revision]);
  const keysOf = (choices: ProviderWrapperChoice[]) => JSON.stringify(choices.map(keyOf));
  const choicesIn = (choices: ProviderWrapperChoice[]): ProviderWrapperChoice[] =>
    choices.map(({ plugin, wrapper, revision }) => ({ plugin, wrapper, revision }));
  const draft = $derived(edit?.choices ?? choicesIn(held?.saved ?? []));
  const addable = $derived((held?.offered ?? []).filter((offer) => !draft.some((choice) => keyOf(choice) === keyOf(offer))));
  const placedElsewhere = (offer: ProviderWrapperChoice) =>
    draft.find((choice) => choice.plugin === offer.plugin && choice.wrapper === offer.wrapper);

  function show(settings: ProviderWrapperSettings): void {
    held = settings;
    edit = null;
    adding = "";
  }

  function editAgainst(original: ProviderWrapperChoice[], choices: ProviderWrapperChoice[]) {
    return keysOf(choices) === keysOf(original) ? null : { original, choices };
  }

  function change(choices: ProviderWrapperChoice[]): void {
    if (!held || busy) return;
    edit = editAgainst(edit?.original ?? choicesIn(held.saved), choices);
    if (edit) return;

    // Hand edits send no notification. Once the draft is undone, only a
    // fresh read can say what a restart would use or offer that restart.
    held = null;
    adding = "";
    problem = "";
    void load();
  }

  let reading = 0;
  async function load(): Promise<void> {
    if (busy) return;
    const request = ++reading;
    try {
      const live = await fetchProviderWrappers();
      if (request !== reading) return;
      if (!live.offered.some(choice => keyOf(choice) === adding)) adding = "";
      if (held?.unreadable_revision && live.unreadable_revision && held.unreadable_revision !== live.unreadable_revision) {
        problem = "The file has changed again. Check it before replacing it.";
      } else problem = "";
      held = live;
    } catch (err) {
      if (request !== reading) return;
      problem = err instanceof Error ? err.message : "Could not load the saved wrapper list.";
    }
  }

  $effect(() => {
    void readings;
    untrack(() => void load());
  });

  // A wrapper is listed once, so another revision of one takes its place.
  function add(): void {
    const offer = addable.find((choice) => keyOf(choice) === adding);
    if (!offer) return;
    const replaced = placedElsewhere(offer);
    change(replaced ? draft.map((choice) => (choice === replaced ? { ...offer } : choice)) : [...draft, { ...offer }]);
    adding = "";
  }

  function moveUp(index: number): void {
    change(draft.toSpliced(index - 1, 2, draft[index], draft[index - 1]));
  }

  // Retain remote additions and the current revisions of untouched
  // wrappers. A local reorder changes only the slots of wrappers the
  // person saw. The person reviews the combined list before retrying.
  function keepEdits(original: ProviderWrapperChoice[], live: ProviderWrapperSettings): void {
    const id = (choice: ProviderWrapperChoice) => JSON.stringify([choice.plugin, choice.wrapper]);
    const read = new Map(original.map(choice => [id(choice), choice]));
    const local = new Map(draft.map(choice => [id(choice), choice]));
    let combined = choicesIn(live.saved).filter(choice => !read.has(id(choice)) || local.has(id(choice)));
    const expected = original.filter(choice => local.has(id(choice))).map(id);
    for (const choice of draft) {
      const key = id(choice);
      const old = read.get(key);
      if (old && keyOf(old) === keyOf(choice)) continue;
      const index = combined.findIndex(entry => id(entry) === key);
      if (index === -1) combined.push(choice);
      else combined[index] = choice;
      if (!old) expected.push(key);
    }
    if (JSON.stringify(expected) !== JSON.stringify(draft.map(id))) {
      const byId = new Map(combined.map(choice => [id(choice), choice]));
      const ordered = draft.flatMap(choice => byId.get(id(choice)) ?? []);
      let next = 0;
      combined = combined.map(choice => local.has(id(choice)) ? ordered[next++] : choice);
    }
    edit = editAgainst(choicesIn(live.saved), combined);
    held = live;
    adding = "";
  }

  async function save(replaceUnreadable?: string): Promise<void> {
    if (!held || busy || (held.problem && !replaceUnreadable)) return;
    busy = true;
    problem = "";
    ++reading;
    const original = edit?.original ?? choicesIn(held.saved);
    try {
      const choices = $state.snapshot(draft);
      show(replaceUnreadable
        ? await saveProviderWrappers(choices, [], replaceUnreadable)
        : await saveProviderWrappers(choices, original));
    } catch (err) {
      problem = err instanceof Error ? err.message : "Could not save the wrapper list.";
      let live: ProviderWrapperSettings;
      try {
        live = await fetchProviderWrappers();
      } catch {
        problem += " Could not reload the saved list.";
        return;
      }
      if (err instanceof ApiError && err.is("save_unconfirmed") && !live.problem && keysOf(live.saved) === keysOf(draft)) {
        show(live);
        problem = "Swage could not confirm the save. The file now contains the list you requested.";
      } else if (!live.problem && keysOf(live.saved) !== keysOf(original)) {
        keepEdits(original, live);
        problem += " Check the combined list before saving again.";
      } else held = live;
    } finally {
      busy = false;
    }
  }

  /** How long an answer is handed on, in the largest whole unit it fills. */
  function keptFor(seconds: number): string {
    const units: [number, string][] = [[86_400, "day"], [3_600, "hour"], [60, "minute"]];
    for (const [size, unit] of units) {
      if (seconds % size === 0) {
        const count = seconds / size;
        return `${count} ${unit}${count === 1 ? "" : "s"}`;
      }
    }
    return `${seconds} second${seconds === 1 ? "" : "s"}`;
  }
</script>

<section class="settings-group" aria-label="Provider call wrappers">
  <div class="setting">
    <div class="setting-text">
      Provider call wrappers
      <small>Provider requests pass through these plugins in order, and replies return in reverse order. Installed programs (such as Codex) bypass wrappers. Stored in <code>{placement.file}</code>.</small>
    </div>
    <div class="setting-control">
      {#if placement.wrappers.length === 0}
        <span class="none">None active</span>
      {:else}
        <ol class="wrappers">
          {#each placement.wrappers as placed (`${placed.plugin}/${placed.wrapper}`)}
            <li>
              <span class="name">{placed.wrapper} · {placed.plugin} · revision {placed.revision}</span>
              {#if placed.problem}
                <p class="problem" role="alert">Provider calls are blocked (except in installed programs): {placed.problem}.</p>
              {/if}
              {#if placed.evidence?.length}
                <div class="evidence">
                  <span>Reads from the provider's address (without your key):</span>
                  <ul aria-label="What {placed.wrapper} reads from each provider">
                    {#each placed.evidence as source (source.name)}
                      <li><code>{source.path}</code> — {source.max_age_seconds === 0 ? "before every call" : `read once, then reused by later calls for up to ${keptFor(source.max_age_seconds)}`}</li>
                    {/each}
                  </ul>
                </div>
              {/if}
            </li>
          {/each}
        </ol>
      {/if}
    </div>
  </div>

  {#if held?.restart_required}
    <div class="notice warning">
      <span>The saved list differs from the active one. Restart Swage to apply it (this stops any running turns).{canRestart ? "" : " Stop and start Swage to apply it."}</span>
      {#if canRestart}<button type="button" class="btn small" disabled={restarting || edit !== null || busy} onclick={onrestart}>Restart Swage</button>{/if}
    </div>
  {/if}
  {#if held?.problem}
    <p class="notice error" role="alert"><span>Could not read the saved list, and Swage cannot start with it: {held.problem}. {held.unreadable_revision ? "Replacing the file overwrites everything in it with the list below." : "Check the file on the gateway and reload the list."}</span></p>
  {/if}

  <div class="setting stacked">
    <div class="setting-text">
      Next start
      <small>Applied after Swage restarts. If a listed wrapper cannot run (for example after its plugin is updated or removed), provider calls are blocked until you update or remove it.</small>
    </div>
    <div class="setting-control stack">
      {#if held}
        {#if draft.length === 0}
          <span class="none">None</span>
        {:else}
          <ol class="wrappers" aria-label="Saved provider call wrappers">
            {#each draft as choice, index (`${choice.plugin}/${choice.wrapper}`)}
              {@const unmet = held.saved.find((placed) => keyOf(placed) === keyOf(choice))?.problem}
              <li>
                <span class="name">{nameOf(choice)} · revision {choice.revision}</span>
                <button type="button" class="btn small" disabled={busy || index === 0} aria-label={`Move ${nameOf(choice)} up`} onclick={() => moveUp(index)}>Move up</button>
                <button type="button" class="btn small" disabled={busy} aria-label={`Remove ${nameOf(choice)}`} onclick={() => change(draft.toSpliced(index, 1))}>Remove</button>
                {#if unmet}<p class="problem">Cannot be used now: {unmet}.</p>{/if}
              </li>
            {/each}
          </ol>
        {/if}
        {#if addable.length > 0}
          <div class="add">
            <select class="input" aria-label="Wrapper to add" bind:value={adding} disabled={busy}>
              <option value="">Choose a wrapper…</option>
              {#each addable as offer (keyOf(offer))}
                <option value={keyOf(offer)}>{nameOf(offer)} · revision {offer.revision}{placedElsewhere(offer) ? " (replaces the one listed)" : ""}</option>
              {/each}
            </select>
            <button type="button" class="btn small" disabled={busy || !adding} onclick={add}>Add wrapper</button>
          </div>
        {:else if held.offered.length === 0}
          <small class="setting-note">No installed plugin offers a wrapper.</small>
        {/if}
        {#if held.problem}
          {#if held.unreadable_revision}
            {@const revision = held.unreadable_revision}
            <button type="button" class="btn primary" disabled={busy || restarting} onclick={() => void save(revision)}>{busy ? "Replacing…" : "Replace unreadable file"}</button>
          {/if}
          <button type="button" class="btn small" disabled={busy} onclick={() => void load()}>Reload list</button>
        {:else if edit}
          <button type="button" class="btn primary" disabled={busy || restarting} onclick={() => void save()}>{busy ? "Saving…" : "Save"}</button>
        {/if}
      {:else if !problem}
        <span class="none" role="status">Loading…</span>
      {/if}
      {#if problem}
        <p class="problem" role="alert">{problem} {#if !held}<button type="button" class="text-btn" onclick={() => void load()}>Reload</button>{/if}</p>
      {/if}
    </div>
  </div>
</section>

<style>
  .wrappers {
    display: grid;
    gap: var(--space-2);
    padding-left: 1.3em;
    font-size: var(--font-body-sm);
  }

  .add {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
  }

  .none {
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .name {
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
  }

  .problem {
    color: var(--error);
  }

  .evidence {
    color: var(--ink-soft);
  }

  .evidence ul {
    padding-left: 1.3em;
  }

  code {
    font-family: var(--font-mono);
    font-size: 0.92em;
  }
</style>
