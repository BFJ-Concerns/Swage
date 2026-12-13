<script lang="ts">
  import type { ToolPreview } from "../stores/streaming";

  let { label, tools, watch }: {
    label: string;
    tools: readonly ToolPreview[];
    watch?: (active: boolean) => void;
  } = $props();

  let open = $state(false);
  $effect(() => {
    if (!open || !watch) return;
    const subscribe = watch;
    subscribe(true);
    return () => subscribe(false);
  });

  let preview: HTMLDivElement | undefined = $state();
  let following = $state(true);
  $effect(() => {
    if (open && preview && following) {
      void tools;
      preview.scrollTop = preview.scrollHeight;
    }
  });
</script>

<details bind:open>
  <summary>{label}</summary>
  {#if open}
    <div bind:this={preview} onscroll={(event) => {
      const el = event.currentTarget;
      following = el.scrollHeight - el.clientHeight - el.scrollTop < 30;
    }}>
      {#each tools as tool (tool.index)}
        {#if tools.length > 1}<strong>{tool.tool}</strong>{/if}
        <pre>{tool.arguments || "Waiting for arguments…"}</pre>
      {/each}
    </div>
  {/if}
</details>

<style>
  summary {
    cursor: pointer;
    width: fit-content;
    color: var(--accent-text);
  }

  div {
    max-height: 18rem;
    overflow: auto;
    margin-top: var(--space-2);
    padding-left: var(--space-3);
    border-left: 2px solid var(--rule-soft);
  }

  pre {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    margin: var(--space-1) 0;
  }
</style>
