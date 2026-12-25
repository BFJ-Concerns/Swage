<!--
  What a way of running means, said beside the control that chooses it: its
  sentence, the short list where it asks about one, and, where Swage cannot
  hold an agent to it here, that it cannot.
-->
<script lang="ts">
  import type { PermissionPreset } from "../protocol/PermissionPreset";
  import { hostSandboxFound } from "../stores/host-sandbox";
  import { THE_SHORT_LIST, WAYS_OF_RUNNING, limitWarning } from "../ways-of-running";

  let { way, sandboxEnabled, id }: { way: PermissionPreset; sandboxEnabled: boolean; id?: string } = $props();
  const warning = $derived(limitWarning(way, sandboxEnabled, $hostSandboxFound));
</script>

<div {id} class="meaning">
  <p>{WAYS_OF_RUNNING[way].meaning}</p>
  {#if WAYS_OF_RUNNING[way].asksAboutTheShortList}<p>{THE_SHORT_LIST}</p>{/if}
  {#if warning}<p class="notice warning"><span>{warning}</span></p>{/if}
</div>

<style>
  .meaning {
    display: grid;
    gap: var(--space-2);
    max-width: 36rem;
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
    line-height: 1.5;
    text-align: left;
    white-space: normal;
  }
</style>
