<!--
  What a way of running means, said beside the control that chooses it: its
  sentence, the short list where it asks about one, and, where Swage cannot
  hold an agent to it here, that it cannot.
-->
<script lang="ts">
  import { hostSandboxFound } from "../stores/host-sandbox";
  import type { SelfConfiningProgram } from "../protocol/SelfConfiningProgram";
  import { THE_SHORT_LIST, WAYS_OF_RUNNING, heldByProgram, limitWarning, meaningOf, type PermissionChoice } from "../ways-of-running";

  interface Props {
    choice: PermissionChoice;
    sandboxEnabled: boolean;
    /** Whether `dangerously_skip_permissions` skips prompts in this scope. */
    questionsSkipped?: boolean;
    /** The program the session's model runs in, where it confines its own commands. */
    program?: SelfConfiningProgram | null;
    id?: string;
  }

  let { choice, sandboxEnabled, questionsSkipped = false, program = null, id }: Props = $props();
  const promptsSkipped = $derived(
    questionsSkipped && !choice.ask_before_changes && choice.preset !== "unrestricted"
  );
  const programHolds = $derived(heldByProgram(choice.preset, program));
  const warning = $derived(limitWarning(choice.preset, sandboxEnabled, $hostSandboxFound));
</script>

<div {id} class="meaning">
  <p>{meaningOf(choice, questionsSkipped)}</p>
  {#if WAYS_OF_RUNNING[choice.preset].asksAboutTheShortList && !promptsSkipped}<p>{THE_SHORT_LIST}</p>{/if}
  {#if warning}<p class="notice warning"><span>{warning}</span></p>{/if}
  {#if programHolds?.inFull}
    <p>{programHolds.says}</p>
  {:else if programHolds}
    <p class="notice warning"><span>{programHolds.says}</span></p>
  {/if}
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
