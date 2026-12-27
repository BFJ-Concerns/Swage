<!--
  How a workflow run stands, in a word or two, beside a link to it: running,
  waiting for a decision, finished, failed. A card in a conversation is drawn
  once, when the run was started, and would otherwise go on reading the same
  whatever became of the run.

  The standing is read from the run's own record and read again when the
  gateway signals that the run changed, until the run has ended.
-->
<script lang="ts">
  import { fetchWorkflowRunStanding, cancelWorkflowRun } from "../api/workflow-runs";
  import { openSharedWorkSurfaceChannel, type WorkSurfaceChannel } from "../api/work-surface";
  import { runStanding, type RunStanding } from "../workflow-decisions";

  // A going run signals often, as each worker makes progress; one read
  // answers a burst.
  const READ_AGAIN_AFTER_MS = 2_000;

  interface Props {
    runId: string;
    notice?: boolean;
    channelFactory?: () => WorkSurfaceChannel;
  }

  let { runId, notice = false, channelFactory = openSharedWorkSurfaceChannel }: Props = $props();

  let standing = $state<RunStanding | null>(null);
  let absent = $state(false);

  let cancelling = $state(false);
  let cancelError = $state("");
  let refresh = $state(0);

  async function cancel() {
    if (cancelling) return;
    cancelling = true;
    cancelError = "";
    try {
      await cancelWorkflowRun(runId);
      refresh++;
    } catch (error) {
      cancelError = error instanceof Error ? error.message : String(error);
    } finally {
      cancelling = false;
    }
  }

  $effect(() => {
    void refresh;
    const watched = runId;
    standing = null;
    absent = false;
    let disposed = false;
    let reading = false;
    let changedDuringRead = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let channel: WorkSurfaceChannel | undefined;

    function stopWatching() {
      clearTimeout(timer);
      timer = undefined;
      channel?.close();
      channel = undefined;
    }

    async function read() {
      if (disposed) return;
      if (reading) {
        changedDuringRead = true;
        return;
      }
      reading = true;
      try {
        const detail = await fetchWorkflowRunStanding(watched);
        if (disposed) return;
        if (detail === null) {
          absent = true;
          standing = null;
          stopWatching();
          return;
        }
        standing = runStanding(detail);
        // An ended run stays as it ended, so there is nothing left to watch.
        if (standing.ended) stopWatching();
      } catch {
        // The last signal may have been the ending.
        if (!disposed && !timer) {
          timer = setTimeout(() => { timer = undefined; void read(); }, 15_000);
        }
      } finally {
        reading = false;
        if (changedDuringRead && !disposed) {
          changedDuringRead = false;
          readSoon();
        }
      }
    }

    function readSoon() {
      if (disposed || timer !== undefined || channel === undefined) return;
      timer = setTimeout(() => {
        timer = undefined;
        void read();
      }, READ_AGAIN_AFTER_MS);
    }

    channel = channelFactory();
    channel.onSignal((event) => {
      if (event.type === "lagged" || (event.type === "workflow_run_updated" && event.run_id === watched)) readSoon();
    });
    channel.onReconnect(readSoon);
    void read();

    return () => {
      disposed = true;
      stopWatching();
    };
  });
</script>

{#if notice}<a href={`/workflow-runs/${runId}`}>Open run</a>{/if}
{#if standing}
  <span class="standing {standing.tone}" aria-live="polite">{standing.label}</span>
  {#if notice && !standing.ended}
    <button type="button" class="btn small" disabled={cancelling} onclick={cancel}>{cancelling ? "Cancelling…" : "Cancel run"}</button>
    {#if cancelError}<span role="alert">{cancelError}</span>{/if}
  {/if}
{:else if absent}
  <span class="standing">No longer kept</span>
{/if}

<style>
  button { margin-inline-start: var(--space-2); }

  .standing::before {
    content: " · ";
  }

  .standing.trouble {
    color: var(--error);
  }

  .standing.waiting {
    color: var(--accent-text);
  }
</style>
