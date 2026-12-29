<script lang="ts">
  import { PluginActionFailure, pluginFailureWords, webAction, type WebActions } from "../web-actions";
  import { onMount } from "svelte";
  import { getConversation, getThread } from "../api/conversations";
  import { transcript, transcriptText, type Transcript } from "../transcript";

  let { actions, sessionId, threadId, branch, onClose }: {
    actions: WebActions;
    sessionId: string;
    threadId: string | null;
    branch: string;
    onClose: () => void;
  } = $props();

  let dialog: HTMLDialogElement;
  let format = $state("md");
  let include = $state({ messages: true, reasoning: false, tools: false, subagents: false });
  let busy = $state(false);
  let error = $state("");
  // Whether the last failure was a plugin's replacement, so that Swage's
  // own way of making the file is on offer.
  let offerOwn = $state(false);
  let worker: Worker | undefined;
  let cancelled = false;

  onMount(() => {
    dialog.showModal();
    return () => {
      cancelled = true;
      worker?.terminate();
    };
  });

  function pdf(contents: Transcript): Promise<Blob> {
    return new Promise((resolve, reject) => {
      worker = new Worker(new URL("../transcript-pdf.worker.ts", import.meta.url), { type: "module" });
      worker.onmessage = ({ data }) => data instanceof Blob ? resolve(data) : reject();
      worker.onerror = reject;
      worker.postMessage(contents);
    });
  }

  // Only the selected passages reach the module. File naming and media
  // type stay with the page, whichever implementation supplies the bytes.
  function renderTranscript(contents: Transcript, own: boolean) {
    const type = format === "pdf" ? "application/pdf"
      : format === "md" ? "text/markdown;charset=utf-8" : "text/plain;charset=utf-8";
    const render = webAction<Transcript, Blob>({
      name: "download_transcript",
      input: value => JSON.stringify({ format, ...value }),
      builtIn: value => format === "pdf" ? pdf(value)
        : new Blob([transcriptText(value, format === "md")], { type }),
      result: bytes => new Blob([bytes], { type }),
    });
    return render(actions, contents, own);
  }

  async function download(own = false) {
    if (busy) return;
    busy = true;
    error = "";
    offerOwn = false;
    try {
      const record = threadId ? await getThread(threadId) : await getConversation(sessionId);
      if (cancelled) return;
      const contents = transcript("Session transcript · " + branch, record.messages, include);
      if (!contents.entries.length) {
        error = "Nothing saved in this thread matches your choices.";
        return;
      }
      const blob = await renderTranscript(contents, own);
      if (cancelled) return;
      const link = document.createElement("a");
      const url = URL.createObjectURL(blob);
      link.href = url;
      link.download = "session-" + (threadId ?? sessionId) + "." + format;
      link.click();
      setTimeout(() => URL.revokeObjectURL(url), 30000);
      dialog.close();
    } catch (failure) {
      offerOwn = failure instanceof PluginActionFailure;
      error = failure instanceof PluginActionFailure
        ? pluginFailureWords(failure, "Download transcript")
        : "Could not download this transcript. Try again or choose another format.";
    } finally {
      worker?.terminate();
      worker = undefined;
      busy = false;
    }
  }
</script>

<dialog class="float" bind:this={dialog} aria-labelledby="transcript-heading" onclose={onClose}>
  <h2 id="transcript-heading">Download transcript</h2>
  <p>{branch} · Saved messages only. Pictures are marked in the text.</p>
  <fieldset disabled={busy}>
    <label>Format
      <select class="input" bind:value={format}>
        <option value="md">Markdown</option>
        <option value="pdf">PDF</option>
        <option value="txt">Plain text</option>
      </select>
    </label>
    {#if format === "pdf"}
      <p>Some scripts and emoji may be missing in the PDF. Markdown and plain text keep every character.</p>
    {/if}
    <details>
      <summary>Customise what to include</summary>
      <label><input type="checkbox" bind:checked={include.messages} /> Your messages and replies</label>
      <label><input type="checkbox" bind:checked={include.reasoning} /> Reasoning</label>
      <label><input type="checkbox" bind:checked={include.tools} /> Tool calls and results</label>
      <label><input type="checkbox" bind:checked={include.subagents} /> Subagent requests and answers in this thread</label>
    </details>
  </fieldset>
  {#if error}
    <p role="alert">
      {error}
      {#if offerOwn}<button class="btn small" type="button" disabled={busy} onclick={() => download(true)}>Download with Swage’s own</button>{/if}
    </p>
  {/if}
  {#if busy}<p role="status">Preparing your transcript…</p>{/if}
  <div class="actions">
    <button class="btn quiet" type="button" onclick={() => dialog.close()}>Cancel</button>
    <button class="btn primary" type="button" disabled={busy || !Object.values(include).some(Boolean)} onclick={() => download()}>Download</button>
  </div>
</dialog>

<style>
  dialog {
    margin: auto;
    padding: var(--space-5);
    width: min(27rem, 92vw);
    color: var(--ink);
  }

  dialog::backdrop { background: var(--scrim); }
  h2 { font-size: var(--font-title-2); }
  p { color: var(--ink-soft); font-size: var(--font-body-sm); margin-top: var(--space-2); }
  [role="alert"] { color: var(--error); }
  fieldset { border: 0; min-width: 0; }
  label, .actions {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    margin-top: var(--space-3);
  }

  summary { cursor: pointer; margin-top: var(--space-4); }
  .actions { justify-content: end; margin-top: var(--space-5); }
</style>
