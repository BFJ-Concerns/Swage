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

  /** How long an answer is handed on, in the largest whole unit it fills. */
  function keptFor(seconds: number): string {
    const units: [number, string][] = [[86_400, "day"], [3_600, "hour"], [60, "minute"]];
    for (const [size, unit] of units) {
      if (seconds % size === 0) {
        const count = seconds / size;
        return `${count} ${unit}${count === 1 ? "" : "s"}`;
      }
    }
    return `${seconds} second${seconds === 1 ? "" : "s"}`;
  }
</script>

<section class="settings-group" aria-label="Around every provider call">
  <div class="setting">
    <div class="setting-text">
      Around every provider call
      <small>Each request to a provider passes through the plugins placed here in this order, and its reply passes back through them in reverse. Conversations that run in a maker's installed program, such as Codex, pass through none. To change the list, edit <code>{placement.file}</code> and restart Swage.</small>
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
                <p class="problem" role="alert">Every provider call is stopped, but for conversations that run in an installed program: {placed.problem}.</p>
              {/if}
              {#if placed.evidence?.length}
                <div class="evidence">
                  <span>Before it decides on a call, Swage reads from that provider's address, without your key:</span>
                  <ul aria-label="What {placed.wrapper} reads from each provider">
                    {#each placed.evidence as source (source.name)}
                      <li><code>{source.path}</code> — {source.max_age_seconds === 0 ? "for every call" : `kept for ${keptFor(source.max_age_seconds)}`}</li>
                    {/each}
                  </ul>
                </div>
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

  .evidence {
    color: var(--ink-soft);
  }

  .evidence ul {
    padding-left: 1.3em;
  }

  code {
    font-family: var(--font-mono);
    font-size: 0.92em;
  }
</style>
