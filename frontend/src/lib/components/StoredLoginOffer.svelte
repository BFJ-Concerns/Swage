<!--
  What the person is offered when an agent asks for a login of a name they
  already have, where that login leaves the agent out: to let the agent use
  the one they have, to enter another, or to say no. The agent is not told
  that there is one.
-->
<script lang="ts">
  import { kindWords, whoWords, type LoginAgent } from "../logins";
  import type { SecretResponse } from "../protocol/SecretResponse";

  interface Props {
    login: SecretResponse;
    /** What the agent that asked is called. */
    agent: string;
    agents: readonly LoginAgent[];
    allow: () => Promise<void>;
    /** Enter another login instead. */
    another: () => void;
    decline: () => Promise<void>;
  }

  let { login, agent, agents, allow, another, decline }: Props = $props();

  let busy = $state(false);
  let error = $state<string | null>(null);

  async function act(what: () => Promise<void>): Promise<void> {
    if (busy) return;
    busy = true;
    error = null;
    try {
      await what();
    } catch (err) {
      error = err instanceof Error ? err.message : "That did not reach Swage. Try again.";
    } finally {
      busy = false;
    }
  }
</script>

<div class="offer">
  <p>
    You already have a login called <strong>{login.name}</strong>. {agent} may not use it, and
    has not been told of it.
  </p>
  <small>
    {kindWords(login.material_kind)}{login.details.username ? ` for ${login.details.username}` : ""}{login.scope_kind === "site" ? `, for ${login.scope_id} only` : ""}.
    Used by: {whoWords(login.details, agents)}.
  </small>
  {#if error}<p class="notice error" role="alert"><span>{error}</span></p>{/if}
  <div class="actions">
    <button type="button" class="btn primary" disabled={busy} onclick={() => act(allow)}>Let {agent} use it</button>
    <button type="button" class="btn" disabled={busy} onclick={another}>Enter a different login</button>
    <button type="button" class="btn" disabled={busy} onclick={() => act(decline)}>Don’t give it one</button>
  </div>
</div>

<style>
  .offer {
    display: grid;
    gap: var(--space-2);
    font-size: var(--font-body-sm);
    overflow-wrap: anywhere;
  }

  small {
    color: var(--ink-mute);
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2);
    margin-top: var(--space-1);
  }
</style>
