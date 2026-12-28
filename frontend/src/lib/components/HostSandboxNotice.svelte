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
  permits that — and what running without isolation still confines, with
  the local sockets it leaves open, since this is where a yes is asked for.

  Where the machine's kernel cannot keep some turn's commands from acting as
  the person, it says what they can reach and what closes it, in the
  gateway's own words: which gaps are open turns on the settings of every
  topic and agent, so the gateway is asked again after each save of them
  here. Put aside, that stays put aside in this browser until the gaps
  differ.
-->
<script lang="ts">
  import { onMount } from "svelte";
  import { hostSandbox } from "../protocol/client";
  import { saveInstallSecuritySettings } from "../api/settings";
  import { savedInstallSecurity, securityRequestOrder, topicSecuritySaves, type SavedInstallSecurity } from "../stores/install-security";
  import type { HostSandboxLimits } from "../protocol/HostSandboxLimits";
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
  let limits = $state<HostSandboxLimits | null>(null);
  // The notice of a sandbox that cannot run carries the limits itself.
  const limitsShown = $derived(
    limits !== null &&
      !(finding?.problem != null && finding.sandbox_enabled) &&
      gapsSeen !== limits.gaps.join(),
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

  function putLimitsAside(): void {
    if (!limits) return;
    gapsSeen = limits.gaps.join();
    try {
      localStorage.setItem(GAPS_SEEN_KEY, gapsSeen);
    } catch {
      // As above: put aside for this page alone.
    }
  }

  // The latest reading sent settles the limits; one it overtook does not.
  let limitsAsked = 0;
  function read(): Promise<HostSandboxResponse> {
    const asked = ++limitsAsked;
    const reading = hostSandbox();
    void reading.then(
      (found) => {
        if (asked === limitsAsked) limits = found.limits ?? null;
      },
      // What was last known stands until a later reading answers.
      () => {},
    );
    return reading;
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
      void read().catch(() => {});
    });
    const unsubscribeTopics = topicSecuritySaves.subscribe(() => {
      if (subscribed) void read().catch(() => {});
    });
    subscribed = true;
    const asked = securityRequestOrder();
    void read().then(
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
    return () => {
      unsubscribe();
      unsubscribeTopics();
    };
  });

  function withSaved(found: HostSandboxResponse, saved: SavedInstallSecurity): HostSandboxResponse {
    return { ...found, sandbox_enabled: saved.value.effective.sandbox_enabled };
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
        Until then, turns whose sandbox is on fall back to running without
        isolation without asking, unless a topic or agent sets otherwise;
        sessions with No limits skip the sandbox altogether.
      {:else}
        Until then, unless a topic or agent sets otherwise, attended turns in a
        session with Only what you gave it ask before falling back to running
        without isolation (allowing once lets later attended turns in that
        session do the same), and turns in the other sessions that use the
        sandbox, unattended and delegated turns fail without asking; sessions
        with No limits skip the sandbox altogether.
      {/if}
      For turns using that fallback, Landlock still restricts shell and Python
      writes to the turn's writable folders and blocks them from this gateway
      and from most of your local sockets, as far as this machine's kernel
      supports it; a kernel without Landlock enforces neither. The sockets left
      open to them are your SSH agent's, those in the folders the turn was
      given, the system's lookups of names, and any you have listed under
      Settings → Security.
    </p>
    {#if limits}<p>{limits.finding} {limits.way_out}</p>{/if}
    <div class="actions">
      <button type="button" class="btn small" disabled={busy} onclick={runWithoutSandbox}>
        Run without the sandbox
      </button>
      <button type="button" class="btn small quiet" onclick={() => (dismissed = true)}>Not now</button>
      <span class="aside">Recorded as a relaxed security check. You can turn the sandbox back on in Settings → Security.</span>
    </div>
    {#if error}<p class="error" role="alert">{error}</p>{/if}
  </div>
{:else if limitsShown && limits}
  <div class="host-sandbox" role="status" aria-label="Sandbox limited by this machine's kernel">
    <p class="finding">
      <strong>This machine's kernel cannot fully keep sandboxed commands from acting as you.</strong>
      {limits.finding}
    </p>
    <p>{limits.way_out}</p>
    <div class="actions">
      <button type="button" class="btn small quiet" onclick={putLimitsAside}>Dismiss</button>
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
