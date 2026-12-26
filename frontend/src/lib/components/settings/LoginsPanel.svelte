<!--
  Every login Swage keeps, in one list: what each is for, which agents may
  use it, how long it is kept and when it was last used, with the logins
  agents are waiting for above them. A login is added, changed, stopped and
  removed here. No value is ever shown.

  The credentials Swage signs in with itself (a model provider's key, a
  channel's token) are in the list too, so nothing the person has given is
  out of sight; each is changed on the page of the thing that uses it.
-->
<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { globalAgentDefinitions, listEffectiveAgentDefinitions } from "../../api/agent-definitions";
  import { listSchedules } from "../../api/operator";
  import { listTopics } from "../../api/topics";
  import { openSharedWorkSurfaceChannel, type WorkSurfaceChannel } from "../../api/work-surface";
  import {
    answer, creation, draftBeside, draftDetails, draftFor, draftName, draftOf, emptyDraft, endWords, fetchCommand, kindWords,
    LOGIN_KINDS, removalWords, whoWords, type LoginAgent, type LoginDraft,
  } from "../../logins";
  import { messagePreview } from "../../message-preview";
  import * as generated from "../../protocol/client";
  import type { Schedule } from "../../protocol/Schedule";
  import type { SecretProblem } from "../../protocol/SecretProblem";
  import type { SecretResponse } from "../../protocol/SecretResponse";
  import type { WaitingLoginRequest } from "../../protocol/WaitingLoginRequest";
  import type { RuntimeRefusals } from "../../runtime-settings";
  import { momentWords } from "../../schedule-words";
  import type { SettingsResponse } from "../../types";
  import LoginForm from "../LoginForm.svelte";
  import StoredLoginOffer from "../StoredLoginOffer.svelte";
  import RuntimeSettingsFields from "./RuntimeSettingsFields.svelte";
  import StoredSecretProblems from "./StoredSecretProblems.svelte";

  interface Props {
    settings: SettingsResponse;
    /** The commands that work the person's own password store, as last saved. */
    savedStore: SettingsResponse["logins"];
    refusals: RuntimeRefusals;
    openChannel?: () => WorkSurfaceChannel;
  }

  let { settings = $bindable(), savedStore, refusals, openChannel = openSharedWorkSurfaceChannel }: Props = $props();

  let kept = $state<SecretResponse[] | null>(null);
  let problems = $state<SecretProblem[]>([]);
  let waiting = $state<WaitingLoginRequest[]>([]);
  let agents = $state<LoginAgent[]>([]);
  let schedules = $state<Schedule[]>([]);
  type Opened = "change" | "replace" | "remove";
  /** What is open below each login. Each stays until it is saved or put away itself. */
  let open = $state<Record<string, Opened>>({});
  /** The requests with a form open, by id. */
  let answering = $state<Record<string, true>>({});
  let adding = $state(false);
  /** The new values being typed, by login. */
  let replacements = $state<Record<string, string>>({});
  let busy = $state(false);
  let loadError = $state<string | null>(null);
  let error = $state<string | null>(null);
  let notice = $state("");

  const logins = $derived(kept?.filter((secret) => secret.presented_by_swage == null) ?? []);
  const swagesOwn = $derived(kept?.filter((secret) => secret.presented_by_swage != null) ?? []);
  const ownStore = $derived(Boolean(savedStore.save_command.trim()));

  onMount(() => {
    void load();
    void loadNames();
    // A login is stored, used and asked for elsewhere while this is open.
    const channel = openChannel();
    channel.onSignal((event) => {
      if (event.type === "session_updated" || event.type === "lagged") void load();
    });
    channel.onReconnect(() => void load());
    return () => channel.close();
  });

  // Which store keeps a login is told by the commands that are saved.
  const store = $derived(JSON.stringify(savedStore));
  let toldBy = untrack(() => store);
  $effect(() => {
    if (store === toldBy) return;
    toldBy = store;
    void load();
  });

  let asked = 0;
  async function load(): Promise<void> {
    const turn = ++asked;
    try {
      const [listed, { requests }] = await Promise.all([generated.listSecrets(), generated.listLoginRequests()]);
      if (turn !== asked) return;
      kept = listed.secrets;
      problems = listed.problems;
      waiting = requests;
      loadError = null;
    } catch (err) {
      if (turn === asked) loadError = err instanceof Error ? err.message : "Your logins could not be read.";
    }
  }

  /** What agents and schedules are called. Without them a login shows their ids. */
  async function loadNames(): Promise<void> {
    const [general, everywhere, scheduled, inTopics] = await Promise.allSettled([
      listEffectiveAgentDefinitions(null), globalAgentDefinitions(), listSchedules(), agentsOfTopics(),
    ]);
    const known = new Map<string, LoginAgent>();
    if (general.status === "fulfilled") for (const agent of general.value) known.set(agent.id, agent);
    if (everywhere.status === "fulfilled") {
      for (const agent of everywhere.value.definitions) if (!known.has(agent.id)) known.set(agent.id, agent);
    }
    if (inTopics.status === "fulfilled") for (const agent of inTopics.value) if (!known.has(agent.id)) known.set(agent.id, agent);
    agents = [...known.values()];
    if (scheduled.status === "fulfilled") schedules = scheduled.value.schedules;
  }

  /** The agents only some topics have, each called after its topics too. */
  async function agentsOfTopics(): Promise<LoginAgent[]> {
    const topics = (await listTopics()).filter((topic) => !topic.isGeneral);
    const read = await Promise.allSettled(topics.map((topic) => listEffectiveAgentDefinitions(topic.id)));
    const found = new Map<string, { called: string; topics: string[] }>();
    read.forEach((definitions, index) => {
      if (definitions.status !== "fulfilled") return;
      for (const agent of definitions.value.filter((defined) => defined.source_scope === "topic")) {
        const entry = found.get(agent.id) ?? { called: agent.display_name, topics: [] };
        entry.topics.push(topics[index].name);
        found.set(agent.id, entry);
      }
    });
    return [...found].map(([id, { called, topics: names }]) => ({
      id, display_name: `${called} (in ${new Intl.ListFormat("en-GB").format(names)})`,
    }));
  }

  function scheduleWords(id: string): string {
    const schedule = schedules.find((known) => known.id === id);
    return schedule ? `the schedule “${messagePreview(schedule.message)}”` : "its schedule";
  }

  function agentName(id: string): string {
    return agents.find((agent) => agent.id === id)?.display_name ?? id;
  }

  function close(id: string): void {
    delete open[id];
    delete replacements[id];
  }

  function show(id: string, as: Opened): void {
    error = null;
    notice = "";
    open[id] = as;
  }

  /**
   * Make one change, say what came of it, and show the list as the gateway
   * holds it. Whatever else is being typed stays as it is.
   */
  async function change<T>(act: () => Promise<T>, done: string | ((came: T) => string), failed: string, finished?: () => void): Promise<void> {
    if (busy) return;
    busy = true;
    error = null;
    notice = "";
    try {
      const came = await act();
      notice = typeof done === "string" ? done : done(came);
      finished?.();
      await load();
    } catch (err) {
      error = err instanceof Error ? err.message : failed;
    } finally {
      busy = false;
    }
  }

  /** Save from a form, which says itself what went wrong and is put away by `finished`. */
  async function saved(act: Promise<unknown>, done: string, finished?: () => void): Promise<void> {
    await act;
    error = null;
    notice = done;
    finished?.();
    await load();
  }

  function whereKept(login: SecretResponse): string | null {
    if (login.in_own_store) return "Kept in your own password store";
    switch (login.backend_kind) {
      case "env": return `Read from the environment variable ${login.external_reference}`;
      case "file": return `Read from the file ${login.external_reference}`;
      case "command": return `Read with the command ${login.external_reference}`;
      default: return null;
    }
  }
</script>

{#snippet lastUse(secret: SecretResponse)}
  {secret.last_used_at ? `Last used ${momentWords(secret.last_used_at)}` : "Not used yet"}
{/snippet}

<StoredSecretProblems {problems} secrets={kept ?? []} changed={load} />

{#if waiting.length}
  <section class="settings-group" aria-label="Logins agents are waiting for">
    <div class="settings-group-head"><h2>Waiting for you</h2></div>
    <p class="settings-group-lead">An agent asked for these. Once you store one, the agent that asked carries on.</p>
    <ul class="ruled-list">
      {#each waiting as request (request.id)}
        <li>
          <div class="login">
            <strong>{request.name}</strong>
            <span>{request.purpose}</span>
            <small>{agentName(request.agent_id)} asked for this {momentWords(request.created_at)}</small>
          </div>
          {#if request.already_stored && !answering[request.id]}
            {@const login = request.already_stored}
            <div class="below">
              <StoredLoginOffer
                {login} agent={agentName(request.agent_id)} {agents}
                allow={() => saved(generated.allowStoredLogin(request.id, { secret_id: login.id }), `${agentName(request.agent_id)} can use ${login.name}.`)}
                another={() => (answering[request.id] = true)}
                decline={() => saved(generated.declineLoginRequest(request.id), `${agentName(request.agent_id)} is told that you said no.`)}
              />
            </div>
          {:else if !answering[request.id]}
            <div class="actions">
              <button type="button" class="btn small primary" aria-label={`Enter ${request.name}`} onclick={() => (answering[request.id] = true)}>Enter it</button>
              <button
                type="button" class="btn small" aria-label={`Don’t store ${request.name}`} disabled={busy}
                onclick={() => change(() => generated.declineLoginRequest(request.id), `${agentName(request.agent_id)} is told that ${request.name} will not be stored.`, "That did not reach Swage. Try again.")}
              >Don’t store it</button>
            </div>
          {:else}
            <div class="below">
              <LoginForm
                start={request.already_stored ? draftBeside(request) : draftFor(request)} {agents} {schedules} askedBy={request.agent_id} saveLabel="Store login"
                save={(draft) => saved(generated.storeRequestedLogin(request.id, answer(draft)), `${draftName(draft)} is stored.`, () => delete answering[request.id])}
                leave={() => { delete answering[request.id]; }}
              />
            </div>
          {/if}
        </li>
      {/each}
    </ul>
  </section>
{/if}

<section class="settings-group" aria-label="Your logins">
  <div class="settings-group-head">
    <h2>Your logins</h2>
    {#if !adding}<button type="button" class="btn small" onclick={() => { adding = true; notice = ""; }}>Add a login</button>{/if}
  </div>
  <p class="settings-group-lead">
    An agent uses these to sign in to websites, and a program it runs can fetch
    one by name. The model never sees a value. One that a program prints is
    blanked, unless it has fewer than four characters.
  </p>
  {#if adding}
    <LoginForm
      start={emptyDraft()} {agents} {schedules} saveLabel="Store login"
      save={(draft: LoginDraft) => saved(generated.createSecret(creation(draft)), `${draftName(draft)} is stored.`, () => { adding = false; })}
      leave={() => { adding = false; }}
    />
  {/if}
  {#if loadError}
    <p class="notice error" role="alert"><span>{loadError}</span> <button type="button" class="btn small" onclick={load}>Try again</button></p>
  {/if}
  {#if error}<p class="notice error" role="alert"><span>{error}</span></p>{/if}
  {#if notice}<p class="notice success" role="status"><span>{notice}</span></p>{/if}
  {#if kept}
    <ul class="ruled-list">
      {#each logins as login (login.id)}
        {@const active = login.status === "active"}
        {@const command = fetchCommand(login)}
        {@const end = endWords(login.details.kept_until, scheduleWords)}
        {@const where = whereKept(login)}
        {@const here = open[login.id] ?? null}
        <li>
          <div class="login">
            <strong>{login.name}{active ? "" : " (revoked: nothing can use it)"}</strong>
            {#if login.details.purpose}<span>{login.details.purpose}</span>{/if}
            <small>
              {kindWords(login.material_kind)}{login.details.username ? ` for ${login.details.username}` : ""}{login.scope_kind === "global" ? "" : `, for ${login.scope_id} only`}
            </small>
            <small>{whoWords(login.details, agents)}. {@render lastUse(login)}.</small>
            {#if end}<small>{end}</small>{/if}
            {#if login.owner_kind === "agent"}<small>Stored by an agent</small>{/if}
            {#if where}<small>{where}</small>{/if}
            {#if command}<small>In a program: <code>{command}</code></small>{/if}
            {#if active && login.scope_kind === "site"}<small>For an agent that cannot look up your logins itself: <code>{login.reference}</code></small>{/if}
          </div>
          {#if here === null}
            <div class="actions">
              <button type="button" class="btn small" aria-label={`Change ${login.name}`} disabled={busy} onclick={() => show(login.id, "change")}>Change</button>
              {#if active && (login.backend_kind === "managed" || login.in_own_store)}
                <button type="button" class="btn small" aria-label={`Replace the value of ${login.name}`} disabled={busy} onclick={() => show(login.id, "replace")}>New value</button>
              {/if}
              {#if active}
                <button
                  type="button" class="btn small" aria-label={`Revoke ${login.name}`} disabled={busy}
                  onclick={() => change(() => generated.revokeSecret(login.id), `${login.name} is revoked. Nothing can use it until you restore it.`, "Nothing was changed. Try again.")}
                >Revoke</button>
              {:else}
                <button
                  type="button" class="btn small" aria-label={`Restore ${login.name}`} disabled={busy}
                  onclick={() => change(() => generated.restoreSecret(login.id), `${login.name} can be used again.`, "Nothing was changed. Try again.")}
                >Restore</button>
              {/if}
              <button type="button" class="btn small" aria-label={`Remove ${login.name}`} disabled={busy} onclick={() => show(login.id, "remove")}>Remove</button>
            </div>
          {:else if here === "change"}
            <div class="below">
              <LoginForm
                start={draftOf(login)} {agents} {schedules} valueWanted={false} saveLabel="Save"
                save={(draft) => saved(
                  generated.changeSecret(login.id, { name: draftName(draft), details: draftDetails(draft) }),
                  `${draftName(draft)} is changed.`,
                  () => close(login.id),
                )}
                leave={() => close(login.id)}
              />
            </div>
          {:else if here === "replace"}
            <form class="below replace" onsubmit={(event) => {
              event.preventDefault();
              void change(() => generated.rotateSecret(login.id, { value: replacements[login.id] }), `${login.name} has its new value.`, "The value was not replaced. Try again.", () => close(login.id));
            }}>
              {#if login.material_kind === "ssh_key"}
                <textarea class="input mono" rows="4" autocomplete="off" spellcheck="false" aria-label={`New value for ${login.name}`} bind:value={replacements[login.id]} {@attach (field) => field.focus()}></textarea>
              {:else}
                <input class="input" type="password" autocomplete="new-password" aria-label={`New value for ${login.name}`} placeholder={LOGIN_KINDS[login.material_kind]?.value} bind:value={replacements[login.id]} {@attach (field) => field.focus()} />
              {/if}
              <button type="submit" class="btn small primary" disabled={busy || !replacements[login.id]}>Save</button>
              <button type="button" class="btn small" disabled={busy} onclick={() => close(login.id)}>Cancel</button>
            </form>
          {:else}
            <div class="below">
              <p class="question">
                {#if login.backend_kind === "managed" || login.in_own_store}
                  Remove {login.name}? Its value is deleted, and whatever uses it can no longer sign in. This cannot be undone.
                {:else}
                  Remove {login.name} from Swage? Its value stays where it is kept.
                {/if}
              </p>
              <div class="actions">
                <button
                  type="button" class="btn small danger" disabled={busy}
                  onclick={() => change(() => generated.removeSecret(login.id), removalWords, `${login.name} was not removed. Try again.`, () => close(login.id))}
                >Remove login</button>
                <button type="button" class="btn small" disabled={busy} onclick={() => close(login.id)}>Keep it</button>
              </div>
            </div>
          {/if}
        </li>
      {:else}
        <li class="none">You have no logins stored.</li>
      {/each}
    </ul>
  {:else if !loadError}<p class="settings-empty" role="status">Loading…</p>{/if}
</section>

{#if swagesOwn.length}
  <section class="settings-group" aria-label="What Swage signs in with itself">
    <div class="settings-group-head"><h2>What Swage signs in with itself</h2></div>
    <p class="settings-group-lead">No agent is given these. Change one on the page of the provider, channel, device or plugin that uses it.</p>
    <ul class="ruled-list">
      {#each swagesOwn as secret (secret.id)}
        <li>
          <div class="login">
            <strong>{secret.name}{secret.status === "active" ? "" : " (revoked)"}</strong>
            <small>This is {secret.presented_by_swage}. {@render lastUse(secret)}.</small>
          </div>
        </li>
      {/each}
    </ul>
  </section>
{/if}

<section class="settings-group">
  <h2>Keep logins in your own password store</h2>
  <p class="settings-group-lead">
    {ownStore ? "Logins you add are kept in your own store, and read from it each time one is used." : "Swage keeps logins itself, encrypted. A password manager with a command of its own can keep them instead."}
  </p>
  <RuntimeSettingsFields panel="automation" sections={["logins"]} bind:settings {refusals} />
</section>

<style>
  li {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-2) var(--space-4);
    padding: 0.6rem 0;
    font-size: var(--font-body-sm);
  }

  .login {
    display: grid;
    gap: var(--space-1);
    min-width: 0;
    overflow-wrap: anywhere;
  }

  .login small,
  .none {
    color: var(--ink-mute);
  }

  code {
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
  }

  .actions,
  .replace {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
  }

  .below {
    flex-basis: 100%;
  }

  .question {
    padding-bottom: var(--space-2);
  }
</style>
