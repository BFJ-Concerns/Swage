<!--
  Where a person enters a login or changes what is kept with one. What is
  typed here goes to Swage's list of logins and nowhere else: `save` is given
  the draft, and the form keeps it only until that has succeeded.

  The value can be entered but never read back, so a form that changes a
  stored login has no field for it (`valueWanted`).
-->
<script lang="ts">
  import { tick, untrack } from "svelte";
  import { dayOf, draftProblem, LOGIN_KINDS, type LoginAgent, type LoginDraft } from "../logins";
  import { messagePreview } from "../message-preview";
  import type { Schedule } from "../protocol/Schedule";
  import { websiteOf } from "../website-address";

  interface Props {
    /** What the form opens with. */
    start: LoginDraft;
    agents: readonly LoginAgent[];
    /** The agent that asked, which is always among those that may use it. */
    askedBy?: string | null;
    schedules?: readonly Schedule[];
    /** Whether a value is entered here, with the kind and the website it is for. */
    valueWanted?: boolean;
    /** Puts who may use it and how long it is kept behind a line that opens. */
    compact?: boolean;
    saveLabel: string;
    save: (draft: LoginDraft, initial: LoginDraft) => Promise<void>;
    onEdited?: (id: string, edited: boolean) => void;
    /** What was typed in this form before it was last closed, to go on from. */
    resumed?: LoginDraft | null;
    /** Told what is typed so far, or null once nothing differs from `start`. */
    onDraft?: (draft: LoginDraft | null) => void;
    /** What the other button does, and what it says. */
    leaveLabel?: string;
    leave?: () => void | Promise<void>;
    /** Whether typing goes here as the form opens. Not where nobody opened it: they may be typing elsewhere. */
    takesFocus?: boolean;
  }

  let {
    start, agents, askedBy = null, schedules = [], valueWanted = true, compact = false,
    saveLabel, save, onEdited, resumed = null, onDraft, leaveLabel = "Cancel", leave, takesFocus = true,
  }: Props = $props();

  const id = $props.id();
  // The list behind the form may refresh before the person saves.
  const initial = untrack(() => $state.snapshot(start));
  const opening = untrack(() => $state.snapshot(resumed)) ?? initial;
  let draft = $state({ ...opening, agents: [...opening.agents] });
  let busy = $state(false);
  let error = $state<string | null>(null);
  const edited = $derived((Object.keys(initial) as (keyof LoginDraft)[]).some((key) =>
    key === "agents"
      ? draft.agents.length !== initial.agents.length || draft.agents.some((agent) => !initial.agents.includes(agent))
      : draft[key] !== initial[key]));
  $effect(() => {
    if (!edited || !onEdited) return;
    const report = onEdited;
    report(id, true);
    return () => report(id, false);
  });
  $effect(() => {
    const typed = edited ? $state.snapshot(draft) : null;
    untrack(() => onDraft?.(typed));
  });

  const kind = $derived(LOGIN_KINDS[draft.kind] ?? { label: draft.kind, value: "Value" });
  const site = $derived(websiteOf(draft.address));
  // An agent the login names that is not among those offered stays in the
  // list, so that saving never drops it unseen.
  const listed = $derived([
    ...agents,
    ...initial.agents
      .filter((agent) => !agents.some((offered) => offered.id === agent))
      .map((agent) => ({ id: agent, display_name: agent })),
  ]);

  // What the form opens in may be hidden until the page has caught up with its opening.
  function focusFirst(form: HTMLFormElement): void {
    void tick().then(() => form.querySelector<HTMLElement>("select, input")?.focus());
  }

  function chooseAgent(agent: string, chosen: boolean): void {
    draft.agents = chosen ? [...draft.agents, agent] : draft.agents.filter((other) => other !== agent);
  }

  async function act(what: () => void | Promise<void>, failed: string): Promise<void> {
    if (busy) return;
    busy = true;
    error = null;
    try {
      await what();
    } catch (err) {
      error = err instanceof Error ? err.message : failed;
    } finally {
      busy = false;
    }
  }

  async function submit(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    error = draftProblem(draft, valueWanted);
    if (error) return;
    // Change rebases an untouched end on a fresh reading. An old schedule
    // may have disappeared precisely because the login is kept for another.
    if (draft.end === "schedule" && draft.scheduleId !== initial.scheduleId
      && !schedules.some((schedule) => schedule.id === draft.scheduleId)) {
      error = "That schedule is no longer available. Choose how long to keep the login.";
      return;
    }
    await act(() => save($state.snapshot(draft), initial), "The login was not saved. Try again.");
  }
</script>

