<script lang="ts">
  import { onMount } from "svelte";
  import { fetchInstallSecuritySettings, saveInstallSecuritySettings, fetchTopicSecuritySettings, saveTopicSecuritySettings } from "../../api/settings";
  import type { SecuritySettingsResponse } from "../../protocol/SecuritySettingsResponse";
  import type { SaveSecuritySettingsRequest } from "../../protocol/SaveSecuritySettingsRequest";
  import type { RequireApprovalEntry } from "../../protocol/RequireApprovalEntry";
  import type { AccessGateMode } from "../../protocol/AccessGateMode";
  import type { SandboxNetwork } from "../../protocol/SandboxNetwork";
  import ApprovalToolPicker from "./ApprovalToolPicker.svelte";
  import RememberedAnswers from "./RememberedAnswers.svelte";
  import { CHECK_LABELS, relaxedBy } from "../../security-settings";
  import { savedInstallSecurity } from "../../stores/install-security";

  let { topicId = null, onSaved }: { topicId?: string | null; onSaved?: () => void | Promise<void> } = $props();
  let security = $state<SecuritySettingsResponse | null>(null);
  let sandbox = $state("inherit");
  let network = $state("inherit");
  let approvalMode = $state("inherit");
  let approvals = $state<RequireApprovalEntry[]>([]);
  let access = $state("inherit");
  let busy = $state(false);
  let error = $state<string | null>(null);
  let notice = $state("");
  const edited = new Set<keyof SaveSecuritySettingsRequest>();
  const NETWORK_LABELS: Record<SandboxNetwork, string> = {
    open: "Open, as the host reaches it",
    none: "None",
    proxy: "Through the recording proxy",
  };
  const scopeLabel = $derived(topicId ? "this topic" : "the install");
  // Each reading this panel shows, newest last: a read applies only if no
  // later save or read has been shown since it was asked for, so an older
  // response never undoes a save.
  let shownGeneration = 0;
  // Show a reading: its effective checks always, and its own overrides in
  // every control the person has not edited since the last save, so a
  // draft survives any reading that arrives while it is being made.
  function show(value: SecuritySettingsResponse): void {
    shownGeneration += 1;
    security = value;
    const own = value.overrides;
    if (!edited.has("sandbox_enabled")) sandbox = own.sandbox_enabled == null ? "inherit" : own.sandbox_enabled ? "on" : "off";
    if (!edited.has("sandbox_network")) network = own.sandbox_network ?? "inherit";
    if (!edited.has("require_approval")) {
      approvalMode = own.require_approval == null ? "inherit" : "own";
      approvals = own.require_approval ?? value.effective.require_approval;
    }
    if (!edited.has("access_gate")) access = own.access_gate ?? "inherit";
  }
  async function reload(): Promise<void> {
    const asked = shownGeneration;
    try {
      const value = await (topicId ? fetchTopicSecuritySettings(topicId) : fetchInstallSecuritySettings());
      if (asked === shownGeneration) show(value);
    } catch (err) {
      if (asked === shownGeneration) error = err instanceof Error ? err.message : "Failed to load security settings.";
    }
  }
  // The install's checks saved elsewhere on the page — the host sandbox
  // notice — change what this panel shows: the install's own reading, or a
  // topic's effective checks beneath it, read again. Subscribed on mount,
  // not in an effect, so the state the callback reads never re-runs the
  // subscription; the value the store already held when this mounted is
  // no newer than the read below.
  onMount(() => {
    let subscribed = false;
    const unsubscribe = savedInstallSecurity.subscribe((saved) => {
      if (!subscribed || !saved) return;
      if (topicId) {
        shownGeneration += 1;
        void reload();
      } else show(saved);
    });
    subscribed = true;
    void reload();
    return unsubscribe;
  });
  async function save(): Promise<void> {
    busy = true; error = null; notice = "";
    const overrides: SaveSecuritySettingsRequest = {};
    if (edited.has("sandbox_enabled")) overrides.sandbox_enabled = sandbox === "inherit" ? null : sandbox === "on";
    if (edited.has("sandbox_network")) overrides.sandbox_network = network === "inherit" ? null : network as SandboxNetwork;
    if (edited.has("require_approval")) overrides.require_approval = approvalMode === "inherit" ? null : approvals;
    if (!topicId && edited.has("access_gate")) overrides.access_gate = access === "inherit" ? null : access as AccessGateMode;
    try {
      const value = await (topicId ? saveTopicSecuritySettings(topicId, overrides) : saveInstallSecuritySettings(overrides));
      edited.clear();
      show(value);
      await onSaved?.();
      notice = security!.relaxed.length ? "Saved. New turns use these settings." : `Saved. Every shipped check is in force for ${scopeLabel}.`;
    } catch (err) { error = err instanceof Error ? err.message : "Failed to save security settings."; }
    finally { busy = false; }
  }
