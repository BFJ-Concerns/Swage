<script lang="ts">
  import "./settings/catalogue.css";
  import { listSkills } from "../api/skills";
  import type { SkillItem } from "../protocol/SkillItem";

  type Presentation = "commands" | "skills";

  interface Props {
    topicId: string | null;
    presentation: Presentation;
  }

  let { topicId, presentation }: Props = $props();
  let skills = $state<SkillItem[]>([]);
  let selectedName = $state("");
  let loading = $state(false);
  let error = $state<string | null>(null);
  let loadGeneration = 0;

  const selected = $derived(skills.find((skill) => skill.name === selectedName) ?? null);
  const isCommands = $derived(presentation === "commands");
  const resourceName = $derived(isCommands ? "commands" : "skills");
  const listLabel = $derived(isCommands ? "Available commands" : "Resolved skills");

  $effect(() => {
    const currentTopicId = topicId;
    const generation = ++loadGeneration;
    skills = [];
    selectedName = "";
    error = null;
    loading = true;
    void listSkills(currentTopicId)
      .then((loaded) => {
        if (generation !== loadGeneration) return;
        skills = loaded;
        selectedName = loaded[0]?.name ?? "";
      })
      .catch((err: unknown) => {
        if (generation !== loadGeneration) return;
        error = err instanceof Error ? err.message : `The ${resourceName} could not be read.`;
      })
      .finally(() => {
        if (generation === loadGeneration) loading = false;
      });
  });

  function scopeLabel(skill: SkillItem): string {
    return skill.level === "topic" ? "This topic" : skill.level === "agent" ? "This agent" : "Every topic";
  }

  function itemLabel(skill: SkillItem): string {
    return isCommands ? `/${skill.name}` : skill.display_name || skill.name;
  }

  function detailLabel(skill: SkillItem): string {
    return `${itemLabel(skill)} details`;
  }
</script>

<section class="catalogue" aria-label={listLabel}>
  {#if loading}
    <p class="catalogue-state" role="status">Loading {resourceName}…</p>
  {:else if error}
    <p class="catalogue-state error" role="alert">{error}</p>
  {:else if skills.length === 0}
    <p class="catalogue-state">No {resourceName} are available for {topicId ? "this topic" : "sessions without a topic"}.</p>
  {:else}
    <div class="catalogue-list" role="list" aria-label={listLabel}>
      {#each skills as skill (skill.name)}
        <button
          type="button"
          aria-pressed={skill.name === selectedName}
          onclick={() => (selectedName = skill.name)}
        >
          <span class="catalogue-name">{itemLabel(skill)}</span>
          <span class="catalogue-meta">{scopeLabel(skill)}{#if skill.shipped} · Shipped with Swage{/if}</span>
          {#if skill.description}<span class="catalogue-about">{skill.description}</span>{/if}
        </button>
      {/each}
    </div>

    {#if selected}
      <article class="catalogue-detail" aria-label={detailLabel(selected)}>
        <header>
          <div>
            <h2>{itemLabel(selected)}</h2>
            <p>{scopeLabel(selected)}</p>
          </div>
          {#if selected.shipped}<span class="tag">Shipped</span>{/if}
        </header>
        <dl class="facts">
          <div><dt>{isCommands ? "Command" : "Name"}</dt><dd><code>{isCommands ? `/${selected.name}` : selected.name}</code></dd></div>
          <div><dt>What it is for</dt><dd>{selected.description || "No description"}</dd></div>
          <div><dt>Applies to</dt><dd>{scopeLabel(selected)}</dd></div>
          <div><dt>Tools</dt><dd>{selected.tools.length ? selected.tools.join(", ") : "None"}</dd></div>
          <div><dt>When it loads</dt><dd>{selected.always_active ? "In every turn" : isCommands ? "When the command is typed" : "When a task calls for it"}</dd></div>
          <div><dt>Where it comes from</dt><dd>{selected.shipped ? "Shipped with Swage" : "Added on this install"}</dd></div>
        </dl>
      </article>
    {/if}
  {/if}
</section>
