<!--
  The box a login is entered in while a conversation goes on: for the login
  an agent asked for, or for one the person adds unasked. It lies over the
  foot of the conversation as a question does, and what is typed in it goes
  straight to Swage's list of logins, never into the conversation.

  A request waits until it is answered, here or on the Logins page of
  Settings, so the box can be put away meanwhile. What was typed in
  it is there when it is opened again (`login-drafts`).
-->
<script lang="ts">
  import { untrack } from "svelte";
  import * as generated from "../protocol/client";
  import { openSharedWorkSurfaceChannel, type WorkSurfaceChannel } from "../api/work-surface";
  import { addSeparateLogin, answer, draftBeside, draftFor, emptyDraft, loginSchedules, type LoginAgent, type LoginDraft } from "../logins";
  import { followLoginRequests, keepLoginDraft, loginDrafts, replacementFor } from "../login-drafts.svelte";
  import type { Schedule } from "../protocol/Schedule";
  import type { SecretResponse } from "../protocol/SecretResponse";
  import type { WaitingLoginRequest } from "../protocol/WaitingLoginRequest";
  import LoginForm from "./LoginForm.svelte";
  import LoginRequestNotes from "./LoginRequestNotes.svelte";
  import StoredLoginOffer from "./StoredLoginOffer.svelte";

  interface Props {
    sessionId: string;
    /** The agent this session runs as, which a login added here is given to. */
    agentId: string;
    agents: readonly LoginAgent[];
    /** Whether the box has anything to show. */
    showing?: boolean;
    deferred?: boolean;
    openChannel?: () => WorkSurfaceChannel;
  }

  let {
    sessionId, agentId, agents, showing = $bindable(false), deferred = $bindable(false), openChannel = openSharedWorkSurfaceChannel,
  }: Props = $props();

  let waiting = $state<WaitingLoginRequest[]>([]);
  /** Whether the last reading of them failed, so that an agent may be waiting unseen. */
  let unread = $state(false);
  let rereading = $state(false);
  // The requests the person put away for now, by id.
  let putAway = $state<string[]>([]);
  let adding = $state(false);
  let schedules = $state<Schedule[]>([]);
  let schedulesRevision = $state(0);
  let scheduleError = $state(false);
  // The request the person enters another login for, though they have one of its name.
  let another = $state<string | null>(null);

  /** The forms with something typed in them, by the form's id. */
  let edited = $state<Record<string, true>>({});
  function onEdited(id: string, now: boolean): void {
    if (now) edited[id] = true;
    else delete edited[id];
  }
  const typing = $derived(Object.keys(edited).length > 0);
  // The request settled some other way while its login was being typed here.
  let settledSince = $state<string | null>(null);

  const request = $derived(waiting.find((asked) => !putAway.includes(asked.id)));
  const more = $derived(waiting.filter((asked) => !putAway.includes(asked.id)).length - 1);

  const visible = $derived(adding || request !== undefined);
  $effect(() => {
    showing = visible || unread;
    deferred = !visible && waiting.length > 0;
  });

  $effect(() => {
    if (!visible) return;
    void schedulesRevision;
    let current = true;
    void loginSchedules().then((eligible) => {
      if (!current) return;
      schedules = eligible;
      scheduleError = false;
    }, () => {
      if (!current) return;
      schedules = [];
      scheduleError = true;
    });
    return () => { current = false; };
  });

  /** Adding a separate login leaves any question and its draft alone. */
  export function open(): void {
    adding = true;
  }

  export function reopenRequests(): void {
    putAway = [];
  }

  let asked = 0;
  async function reread(id: string): Promise<void> {
    const turn = ++asked;
    rereading = true;
    try {
      const { requests } = await generated.listLoginRequests(id);
      if (turn !== asked) return;
      // What is being typed stays, though its request has been settled. Where
      // the agent has asked anew, it goes with the new request.
      const gone = typing && request && !requests.some(({ id }) => id === request.id) ? request : undefined;
      const now = gone && replacementFor(gone, requests);
      const overtaken = now ? undefined : gone;
      if (now && another === gone.id) another = now.id;
      settledSince = overtaken?.id ?? null;
      followLoginRequests(requests, id, overtaken ? [overtaken.id] : []);
      waiting = overtaken ? [overtaken, ...requests] : now ? [now, ...requests.filter((other) => other !== now)] : requests;
      unread = false;
    } catch (err) {
      if (turn !== asked) return;
      console.warn("Could not read the logins this session is waiting for:", err);
      unread = true;
    } finally {
      if (turn === asked) rereading = false;
    }
  }

  // A request is made and settled in other places too: by the agent's call,
  // in another window, on the Logins page. Derived, so that a fresh reading
  // of the same session never clears what is being typed.
  const session = $derived(sessionId);
  $effect(() => {
    const id = session;
    waiting = [];
    putAway = [];
    adding = untrack(() => id in loginDrafts);
    settledSince = null;
    unread = false;
    void reread(id);
    const channel = openChannel();
    channel.onSignal((event) => {
      if ((event.type === "session_updated" && event.session_id === id) || event.type === "logins_changed" || event.type === "lagged") void reread(id);
      if (event.type === "schedules_changed" || event.type === "lagged") schedulesRevision++;
    });
    channel.onReconnect(() => {
      void reread(id);
      schedulesRevision++;
    });
    return () => {
      asked++;
      channel.close();
    };
  });

  function settled(id: string): void {
    delete loginDrafts[id];
    waiting = waiting.filter((other) => other.id !== id);
  }

  async function store(asked: WaitingLoginRequest, draft: LoginDraft): Promise<void> {
    if (settledSince === asked.id) await addSeparateLogin(draft);
    else await generated.storeRequestedLogin(asked.id, answer(draft));
    settled(asked.id);
  }

  async function allow(asked: WaitingLoginRequest, login: SecretResponse): Promise<void> {
    await generated.allowStoredLogin(asked.id, { secret_id: login.id });
    settled(asked.id);
  }

  async function decline(asked: WaitingLoginRequest): Promise<void> {
    if (settledSince !== asked.id) await generated.declineLoginRequest(asked.id);
    settled(asked.id);
  }

  async function add(draft: LoginDraft): Promise<void> {
    const id = sessionId;
    await addSeparateLogin(draft);
    delete loginDrafts[id];
    if (id === sessionId) adding = false;
  }

  function stopAdding(): void {
    delete loginDrafts[sessionId];
    adding = false;
  }

  function nameOf(agent: string): string {
    return agents.find((known) => known.id === agent)?.display_name ?? agent;
  }
