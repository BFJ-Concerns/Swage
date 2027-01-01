<script lang="ts">
  import { securitySettingsLabels as labels } from "../../protocol/settings-labels";
  import { onMount } from "svelte";
  import { fetchInstallSecuritySettings, saveInstallSecuritySettings, fetchTopicSecuritySettings, saveTopicSecuritySettings } from "../../api/settings";
  import type { SecuritySettingsResponse } from "../../protocol/SecuritySettingsResponse";
  import type { SaveSecuritySettingsRequest } from "../../protocol/SaveSecuritySettingsRequest";
  import type { EffectiveSecurityChecks } from "../../protocol/EffectiveSecurityChecks";
  import { ApiError } from "../../api/error";
  import type { RequireApprovalEntry } from "../../protocol/RequireApprovalEntry";
  import type { AccessGateMode } from "../../protocol/AccessGateMode";
  import type { SandboxNetwork } from "../../protocol/SandboxNetwork";
  import type { PermissionPreset } from "../../protocol/PermissionPreset";
  import AskBeforeChanges from "../AskBeforeChanges.svelte";
  import { toolRuleChoices, type SettingsChoicesResponse } from "../../settings-choices";
  import ApprovalToolPicker from "./ApprovalToolPicker.svelte";
  import RememberedAnswers from "./RememberedAnswers.svelte";
  import WaitsForYesList from "./WaitsForYesList.svelte";
  import WayMeaning from "../WayMeaning.svelte";
  import WebsiteSignIn from "./WebsiteSignIn.svelte";
  import { CHECK_LABELS, relaxedBy, topicsWithOwnChecks, type TopicOwnChecks } from "../../security-settings";
  import { waitsUnder, waitsWords } from "../../waits-for-yes";
  import { ASK_BEFORE_CHANGES, OFFERED_WAYS, WAYS_OF_RUNNING, type PermissionChoice } from "../../ways-of-running";
  import { listTopics } from "../../api/topics";
  import { listed } from "../../utils/listed";
  import { latestSecurityRequest, savedInstallSecurity, securityRequestOrder } from "../../stores/install-security";

  let { topicId = null, settingsRevision = 0, choices, bundles, onSaved, onNavigate }: {
    topicId?: string | null;
    settingsRevision?: number;
    choices?: SettingsChoicesResponse | null;
    bundles?: Record<string, string[]>;
    onSaved?: () => void | Promise<void>;
    onNavigate?: (path: string) => void;
  } = $props();
  let security = $state<SecuritySettingsResponse | null>(null);
  const offeredTools = $derived(toolRuleChoices(choices)?.map(choice => choice.value));
  let sandbox = $state("inherit");
  let network = $state("inherit");
  let approvalMode = $state("inherit");
  let approvals = $state<RequireApprovalEntry[]>([]);
  // Keep the reading behind each draft even when another control refreshes.
  let approvalBaseline: RequireApprovalEntry[] = [];
  let typingTimeout = false;
  function approvalEdits(): RequireApprovalEntry[] {
    // Clearing a timeout can leave a detailed rule equivalent to the
    // original bare tool name. Keep the original representation.
    const originals = new Map(approvalBaseline.map(entry => [typeof entry === "string" ? entry : entry.tool, entry]));
    return approvals.map(entry => {
      if (typeof entry === "string" || entry.timeout != null || entry.timeout_policy != null) return entry;
      const original = originals.get(entry.tool);
      return typeof original === "string" ? original : entry;
    });
  }
  const reachBaseline: Record<ReachList, string[]> = { local_sockets: [], egress_hosts: [], browser_hosts: [] };
  let access = $state("inherit");
  let presetDefault = $state("inherit");
  let waitsMode = $state("inherit");
  let waitsBaseline: string[] = [];
  let waits = $state<string[]>([]);
  let asksBeforeChanges = $state(false);
  // Each list names what a sandboxed command or the browser may reach, one entry to a line;
  // its scope either follows the one beneath or keeps a list of its own.
  const REACH_LISTS = ["local_sockets", "egress_hosts", "browser_hosts"] as const;
  type ReachList = (typeof REACH_LISTS)[number];
  let reachMode = $state<Record<ReachList, string>>({ local_sockets: "inherit", egress_hosts: "inherit", browser_hosts: "inherit" });
  let reachLines = $state<Record<ReachList, string>>({ local_sockets: "", egress_hosts: "", browser_hosts: "" });
  let busy = $state(false);
  let loadError = $state<string | null>(null);
  let saveError = $state<{ message: string; outcome: "refused" | "failed" | "unanswered" } | null>(null);
  let notice = $state("");
  type Control = Exclude<keyof SaveSecuritySettingsRequest, "list_baseline">;
  // A refresh can show newer overrides beside a draft. Compare each
  // control with the value it showed when editing began.
  const edited = new Map<Control, string>();
  function beginEdit(field: Control): void {
    if (!edited.has(field)) edited.set(field, JSON.stringify(security?.overrides[field] ?? null));
  }
  // How agents run is one choice, though the scope's file keeps it as two.
  function beginChoiceEdit(): void {
    beginEdit("permission_preset");
    beginEdit("ask_before_changes");
  }
  const NETWORK_LABELS: Record<SandboxNetwork, string> = {
    open: "Open (same as this machine)",
    none: "None",
    proxy: "Recording proxy",
  };
  const approvalWords = (entry: RequireApprovalEntry) => typeof entry === "string" ? entry
    : [entry.tool, entry.timeout != null && `after ${entry.timeout} seconds`, entry.timeout_policy].filter(Boolean).join(", ");
  const approvalList = (entries: RequireApprovalEntry[]) => entries.map(approvalWords).join("; ") || "none";
  // The sandbox may be on and still confine no new session: a preset that
  // runs without one says so.
  function sandboxWords({ sandbox_enabled, permission_preset }: EffectiveSecurityChecks): string {
    if (!sandbox_enabled) return "Off";
    return permission_preset === "unrestricted" ? "Off for new sessions" : "On";
  }
  // The rules as sessions meet them: bundles opened, and no tool that is denied.
  const ASKED_ABOUT = "Tools sessions ask about";
  function askedWords(checks: EffectiveSecurityChecks, asked: RequireApprovalEntry[]): string {
    const newSessionsAsk = checks.permission_preset !== "unrestricted";
    return approvalList(asked) + (asked.length && !newSessionsAsk ? " (none in new sessions)" : "");
  }
  function questionsWords(checks: EffectiveSecurityChecks): string {
    if (!checks.questions_skipped) {
      return "asked (including model, voice, and provider confirmations)";
    }
    if (!checks.ask_before_changes) {
      return "skipped (dangerously_skip_permissions; includes model, voice, and provider confirmations)";
    }
    return checks.permission_preset === "unrestricted"
      ? "skipped where Ask me before it changes anything is off (new sessions still ask before changes and keep-change confirmations; No limits bypasses tool, folder, and site reviews)"
      : "skipped where Ask me before it changes anything is off (new sessions still ask)";
  }
  // Each check by its name here, and what a set of checks makes of it.
  const CHECK_WORDS: [string, (checks: EffectiveSecurityChecks, asked: RequireApprovalEntry[]) => string][] = [
    [labels.permission_preset, (checks) => WAYS_OF_RUNNING[checks.permission_preset].name],
    [ASK_BEFORE_CHANGES, (checks) => checks.ask_before_changes ? "On" : "Off"],
    [labels.sandbox_enabled, sandboxWords],
    [labels.sandbox_network, (checks) => NETWORK_LABELS[checks.sandbox_network]],
    [labels.local_sockets, (checks) => checks.local_sockets.join(", ") || "none"],
    [labels.egress_hosts, (checks) => checks.egress_hosts.join(", ") || "none"],
    [labels.browser_hosts, (checks) => checks.browser_hosts.join(", ") || "none"],
    [labels.environment_passthrough, (checks) => checks.environment_passthrough.join(", ") || "none"],
    [ASKED_ABOUT, askedWords],
    [labels.require_approval, (checks) => approvalList(checks.require_approval)],
    [labels.waits_for_yes, (checks) => checks.waits_for_yes.map(waitsWords).join("; ") || "nothing"],
    [labels.access_gate, (checks) => checks.access_gate],
    ["Questions", questionsWords],
  ];
  const askedAbout = $derived(security?.tools_asked_about ?? security?.effective.require_approval ?? []);
  // What the install's file holds otherwise than what is running.
  const waiting = $derived.by(() => {
    const [now, then] = [security?.effective, security?.after_restart];
    if (!now || !then) return [];
    const differing = CHECK_WORDS
      .map(([name, words]) => ({ name, now: words(now, askedAbout), then: words(then, then.tools_asked_about) }))
      .filter((check) => check.now !== check.then);
    // The rules say the same again where the tools they cover are told.
    return differing.some((check) => check.name === ASKED_ABOUT)
      ? differing.filter((check) => check.name !== labels.require_approval) : differing;
  });
  // The list of hosts does nothing under any other network.
  const proxied = $derived(security?.effective.sandbox_network === "proxy");
  const effectivePreset = $derived(security?.effective.permission_preset ?? "workspace");
  // What new sessions here start with once the menu's choice is saved. A
  // choice to follow the scope beneath shows what is in force until then.
  const chosen = $derived<PermissionChoice | null>(presetDefault === "inherit"
    ? inheritedChoice()
    : { preset: presetDefault as PermissionPreset, ask_before_changes: asksBeforeChanges });
  // The sandbox as it stands where the menu follows the scope beneath: on, as
  // shipped, for the install, and for a topic with a setting of its own,
  // until that is saved, what is in force.
  const inheritedSandbox = $derived(!topicId || (security?.effective.sandbox_enabled ?? true));
  const scopeLabel = $derived(topicId ? "this topic" : "this installation");
  /** What the menu's first choice gives: known for the install, and for a
   *  topic only while nothing of its own hides the install's. */
  function inheritedChoice(): PermissionChoice | null {
    if (!topicId) return { preset: "workspace", ask_before_changes: false };
    return security && !hasOwnChoice(security)
      ? { preset: effectivePreset, ask_before_changes: security.effective.ask_before_changes }
      : null;
  }
  function hasOwnChoice({ overrides }: SecuritySettingsResponse): boolean {
    return overrides.permission_preset != null || overrides.ask_before_changes != null;
  }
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
    changes(true);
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
      approvalBaseline = own.require_approval ?? value.effective.require_approval;
      approvals = approvalBaseline;
    }
    if (!edited.has("waits_for_yes")) {
      waitsMode = own.waits_for_yes == null ? "inherit" : "own";
      waitsBaseline = own.waits_for_yes ?? value.effective.waits_for_yes;
      waits = waitsBaseline;
    }
    for (const field of REACH_LISTS) {
      if (edited.has(field)) continue;
      reachMode[field] = own[field] == null ? "inherit" : "own";
      reachBaseline[field] = own[field] ?? value.effective[field];
      reachLines[field] = reachBaseline[field].join("\n");
    }
    if (!edited.has("access_gate")) access = own.access_gate ?? "inherit";
    if (!edited.has("permission_preset") && !edited.has("ask_before_changes")) {
      // Either may be set by itself in the scope's file; the controls then
      // show what the two come to.
      presetDefault = hasOwnChoice(value) ? value.effective.permission_preset : "inherit";
      asksBeforeChanges = value.effective.ask_before_changes;
    }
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
      topicsUnread = err instanceof Error ? err.message : "Could not list topics.";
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
    return unsubscribe;
  });
  // A topic's reading includes the tools and bundles in its own scope.
  // Keep the panel mounted so a new reading preserves controls being edited.
  $effect(() => {
    void settingsRevision;
    void reload();
    void readTopicsOwnChecks();
  });
  function changes(refreshing = false): SaveSecuritySettingsRequest {
    const overrides: SaveSecuritySettingsRequest = {};
    if (edited.has("sandbox_enabled")) overrides.sandbox_enabled = sandbox === "inherit" ? null : sandbox === "on";
    if (edited.has("sandbox_network")) overrides.sandbox_network = network === "inherit" ? null : network as SandboxNetwork;
    if (edited.has("require_approval")) {
      overrides.require_approval = approvalMode === "inherit" ? null : approvalEdits();
    }
    if (edited.has("waits_for_yes")) overrides.waits_for_yes = waitsMode === "inherit" ? null : waits;
    for (const field of REACH_LISTS) {
      if (!edited.has(field)) continue;
      overrides[field] = reachMode[field] === "inherit" ? null : reachLines[field].split("\n").map((line) => line.trim()).filter(Boolean);
    }
    const follows = presetDefault === "inherit";
    if (edited.has("permission_preset")) overrides.permission_preset = follows ? null : presetDefault as PermissionPreset;
    if (edited.has("ask_before_changes")) overrides.ask_before_changes = follows ? null : asksBeforeChanges;
    if (!topicId && edited.has("access_gate")) overrides.access_gate = access === "inherit" ? null : access as AccessGateMode;
    for (const [field, original] of edited) {
      if (JSON.stringify(overrides[field]) === original) {
        delete overrides[field];
        // A timeout being typed is taken only on change.
        if (!refreshing || field !== "require_approval" || !typingTimeout) edited.delete(field);
      }
    }
    if ("require_approval" in overrides) overrides.list_baseline = { require_approval: approvalBaseline };
    if ("waits_for_yes" in overrides) (overrides.list_baseline ??= {}).waits_for_yes = waitsBaseline;
    for (const field of REACH_LISTS) {
      if (field in overrides) (overrides.list_baseline ??= {})[field] = reachBaseline[field];
    }
    return overrides;
  }
  async function save(): Promise<void> {
    busy = true; saveError = null; notice = "";
    const overrides = changes();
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
      notice = security!.relaxed.length ? "Saved. New turns use these settings." : `Saved. All default checks are on for ${scopeLabel}.`;
    } catch (err) {
      const outcome = !(err instanceof ApiError) ? "unanswered" : err.status < 500 ? "refused" : "failed";
      saveError = { message: err instanceof Error ? err.message : "Swage did not answer.", outcome };
      // Without a refusal the save may have landed all the same.
      if (outcome !== "refused") await reload();
    }
    if (notice) {
      try { await onSaved?.(); }
      catch { notice += " Could not refresh other Settings pages; reload before editing them."; }
    }
    busy = false;
  }
