<script lang="ts">
  import { tick, untrack } from "svelte";
  import { listSkills } from "../api/skills";
  import type { SkillItem } from "../protocol/SkillItem";

  interface Props {
    id: string;
    query: string;
    topicId: string | null;
    agentId: string;
    activeId: string | undefined;
    choose: (name: string) => void;
    dismiss: () => void;
  }

  let { id, query, topicId, agentId, activeId = $bindable(), choose, dismiss }: Props = $props();
  let skills = $state<SkillItem[]>();
  let failed = $state(false);
  let index = $state(0);
  const matches = $derived(skills?.filter(({ name, switched_on }) => switched_on && name.startsWith(query)) ?? []);
  const selected = $derived(matches[index]);

  // Read for each place the composer writes for, and again with each
  // change to what is typed while the last reading stands failed: typing
  // on is the one thing a person can do here without leaving the composer.
  let reading = 0;
  function read(): void {
    const asked = ++reading;
    skills = undefined;
    failed = false;
    void listSkills(topicId, agentId).then((items) => {
      if (asked === reading) skills = items.sort((a, b) => a.name.localeCompare(b.name));
    }).catch(() => {
      if (asked === reading) failed = true;
    });
  }

  $effect(() => {
    void topicId;
    void agentId;
    untrack(read);
    return () => { reading += 1; };
  });

  $effect(() => {
    void query;
    if (untrack(() => failed)) untrack(read);
  });

  $effect(() => {
    void matches;
    index = 0;
  });

  $effect(() => {
    activeId = selected ? `${id}-${selected.name}` : undefined;
    const target = activeId;
    if (target) void tick().then(() => document.getElementById(target)?.scrollIntoView?.({ block: "nearest" }));
  });

  export function handleKey(event: KeyboardEvent): boolean {
    if (event.isComposing || event.shiftKey || event.altKey || event.ctrlKey || event.metaKey) return false;
    if (event.key === "Escape") dismiss();
    else if (!skills && !failed && event.key === "Enter") {
      // While the list loads, Enter must never send an unfinished name.
      event.preventDefault();
      return true;
    }
    else if (!selected) return false;
    else if (event.key === "ArrowDown") index = (index + 1) % matches.length;
    else if (event.key === "ArrowUp") index = (index + matches.length - 1) % matches.length;
    else if (event.key === "Tab" || event.key === "Enter") choose(selected.name);
    else return false;
    event.preventDefault();
    return true;
  }
</script>

<div class="suggestions">
  <div class="heading">Skills <span>Enter to insert · Esc to close</span></div>
  <div {id} role="listbox" aria-label="Skills">
    {#each matches as skill (skill.name)}
      <button
        type="button"
        role="option"
        tabindex="-1"
        id={`${id}-${skill.name}`}
        aria-selected={selected === skill}
        onmousedown={(event) => event.preventDefault()}
        onclick={() => choose(skill.name)}
      >
        <strong>/{skill.name}</strong>
        {#if skill.always_active}<span>Always active</span>{/if}
        <span class="description">{skill.description}</span>
      </button>
    {/each}
  </div>
  {#if !matches.length}
    <div class="notice" role="status">
      {failed ? "Could not load skills. Keep typing to try again, or send as text." : !skills ? "Loading skills…" : "No matching skill. Send as text or press Esc to close."}
    </div>
  {/if}
</div>

<style>
  .suggestions {
    position: absolute;
    z-index: 3;
    inset: auto 0 calc(100% + var(--space-2));
    border: var(--border-strong);
    border-radius: var(--radius);
    background: var(--surface);
    color: var(--ink);
    font-size: var(--font-body-sm);
  }
  .heading, .notice {
    padding: var(--space-2) var(--space-3);
    color: var(--ink-soft);
  }
  .heading {
    display: flex;
    justify-content: space-between;
    flex-wrap: wrap;
    font-size: var(--font-label-md);
    border-bottom: var(--border-strong);
  }
  [role="listbox"] {
    max-height: min(22rem, 38dvh);
    overscroll-behavior: contain;
    overflow-y: auto;
  }
  button {
    display: block;
    width: 100%;
    padding: var(--space-2) var(--space-3);
    text-align: left;
    overflow-wrap: anywhere;
    line-height: 1.45;
  }
  button:hover, button[aria-selected="true"] {
    background: var(--surface-2);
  }
  button[aria-selected="true"] {
    box-shadow: inset 3px 0 var(--accent);
  }
  strong { margin-right: var(--space-2); }
  .description {
    display: -webkit-box;
    overflow: hidden;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    color: var(--ink-soft);
  }
</style>
