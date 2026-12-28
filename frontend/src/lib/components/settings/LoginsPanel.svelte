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
  import { changeLogin } from "../../api/operator";
  import { listTopics } from "../../api/topics";
  import { openSharedWorkSurfaceChannel, type WorkSurfaceChannel } from "../../api/work-surface";
  import {
    addSeparateLogin, answer, draftBeside, draftFor, draftName, draftOf, emptyDraft, endWords, fetchCommand, kindWords,
    LOGIN_KINDS, loginChange, loginSchedules, removalWords, RESTORATION, revocationWords, whoWords,
    type LoginAgent, type LoginDraft,
  } from "../../logins";
  import { followLoginRequests, keepLoginDraft, loginDrafts, replacementFor } from "../../login-drafts.svelte";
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
  import LoginRequestNotes from "../LoginRequestNotes.svelte";
  import StoredLoginOffer from "../StoredLoginOffer.svelte";
  import RuntimeSettingsFields from "./RuntimeSettingsFields.svelte";
  import StoredSecretProblems from "./StoredSecretProblems.svelte";

  interface Props {
    settings: SettingsResponse;
    /** The commands that work the person's own password store, as last saved. */
    savedStore: SettingsResponse["logins"];
    refusals: RuntimeRefusals;
    unsavedLogins?: boolean;
    openChannel?: () => WorkSurfaceChannel;
  }

  let { settings = $bindable(), savedStore, refusals, unsavedLogins = $bindable(false), openChannel = openSharedWorkSurfaceChannel }: Props = $props();

  let kept = $state<SecretResponse[] | null>(null);
  let problems = $state<SecretProblem[]>([]);
  let waiting = $state<WaitingLoginRequest[]>([]);
  let agents = $state<LoginAgent[]>([]);
  let schedules = $state<Schedule[]>([]);
  let scheduleError = $state(false);
  type Opened = "change" | "replace" | "remove";
  /** What is open below each login. Each stays until it is saved or put away itself. */
  let open = $state<Record<string, Opened>>({});
  /** The requests with a form open, by id, and whether the person has turned down the login they have for it. */
  let answering = $state<Record<string, "asked" | "another">>({});
  /** The requests settled some other way while their form was open here. */
  let settledSince = $state<Record<string, true>>({});
  let adding = $state(false);
  /** The new values being typed, by login. */
  let replacements = $state<Record<string, string>>({});
  let editedForms = $state<Record<string, true>>({});
  function onEdited(id: string, edited: boolean): void {
    if (edited) editedForms[id] = true;
    else delete editedForms[id];
  }
  let busy = $state(false);
  let loadError = $state<string | null>(null);
  let error = $state<string | null>(null);
  let notice = $state("");

  const logins = $derived(kept?.filter((secret) => secret.presented_by_swage == null) ?? []);
  const swagesOwn = $derived(kept?.filter((secret) => secret.presented_by_swage != null) ?? []);
  const ownStore = $derived(Boolean(savedStore.save_command.trim()));
  /** A script of the person's own may go by the id with none of them saying so. */
  const mayGoByName = $derived(
    ownStore && ![savedStore.save_command, savedStore.read_command, savedStore.remove_command].every((command) => command.includes("SWAGE_LOGIN_ID")),
  );

  $effect(() => {
    unsavedLogins = Object.keys(editedForms).length > 0 || logins.some((login) => Boolean(replacements[login.id]));
    return () => { unsavedLogins = false; };
  });

  onMount(() => {
    void load();
    void loadNames();
    void loadSchedules();
    // A login is stored, used and asked for elsewhere while this is open.
    const channel = openChannel();
    channel.onSignal((event) => {
      if (["session_updated", "logins_changed", "lagged"].includes(event.type)) void load();
      if (event.type === "schedules_changed" || event.type === "lagged") void loadSchedules();
    });
    channel.onReconnect(() => {
      void load();
      void loadSchedules();
    });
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
      // A form somebody has open stays, though its request has been settled.
      // Where the agent has asked anew, it is open for the new request.
      const gone = waiting.filter(({ id }) => answering[id] && !requests.some((request) => request.id === id));
      const overtaken = gone.filter((request) => {
        const now = replacementFor(request, requests);
        if (!now) return true;
        answering[now.id] = answering[request.id];
        delete answering[request.id];
        return false;
      });
      followLoginRequests(requests, null, overtaken.map(({ id }) => id));
      settledSince = Object.fromEntries(overtaken.map(({ id }) => [id, true]));
      waiting = [...requests, ...overtaken];
      loadError = null;
    } catch (err) {
      if (turn === asked) loadError = err instanceof Error ? err.message : "Your logins could not be read.";
    }
  }

  let scheduleRead = 0;
  async function loadSchedules(): Promise<void> {
    const turn = ++scheduleRead;
    try {
      const eligible = await loginSchedules();
      if (turn !== scheduleRead) return;
      schedules = eligible;
      scheduleError = false;
    } catch {
      if (turn !== scheduleRead) return;
      schedules = [];
      scheduleError = true;
    }
  }

  /** What agents are called. Without them a login shows their ids. */
  async function loadNames(): Promise<void> {
    const [general, everywhere, inTopics] = await Promise.allSettled([
      listEffectiveAgentDefinitions(null), globalAgentDefinitions(), agentsOfTopics(),
    ]);
    const known = new Map<string, LoginAgent>();
    if (general.status === "fulfilled") for (const agent of general.value) known.set(agent.id, agent);
    if (everywhere.status === "fulfilled") {
      for (const agent of everywhere.value.definitions) if (!known.has(agent.id)) known.set(agent.id, agent);
    }
    if (inTopics.status === "fulfilled") for (const agent of inTopics.value) if (!known.has(agent.id)) known.set(agent.id, agent);
    agents = [...known.values()];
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
      // A change that failed can leave an entry behind in the person's own store.
      await load();
    } finally {
      busy = false;
    }
  }

  /** Save from a form, which says itself what went wrong and is put away by `finished`. */
  async function saved(act: Promise<unknown>, done: string, finished?: () => void): Promise<void> {
    try {
      await act;
    } catch (err) {
      // Another edit may have won, or an entry been left behind in the
      // person's own store. The list says which; the form keeps its draft.
      void load();
      throw err;
    }
    error = null;
    notice = done;
    finished?.();
    await load();
  }

  async function saveChange(id: string, draft: LoginDraft, initial: LoginDraft): Promise<void> {
    const current = await generated.getSecret(id);
    // Reopening after a conflict must show the details we compared against.
    kept = kept?.map((login) => login.id === id ? current : login) ?? null;
    const edit = loginChange(initial, draft, current);
    await saved(changeLogin(current, edit), `${edit.name} is changed.`, () => close(id));
  }

  function putAwayAnswer(id: string): void {
    delete answering[id];
    delete loginDrafts[id];
    if (settledSince[id]) waiting = waiting.filter((request) => request.id !== id);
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

{#snippet restore(secret: SecretResponse)}
  <button
    type="button" class="btn small" aria-label={`Restore ${secret.name}`} disabled={busy}
    onclick={() => change(() => generated.restoreSecret(secret.id), `${secret.name} can be used again.`, "Nothing was changed. Try again.")}
  >Restore</button>
{/snippet}

{#snippet lastUse(secret: SecretResponse)}
  {secret.last_used_at ? `Last used ${momentWords(secret.last_used_at)}` : "Not used yet"}
{/snippet}

<StoredSecretProblems {problems} secrets={kept ?? []} changed={load} {onEdited} />

{#if scheduleError}
  <p class="notice error" role="alert">Could not read schedules. <button type="button" class="btn small" onclick={loadSchedules}>Try again</button></p>
{/if}

{#if waiting.length}
  <section class="settings-group" aria-label="Logins agents are waiting for">
    <div class="settings-group-head"><h2>Waiting for you</h2></div>
    <p class="settings-group-lead">An agent asked for these. Your answer lets it carry on if the work is still waiting.</p>
    <ul class="ruled-list">
      {#each waiting as request (request.id)}
        <li>
          <div class="login">
            <strong>{request.name}</strong>
            <span>{request.purpose}</span>
            <small>{agentName(request.agent_id)} asked for this {momentWords(request.created_at)}</small>
          </div>
          {#if request.already_stored && request.already_stored_fits && !answering[request.id]}
            {@const login = request.already_stored}
            <div class="below">
              <StoredLoginOffer
                {login} agent={agentName(request.agent_id)} {agents}
                allow={() => saved(generated.allowStoredLogin(request.id, { secret_id: login.id }), `${agentName(request.agent_id)} can use ${login.name}.`)}
                another={() => (answering[request.id] = "another")}
                decline={() => saved(generated.declineLoginRequest(request.id), `${agentName(request.agent_id)} is told that you said no.`)}
              />
            </div>
          {:else if !answering[request.id]}
            <div class="actions">
              <button type="button" class="btn small primary" aria-label={`Enter ${request.name}`} onclick={() => (answering[request.id] = "asked")}>Enter it</button>
              <button
                type="button" class="btn small" aria-label={`Don’t store ${request.name}`} disabled={busy}
                onclick={() => change(() => generated.declineLoginRequest(request.id), `${agentName(request.agent_id)} is told that ${request.name} will not be stored.`, "That did not reach Swage. Try again.")}
              >Don’t store it</button>
            </div>
          {:else}
            <div class="below">
              <LoginRequestNotes
                {request} agent={agentName(request.agent_id)} settledSince={Boolean(settledSince[request.id])}
                offerDeclined={answering[request.id] === "another"}
                allow={(login) => saved(generated.allowStoredLogin(request.id, { secret_id: login.id }), `${agentName(request.agent_id)} can use ${login.name}.`, () => putAwayAnswer(request.id))}
              />
              <LoginForm
                resumed={loginDrafts[request.id]?.draft} onDraft={(draft) => keepLoginDraft(request.id, request, draft)}
                start={request.already_stored ? draftBeside(request) : draftFor(request)} {agents} {schedules} {onEdited} askedBy={request.agent_id} saveLabel="Store login"
                save={(draft) => saved(settledSince[request.id] ? addSeparateLogin(draft) : generated.storeRequestedLogin(request.id, answer(draft)), `${draftName(draft)} is stored.`, () => putAwayAnswer(request.id))}
                leave={() => putAwayAnswer(request.id)}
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
      start={emptyDraft()} {agents} {schedules} {onEdited} saveLabel="Store login"
      save={(draft: LoginDraft) => saved(addSeparateLogin(draft), `${draftName(draft)} is stored.`, () => { adding = false; })}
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
            {#if !active}<small>{RESTORATION}</small>{/if}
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
                  onclick={() => change(() => generated.revokeSecret(login.id), revocationWords(login.name), "Nothing was changed. Try again.")}
                >Revoke</button>
              {:else}
                {@render restore(login)}
              {/if}
              <button type="button" class="btn small" aria-label={`Remove ${login.name}`} disabled={busy} onclick={() => show(login.id, "remove")}>Remove</button>
            </div>
          {:else if here === "change"}
            <div class="below">
              <LoginForm
                start={draftOf(login)} {agents} {schedules} {onEdited} valueWanted={false} saveLabel="Save"
                save={(draft, initial) => saveChange(login.id, draft, initial)}
                leave={() => close(login.id)}
              />
            </div>
          {:else if here === "replace"}
            <form class="below replace" inert={busy} onsubmit={(event) => {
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
              {#if replacements[login.id]}<small>The new value is not saved until you choose “Save”.</small>{/if}
            </form>
          {:else}
            <div class="below">
              <p class="question">
                {#if login.in_own_store}
                  Remove {login.name} from Swage and ask your password store to delete its value? If the store cannot confirm deletion, Swage will show you which entry to check.
                {:else if login.backend_kind === "managed"}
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
            {#if secret.status === "revoked"}<small>{RESTORATION}</small>{/if}
            <small>This is {secret.presented_by_swage}. {@render lastUse(secret)}.</small>
          </div>
          {#if secret.status === "revoked"}<div class="actions">{@render restore(secret)}</div>{/if}
        </li>
      {/each}
    </ul>
  </section>
{/if}

<section class="settings-group">
  <h2>Keep logins in your own password store</h2>
  <p class="settings-group-lead">These commands are saved automatically. Use the save button on each login to save its changes.</p>
  <p class="settings-group-lead">
    {ownStore ? "Logins you add are kept in your own store, and read from it each time one is used." : "Swage keeps logins itself, encrypted. A password manager with a command of its own can keep them instead."}
  </p>
  {#if mayGoByName}
    <p class="settings-group-lead">
      Do your commands file a login under its name? Then Swage can read and remove it but not replace it, because the new one would be written over the one in use.
      Change such a login in your password store itself, and Swage reads what is there. To replace logins here, have all three commands go by <code>SWAGE_LOGIN_ID</code>.
      A new login is saved only where the command that reads one succeeds and prints nothing for a login that is not there. If it fails, Swage cannot tell an empty place from a locked store, and saves nothing.
      Logins you have already stored go on being read as they were.
    </p>
  {/if}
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
