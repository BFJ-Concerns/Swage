<script lang="ts">
  import type { ProviderCallPlacement } from "../../protocol/ProviderCallPlacement";

  interface Props {
    placement: ProviderCallPlacement;
  }

  let { placement }: Props = $props();
</script>

{#if placement.wrappers.length > 0}
  <div class="field" aria-label="Around every provider call">
    <div class="key">
      Around every provider call
      <small>Every request to every provider passes these plugins in this order, and its reply passes them in reverse; conversations that run in the Codex app server pass none. Set in <code>{placement.file}</code>; edit that file and restart Swage to change it.</small>
    </div>
    <div class="val">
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
    </div>
  </div>
{/if}

<style>
  .wrappers { margin: 0; padding-left: 1.2em; display: flex; flex-direction: column; gap: 6px; }
  .name { font-family: var(--font-mono); }
  .problem { margin: 4px 0 0; color: var(--error); }
</style>
