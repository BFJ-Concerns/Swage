<script lang="ts">
  import "./settings/catalogue.css";
  import { listEffectiveAgentDefinitions } from "../api/agent-definitions";
  import type { EffectiveAgentDefinitionResponse } from "../protocol/EffectiveAgentDefinitionResponse";

  interface Props {
    // The scope whose effective definitions are shown: a topic, or null
    // for the general scope.
    topicId: string | null;
  }

  let { topicId }: Props = $props();
  let definitions = $state<EffectiveAgentDefinitionResponse[]>([]);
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
    void listEffectiveAgentDefinitions(currentTopicId)
      .then((loaded) => {
        if (generation !== loadGeneration) return;
        definitions = loaded.filter((definition) => definition.selectable || definition.is_builtin);
        selectedId = definitions[0]?.id ?? "";
      })
      .catch((err: unknown) => {
        if (generation !== loadGeneration) return;
        error = err instanceof Error ? err.message : "The agents could not be read.";
      })
      .finally(() => {
        if (generation === loadGeneration) loading = false;
      });
  });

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
    <p class="catalogue-state">No agents are defined for {topicId ? "this topic" : "sessions without a topic"}.</p>
  {:else}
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
          <div><dt>Instructions</dt><dd>{selected.instructions || "None of its own"}</dd></div>
          <div><dt>Model</dt><dd>{selected.model_id || "The default model"}</dd></div>
          <div><dt>Tool permissions</dt><dd>{#if selected.tool_permissions == null}The install's own{:else}<pre>{formatted(selected.tool_permissions)}</pre>{/if}</dd></div>
          <div><dt>Skills</dt><dd>{selected.skills.length ? selected.skills.join(", ") : "None"}</dd></div>
          <div><dt>Output schema</dt><dd>{#if selected.output_schema == null}None{:else}<pre>{formatted(selected.output_schema)}</pre>{/if}</dd></div>
          <div><dt>Output retries</dt><dd>{selected.output_max_retries ?? "The default"}</dd></div>
        </dl>
      </article>
    {/if}
  {/if}
</section>
