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

  Where the sandbox runs but the machine's kernel cannot keep commands from
  acting as the person while they share its network, it says what they can
  reach and what closes it. Put aside, that stays put aside in this browser
  until the kernel's gaps differ.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import { hostSandbox } from "../protocol/client";
  import { saveInstallSecuritySettings } from "../api/settings";
  import { savedInstallSecurity, securityRequestOrder, type SavedInstallSecurity } from "../stores/install-security";
  import type { HostSandboxResponse } from "../protocol/HostSandboxResponse";

  let finding = $state<HostSandboxResponse | null>(null);
  let dismissed = $state(false);
  const GAPS_SEEN_KEY = "swage.sandbox-gaps-seen";
  let gapsSeen = $state(readGapsSeen());
  let busy = $state(false);
  let error = $state<string | null>(null);

  const shown = $derived(
    !dismissed && finding !== null && finding.problem != null && finding.sandbox_enabled,
  );
  const gaps = $derived(finding?.cannot_refuse ?? []);
  const gapsShown = $derived(
    finding !== null &&
      finding.problem == null &&
      finding.sandbox_enabled &&
      finding.sandbox_network === "open" &&
      gaps.length > 0 &&
      gapsSeen !== gaps.join(),
  );
  const firstWayOut = $derived(
    finding?.problem === "cannot_start"
      ? "Let bubblewrap start a sandbox on this machine and restart the gateway"
      : "Install bubblewrap and restart the gateway",
  );

  function readGapsSeen(): string | null {
    try {
      return localStorage.getItem(GAPS_SEEN_KEY);
    } catch {
      // Storage can be refused; the notice then returns with each load.
      return null;
    }
  }

  function putGapsAside(): void {
    gapsSeen = gaps.join();
    try {
      localStorage.setItem(GAPS_SEEN_KEY, gapsSeen);
    } catch {
      // As above: put aside for this page alone.
    }
  }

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
      if (finding) finding = withSaved(finding, value);
    });
    subscribed = true;
    const asked = securityRequestOrder();
    void hostSandbox().then(
      (found) => {
        if (asked > shownAsked) {
          shownAsked = asked;
          finding = found;
        } else {
          finding = withSaved(found, saved!);
        }
      },
      // A gateway that cannot answer this says so elsewhere; the notice
      // only speaks to what it was told.
      () => (finding = null),
    );
    return unsubscribe;
  });

  function withSaved(found: HostSandboxResponse, saved: SavedInstallSecurity): HostSandboxResponse {
    const { sandbox_enabled, sandbox_network } = saved.value.effective;
    return { ...found, sandbox_enabled, sandbox_network };
  }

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
      turn's writable folders, and keeps them from this gateway and your
      session's local sockets, as far as this machine's kernel supports it; a
      kernel without Landlock confines neither.
    </p>
    <div class="actions">
      <button type="button" class="btn small" disabled={busy} onclick={runWithoutSandbox}>
        Run without the sandbox
      </button>
      <button type="button" class="btn small quiet" onclick={() => (dismissed = true)}>Not now</button>
      <span class="aside">This is recorded as a relaxed security check. Security, in Settings, turns the sandbox back on.</span>
    </div>
    {#if error}<p class="error" role="alert">{error}</p>{/if}
  </div>
{:else if gapsShown}
  <div class="host-sandbox" role="status" aria-label="Sandbox limited by this machine's kernel">
    <p class="finding">
      <strong>This machine's kernel cannot fully keep sandboxed commands from acting as you</strong>
      while they share its network.
      {#if gaps.includes("gateway_api")}
        A command an agent runs can call this gateway as you do: read stored
        secrets, answer approvals and change settings.
      {/if}
      {#if gaps.includes("abstract_sockets")}
        A command an agent runs can reach programs of yours that listen on a
        local socket with no file, such as an X display.
      {/if}
    </p>
    <p>
      To close this, run Linux {gaps.includes("abstract_sockets") ? "6.12" : "6.7"}
      or later with Landlock enabled and restart the gateway, or set the
      sandbox's network to none in Settings → Security.
    </p>
    <div class="actions">
      <button type="button" class="btn small quiet" onclick={putGapsAside}>Put aside</button>
    </div>
  </div>
{/if}

<style>
  .host-sandbox {
    display: grid;
    gap: var(--space-2);
    flex-shrink: 0;
    padding: var(--space-3) var(--space-5);
    border-bottom: 2px solid var(--error);
    background: var(--surface);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    line-height: 1.5;
  }

  .host-sandbox p {
    max-width: 62rem;
  }

  .finding {
    color: var(--ink);
  }

  .finding strong {
    color: var(--error);
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-3);
  }

  .aside {
    color: var(--ink-mute);
    font-size: var(--font-label-md);
  }

  .error {
    color: var(--error);
  }
</style>
