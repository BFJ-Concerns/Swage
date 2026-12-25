<!--
  The plugins every provider call passes through, shown so a person knows
  something stands between Swage and their provider, and the saved list of
  them, which the gateway takes up when it starts.
-->
<script lang="ts">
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

  // The list as it was last read here, which `draft` is a change to.
  let held = $state<ProviderWrapperSettings | null>(null);
  let draft = $state<ProviderWrapperChoice[]>([]);
  let adding = $state("");
  let busy = $state(false);
  let problem = $state("");

  const nameOf = (choice: ProviderWrapperChoice) => `${choice.wrapper} · ${choice.plugin}`;
  const keyOf = (choice: ProviderWrapperChoice) => JSON.stringify([choice.plugin, choice.wrapper, choice.revision]);
  const keysOf = (choices: ProviderWrapperChoice[]) => JSON.stringify(choices.map(keyOf));
  const edited = $derived(held !== null && keysOf(draft) !== keysOf(held.saved));
  const choicesIn = (choices: ProviderWrapperChoice[]): ProviderWrapperChoice[] =>
    choices.map(({ plugin, wrapper, revision }) => ({ plugin, wrapper, revision }));
  const addable = $derived((held?.offered ?? []).filter((offer) => !draft.some((choice) => keyOf(choice) === keyOf(offer))));
  const placedElsewhere = (offer: ProviderWrapperChoice) =>
    draft.find((choice) => choice.plugin === offer.plugin && choice.wrapper === offer.wrapper);

  function show(settings: ProviderWrapperSettings): void {
    held = settings;
    draft = choicesIn(settings.saved);
    adding = "";
  }

  async function load(): Promise<void> {
    problem = "";
    try {
      show(await fetchProviderWrappers());
    } catch (err) {
      problem = err instanceof Error ? err.message : "The saved list could not be read.";
    }
  }

  // Read the list again, for a save made elsewhere or another run of the
  // gateway. A change being made here stays, and with it the list it is a
  // change to: saving it is refused where that is no longer the saved one.
  async function reread(): Promise<void> {
    const before = held;
    try {
      const live = await fetchProviderWrappers();
      if (held !== before || busy) return;
      if (edited && before) held = { ...before, restart_required: live.restart_required };
      else if (before && keysOf(live.saved) === keysOf(before.saved)) held = live;
      else show(live);
    } catch (err) {
      console.error("Failed to read the wrappers around provider calls again:", err);
    }
  }

  $effect(() => {
    void readings;
    untrack(() => void (held ? reread() : load()));
  });

  // A wrapper is listed once, so another revision of one takes its place.
  function add(): void {
    const offer = addable.find((choice) => keyOf(choice) === adding);
    if (!offer) return;
    const replaced = placedElsewhere(offer);
    draft = replaced ? draft.map((choice) => (choice === replaced ? { ...offer } : choice)) : [...draft, { ...offer }];
    adding = "";
  }

  function moveUp(index: number): void {
    draft = draft.toSpliced(index - 1, 2, draft[index], draft[index - 1]);
  }

  async function save(): Promise<void> {
    if (!held) return;
    busy = true;
    problem = "";
    const from = keysOf(held.saved);
    try {
      show(await saveProviderWrappers($state.snapshot(draft), choicesIn(held.saved)));
    } catch (err) {
      problem = err instanceof Error ? err.message : "The list could not be saved.";
      // Refused because the list has moved on, the change is made again from
      // the list as it is; refused for any other reason, it is still here.
      const live = await fetchProviderWrappers().catch(() => null);
      if (live && keysOf(live.saved) !== from) show(live);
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

<section class="settings-group" aria-label="Around every provider call">
  <div class="setting">
    <div class="setting-text">
      Around every provider call
      <small>Each request to a provider passes through the plugins placed here in this order, and its reply passes back through them in reverse. Conversations that run in a maker's installed program, such as Codex, pass through none. The list is kept in <code>{placement.file}</code>.</small>
    </div>
    <div class="setting-control">
      {#if placement.wrappers.length === 0}
        <span class="none">No provider call wrappers placed</span>
      {:else}
        <ol class="wrappers">
          {#each placement.wrappers as placed (`${placed.plugin}/${placed.wrapper}`)}
            <li>
              <span class="name">{placed.wrapper} · {placed.plugin} · revision {placed.revision}</span>
              {#if placed.problem}
                <p class="problem" role="alert">Every provider call is stopped, but for conversations that run in an installed program: {placed.problem}.</p>
              {/if}
              {#if placed.evidence?.length}
                <div class="evidence">
                  <span>Before it decides on a call, Swage reads from that provider's address, without your key:</span>
                  <ul aria-label="What {placed.wrapper} reads from each provider">
                    {#each placed.evidence as source (source.name)}
                      <li><code>{source.path}</code> — {source.max_age_seconds === 0 ? "for every call" : `kept for ${keptFor(source.max_age_seconds)}`}</li>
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
      <span>The saved list below differs from the one in force. It takes effect when Swage restarts, which ends every running turn.{canRestart ? "" : " Stop Swage and start it again to use it."}</span>
      {#if canRestart}<button type="button" class="btn small" disabled={restarting || edited || busy} onclick={onrestart}>Restart Swage</button>{/if}
    </div>
  {/if}
  {#if held?.problem}
    <p class="notice error" role="alert"><span>The saved list cannot be read, and Swage would not start with it: {held.problem}. Saving a list here replaces it.</span></p>
  {/if}

  <div class="setting stacked">
    <div class="setting-text">
      Saved list
      <small>What stands around provider calls from the next start. A wrapper is offered here once its plugin is installed. While one in the list cannot be used, as after its plugin is updated or removed, provider calls are stopped, so choose the new revision or take it out.</small>
    </div>
    <div class="setting-control stack">
      {#if held}
        {#if draft.length === 0}
          <span class="none">None: provider calls go out as Swage makes them</span>
        {:else}
          <ol class="wrappers" aria-label="Saved provider call wrappers">
            {#each draft as choice, index (`${choice.plugin}/${choice.wrapper}`)}
              {@const unmet = held.saved.find((placed) => keyOf(placed) === keyOf(choice))?.problem}
              <li>
                <span class="name">{nameOf(choice)} · revision {choice.revision}</span>
                <button type="button" class="btn small" disabled={busy || index === 0} aria-label={`Move ${nameOf(choice)} up`} onclick={() => moveUp(index)}>Move up</button>
                <button type="button" class="btn small" disabled={busy} aria-label={`Remove ${nameOf(choice)}`} onclick={() => { draft = draft.toSpliced(index, 1); }}>Remove</button>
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
        {#if edited || held.problem}
          <button type="button" class="btn primary" disabled={busy || restarting} onclick={() => void save()}>{busy ? "Saving…" : "Save the list"}</button>
        {/if}
      {:else if !problem}
        <span class="none" role="status">Loading…</span>
      {/if}
      {#if problem}
        <p class="problem" role="alert">{problem} {#if !held}<button type="button" class="text-btn" onclick={() => void load()}>Try again</button>{/if}</p>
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