</script>

{#snippet privacy()}
  <p class="lead">
    The password, key or code goes straight to your logins, kept in Settings under Logins.
    No model sees it, and it is not part of this conversation. An agent you let use the
    login sees its name, user name, website and what it is for.
  </p>
{/snippet}

{#if unread}
  <div class="login-card float">
    <p class="notice error" role="alert">
      <span>Could not check whether an agent is waiting for a login.</span>
      <button type="button" class="btn small" disabled={rereading} onclick={() => reread(sessionId)}>Try again</button>
    </p>
  </div>
{/if}
{#if visible && scheduleError}
  <p class="notice error" role="alert">Could not read schedules. <button type="button" class="btn small" onclick={() => schedulesRevision++}>Try again</button></p>
{/if}
{#if adding}
  <div class="login-card float" role="dialog" aria-label="Add a login">
    <h2>Add a login</h2>
    {@render privacy()}
    {#key sessionId}
      <LoginForm
        start={emptyDraft({ sessionId, anyAgent: false, agents: [agentId] })} {agents} {schedules} compact
        saveLabel="Store login" save={add} leave={stopAdding}
        resumed={loginDrafts[sessionId]?.draft} onDraft={(draft) => keepLoginDraft(sessionId, null, draft)}
      />
    {/key}
  </div>
{/if}
{#if request}
  {#key request.id}
    <div hidden={adding} class="login-card float" role="dialog" aria-label="An agent asks for a login">
      <header>
        <h2>{nameOf(request.agent_id)} asks for a login: {request.name}</h2>
        <button type="button" class="btn small quiet" title="Put this away. It stays in Settings, under Logins, until you answer it." onclick={() => (putAway = [...putAway, request.id])}>Later</button>
      </header>
      <p class="purpose">{request.purpose}</p>
      {#if request.already_stored && request.already_stored_fits && another !== request.id && !typing && !(request.id in loginDrafts)}
        {@const login = request.already_stored}
        <StoredLoginOffer
          {login} agent={nameOf(request.agent_id)} {agents} allow={() => allow(request, login)}
          another={() => { another = request.id; }} decline={() => decline(request)}
        />
      {:else}
        <LoginRequestNotes
          {request} agent={nameOf(request.agent_id)} settledSince={settledSince === request.id}
          offerDeclined={another === request.id} allow={(login) => allow(request, login)}
        />
        {@render privacy()}
        <LoginForm
          {onEdited} resumed={loginDrafts[request.id]?.draft} onDraft={(draft) => keepLoginDraft(request.id, request, draft)}
          start={request.already_stored ? draftBeside(request) : draftFor(request)} {agents} {schedules} askedBy={request.agent_id} compact
          saveLabel="Store login" save={(draft) => store(request, draft)}
          leaveLabel={settledSince === request.id ? "Close" : "Don’t store it"} leave={() => decline(request)}
          takesFocus={another === request.id}
        />
      {/if}
      {#if more > 0}<p class="lead">{more === 1 ? "One more login is" : `${more} more logins are`} asked for after this.</p>{/if}
    </div>
  {/key}
{/if}

<style>
  .login-card[hidden] {
    display: none;
  }

  .login-card {
    display: grid;
    gap: var(--space-2);
    max-width: 50rem;
    margin: 0 auto;
    padding: 0.7rem 0.9rem 0.8rem;
  }

  header {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: var(--space-3);
  }

  h2 {
    font-size: var(--font-body-lg);
    font-weight: 600;
    line-height: 1.35;
    overflow-wrap: anywhere;
  }

  .purpose {
    overflow-wrap: anywhere;
    font-size: var(--font-body-sm);
  }

  .lead {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }
</style>
