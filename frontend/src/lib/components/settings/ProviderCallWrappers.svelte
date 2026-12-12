<!--
  The plugins every provider call passes through, shown so a person knows
  something stands between Swage and their provider. Set in a file, never here.
-->
<script lang="ts">
  import type { ProviderCallPlacement } from "../../protocol/ProviderCallPlacement";

  interface Props {
    placement: ProviderCallPlacement;
  }

  let { placement }: Props = $props();
</script>

<section class="settings-group" aria-label="Around every provider call">
  <div class="setting">
    <div class="setting-text">
      Around every provider call
      <small>Each request to a provider passes through the plugins placed here in this order, and its reply passes back through them in reverse. Conversations that run in the Codex app server pass through none. To change the list, edit <code>{placement.file}</code> and restart Swage.</small>
    </div>
    <div class="setting-control">
      {#if placement.wrappers.length === 0}
        <span class="none">No provider call wrappers placed</span>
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
</section>

<style>
  .wrappers {
    display: grid;
    gap: var(--space-2);
    padding-left: 1.3em;
    font-size: var(--font-body-sm);
  }

  .none {
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .name {
    font-family: var(--font-mono);
    font-size: var(--font-label-md);
  }

  .problem {
    color: var(--error);
  }

  code {
    font-family: var(--font-mono);
    font-size: 0.92em;
  }
</style>
