<!--
  Connection status indicator — non-intrusive display of WebSocket state.

  Hidden when connected. Shows as a compact banner for transient states
  (disconnected, reconnecting) and a persistent banner with a Retry button
  for error states that require user action.
-->
<script lang="ts">
  import type { ConnectionStore } from "../stores/connection";

  interface Props {
    // Injected by App.svelte once all stores are wired.
    store?: ConnectionStore;
    // Called when the user clicks Retry. The parent binds this to
    // connectionStore.connectTo(activeConversationId) at wiring time.
    onRetry?: () => void;
  }

  let { store, onRetry }: Props = $props();
</script>

{#if store && store.status !== "connected"}
  <div
    class="banner"
    class:disconnected={store.status === "disconnected"}
    class:reconnecting={store.status === "reconnecting"}
    class:error={store.status === "error"}
    role="status"
    aria-live="polite"
  >
    {#if store.hasConnected === false && store.status !== "error"}
      <!-- No connection has been made for this conversation yet, so none
           dropped and there is none to make again. -->
      <span class="dot pulsing" aria-hidden="true"></span>
      <span class="message">Connecting to the gateway…</span>
    {:else if store.status === "reconnecting"}
      <span class="dot pulsing" aria-hidden="true"></span>
      <span class="message">Reconnecting to the gateway…</span>
    {:else if store.status === "disconnected"}
      <span class="dot" aria-hidden="true"></span>
      <span class="message">The connection to the gateway dropped.</span>
    {:else if store.status === "error"}
      <span class="dot" aria-hidden="true"></span>
      <span class="message">
        {store.errorMessage ?? "The connection to the gateway failed."}
      </span>
      {#if onRetry}
        <button type="button" class="btn small" onclick={onRetry}>Reconnect</button>
      {/if}
    {/if}
  </div>
{/if}

<style>
  .banner {
    background: var(--ground);
    flex: none;
    display: flex;
    align-items: center;
    gap: var(--space-2);
    padding: var(--space-2) var(--space-5);
    border-bottom: var(--border);
    background: var(--surface);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .banner.error {
    color: var(--error);
  }

  .message {
    flex: 1;
    min-width: 0;
  }

  .dot {
    flex: none;
    width: 0.5rem;
    height: 0.5rem;
    border-radius: 50%;
    background: var(--warning);
  }

  .error .dot {
    background: var(--error);
    border-radius: 0;
    rotate: 45deg;
  }

  .dot.pulsing {
    animation: pulse 1.4s ease-in-out infinite;
  }

  @keyframes pulse {
    50% { opacity: 0.3; }
  }
</style>
