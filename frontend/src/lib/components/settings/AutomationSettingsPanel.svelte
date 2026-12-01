<script module lang="ts">
  /** A field whose value the Settings page refuses to send. */
  export type RefusedField = "archive_after_days" | "max_delegation_depth" | "curator_idle_minutes" | "search" | "search_provider" | "generation_presets" | "context_assembly" | "context_timeout" | "context_budget" | "hitl_timeout";
  /** The longest archive delay the gateway takes, in days (`MAX_ARCHIVE_AFTER_DAYS`). */
  export const MAX_ARCHIVE_AFTER_DAYS = 3650;
  /** The longest idle wait before memory curation the gateway takes, in minutes (`MAX_CURATOR_IDLE_MINUTES`). */
  export const MAX_CURATOR_IDLE_MINUTES = 10_080;
  /** The search backends the gateway's web search implements (`SUPPORTED_SEARCH_PROVIDERS`). */
  export const SUPPORTED_SEARCH_PROVIDERS: readonly string[] = ["searxng"];
</script>

<script lang="ts">
  import { SETTINGS_LABELS } from "../../settings-labels";
  import type { SettingsResponse } from "../../types";
  // bundlesDraft is Tool bundles text that does not parse: the page holds it
  // so its save state counts it, and the editor shows it until it parses.
  interface Props { refusals?: Partial<Record<RefusedField, string>>; settings: SettingsResponse; bundlesDraft?: string | null; onNavigate?: (path: string) => void; }
  let { refusals = {}, settings = $bindable(), bundlesDraft = $bindable(null), onNavigate }: Props = $props();
  const BUNDLES_SHAPE_MESSAGE = "Tool bundles must be a JSON object of string arrays.";
  const id = $props.id();
  const bundlesError = $derived(bundlesDraft == null ? null : describeBundlesError(bundlesDraft));
  function changed(): void { settings = { ...settings }; }
  function lines(values: string[]): string { return values.join("\n"); }
  function parseLines(value: string): string[] { return value.split("\n").map((line) => line.trim()).filter(Boolean); }
  function parseBundles(value: string): Record<string, string[]> {
    const parsed = JSON.parse(value) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) throw new Error(BUNDLES_SHAPE_MESSAGE);
    const bundles: Record<string, string[]> = {};
    for (const [name, tools] of Object.entries(parsed)) { if (!Array.isArray(tools) || tools.some((tool) => typeof tool !== "string")) throw new Error(BUNDLES_SHAPE_MESSAGE); bundles[name] = tools; }
    return bundles;
  }
  // A bundles draft reaches the settings only once it parses; until then the
  // editor keeps it and says where it fails.
  function updateBundles(value: string): void {
    try {
      settings.tool_permissions.bundles = parseBundles(value); bundlesDraft = null; changed();
    } catch {
      bundlesDraft = value;
    }
  }
  function describeBundlesError(value: string): string | null {
    try {
      parseBundles(value);
      return null;
    } catch (error) {
      const message = error instanceof Error ? error.message : "";
      const location = message.match(/line (\d+) column (\d+)/);
      const position = message.match(/position (\d+)/);
      let suffix = "";
      if (location) {
        suffix = ` at line ${location[1]}, column ${location[2]}`;
      } else if (position || !value.trim()) {
        const prefix = value.slice(0, position ? Number(position[1]) : value.length);
        const lines = prefix.split("\n");
        suffix = ` at line ${lines.length}, column ${lines.at(-1)!.length + 1}`;
      }
      return error instanceof SyntaxError
        ? `Tool bundles: invalid JSON${suffix}. Use an object mapping bundle names to arrays of tool names.`
        : `Tool bundles: ${message || "Use an object mapping bundle names to arrays of tool names."}`;
    }
  }
</script>