</script>

<section aria-label="Security settings">
  <h2>Security checks</h2>
  <p>Every shipped check is on by default. Saved changes apply to the next turn without a restart. Relaxations are recorded in the audit trail.</p>
  {#if error}<p role="alert">{error}</p>{/if}
  {#if security}
    <div aria-label="Effective security checks">
      <p>Sandbox: {security.effective.sandbox_enabled ? "On" : "Off"}</p>
      <p>Sandbox network: {NETWORK_LABELS[security.effective.sandbox_network]}</p>
      <p>Approval prompts: {security.effective.require_approval.map((entry) => typeof entry === "string" ? entry : entry.tool).join(", ") || "none"}</p>
      <p>Access gate: {security.effective.access_gate}{topicId ? " (install setting)" : ""}</p>
    </div>
    <div aria-label="Relaxed checks">
      {#each security.relaxed as entry (entry.check)}
        <p><strong>{CHECK_LABELS[entry.check]} — {relaxedBy(entry)}</strong><br />{entry.detail}</p>
      {:else}<p>Every shipped check is in force for {scopeLabel}.</p>{/each}
    </div>
    <form onsubmit={(event) => { event.preventDefault(); void save(); }}>
      <fieldset disabled={busy}>
        <label>Sandbox
          <select aria-label={`Sandbox for ${scopeLabel}`} bind:value={sandbox} onchange={() => edited.add("sandbox_enabled")}>
            <option value="inherit">{topicId ? "Follow the install" : "Use shipped default"}</option>
            <option value="on">On</option><option value="off">Off (relaxed)</option>
          </select>
        </label>
        <label>Sandbox network
          <select aria-label={`Sandbox network for ${scopeLabel}`} bind:value={network} onchange={() => edited.add("sandbox_network")}>
            <option value="inherit">{topicId ? "Follow the install" : "Use shipped default"}</option>
            <option value="open">{NETWORK_LABELS.open}</option><option value="none">{NETWORK_LABELS.none}</option>
            {#if network === "proxy"}<option value="proxy">{NETWORK_LABELS.proxy}</option>{/if}
          </select>
        </label>
        <label>Approval prompts
          <select aria-label={`Approval prompts for ${scopeLabel}`} bind:value={approvalMode} onchange={() => edited.add("require_approval")}>
            <option value="inherit">{topicId ? "Follow the install" : "Use shipped default"}</option>
            <option value="own">{topicId ? "This topic's own list" : "The install's own list"}</option>
          </select>
        </label>
        {#if approvalMode === "own"}
          <ApprovalToolPicker tools={security.available_tools} entries={approvals} onChange={(entries) => { approvals = entries; edited.add("require_approval"); }} />
        {/if}
        {#if !topicId}
          <label>Access gate
            <select aria-label="Access gate for the install" bind:value={access} onchange={() => edited.add("access_gate")}>
              <option value="inherit">Use shipped default</option><option value="token">Require token</option>
              <option value="warn">Warn (relaxed)</option><option value="off">Off (relaxed)</option>
            </select>
          </label>
        {/if}
        <button type="submit">{busy ? "Saving…" : "Save security settings"}</button>
      </fieldset>
    </form>
    {#if notice}<p role="status">{notice}</p>{/if}
  {:else if !error}<p>Loading…</p>{/if}
</section>

<RememberedAnswers {topicId} />

<style>
  section, fieldset { display: grid; gap: 1rem; }
  fieldset { border: 0; padding: 0; }
  label { display: grid; gap: 0.25rem; }
  select, button { color: var(--ink); background: var(--paper); border: 1px solid var(--rule); padding: 0.5rem; }
</style>