{#snippet limits()}
  <fieldset>
    <legend>Who may use it</legend>
    <label class="choice"><input type="radio" name={`${id}-who`} checked={draft.anyAgent} onchange={() => (draft.anyAgent = true)} /> Any agent, as far as its own permissions let it</label>
    <label class="choice"><input type="radio" name={`${id}-who`} checked={!draft.anyAgent} onchange={() => (draft.anyAgent = false)} /> Only these agents</label>
    {#if !draft.anyAgent}
      <div class="agents">
        {#each listed as agent (agent.id)}
          <label class="choice">
            <input
              type="checkbox" checked={draft.agents.includes(agent.id)} disabled={agent.id === askedBy}
              onchange={(event) => chooseAgent(agent.id, event.currentTarget.checked)}
            /> {agent.display_name}{agent.id === askedBy ? " (asked for it)" : ""}
          </label>
        {/each}
      </div>
    {/if}
    <label class="choice"><input type="checkbox" bind:checked={draft.waitsForYes} /> Ask me before an agent uses it</label>
    {#if draft.waitsForYes}<p class="hint">A conversation with No limits asks nothing, so an agent there uses it without asking.</p>{/if}
  </fieldset>
  <label class="entry" for={`${id}-end`}>
    <span>Keep it</span>
    <select id={`${id}-end`} class="input" bind:value={draft.end}>
      <option value="removed">Until I remove it</option>
      <option value="date">Until a date</option>
      {#if draft.sessionId}<option value="conversation">Until this conversation is archived or deleted</option>{/if}
      {#if schedules.length || draft.end === "schedule"}<option value="schedule">Until a schedule has finished</option>{/if}
    </select>
  </label>
  {#if draft.end === "date"}
    <label class="entry" for={`${id}-day`}>
      <span>Last day</span>
      <input id={`${id}-day`} class="input" type="date" min={dayOf(new Date())} bind:value={draft.lastDay} />
    </label>
  {:else if draft.end === "schedule"}
    <label class="entry" for={`${id}-schedule`}>
      <span>Schedule</span>
      <select id={`${id}-schedule`} class="input" bind:value={draft.scheduleId}>
        <option value="">Choose one</option>
        {#if draft.scheduleId && !schedules.some((schedule) => schedule.id === draft.scheduleId)}
          <option value={draft.scheduleId} disabled>Schedule unavailable</option>
        {/if}
        {#each schedules as schedule (schedule.id)}
          <option value={schedule.id}>{messagePreview(schedule.message)}</option>
        {/each}
      </select>
    </label>
  {/if}
{/snippet}

<form class="login-form" onsubmit={submit} autocomplete="off" inert={busy} {@attach takesFocus && focusFirst}>
  {#if valueWanted}
    <label class="entry" for={`${id}-kind`}>
      <span>Kind</span>
      <select id={`${id}-kind`} class="input" bind:value={draft.kind}>
        {#each Object.entries(LOGIN_KINDS) as [value, { label }] (value)}<option {value}>{label}</option>{/each}
        {#if !(draft.kind in LOGIN_KINDS)}<option value={draft.kind}>{draft.kind}</option>{/if}
      </select>
    </label>
  {/if}
  <label class="entry" for={`${id}-name`}>
    <span>Name</span>
    <input id={`${id}-name`} class="input" type="text" autocomplete="off" placeholder={site ? new URL(site).host : "Work mail"} bind:value={draft.name} />
  </label>
  <label class="entry" for={`${id}-username`}>
    <span>User name</span>
    <input id={`${id}-username`} class="input" type="text" autocomplete="off" autocapitalize="none" spellcheck="false" placeholder="Optional" bind:value={draft.username} />
  </label>
  {#if valueWanted}
    <label class="entry" for={`${id}-value`}>
      <span>{kind.value}</span>
      {#if draft.kind === "ssh_key"}
        <textarea id={`${id}-value`} class="input mono" rows="4" autocomplete="off" autocapitalize="none" spellcheck="false" bind:value={draft.value}></textarea>
      {:else}
        <input id={`${id}-value`} class="input" type="password" autocomplete="new-password" bind:value={draft.value} />
      {/if}
    </label>
    {#if kind.hint}<p class="hint">{kind.hint}</p>{/if}
    <label class="entry" for={`${id}-site`}>
      <span>One website</span>
      <input id={`${id}-site`} class="input" type="text" inputmode="url" autocomplete="off" autocapitalize="none" spellcheck="false" placeholder="Optional, such as example.org" bind:value={draft.address} />
    </label>
    <p class="hint">
      {#if site}Typed on {site} only. No program is given it.
      {:else}With no website, any site or program an agent signs in to can have it.{/if}
    </p>
  {/if}
  <label class="entry" for={`${id}-purpose`}>
    <span>What it is for</span>
    <input id={`${id}-purpose`} class="input" type="text" autocomplete="off" placeholder="Optional" bind:value={draft.purpose} />
  </label>
  {#if compact}
    <details><summary>Who may use it, and for how long</summary><div class="limits">{@render limits()}</div></details>
  {:else}
    {@render limits()}
  {/if}
  {#if error}<p class="notice error" role="alert"><span>{error}</span></p>{/if}
  {#if edited && !busy}<p class="hint">Login changes are not saved until you choose “{saveLabel}”.</p>{/if}
  <div class="actions">
    <button type="submit" class="btn primary" disabled={busy}>{busy ? "Saving…" : saveLabel}</button>
    {#if leave}<button type="button" class="btn" disabled={busy} onclick={() => act(leave, "That did not reach Swage. Try again.")}>{leaveLabel}</button>{/if}
  </div>
</form>

<style>
  .login-form,
  .limits {
    display: grid;
    gap: var(--space-2);
  }

  .limits {
    padding-top: var(--space-2);
  }

  .entry {
    display: grid;
    grid-template-columns: minmax(6rem, 9rem) minmax(0, 1fr);
    align-items: center;
    gap: var(--space-1) var(--space-3);
    font-size: var(--font-body-sm);
  }

  .entry .input {
    width: 100%;
    max-width: 30rem;
  }

  textarea.input {
    resize: vertical;
  }

  .hint {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  fieldset {
    display: grid;
    gap: var(--space-1);
    border: 0;
  }

  legend {
    padding-bottom: var(--space-1);
    font-size: var(--font-body-sm);
  }

  .agents {
    display: grid;
    gap: var(--space-1);
    max-height: 12rem;
    overflow-y: auto;
    padding-left: var(--space-5);
  }

  .choice {
    display: flex;
    align-items: baseline;
    gap: var(--space-2);
    font-size: var(--font-body-sm);
  }

  summary {
    cursor: pointer;
    font-size: var(--font-body-sm);
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
    margin-top: var(--space-1);
  }

  @media (max-width: 640px) {
    .entry {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
