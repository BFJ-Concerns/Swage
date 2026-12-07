<script lang="ts">
  import { securitySettingsLabels as labels } from "../../protocol/settings-labels";
  import { onMount } from "svelte";
  import { fetchInstallSecuritySettings, saveInstallSecuritySettings, fetchTopicSecuritySettings, saveTopicSecuritySettings } from "../../api/settings";
  import type { SecuritySettingsResponse } from "../../protocol/SecuritySettingsResponse";
  import type { SaveSecuritySettingsRequest } from "../../protocol/SaveSecuritySettingsRequest";
  import type { RequireApprovalEntry } from "../../protocol/RequireApprovalEntry";
  import type { AccessGateMode } from "../../protocol/AccessGateMode";
  import type { SandboxNetwork } from "../../protocol/SandboxNetwork";
  import type { PermissionPreset } from "../../protocol/PermissionPreset";
  import ApprovalToolPicker from "./ApprovalToolPicker.svelte";
  import RememberedAnswers from "./RememberedAnswers.svelte";
  import { CHECK_LABELS, relaxedBy } from "../../security-settings";
  import { latestSecurityRequest, savedInstallSecurity, securityRequestOrder } from "../../stores/install-security";

  let { topicId = null, onSaved }: { topicId?: string | null; onSaved?: () => void | Promise<void> } = $props();
  let security = $state<SecuritySettingsResponse | null>(null);
  let sandbox = $state("inherit");
  let network = $state("inherit");
  let approvalMode = $state("inherit");
  let approvals = $state<RequireApprovalEntry[]>([]);
  let access = $state("inherit");
  let presetDefault = $state("inherit");
  let busy = $state(false);
  let loadError = $state<string | null>(null);
  let saveError = $state<string | null>(null);
  let notice = $state("");
  const edited = new Set<keyof SaveSecuritySettingsRequest>();
  const NETWORK_LABELS: Record<SandboxNetwork, string> = {
    open: "Open, as the host reaches it",
    none: "None",
    proxy: "Through the recording proxy",
  };
  const PRESET_LABELS: Record<PermissionPreset, string> = {
    workspace: "Workspace — asks at the boundary",
    read_only: "Read-only — reads and browses, never acts",
    unrestricted: "Unrestricted — asks nothing, no sandbox",
  };
  const scopeLabel = $derived(topicId ? "this topic" : "the install");
  // The place, in the page's order of security requests, of the reading
  // shown now: an answer is shown only when it was asked for later, so an
  // older read or save that answers late never undoes a newer one
  // (stores/install-security.ts).
  let shownAsked = 0;
  function newer(asked: number): boolean {
    return asked > shownAsked;
  }
  // Show a reading asked for at `asked`, if it is newer than the one shown:
  // its effective checks always, and its own overrides in every control the
  // person has not edited since the last save, so a draft survives any
  // reading that arrives while it is being made. A shown reading ends any
  // earlier failure to read.
  function show(asked: number, value: SecuritySettingsResponse): void {
    if (!newer(asked)) return;
    shownAsked = asked;
    security = value;
    loadError = null;
    showControls(value);
  }
  function showControls(value: SecuritySettingsResponse): void {
    const own = value.overrides;
    if (!edited.has("sandbox_enabled")) sandbox = own.sandbox_enabled == null ? "inherit" : own.sandbox_enabled ? "on" : "off";
    if (!edited.has("sandbox_network")) network = own.sandbox_network ?? "inherit";
    if (!edited.has("require_approval")) {
      approvalMode = own.require_approval == null ? "inherit" : "own";
      approvals = own.require_approval ?? value.effective.require_approval;
    }
    if (!edited.has("access_gate")) access = own.access_gate ?? "inherit";
    if (!edited.has("permission_preset")) presetDefault = own.permission_preset ?? "inherit";
  }
  async function reload(): Promise<void> {
    const asked = securityRequestOrder();
    try {
      show(asked, await (topicId ? fetchTopicSecuritySettings(topicId) : fetchInstallSecuritySettings()));
    } catch (err) {
      // The failure is the newest thing known, so a reading asked for
      // before it that answers late cannot clear it.
      if (!newer(asked)) return;
      shownAsked = asked;
      loadError = err instanceof Error ? err.message : "Failed to load security settings.";
    }
  }
  // The install's checks saved anywhere on the page — the host sandbox
  // notice, or this panel's own install save — change what this panel
  // shows: the install's own reading, or a topic's effective checks beneath
  // it, read again. Subscribed on mount, not in an effect, so the state the
  // callback reads never re-runs the subscription; the value the store
  // already held when this mounted is no newer than the read below.
  onMount(() => {
    let subscribed = false;
    const unsubscribe = savedInstallSecurity.subscribe((saved) => {
      if (!subscribed || !saved) return;
      if (topicId) {
        if (newer(saved.asked)) void reload();
      } else show(saved.asked, saved.value);
    });
    subscribed = true;
    void reload();
    return unsubscribe;
  });
  async function save(): Promise<void> {
    busy = true; saveError = null; notice = "";
    const overrides: SaveSecuritySettingsRequest = {};
    if (edited.has("sandbox_enabled")) overrides.sandbox_enabled = sandbox === "inherit" ? null : sandbox === "on";
    if (edited.has("sandbox_network")) overrides.sandbox_network = network === "inherit" ? null : network as SandboxNetwork;
    if (edited.has("require_approval")) overrides.require_approval = approvalMode === "inherit" ? null : approvals;
    if (edited.has("permission_preset")) overrides.permission_preset = presetDefault === "inherit" ? null : presetDefault as PermissionPreset;
    if (!topicId && edited.has("access_gate")) overrides.access_gate = access === "inherit" ? null : access as AccessGateMode;
    try {
      const before = latestSecurityRequest();
      const value = await (topicId ? saveTopicSecuritySettings(topicId, overrides) : saveInstallSecuritySettings(overrides));
      // The edits are saved: every control now shows the newest reading.
      // An install save's answer is already shown through the page's store.
      // A topic save's answer is the newest state only when nothing else on
      // the page asked about security while it was on its way; otherwise a
      // change that request saw — the install's, beneath this topic — may
      // postdate the answer, so the topic's checks are read again.
      edited.clear();
      if (topicId) {
        if (latestSecurityRequest() === before) show(securityRequestOrder(), value);
        else await reload();
      }
      showControls(security!);
      await onSaved?.();
      notice = security!.relaxed.length ? "Saved. New turns use these settings." : `Saved. Every shipped check is in force for ${scopeLabel}.`;
    } catch (err) { saveError = err instanceof Error ? err.message : "Failed to save security settings."; }
    finally { busy = false; }
  }
