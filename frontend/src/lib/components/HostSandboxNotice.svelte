<!--
  What the gateway found at startup about this machine's sandbox, shown
  across the shell while the install asks for a sandbox the machine cannot
  run. It names what stops the sandbox and the two ways out: make
  bubblewrap work and restart the gateway, or run the install without the
  sandbox — the install's own Sandbox setting, saved here as it would be in
  Settings → Security and recorded as a relaxation. Until one is taken it
  says what the install's configuration does where a topic or agent does
  not set otherwise: a turn whose sandbox is on asks before it runs
  unsandboxed, and an approval lets the conversation's later turns do so
  without asking — or runs them so without asking where the configuration
  permits that — and what running without isolation still confines.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import { hostSandbox } from "../protocol/client";
  import { saveInstallSecuritySettings } from "../api/settings";
  import { savedInstallSecurity, securityRequestOrder, type SavedInstallSecurity } from "../stores/install-security";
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
    // A save of the install's checks anywhere on the page — here or in
    // Settings → Security — decides whether the install still asks for the
    // sandbox, where it was sent after the reading this notice shows
    // (stores/install-security.ts). Subscribed on mount, not in an effect,
    // so the finding the callback rewrites never re-runs the subscription;
    // the value the store already held when this mounted is no newer than
    // the read below.
    let shownAsked = 0;
    let saved: SavedInstallSecurity | null = null;
    let subscribed = false;
    const unsubscribe = savedInstallSecurity.subscribe((value) => {
      if (!subscribed || !value || value.asked <= shownAsked) return;
      saved = value;
      shownAsked = value.asked;
      if (finding) finding = { ...finding, sandbox_enabled: value.value.effective.sandbox_enabled };
    });
    subscribed = true;
    const asked = securityRequestOrder();
    void hostSandbox().then(
      (found) => {
        if (asked > shownAsked) {
          shownAsked = asked;
          finding = found;
        } else {
          finding = { ...found, sandbox_enabled: saved!.value.effective.sandbox_enabled };
        }
      },
      // A gateway that cannot answer this says so elsewhere; the notice
      // only speaks to what it was told.
      () => (finding = null),
    );
    return unsubscribe;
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
      {firstWayOut}, or run this install without the sandbox.
      {#if finding.allow_degraded_execution}
        Until then, the install's configuration lets a turn whose sandbox is on
        run without isolation, without asking, unless its topic or agent sets
        otherwise.
      {:else}
        Until then, unless a topic or agent sets otherwise, a turn whose sandbox
        is on asks before it runs without isolation, and allowing it lets that
        conversation's later attended turns do the same without asking;
        unattended and delegated work fails.
      {/if}
      Without isolation, Landlock keeps what commands and Python write to the
      turn's writable folders as far as this machine's kernel supports it; a
      kernel without Landlock leaves their writes unconfined.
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
