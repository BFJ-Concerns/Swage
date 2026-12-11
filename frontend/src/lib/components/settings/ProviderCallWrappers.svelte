<script lang="ts">
  import type { ProviderCallPlacement } from "../../protocol/ProviderCallPlacement";

  interface Props {
    placement: ProviderCallPlacement;
  }

  let { placement }: Props = $props();
</script>

<div class="field" aria-label="Around every provider call">
  <div class="key">
    Around every provider call
    <small>Provider calls use the placement in <code>{placement.file}</code>. Edit the file and restart Swage to change it. Conversations that run in the Codex app server pass none.</small>
  </div>
  <div class="val">
    {#if placement.wrappers.length === 0}
      <span>No provider call wrappers placed</span>
    {:else}
      <ol class="wrappers">
        {#each placement.wrappers as placed (`${placed.plugin}/${placed.wrapper}`)}
          <li>
            <span class="name">{placed.wrapper} · {placed.plugin} · revision {placed.revision}</span>
            {#if placed.problem}
              <p class="problem" role="alert">Every provider call but a Codex conversation's is stopped: {placed.problem}.</p>
            {/if}
          </li>
        {/each}
      </ol>
    {/if}
  </div>
</div>

<style>
  .wrappers { margin: 0; padding-left: 1.2em; display: flex; flex-direction: column; gap: 6px; }
  .name { font-family: var(--font-mono); }
  .problem { margin: 4px 0 0; color: var(--error); }
</style>
