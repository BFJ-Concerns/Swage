<!--
  Where the person opens a website in the gateway's browser themselves, with
  no agent asking, and comes back to a page they have open: on this device,
  or after starting on another.
-->
<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { browserPagePath } from "../browser-page";
  import * as generated from "../protocol/client";
  import type { BrowserPageSummary } from "../protocol/BrowserPageSummary";
  import { momentWords } from "../schedule-words";

  interface Props {
    /** The session whose agent gets the page once the person is done. */
    sessionId?: string | null;
    /** The website to suggest. */
    website?: string | null;
    onNavigate?: (path: string) => void;
  }

  let { sessionId = null, website = null, onNavigate }: Props = $props();

  let open = $state<BrowserPageSummary[]>([]);
  let loadError = $state<string | null>(null);
  let address = $state(untrack(() => website ?? ""));
  let opening = $state(false);
  let error = $state<string | null>(null);

  onMount(load);

  async function load(): Promise<void> {
    loadError = null;
    try {
      open = (await generated.listBrowserPages()).pages;
    } catch (err) {
      loadError = err instanceof Error ? err.message : "The pages you have open could not be read.";
    }
  }

  async function start(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    opening = true;
    error = null;
    try {
      const page = await generated.openBrowserPage({ session_id: sessionId, address: address.trim() });
      onNavigate?.(browserPagePath(page.id));
    } catch (err) {
      error = err instanceof Error ? err.message : "The website did not open. Try again.";
    } finally {
      opening = false;
    }
  }

  function follow(event: MouseEvent, path: string): void {
    if (!onNavigate || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey || event.button !== 0) return;
    event.preventDefault();
    onNavigate(path);
  }
</script>

<div class="browser-pages">
  <h1>Use a website yourself</h1>
  <p class="lead">
    Open a website in the browser your agents use, and sign in there yourself.
    It stays signed in, for every agent that may open the website. What you
    type goes to the website. No agent sees the page while you have it.
  </p>

  <form onsubmit={start}>
    <label for="browser-website">Website</label>
    <div class="row">
      <input
        id="browser-website" class="input" type="text" inputmode="url" placeholder="example.org"
        autocomplete="off" autocapitalize="none" spellcheck="false" bind:value={address}
      />
      <button type="submit" class="btn primary" disabled={opening || !address.trim()}>{opening ? "Opening…" : "Open"}</button>
    </div>
    {#if sessionId}
      <p class="lead">
        When you are done, you can hand the page to the session's agent. It then
        reads the page as it stands, and that is kept with the session. What you
        typed in a password field, or in one the website marks for a code, is
        masked, but a password or a code that the page itself still shows may be
        read, so finish the step first.
      </p>
    {/if}
  </form>
  {#if error}<p class="notice error" role="alert"><span>{error}</span></p>{/if}

  {#if loadError}
    <p class="notice error" role="alert"><span>{loadError}</span> <button type="button" class="btn small" onclick={load}>Try again</button></p>
  {:else if open.length > 0}
    <section aria-labelledby="browser-open-pages">
      <h2 id="browser-open-pages">Pages you have open</h2>
      <ul class="ruled-list">
        {#each open as page (page.id)}
          {@const path = browserPagePath(page.id)}
          <li>
            <a href={path} onclick={(event) => follow(event, path)}>{page.site ?? "A page that is still opening"}</a>
            <span class="lead">{page.session_id ? "From a session, opened" : "Opened"} {momentWords(page.opened_at)}</span>
          </li>
        {/each}
      </ul>
    </section>
  {/if}
</div>

<style>
  .browser-pages {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: var(--space-5);
    max-width: var(--measure);
    margin: 0 auto;
    padding: var(--space-6) var(--space-4);
  }

  h1 {
    font-size: var(--font-title-1);
  }

  h2 {
    padding-bottom: var(--space-2);
    font-size: var(--font-title-2);
  }

  .lead {
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  form {
    display: grid;
    gap: var(--space-2);
  }

  label {
    font-weight: 500;
  }

  .row {
    display: flex;
    gap: var(--space-2);
  }

  .row .input {
    flex: 1;
    min-width: 0;
  }

  li {
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    gap: var(--space-1) var(--space-4);
    padding: 0.5rem 0;
  }

  a {
    color: var(--accent-text);
    text-decoration: underline;
    text-underline-offset: 0.15em;
    overflow-wrap: anywhere;
  }
</style>
