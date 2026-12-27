<script lang="ts">
  import "./settings/catalogue.css";
  import "./settings/controls.css";
  import { listEverySkill } from "../api/skills";
  import { switchSkill } from "../protocol/client";
  import type { SkillItem } from "../protocol/SkillItem";

  type Presentation = "commands" | "skills";

  interface Props {
    topicId: string | null;
    presentation: Presentation;
    generalName?: string;
  }

  let { topicId, presentation, generalName = "General" }: Props = $props();
  let skills = $state<SkillItem[]>([]);
  let selectedName = $state("");
  let loading = $state(false);
  let error = $state<string | null>(null);
  let switching = $state(false);
  let switchError = $state<string | null>(null);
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
    void listEverySkill(currentTopicId)
      .then((loaded) => {
        if (generation !== loadGeneration) return;
        skills = loaded;
        selectedName = loaded[0]?.name ?? "";
      })
      .catch((err: unknown) => {
        if (generation !== loadGeneration) return;
        error = err instanceof Error ? err.message : `Could not load ${resourceName}.`;
      })
      .finally(() => {
        if (generation === loadGeneration) loading = false;
      });
  });

  // A switch applies to every topic, so the listing keeps whatever topic it
  // was read for and only the one skill's state changes.
  async function toggle(skill: SkillItem): Promise<void> {
    switching = true;
    switchError = null;
    try {
      const answer = await switchSkill(skill.name, { switched_on: !skill.switched_on });
      skills = skills.map((item) => (item.name === answer.name ? { ...item, switched_on: answer.switched_on } : item));
    } catch (err: unknown) {
      switchError = err instanceof Error ? err.message : `Could not update /${skill.name}.`;
    } finally {
      switching = false;
    }
  }

  function scopeLabel(skill: SkillItem): string {
    if (skill.agents?.length) return `${skill.agents.length === 1 ? "Agent" : "Agents"} ${skill.agents.join(", ")}`;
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
    <p class="catalogue-state">No {resourceName} for {topicId ? "this topic" : generalName}.</p>
  {:else}
    <div class="catalogue-list" role="list" aria-label={listLabel}>
      {#each skills as skill (skill.name)}
        <button
          type="button"
          aria-pressed={skill.name === selectedName}
          onclick={() => (selectedName = skill.name)}
        >
          <span class="catalogue-name">{itemLabel(skill)}</span>
          <span class="catalogue-meta">{scopeLabel(skill)}{#if skill.shipped} · Shipped with Swage{/if}{#if !skill.switched_on} · Switched off{/if}</span>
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
          <div><dt>When it loads</dt><dd>{!selected.switched_on ? "Off" : selected.always_active ? "In every turn" : `When you send /${selected.name} or the agent activates it`}</dd></div>
          <div><dt>Where it comes from</dt><dd>{selected.shipped ? "Shipped with Swage" : "Added on this installation"}</dd></div>
        </dl>
        <div class="setting">
          <span class="setting-text" id="skill-switch">
            Switched on
            <small>Applies to all topics. When off, agents cannot use this skill and its slash command is unavailable.</small>
          </span>
          <div class="setting-control">
            <button
              type="button"
              role="switch"
              aria-checked={selected.switched_on}
              aria-labelledby="skill-switch"
              disabled={switching}
              onclick={() => toggle(selected)}
            ></button>
          </div>
        </div>
        {#if switchError}<p class="catalogue-state error" role="alert">{switchError}</p>{/if}
      </article>
    {/if}
  {/if}
</section>
