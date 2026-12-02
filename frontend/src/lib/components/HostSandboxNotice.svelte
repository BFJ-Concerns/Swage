<!--
  What the gateway found at startup about this machine's sandbox, shown
  across the shell while the install asks for a sandbox the machine cannot
  run. It names what stops the sandbox and the two ways out: make
  bubblewrap work and restart the gateway, or run the install without the
  sandbox — the install's own Sandbox setting, saved here as it would be in
  Settings → Security and recorded as a relaxation. Until one is taken,
  each conversation asks once before its turns run unsandboxed.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import { hostSandbox } from "../protocol/client";
  import { saveInstallSecuritySettings } from "../api/settings";
  import { savedInstallSecurity } from "../stores/install-security";
  import type { HostSandboxResponse } from "../protocol/HostSandboxResponse";

  let finding = $state<HostSandboxResponse | null>(null);
  let dismissed = $state(false);
  let busy = $state(false);
  let error = $state<string | null>(null);

  const shown = $derived(
    !dismissed && finding !== null && finding.problem != null && finding.sandbox_enabled,
  );
  const firstWayOut = $derived(
    finding?.problem === "cannot_start"
      ? "Let bubblewrap start a sandbox on this machine and restart the gateway"
      : "Install bubblewrap and restart the gateway",
  );

  onMount(() => {
    void hostSandbox().then(
      (found) => (finding = found),
      // A gateway that cannot answer this says so elsewhere; the notice
      // only speaks to what it was told.
      () => (finding = null),
    );
    // A save of the install's checks anywhere on the page — here or in
    // Settings → Security — decides whether the install still asks for the
    // sandbox. Subscribed on mount, not in an effect, so the finding the
    // callback rewrites never re-runs the subscription.
    return savedInstallSecurity.subscribe((saved) => {
      if (saved && finding) finding = { ...finding, sandbox_enabled: saved.effective.sandbox_enabled };
    });
  });

  async function runWithoutSandbox(): Promise<void> {
    if (busy) return;
    busy = true;
    error = null;
    try {
      await saveInstallSecuritySettings({ sandbox_enabled: false });
    } catch (err) {
      error = err instanceof Error ? err.message : "The setting could not be saved.";
    } finally {
      busy = false;
    }
  }
</script>

{#if shown && finding}
  <div class="host-sandbox" role="status" aria-label="Sandbox unavailable">
    <p class="finding">
      <strong>This machine cannot run the sandbox:</strong>
      {finding.detail}
    </p>
    <p>
      {firstWayOut}, or run this install without the sandbox. Until then, each
      conversation asks once before its turns run without isolation, and
      unattended work fails.
    </p>
    <div class="actions">
      <button type="button" disabled={busy} onclick={runWithoutSandbox}>
        Run without the sandbox
      </button>
      <button type="button" class="quiet" onclick={() => (dismissed = true)}>Not now</button>
      <span class="aside">Recorded as a security relaxation; Settings → Security turns it back on.</span>
    </div>
    {#if error}<p class="error" role="alert">{error}</p>{/if}
  </div>
{/if}

<style>
  .host-sandbox {
    display: grid;
    gap: var(--topic-2);
    padding: var(--topic-3) var(--topic-5);
    flex-shrink: 0;
    background: var(--paper);
    color: var(--ink);
    border-bottom: 2px solid var(--error);
    font-family: var(--font-body);
  }
  .host-sandbox p {
    margin: 0;
  }
  .finding strong {
    color: var(--error);
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--topic-3);
  }
  .actions button {
    padding: var(--topic-1) var(--topic-3);
    background: transparent;
    color: var(--ink);
    border: var(--border-strong);
    cursor: pointer;
  }
  .actions button.quiet {
    border: var(--border);
  }
  .aside {
    font-family: var(--font-mono);
    font-size: 0.8em;
  }
  .error {
    color: var(--error);
  }
</style>
