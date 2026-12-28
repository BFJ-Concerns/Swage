<script lang="ts">
  import "./settings/catalogue.css";
  import { agentCatalogue, globalAgentDefinitions } from "../api/agent-definitions";
  import type { EffectiveAgentDefinitionResponse } from "../protocol/EffectiveAgentDefinitionResponse";

  import { setDefaultAgent } from "../protocol/client";
  import ToolsWithoutEffect from "./ToolsWithoutEffect.svelte";
  import { nameWithKey } from "../model-names";

  interface Props {
    // A topic id edits its override. Null edits the installation default.
    topicId: string | null;
  }

  let { topicId }: Props = $props();
  let definitions = $state<EffectiveAgentDefinitionResponse[]>([]);
  let defaultOptions = $state<Pick<EffectiveAgentDefinitionResponse, "id" | "display_name">[]>([]);
  let defaultAgent = $state<string | null>(null);
  const installationAssistant = $derived(!topicId && definitions.some((agent) => agent.id === defaultAgent && agent.is_builtin));
  let saving = $state(false);
  let saveError = $state("");
  let selectedId = $state("");
  let loading = $state(false);
  let error = $state<string | null>(null);
  let loadGeneration = 0;

  const selected = $derived(definitions.find((definition) => definition.id === selectedId) ?? null);

  $effect(() => {
    const currentTopicId = topicId;
    const generation = ++loadGeneration;
    definitions = [];
    selectedId = "";
    error = null;
    loading = true;
    saving = false;
    saveError = "";
    void Promise.all([
      agentCatalogue(currentTopicId),
      currentTopicId ? null : globalAgentDefinitions(),
    ])
      .then(([loaded, global]) => {
        if (generation !== loadGeneration) return;
        defaultAgent = loaded.default_agent ?? null;
        definitions = loaded.definitions.filter((definition) => definition.selectable || definition.is_builtin);
        defaultOptions = global?.definitions ?? definitions.filter((agent) => agent.selectable);
        selectedId = definitions[0]?.id ?? "";
      })
      .catch((err: unknown) => {
        if (generation !== loadGeneration) return;
        error = err instanceof Error ? err.message : "Could not load agents.";
      })
      .finally(() => {
        if (generation === loadGeneration) loading = false;
      });
  });

  async function changeDefault(control: HTMLSelectElement) {
    const generation = loadGeneration;
    const next = control.value || null;
    saving = true;
    saveError = "";
    try {
      await setDefaultAgent({ topic_id: topicId, agent_id: next });
      if (generation === loadGeneration) defaultAgent = next;
    } catch (cause) {
      if (generation === loadGeneration) {
        saveError = cause instanceof Error ? cause.message : "Could not save the default agent.";
        control.value = installationAssistant ? "" : defaultAgent ?? "";
      }
    } finally {
      if (generation === loadGeneration) saving = false;
    }
  }

  function sourceLabel(definition: EffectiveAgentDefinitionResponse): string {
    if (definition.source_scope === "built_in") return "Built in";
    if (definition.source_scope === "topic") return "This topic";
    return "Every topic";
  }

  function formatted(value: unknown): string {
    return JSON.stringify(value, null, 2);
  }
</script>

<section class="catalogue" aria-label="Agent definitions">
  {#if loading}
    <p class="catalogue-state" role="status">Loading agents…</p>
  {:else if error}
    <p class="catalogue-state error" role="alert">{error}</p>
  {:else if definitions.length === 0}
    <p class="catalogue-state">No agents defined for {topicId ? "this topic" : "this installation"}.</p>
  {:else}
    <label class="setting">
      <span class="setting-text">Default agent for new sessions</span>
      <select class="input" value={installationAssistant ? "" : defaultAgent ?? ""} disabled={saving} onchange={(event) => void changeDefault(event.currentTarget)}>
        <option value="">{topicId ? "Use installation default" : "Assistant (built in)"}</option>
        {#each defaultOptions as agent (agent.id)}
          <option value={agent.id}>{agent.display_name}</option>
        {/each}
        {#if defaultAgent && !installationAssistant && !defaultOptions.some((agent) => agent.id === defaultAgent)}
          <option value={defaultAgent}>Unavailable ({defaultAgent})</option>
        {/if}
      </select>
    </label>
    {#if saveError}<p class="catalogue-state error" role="alert">{saveError}</p>{/if}
    <div class="catalogue-list" role="list" aria-label="Effective agent definitions">
      {#each definitions as definition (definition.id)}
        <button
          type="button"
          aria-pressed={definition.id === selectedId}
          onclick={() => (selectedId = definition.id)}
        >
          <span class="catalogue-name">{definition.display_name}</span>
          <span class="catalogue-meta">{sourceLabel(definition)}</span>
          {#if definition.description}<span class="catalogue-about">{definition.description}</span>{/if}
        </button>
      {/each}
    </div>

    {#if selected}
      <article class="catalogue-detail" aria-label={`${selected.display_name} configuration`}>
        <header>
          <div>
            <h2>{selected.display_name}</h2>
            <p>{sourceLabel(selected)}</p>
          </div>
          <code class="tag">{selected.id}</code>
        </header>
        <dl class="facts">
          {#if selected.description}<div><dt>What it is for</dt><dd>{selected.description}</dd></div>{/if}
          <div><dt>Instructions</dt><dd>{selected.instructions || "None"}</dd></div>
          <div><dt>Model</dt><dd>{selected.model_id ? nameWithKey(selected.model_id, selected.model_catalogue?.offered ?? {}) : "Default model (or the parent session's model when delegated)"}</dd></div>
          {#if selected.light_work}<div><dt>Work</dt><dd>{selected.model_id ? "Light work (overridden by its own model)" : "Light work (delegated runs use the Light work model when set)"}</dd></div>{/if}
          <div><dt>Tool permissions</dt><dd>{#if selected.tool_permissions == null}None set by this agent{:else}<pre>{formatted(selected.tool_permissions)}</pre>{/if}</dd></div>
          {#if selected.unmatched_denials?.length}
            <div><dt>Check deny rules</dt><dd class="notice warning">{selected.unmatched_denials.join(", ")} — these rules withhold no tools here. Check the tool and bundle names in this definition and the topic and agent files.</dd></div>
          {/if}
          {#if selected.tools_without_effect?.length}<div><dt>Tools it does not get</dt><dd>Named above, but not given to this agent:<ToolsWithoutEffect tools={selected.tools_without_effect} /></dd></div>{/if}
          <div><dt>Skills</dt><dd>{selected.skills.length ? selected.skills.join(", ") : "None"}</dd></div>
          <div><dt>Output schema</dt><dd>{#if selected.output_schema == null}None{:else}<pre>{formatted(selected.output_schema)}</pre>{/if}</dd></div>
          <div><dt>Output retries</dt><dd>{selected.output_max_retries ?? "Default"}</dd></div>
        </dl>
      </article>
    {/if}
  {/if}
</section>