</script>

<section aria-label="Security settings">
  <h2>Security checks</h2>
  <p>Every shipped check is on by default. Saved changes apply to the next turn without a restart. Relaxations are recorded in the audit trail.</p>
  {#if loadError}<p role="alert">{loadError}</p>{/if}
  {#if saveError}<p role="alert">{saveError}</p>{/if}
  {#if security}
    <div aria-label="Effective security checks">
      <p>New sessions start: {PRESET_LABELS[security.effective.permission_preset]}</p>
      <p>{labels.sandbox_enabled}{security.effective.sandbox_enabled && security.effective.permission_preset === "unrestricted" ? " for new sessions" : ""}: {security.effective.sandbox_enabled && security.effective.permission_preset !== "unrestricted" ? "On" : "Off"}</p>
      <p>Sandbox network: {NETWORK_LABELS[security.effective.sandbox_network]}</p>
      {#if security.effective.permission_preset === "workspace" && !security.effective.questions_skipped}
        <p>Configured approval rules: {security.effective.require_approval.map((entry) => typeof entry === "string" ? entry : entry.tool).join(", ") || "none"}</p>
      {:else}
        <p>Approval prompts for new sessions: none</p>
      {/if}
      <p>Access gate: {security.effective.access_gate}{topicId ? " (install setting)" : ""}</p>
      {#if security.effective.questions_skipped}<p>Questions: skipped (dangerously_skip_permissions)</p>{/if}
    </div>
    <div aria-label="Relaxed checks">
      {#each security.relaxed as entry (entry.check)}
        <p><strong>{CHECK_LABELS[entry.check]} — {relaxedBy(entry)}</strong><br />{entry.detail}</p>
      {:else}<p>Every shipped check is in force for {scopeLabel}.</p>{/each}
    </div>
    <form onsubmit={(event) => { event.preventDefault(); void save(); }}>
      <fieldset disabled={busy}>
        <label>{labels.permission_preset}
          <select aria-label={`Preset new sessions start under in ${scopeLabel}`} bind:value={presetDefault} onchange={() => edited.add("permission_preset")}>
            <option value="inherit">{topicId ? "Follow the install" : "Use shipped default (workspace)"}</option>
            {#each Object.entries(PRESET_LABELS) as [value, label] (value)}
              <option {value}>{label}</option>
            {/each}
          </select>
        </label>
        <label>{labels.sandbox_enabled}
          <select aria-label={`Sandbox for ${scopeLabel}`} bind:value={sandbox} onchange={() => edited.add("sandbox_enabled")}>
            <option value="inherit">{topicId ? "Follow the install" : "Use shipped default"}</option>
            <option value="on">On</option><option value="off">Off (relaxed)</option>
          </select>
        </label>
        <label>{labels.sandbox_network}
          <select aria-label={`Sandbox network for ${scopeLabel}`} bind:value={network} onchange={() => edited.add("sandbox_network")}>
            <option value="inherit">{topicId ? "Follow the install" : "Use shipped default"}</option>
            <option value="open">{NETWORK_LABELS.open}</option><option value="none">{NETWORK_LABELS.none}</option>
            {#if network === "proxy"}<option value="proxy">{NETWORK_LABELS.proxy}</option>{/if}
          </select>
        </label>
        <label>{labels.require_approval}
          <select aria-label={`Approval prompts for ${scopeLabel}`} bind:value={approvalMode} onchange={() => edited.add("require_approval")}>
            <option value="inherit">{topicId ? "Follow the install" : "Use shipped default"}</option>
            <option value="own">{topicId ? "This topic's own list" : "The install's own list"}</option>
          </select>
        </label>
        {#if approvalMode === "own"}
          <ApprovalToolPicker tools={security.available_tools} entries={approvals} onChange={(entries) => { approvals = entries; edited.add("require_approval"); }} />
        {/if}
        {#if !topicId}
          <label>{labels.access_gate}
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
  {:else if !loadError}<p>Loading…</p>{/if}
</section>

<RememberedAnswers {topicId} />

<style>
  section, fieldset { display: grid; gap: 1rem; }
  fieldset { border: 0; padding: 0; }
  label { display: grid; gap: 0.25rem; }
  select, button { color: var(--ink); background: var(--paper); border: 1px solid var(--rule); padding: 0.5rem; }
</style>
