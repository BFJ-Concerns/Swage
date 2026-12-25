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
  import StoredSecretProblems from "./StoredSecretProblems.svelte";
  import WaitsForYesList from "./WaitsForYesList.svelte";
  import WebsitePasswords from "./WebsitePasswords.svelte";
  import { CHECK_LABELS, relaxedBy, topicsWithOwnChecks, type TopicOwnChecks } from "../../security-settings";
  import { waitsUnder } from "../../waits-for-yes";
  import { listTopics } from "../../api/topics";
  import { listed } from "../../utils/listed";
  import { latestSecurityRequest, savedInstallSecurity, securityRequestOrder } from "../../stores/install-security";

  let { topicId = null, onSaved, onNavigate }: {
    topicId?: string | null;
    onSaved?: () => void | Promise<void>;
    onNavigate?: (path: string) => void;
  } = $props();
  let security = $state<SecuritySettingsResponse | null>(null);
  let sandbox = $state("inherit");
  let network = $state("inherit");
  let approvalMode = $state("inherit");
  let approvals = $state<RequireApprovalEntry[]>([]);
  let access = $state("inherit");
  let presetDefault = $state("inherit");
  let waitsMode = $state("inherit");
  let waits = $state<string[]>([]);
  // Each list names what a sandboxed command may reach, one entry to a line;
  // its scope either follows the one beneath or keeps a list of its own.
  type ReachList = "local_sockets" | "egress_hosts";
  let reachMode = $state<Record<ReachList, string>>({ local_sockets: "inherit", egress_hosts: "inherit" });
  let reachLines = $state<Record<ReachList, string>>({ local_sockets: "", egress_hosts: "" });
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
    takes_what_it_needs: "Gets what it needs — asks only for what is on the list",
    unrestricted_but_asks: "No limits — asks only for what is on the list",
    unrestricted: "Unrestricted — asks nothing, no sandbox",
  };
  const OFFERED: PermissionPreset[] = ["workspace", "read_only", "unrestricted"];
  // The list of hosts does nothing under any other network.
  const proxied = $derived(security?.effective.sandbox_network === "proxy");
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
    if (!edited.has("waits_for_yes")) {
      waitsMode = own.waits_for_yes == null ? "inherit" : "own";
      waits = own.waits_for_yes ?? value.effective.waits_for_yes;
    }
    for (const field of ["local_sockets", "egress_hosts"] as const) {
      if (edited.has(field)) continue;
      reachMode[field] = own[field] == null ? "inherit" : "own";
      reachLines[field] = (own[field] ?? value.effective[field]).join("\n");
    }
    if (!edited.has("access_gate")) access = own.access_gate ?? "inherit";
    if (!edited.has("permission_preset")) presetDefault = own.permission_preset ?? "inherit";
  }
  // On the install's page, the topics that relax a check of their own: the
  // install's checks can all be in force while a topic's are not, and the
  // page that says the first must say the second beside it.
  let topicsOwnChecks = $state<TopicOwnChecks[]>([]);
  let topicsUnread = $state<string | null>(null);
  let topicsAsked = 0;
  async function readTopicsOwnChecks(): Promise<void> {
    if (topicId) return;
    const asked = ++topicsAsked;
    try {
      const own = topicsWithOwnChecks(await listTopics());
      if (asked !== topicsAsked) return;
      topicsOwnChecks = own;
      topicsUnread = null;
    } catch (err) {
      if (asked !== topicsAsked) return;
      topicsOwnChecks = [];
      topicsUnread = err instanceof Error ? err.message : "The topics could not be listed.";
    }
  }
  function topicSecurityPath(topic: TopicOwnChecks): string {
    return `/settings/topic/${encodeURIComponent(topic.slug)}/security`;
  }
  function follow(event: MouseEvent): void {
    if (!onNavigate || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey || event.button !== 0) return;
    const path = (event.currentTarget as HTMLAnchorElement).getAttribute("href");
    if (path) {
      event.preventDefault();
      onNavigate(path);
    }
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
    void readTopicsOwnChecks();
    return unsubscribe;
  });
  async function save(): Promise<void> {
    busy = true; saveError = null; notice = "";
    const overrides: SaveSecuritySettingsRequest = {};
    if (edited.has("sandbox_enabled")) overrides.sandbox_enabled = sandbox === "inherit" ? null : sandbox === "on";
    if (edited.has("sandbox_network")) overrides.sandbox_network = network === "inherit" ? null : network as SandboxNetwork;
    if (edited.has("require_approval")) overrides.require_approval = approvalMode === "inherit" ? null : approvals;
    if (edited.has("waits_for_yes")) overrides.waits_for_yes = waitsMode === "inherit" ? null : waits;
    for (const field of ["local_sockets", "egress_hosts"] as const) {
      if (edited.has(field)) overrides[field] = reachMode[field] === "inherit" ? null : reachLines[field].split("\n").map((line) => line.trim()).filter(Boolean);
    }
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

{#snippet reachList(field: ReachList, hint: string, example: string)}
  <div class="setting" class:stacked={reachMode[field] === "own"}>
    <div class="setting-text"><label for={`security-${field}`}>{labels[field]}</label><small id={`security-${field}-hint`}>{hint}</small></div>
    <div class="setting-control stack">
      <select id={`security-${field}`} class="input" aria-label={`${labels[field]} for ${scopeLabel}`} aria-describedby={`security-${field}-hint`} bind:value={reachMode[field]} onchange={() => edited.add(field)}>
        <option value="inherit">{topicId ? "Follow the install" : "Use shipped default (none)"}</option>
        <option value="own">{topicId ? "This topic's own list" : "The install's own list"}</option>
      </select>
      {#if reachMode[field] === "own"}
        <textarea class="input mono" rows="3" spellcheck="false" aria-label={`${labels[field]}, one to a line`} aria-describedby={`security-${field}-hint`} placeholder={example} bind:value={reachLines[field]} oninput={() => edited.add(field)}></textarea>
      {/if}
    </div>
  </div>
{/snippet}

<section class="settings-group" aria-label="Security settings">
  <div class="settings-group-head"><h2>In force now</h2></div>
  <p class="settings-group-lead">Every check Swage ships with is on unless it is relaxed here. A saved change applies from the next turn, with no restart, and relaxing a check is recorded in the audit trail.</p>
  {#if loadError}<p class="notice error" role="alert"><span>{loadError}</span></p>{/if}
  {#if saveError}<p class="notice error" role="alert"><span>{saveError}</span></p>{/if}
  {#if security}
    <div class="in-force" aria-label="Effective security checks">
      <p>New sessions start: {PRESET_LABELS[security.effective.permission_preset]}</p>
      <p>{labels.sandbox_enabled}{security.effective.sandbox_enabled && security.effective.permission_preset === "unrestricted" ? " for new sessions" : ""}: {security.effective.sandbox_enabled && security.effective.permission_preset !== "unrestricted" ? "On" : "Off"}</p>
      <p>Sandbox network: {NETWORK_LABELS[security.effective.sandbox_network]}</p>
      <p>{labels.local_sockets}: {security.effective.local_sockets.join(", ") || "none"}</p>
      {#if proxied}<p>{labels.egress_hosts}: {security.effective.egress_hosts.join(", ") || "none"}</p>{/if}
      {#if security.effective.environment_passthrough.length}<p>{labels.environment_passthrough}: {security.effective.environment_passthrough.join(", ")}</p>{/if}
      {#if security.effective.permission_preset === "workspace" && !security.effective.questions_skipped}
        <p>Configured approval rules: {security.effective.require_approval.map((entry) => typeof entry === "string" ? entry : entry.tool).join(", ") || "none"}</p>
      {:else}
        <p>Tools new sessions ask about: none</p>
      {/if}
      <p>{labels.waits_for_yes} in new sessions: {security.effective.questions_skipped ? "nothing" : waitsUnder(security.effective.permission_preset, security.effective.waits_for_yes).join("; ")}</p>
      <p>Access gate: {security.effective.access_gate}{topicId ? " (install setting)" : ""}</p>
      {#if security.effective.questions_skipped}<p>Questions: skipped (dangerously_skip_permissions)</p>{/if}
    </div>
    <div class="relaxed" aria-label="Relaxed checks">
      {#each security.relaxed as entry (entry.check)}
        <p class="notice warning"><span><strong>{CHECK_LABELS[entry.check]} — {relaxedBy(entry)}</strong><br />{entry.detail}</span></p>
      {:else}<p class="notice success"><span>Every shipped check is in force for {scopeLabel}.</span></p>{/each}
      {#each topicsOwnChecks as topic (topic.id)}
        <p class="notice warning">
          <span>
            {#if topic.unread}
              Whether the topic <strong>{topic.name}</strong> relaxes a check of its own could not be read: {topic.unread}
            {:else}
              The topic <strong>{topic.name}</strong> relaxes {topic.relaxed.length === 1 ? "a check" : "checks"} of its own: {listed(topic.relaxed.map((check) => CHECK_LABELS[check]))}.
            {/if}
            <a href={topicSecurityPath(topic)} onclick={follow}>Open {topic.name}’s Security settings</a>
          </span>
        </p>
      {/each}
      {#if topicsUnread}
        <p class="notice warning"><span>Whether a topic relaxes a check of its own could not be read: {topicsUnread}</span></p>
      {/if}
    </div>
    <form onsubmit={(event) => { event.preventDefault(); void save(); }}>
      <fieldset disabled={busy}>
        <div class="settings-group-head"><h2>Change the checks</h2></div>
        <div class="setting">
          <label class="setting-text" for="security-preset">{labels.permission_preset}</label>
          <div class="setting-control">
            <select id="security-preset" class="input" aria-label={`Preset new sessions start under in ${scopeLabel}`} bind:value={presetDefault} onchange={() => edited.add("permission_preset")}>
              <option value="inherit">{topicId ? "Follow the install" : "Use shipped default (workspace)"}</option>
              {#each Object.keys(PRESET_LABELS) as PermissionPreset[] as value (value)}
                {#if OFFERED.includes(value) || value === presetDefault}
                  <option {value}>{PRESET_LABELS[value]}</option>
                {/if}
              {/each}
            </select>
          </div>
        </div>
        <div class="setting">
          <label class="setting-text" for="security-sandbox">{labels.sandbox_enabled}</label>
          <div class="setting-control">
            <select id="security-sandbox" class="input" aria-label={`Sandbox for ${scopeLabel}`} bind:value={sandbox} onchange={() => edited.add("sandbox_enabled")}>
              <option value="inherit">{topicId ? "Follow the install" : "Use shipped default"}</option>
              <option value="on">On</option><option value="off">Off (relaxed)</option>
            </select>
          </div>
        </div>
        <div class="setting">
          <label class="setting-text" for="security-network">{labels.sandbox_network}</label>
          <div class="setting-control">
            <select id="security-network" class="input" aria-label={`Sandbox network for ${scopeLabel}`} bind:value={network} onchange={() => edited.add("sandbox_network")}>
              <option value="inherit">{topicId ? "Follow the install" : "Use shipped default"}</option>
              <option value="open">{NETWORK_LABELS.open}</option><option value="none">{NETWORK_LABELS.none}</option>
              {#if network === "proxy"}<option value="proxy">{NETWORK_LABELS.proxy}</option>{/if}
            </select>
          </div>
        </div>
        {@render reachList("local_sockets", "Services on this machine a sandboxed command may connect to, such as Docker or a database: the path of a socket, or of a folder of them, one to a line. Whatever listens on one runs outside the sandbox and can act as you.", "/run/docker.sock")}
        {#if proxied}
          {@render reachList("egress_hosts", "Hosts a command reaches through the recording proxy without the request being judged first, one to a line. *.example.org covers example.org and every name under it.", "*.example.org")}
        {/if}
        <div class="setting" class:stacked={approvalMode === "own"}>
          <label class="setting-text" for="security-approvals">{labels.require_approval}</label>
          <div class="setting-control stack">
            <select id="security-approvals" class="input" aria-label={`Approval prompts for ${scopeLabel}`} bind:value={approvalMode} onchange={() => edited.add("require_approval")}>
              <option value="inherit">{topicId ? "Follow the install" : "Use shipped default"}</option>
              <option value="own">{topicId ? "This topic's own list" : "The install's own list"}</option>
            </select>
            {#if approvalMode === "own"}
              <ApprovalToolPicker tools={security.available_tools} entries={approvals} onChange={(entries) => { approvals = entries; edited.add("require_approval"); }} />
            {/if}
          </div>
        </div>
        <div class="setting" class:stacked={waitsMode === "own"}>
          <label class="setting-text" for="security-waits">{labels.waits_for_yes}</label>
          <div class="setting-control stack">
            <select id="security-waits" class="input" aria-label={`What waits for your yes in ${scopeLabel}`} bind:value={waitsMode} onchange={() => edited.add("waits_for_yes")}>
              <option value="inherit">{topicId ? "Follow the install" : "Use shipped default"}</option>
              <option value="own">{topicId ? "This topic's own list" : "The install's own list"}</option>
            </select>
            {#if waitsMode === "own"}
              <WaitsForYesList entries={waits} onChange={(entries) => { waits = entries; edited.add("waits_for_yes"); }} />
            {/if}
          </div>
        </div>
        {#if !topicId}
          <div class="setting">
            <label class="setting-text" for="security-access">{labels.access_gate}</label>
            <div class="setting-control">
              <select id="security-access" class="input" aria-label="Access gate for the install" bind:value={access} onchange={() => edited.add("access_gate")}>
                <option value="inherit">Use shipped default</option><option value="token">Require token</option>
                <option value="warn">Warn (relaxed)</option><option value="off">Off (relaxed)</option>
              </select>
            </div>
          </div>
        {/if}
        <button type="submit" class="btn primary reactive">{busy ? "Saving…" : "Save security settings"}</button>
      </fieldset>
    </form>
    {#if notice}<p class="notice success" role="status"><span>{notice}</span></p>{/if}
  {:else if !loadError}<p class="settings-empty" role="status">Loading…</p>{/if}
</section>

<RememberedAnswers {topicId} />
{#if !topicId}<StoredSecretProblems /><WebsitePasswords />{/if}

<style>
  .in-force {
    display: grid;
    gap: 0.3rem;
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .relaxed {
    display: grid;
    gap: var(--space-2);
    margin: var(--space-3) 0 var(--space-5);
  }

  fieldset {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    border: 0;
  }

  textarea.input {
    resize: vertical;
  }

  fieldset > .btn {
    justify-self: start;
    margin-top: var(--space-4);
  }
</style>
