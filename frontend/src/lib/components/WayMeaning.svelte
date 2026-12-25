<!--
  What a way of running means, said beside the control that chooses it: its
  sentence, the short list where it asks about one, and, where Swage cannot
  hold an agent to it here, that it cannot.
-->
<script lang="ts">
  import { hostSandboxFound } from "../stores/host-sandbox";
  import { THE_SHORT_LIST, WAYS_OF_RUNNING, limitWarning, meaningOf, type PermissionChoice } from "../ways-of-running";

  let { choice, sandboxEnabled, id }: { choice: PermissionChoice; sandboxEnabled: boolean; id?: string } = $props();
  const warning = $derived(limitWarning(choice.preset, sandboxEnabled, $hostSandboxFound));
</script>

<div {id} class="meaning">
  <p>{meaningOf(choice)}</p>
  {#if WAYS_OF_RUNNING[choice.preset].asksAboutTheShortList}<p>{THE_SHORT_LIST}</p>{/if}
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