<div class="field"><div class="key">{SETTINGS_LABELS["judge.model"]}<small>The model that answers for a request an unattended session's grants do not cover — a file outside its granted locations — allowing or refusing it with a reason. Name a model from the catalogue; leave empty for no judge, and such requests are refused.</small></div><div class="val"><input type="text" class="text" aria-label={SETTINGS_LABELS["judge.model"]} bind:value={settings.judge.model} oninput={changed} placeholder="none"/></div></div>
<div class="field"><div class="key">{SETTINGS_LABELS["attachments.accepted_schemes"]}<small>Allowed URI schemes, one per line without a colon. Defaults: https and data. Saved changes apply to new turns; provider restrictions still apply.</small></div><div class="val"><textarea class="text" rows="3" aria-label="Accepted image reference schemes" value={lines(settings.attachments.accepted_schemes)} oninput={(event) => { settings.attachments.accepted_schemes = parseLines(event.currentTarget.value); changed(); }}></textarea></div></div>
<div class="field"><div class="key">{SETTINGS_LABELS["memory.curator_idle_minutes"]}<small>Minutes a conversation you are in must have been idle before the curator reads what was said into your memory.</small></div><div class="val"><input type="number" class="text small" aria-label="Curate memory after idle minutes" aria-invalid={refusals.curator_idle_minutes ? "true" : undefined} aria-describedby={refusals.curator_idle_minutes ? `${id}-curator-error` : undefined} bind:value={settings.memory.curator_idle_minutes} oninput={changed} min="1" max={MAX_CURATOR_IDLE_MINUTES} step="1" placeholder="10"/>{#if refusals.curator_idle_minutes}<small id={`${id}-curator-error`} role="alert">{refusals.curator_idle_minutes}</small>{/if}</div></div>
<div class="field"><div class="key">Delegation depth<small>Maximum child levels in a delegation chain, including cycles. Changes apply to new chains.</small></div><div class="val"><input type="number" class="text small" aria-label="Maximum delegation depth" aria-invalid={refusals.max_delegation_depth ? "true" : undefined} aria-describedby={refusals.max_delegation_depth ? `${id}-depth-error` : undefined} bind:value={settings.sessions.max_delegation_depth} oninput={changed} min="1" step="1" placeholder="4"/>{#if refusals.max_delegation_depth}<small id={`${id}-depth-error`} role="alert">{refusals.max_delegation_depth}</small>{/if}</div></div>
<div class="field"><div class="key">{SETTINGS_LABELS["sessions.archive_after_days"]}<small id="archive-delay-hint">From 1 to {MAX_ARCHIVE_AFTER_DAYS} days. Days without a user or assistant message before a session leaves the recent list. Only a session with a turn executing stays; the next turn on an archived session brings it back, and nothing is cancelled.</small></div><div class="val"><input type="number" class="text small" aria-label="Archive sessions after days" aria-invalid={refusals.archive_after_days ? "true" : undefined} aria-describedby={refusals.archive_after_days ? "archive-delay-hint archive-delay-error" : "archive-delay-hint"} bind:value={settings.sessions.archive_after_days} oninput={changed} min="1" max={MAX_ARCHIVE_AFTER_DAYS} step="1" placeholder="7"/>{#if refusals.archive_after_days}<small id="archive-delay-error" role="alert">{refusals.archive_after_days}</small>{/if}</div></div>
<div class="field"><div class="key">{SETTINGS_LABELS["tool_runtime.search"]}<small>Enable SearxNG search and choose its endpoint. Saved changes apply to new turns.</small></div><div class="val val-stack">
  <label><input type="checkbox" aria-label="Enable web search" checked={settings.tool_runtime.search != null} onchange={(event) => {
    settings.tool_runtime.search = event.currentTarget.checked ? { provider_type: "searxng", base_url: "" } : null;
    changed();
  }}/> Enable web search</label>
  {#if settings.tool_runtime.search}
    <label>{SETTINGS_LABELS["tool_runtime.search.provider_type"]}<input type="text" class="text" aria-label="Search provider type" aria-invalid={refusals.search_provider ? "true" : undefined} bind:value={settings.tool_runtime.search.provider_type} oninput={changed} autocomplete="off" placeholder="searxng" required/></label>
    <small>Supported provider: searxng. Search changes wait until both required fields are filled; other settings save normally.</small>
    <label>{SETTINGS_LABELS["tool_runtime.search.base_url"]}<input type="url" class="text" aria-label="Search base URL" bind:value={settings.tool_runtime.search.base_url} oninput={changed} autocomplete="off" placeholder="https://search.example.org" required/></label>
    {#if refusals.search_provider}<small role="alert">{refusals.search_provider}</small>{/if}
  {/if}
</div></div>
<div class="field"><div class="key">{SETTINGS_LABELS["hitl"]}<small>How long a question waits for an answer before its timeout policy applies, for questions without a per-tool timeout. Leave it empty and a question waits until it is answered.</small></div><div class="val val-stack"><div class="search-row"><label>Approval timeout (seconds)<input type="number" class="text small" bind:value={settings.hitl.timeout} oninput={changed} min="1" step="1" placeholder="No timer" aria-invalid={refusals.hitl_timeout ? "true" : undefined} aria-describedby={refusals.hitl_timeout ? `${id}-hitl-timeout-error` : undefined}/></label><button type="button" class="opt" class:active={settings.hitl.timeout_policy === "reject"} onclick={() => {settings.hitl.timeout_policy="reject";changed();}}>Reject</button><button type="button" class="opt" class:active={settings.hitl.timeout_policy === "interrupt"} onclick={() => {settings.hitl.timeout_policy="interrupt";changed();}}>Interrupt</button></div>{#if refusals.hitl_timeout}<small id={`${id}-hitl-timeout-error`} role="alert">{refusals.hitl_timeout}</small>{/if}</div></div>
<div class="field"><div class="key">{SETTINGS_LABELS["context"]}<small>Assembly strategy, assembly timeout, and optional token budget.</small></div><div class="val val-stack"><div class="search-row"><label>Context assembly<input type="text" class="text" bind:value={settings.context.assembly} oninput={changed} placeholder="default" autocomplete="off" aria-invalid={refusals.context_assembly ? "true" : undefined} aria-describedby={refusals.context_assembly ? `${id}-assembly-error` : undefined}/></label><label>Context assembly timeout (seconds)<input type="number" class="text small" bind:value={settings.context.timeout} oninput={changed} min="1" step="1" placeholder="5" aria-invalid={refusals.context_timeout ? "true" : undefined} aria-describedby={refusals.context_timeout ? `${id}-context-timeout-error` : undefined}/></label><label>Context token budget<input type="number" class="text small" value={settings.context.budget ?? ""} min="1" step="1" placeholder="model limit" aria-invalid={refusals.context_budget ? "true" : undefined} aria-describedby={refusals.context_budget ? `${id}-budget-error` : undefined} oninput={(event)=>{settings.context.budget=event.currentTarget.value?Number(event.currentTarget.value):null;changed();}}/></label></div>{#if refusals.context_assembly}<small id={`${id}-assembly-error`} role="alert">{refusals.context_assembly}</small>{/if}{#if refusals.context_timeout}<small id={`${id}-context-timeout-error`} role="alert">{refusals.context_timeout}</small>{/if}{#if refusals.context_budget}<small id={`${id}-budget-error`} role="alert">{refusals.context_budget}</small>{/if}</div></div>
<div class="field"><div class="key"><label for={`${id}-allow`}>{SETTINGS_LABELS["tool_permissions.allow"]}</label><small>One rule per line. Use * for broad availability.</small></div><div class="val"><textarea class="text" rows="4" id={`${id}-allow`} value={lines(settings.tool_permissions.allow)} oninput={(event)=>{settings.tool_permissions.allow=parseLines(event.currentTarget.value);changed();}}></textarea></div></div>
<div class="field"><div class="key"><label for={`${id}-deny`}>{SETTINGS_LABELS["tool_permissions.deny"]}</label><small>One denied tool name or pattern per line.</small></div><div class="val"><textarea class="text" rows="4" id={`${id}-deny`} value={lines(settings.tool_permissions.deny)} oninput={(event)=>{settings.tool_permissions.deny=parseLines(event.currentTarget.value);changed();}}></textarea></div></div>
<div class="field"><div class="key"><label for={`${id}-bundles`}>{SETTINGS_LABELS["tool_permissions.bundles"]}</label><small>JSON object mapping bundle names to tool arrays.</small></div><div class="val val-stack"><textarea class="text code" rows="7" id={`${id}-bundles`} value={bundlesDraft ?? JSON.stringify(settings.tool_permissions.bundles,null,2)} spellcheck="false" aria-label={SETTINGS_LABELS["tool_permissions.bundles"]} aria-invalid={bundlesError ? "true" : undefined} aria-describedby={bundlesError ? "tool-bundles-error" : undefined} oninput={(event)=>updateBundles(event.currentTarget.value)}></textarea>{#if bundlesError}<small id="tool-bundles-error" role="alert">{bundlesError}</small>{/if}</div></div>
<p>Sandbox and approval-gated tools are configured in <a href="/settings/security" onclick={(event) => { if (!onNavigate || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return; event.preventDefault(); onNavigate("/settings/security"); }}>Security settings</a>.</p>

<style>
  .search-row label { display: flex; flex-direction: column; gap: 4px; font-size: 12px; }
  .search-row { display: flex; gap: 8px; flex-wrap: wrap; }
</style>
