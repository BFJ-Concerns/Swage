<script lang="ts">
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

  let { topicId = null, onSaved }: { topicId?: string | null; onSaved?: () => void | Promise<void> } = $props();
  let security = $state<SecuritySettingsResponse | null>(null);
  let sandbox = $state("inherit");
  let network = $state("inherit");
  let approvalMode = $state("inherit");
  let approvals = $state<RequireApprovalEntry[]>([]);
  let access = $state("inherit");
  let presetDefault = $state("inherit");
  let busy = $state(false);
  let error = $state<string | null>(null);
  let notice = $state("");
  const edited = new Set<keyof SaveSecuritySettingsRequest>();
  const NETWORK_LABELS: Record<SandboxNetwork, string> = {
    open: "Open, as the host reaches it",
    none: "None",
    proxy: "Through the recording proxy",
  };
  const PRESET_LABELS: Record<PermissionPreset, string> = {
    workspace: "Workspace — asks only at the boundary, sandboxed",
    read_only: "Read-only — reads and browses, never acts",
    unrestricted: "Unrestricted — asks nothing, no sandbox",
  };
  const scopeLabel = $derived(topicId ? "this topic" : "the install");
  function loaded(value: SecuritySettingsResponse): void {
    edited.clear();
    security = value;
    const own = value.overrides;
    sandbox = own.sandbox_enabled == null ? "inherit" : own.sandbox_enabled ? "on" : "off";
    network = own.sandbox_network ?? "inherit";
    approvalMode = own.require_approval == null ? "inherit" : "own";
    approvals = own.require_approval ?? value.effective.require_approval;
    access = own.access_gate ?? "inherit";
    presetDefault = own.permission_preset ?? "inherit";
  }
  onMount(async () => {
    try { loaded(await (topicId ? fetchTopicSecuritySettings(topicId) : fetchInstallSecuritySettings())); }
    catch (err) { error = err instanceof Error ? err.message : "Failed to load security settings."; }
  });
  async function save(): Promise<void> {
    busy = true; error = null; notice = "";
    const overrides: SaveSecuritySettingsRequest = {};
    if (edited.has("sandbox_enabled")) overrides.sandbox_enabled = sandbox === "inherit" ? null : sandbox === "on";
    if (edited.has("sandbox_network")) overrides.sandbox_network = network === "inherit" ? null : network as SandboxNetwork;
    if (edited.has("require_approval")) overrides.require_approval = approvalMode === "inherit" ? null : approvals;
    if (edited.has("permission_preset")) overrides.permission_preset = presetDefault === "inherit" ? null : presetDefault as PermissionPreset;
    if (!topicId && edited.has("access_gate")) overrides.access_gate = access === "inherit" ? null : access as AccessGateMode;
    try {
      loaded(await (topicId ? saveTopicSecuritySettings(topicId, overrides) : saveInstallSecuritySettings(overrides)));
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
      <p>New sessions start: {PRESET_LABELS[security.effective.permission_preset]}</p>
      <p>Sandbox: {security.effective.sandbox_enabled ? "On" : "Off"}</p>
      <p>Sandbox network: {NETWORK_LABELS[security.effective.sandbox_network]}</p>
      <p>Approval prompts: {security.effective.require_approval.map((entry) => typeof entry === "string" ? entry : entry.tool).join(", ") || "none"}</p>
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
        <label>Preset new sessions start under
          <select aria-label={`Preset new sessions start under in ${scopeLabel}`} bind:value={presetDefault} onchange={() => edited.add("permission_preset")}>
            <option value="inherit">{topicId ? "Follow the install" : "Use shipped default (workspace)"}</option>
            {#each Object.entries(PRESET_LABELS) as [value, label] (value)}
              <option {value}>{label}</option>
            {/each}
          </select>
        </label>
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
