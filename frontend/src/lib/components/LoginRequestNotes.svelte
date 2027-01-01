<!--
  What a person is told above the form for a login an agent asked for, where
  something has changed since the agent asked or since they began to type: the
  request is answered, the agent asks for something else, or they have a login
  of that name already.
-->
<script lang="ts">
  import { kindWords } from "../logins";
  import { loginDrafts } from "../login-drafts.svelte";
  import type { SecretResponse } from "../protocol/SecretResponse";
  import type { WaitingLoginRequest } from "../protocol/WaitingLoginRequest";

  interface Props {
    request: WaitingLoginRequest;
    /** What the agent that asked is called. */
    agent: string;
    /** Whether it was settled some other way while the form was open. */
    settledSince: boolean;
    /** Whether the person chose to enter another login than the one they have. */
    offerDeclined?: boolean;
    allow: (login: SecretResponse) => Promise<void>;
  }

  let { request, agent, settledSince, offerDeclined = false, allow }: Props = $props();

  let busy = $state(false);
  let error = $state<string | null>(null);
  const stored = $derived(request.already_stored);

  async function letIn(login: SecretResponse): Promise<void> {
    if (busy) return;
    busy = true;
    error = null;
    try {
      await allow(login);
    } catch (err) {
      error = err instanceof Error ? err.message : "Could not reach Swage. Try again.";
    } finally {
      busy = false;
    }
  }
</script>

{#if settledSince}
  <p class="notice" role="status">This request was already answered. What you typed has not been saved, but you can still store it as a separate login.</p>
{:else}
  {#if loginDrafts[request.id]?.askedAnew}
    <p class="notice" role="status">{agent} updated its request while you were typing. Check the kind, username, and website before storing.</p>
  {/if}
  {#if stored && !request.already_stored_fits}
    <p class="notice" role="status">
      You already have a login named {stored.name} ({kindWords(stored.material_kind)}{stored.scope_kind === "site" ? `, for ${stored.scope_id} only` : ""}), which does not match what {agent} asked for. Give this login a different name.
    </p>
  {:else if stored && !offerDeclined}
    <p class="notice" role="status">
      <span>You already have a login named {stored.name}, which {agent} is not allowed to use. Give this one a different name, or let {agent} use it.</span>
      <button type="button" class="btn small" disabled={busy} onclick={() => letIn(stored)}>Let {agent} use {stored.name}</button>
    </p>
  {/if}
{/if}
{#if error}<p class="notice error" role="alert">{error}</p>{/if}