</script>

{#snippet reachList(field: ReachList, hint: string, example: string)}
  <div class="setting" class:stacked={reachMode[field] === "own"}>
    <div class="setting-text"><label for={`security-${field}`}>{labels[field]}</label><small id={`security-${field}-hint`}>{hint}</small></div>
    <div class="setting-control stack">
      <select id={`security-${field}`} class="input" aria-label={`${labels[field]} for ${scopeLabel}`} aria-describedby={`security-${field}-hint`} bind:value={reachMode[field]} onchange={() => beginEdit(field)}>
        <option value="inherit">{topicId ? "Follow this installation" : "Use default (none)"}</option>
        <option value="own">{topicId ? "This topic's list" : "This installation's list"}</option>
      </select>
      {#if reachMode[field] === "own"}
        <textarea class="input mono" rows="3" spellcheck="false" aria-label={`${labels[field]}, one to a line`} aria-describedby={`security-${field}-hint`} placeholder={example} bind:value={reachLines[field]} oninput={() => beginEdit(field)}></textarea>
      {/if}
    </div>
  </div>
{/snippet}

<section class="settings-group" aria-label="Security settings">
  <div class="settings-group-head"><h2>In force now</h2></div>
  <p class="settings-group-lead">Default checks stay on unless relaxed here. Saved changes apply on the next turn without a restart. Relaxing a check is recorded in the audit trail.</p>
  {#if loadError}<p class="notice error" role="alert"><span>{loadError}</span></p>{/if}
  {#if loadError && security}<p class="setting-note">The settings below were loaded earlier and may be out of date.</p>{/if}
  {#if security}
    <div class="in-force" aria-label="Effective security checks">
      <p>{labels.permission_preset}: {WAYS_OF_RUNNING[effectivePreset].name}</p>
      <p>{labels.sandbox_enabled}{security.effective.sandbox_enabled && effectivePreset === "unrestricted" ? " for new sessions" : ""}: {security.effective.sandbox_enabled && effectivePreset !== "unrestricted" ? "On" : "Off"}</p>
      <p>Sandbox network: {NETWORK_LABELS[security.effective.sandbox_network]}</p>
      <p>{labels.local_sockets}: {security.effective.local_sockets.join(", ") || "none"}</p>
      {#if proxied}<p>{labels.egress_hosts}: {security.effective.egress_hosts.join(", ") || "none"}</p>{/if}
      <p>{labels.browser_hosts}: {security.effective.browser_hosts.join(", ") || "none"}</p>
      {#if security.effective.environment_passthrough.length}<p>{labels.environment_passthrough}: {security.effective.environment_passthrough.join(", ")}</p>{/if}
      {#if security.effective.ask_before_changes}
        <p>Approval prompts for new sessions: before each change (and acting or posting in your place; reading for you asks only if listed for approval under presets that review calls)</p>
      {:else if effectivePreset !== "unrestricted" && !security.effective.questions_skipped}
        <p>{ASKED_ABOUT}: {askedAbout.map((entry) => typeof entry === "string" ? entry : entry.tool).join(", ") || "none"} (acting or posting in your place always asks; reading for you asks only if listed above)</p>
      {:else}
        <p>Tools new sessions ask about: none (acting or posting in your place still asks each time; reading for you does not)</p>
      {/if}
      <p>{labels.waits_for_yes} in new sessions: {security.effective.questions_skipped && !security.effective.ask_before_changes ? "nothing" : waitsUnder(effectivePreset, security.effective.waits_for_yes).join("; ") || "nothing"}</p>
      <p>Access gate: {security.effective.access_gate}{topicId ? " (installation setting)" : ""}</p>
      {#if security.effective.questions_skipped}<p>Questions: {questionsWords(security.effective)}</p>{/if}
    </div>
    {#if waiting.length}
      <div class="notice warning" role="status" aria-label="Checks after a restart">
        <div>
          <strong>config.toml differs from the running settings.</strong> These take effect after a restart:
          <ul>{#each waiting as check (check.name)}<li>{check.name}: {check.then} (now {check.now})</li>{/each}</ul>
        </div>
      </div>
    {/if}
    <div class="relaxed" aria-label="Relaxed checks">
      {#each security.relaxed as entry (entry.check)}
        <p class="notice warning"><span><strong>{CHECK_LABELS[entry.check]} — {relaxedBy(entry)}</strong><br />{entry.detail}</span></p>
      {:else}<p class="notice success"><span>All default checks are on for {scopeLabel}.</span></p>{/each}
      {#each topicsOwnChecks as topic (topic.id)}
        <p class="notice warning">
          <span>
            {#if topic.unread}
              Could not load security overrides for <strong>{topic.name}</strong>: {topic.unread}
            {:else}
              <strong>{topic.name}</strong> relaxes {listed(topic.relaxed.map((check) => CHECK_LABELS[check]))}.
            {/if}
            <a href={topicSecurityPath(topic)} onclick={follow}>Open {topic.name}’s Security settings</a>
          </span>
        </p>
      {/each}
      {#if topicsUnread}
        <p class="notice warning"><span>Could not check topic security overrides: {topicsUnread}</span></p>
      {/if}
    </div>
    <form onsubmit={(event) => { event.preventDefault(); void save(); }}>
      <fieldset disabled={busy}>
        <div class="settings-group-head"><h2>Change the checks</h2></div>
        {#if waiting.length}<p class="settings-group-lead">These controls show what is in config.toml. Saving a changed setting applies it now and updates the file; unchanged settings wait for a restart.</p>{/if}
        <div class="setting stacked">
          <label class="setting-text" for="security-preset">{labels.permission_preset}</label>
          <div class="setting-control stack">
            <select id="security-preset" class="input" aria-label={`${labels.permission_preset} in ${scopeLabel}`} aria-describedby="security-preset-meaning" bind:value={presetDefault} onchange={() => beginChoiceEdit()}>
              <option value="inherit">{topicId ? "Follow this installation" : `Use default (${WAYS_OF_RUNNING.workspace.name})`}</option>
              {#each OFFERED_WAYS as way (way)}
                <option value={way}>{WAYS_OF_RUNNING[way].name}</option>
              {/each}
            </select>
            {#if chosen}<WayMeaning id="security-preset-meaning" choice={chosen} sandboxEnabled={sandbox === "inherit" ? inheritedSandbox : sandbox === "on"} questionsSkipped={security.effective.questions_skipped} />{/if}
            {#if presetDefault !== "inherit"}
              <AskBeforeChanges
                checked={asksBeforeChanges}
                disabled={busy}
                onChoose={(checked) => { asksBeforeChanges = checked; beginChoiceEdit(); }}
              />
            {/if}
          </div>
        </div>
        <div class="setting">
          <label class="setting-text" for="security-sandbox">{labels.sandbox_enabled}</label>
          <div class="setting-control">
            <select id="security-sandbox" class="input" aria-label={`Sandbox for ${scopeLabel}`} bind:value={sandbox} onchange={() => beginEdit("sandbox_enabled")}>
              <option value="inherit">{topicId ? "Follow this installation" : "Use default"}</option>
              <option value="on">On</option><option value="off">Off (relaxed)</option>
            </select>
          </div>
        </div>
        <div class="setting">
          <label class="setting-text" for="security-network">{labels.sandbox_network}</label>
          <div class="setting-control">
            <select id="security-network" class="input" aria-label={`Sandbox network for ${scopeLabel}`} bind:value={network} onchange={() => beginEdit("sandbox_network")}>
              <option value="inherit">{topicId ? "Follow this installation" : "Use default"}</option>
              <option value="open">{NETWORK_LABELS.open}</option><option value="none">{NETWORK_LABELS.none}</option>
              {#if network === "proxy"}<option value="proxy">{NETWORK_LABELS.proxy}</option>{/if}
            </select>
          </div>
        </div>
        {@render reachList("local_sockets", "Local sockets or socket folders sandboxed commands may connect to (such as Docker or a database), one per line. Services listening on these sockets run outside the sandbox and can act as you.", "/run/docker.sock")}
        {#if proxied}
          {@render reachList("egress_hosts", `Hosts commands may reach through the recording proxy without approval, one per line. *.example.org matches example.org and its subdomains. In sessions that review "${labels.waits_for_yes}", if a host is also on that list, the proxy refuses it until the run has prior permission (an agent can ask by naming the site in its needs).`, "*.example.org")}
        {/if}
        {@render reachList("browser_hosts", `Sites the browser and page-fetch tools can open without asking (including local and LAN hosts), one per line. Enter the full hostname without https:// or *. If a site is also on the "${labels.waits_for_yes}" list, Swage asks first in sessions that review that list.`, "wiki.example.org")}
        <div class="setting" class:stacked={approvalMode === "own"}>
          <label class="setting-text" for="security-approvals">{labels.require_approval}</label>
          <div class="setting-control stack">
            <select id="security-approvals" class="input" aria-label={`Approval prompts for ${scopeLabel}`} bind:value={approvalMode} onchange={() => beginEdit("require_approval")}>
              <option value="inherit">{topicId ? "Follow this installation" : "Use default"}</option>
              <option value="own">{topicId ? "This topic's list" : "This installation's list"}</option>
            </select>
            {#if approvalMode === "own"}
              <ApprovalToolPicker tools={offeredTools ?? security.available_tools} bundles={Object.keys(bundles ?? {})} entries={approvals} onTyping={(typing) => { typingTimeout = typing; if (typing) beginEdit("require_approval"); }} onChange={(entries) => { approvals = entries; beginEdit("require_approval"); }} />
            {/if}
          </div>
        </div>
        <div class="setting" class:stacked={waitsMode === "own"}>
          <div class="setting-text">
            <label for="security-waits">{labels.waits_for_yes}</label>
            <small>Under No limits, or when questions are skipped with {ASK_BEFORE_CHANGES} off, agents skip this list. With an open network or without a sandbox, commands can reach listed websites without asking.</small>
          </div>
          <div class="setting-control stack">
            <select id="security-waits" class="input" aria-label={`${labels.waits_for_yes} for ${scopeLabel}`} bind:value={waitsMode} onchange={() => beginEdit("waits_for_yes")}>
              <option value="inherit">{topicId ? "Follow this installation" : "Use default"}</option>
              <option value="own">{topicId ? "This topic's list" : "This installation's list"}</option>
            </select>
            {#if waitsMode === "own"}
              <WaitsForYesList entries={waits} onChange={(entries) => { waits = entries; beginEdit("waits_for_yes"); }} />
            {/if}
          </div>
        </div>
        {#if !topicId}
          <div class="setting">
            <label class="setting-text" for="security-access">{labels.access_gate}</label>
            <div class="setting-control">
              <select id="security-access" class="input" aria-label="Access gate for this installation" bind:value={access} onchange={() => beginEdit("access_gate")}>
                <option value="inherit">Use default</option><option value="token">Require token</option>
                <option value="warn">Warn (relaxed)</option><option value="off">Off (relaxed)</option>
              </select>
            </div>
          </div>
        {/if}
        <button type="submit" class="btn primary reactive">{busy ? "Saving…" : "Save security settings"}</button>
        {#if saveError}
          <p class="notice error" role="alert"><span>
            {#if saveError.outcome === "refused"}Not saved. Current checks are unchanged, and your edits are still in the form.
            {:else}
              {saveError.outcome === "failed" ? "Save failed." : "Could not confirm whether this saved."}
              {loadError ? "Could not reload running settings." : "See \"In force now\" above for the running settings."}
            {/if}
            <br />{saveError.message}
          </span></p>
        {/if}
      </fieldset>
    </form>
    {#if notice}<p class="notice success" role="status"><span>{notice}</span></p>{/if}
  {:else if !loadError}<p class="settings-empty" role="status">Loading…</p>{/if}
</section>

<RememberedAnswers {topicId} />
{#if !topicId}<WebsiteSignIn {onNavigate} />{/if}

<style>
  .in-force {
    display: grid;
    gap: 0.3rem;
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  ul {
    margin: var(--space-1) 0 0;
    padding-left: var(--space-5);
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
