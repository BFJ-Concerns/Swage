<!--
  A page of the gateway's browser while the person uses it: what it shows, as
  a picture and as controls, and the way out of it. A page a session's agent
  asked about goes back to that agent; any other closes, and the website
  stays signed in either way.
-->
<script lang="ts">
  import { untrack } from "svelte";
  import { ApiError } from "../api/error";
  import { InputQueue } from "../browser-page-inputs";
  import { newBrowserPagePath } from "../browser-page";
  import * as generated from "../protocol/client";
  import type { BrowserPageInput } from "../protocol/BrowserPageInput";
  import type { BrowserPageView } from "../protocol/BrowserPageView";
  import { conversationPath } from "../router";
  import BrowserPageMessage from "./BrowserPageMessage.svelte";
  import BrowserPageParts from "./BrowserPageParts.svelte";
  import BrowserPageScreen from "./BrowserPageScreen.svelte";
  import BrowserPageTyping from "./BrowserPageTyping.svelte";
  import Icon from "./Icon.svelte";

  interface Props {
    pageId: string;
    onNavigate?: (path: string) => void;
  }

  let { pageId, onNavigate }: Props = $props();

  const FIRST_RETRY_MS = 500;
  const LAST_RETRY_MS = 10_000;

  let view = $state.raw<BrowserPageView | null>(null);
  // The session whose agent has the page next. Undefined until it is known.
  let sessionId = $state<string | null | undefined>(undefined);
  // Why there is no page any more.
  let ended = $state<string | null>(null);
  // Why what is shown may be out of date.
  let outOfTouch = $state(false);
  // Why the last thing done did not reach the page.
  let refused = $state<string | null>(null);
  let address = $state<string | null>(null);
  let closing = $state(false);

  const queue = $derived(new InputQueue(
    (inputs) => generated.useBrowserPage(pageId, { inputs }),
    (error) => {
      refused = error instanceof ApiError ? error.message : "That did not reach the page. Try again.";
    },
  ));

  function act(...inputs: BrowserPageInput[]): Promise<boolean> {
    // The page is on its way out of the person's hands.
    if (closing) return Promise.resolve(false);
    // The page's size is told as it is measured, which answers nothing the
    // person did.
    if (inputs.some((input) => input.kind !== "resize" && !(input.kind === "pointer" && input.phase === "move"))) {
      refused = null;
    }
    return queue.add(...inputs);
  }

  // A page may ask something else as soon as it is answered. That is a new
  // message, with none of the last answer in it.
  let answers = $state(0);
  async function answer(...inputs: BrowserPageInput[]): Promise<boolean> {
    const taken = await act(...inputs);
    if (taken) answers += 1;
    return taken;
  }

  $effect(() => {
    const id = pageId;
    view = null;
    sessionId = undefined;
    ended = null;
    outOfTouch = false;
    refused = null;
    address = null;
    let followed = true;
    // Ends a wait early: the page came back into view, or is left.
    let wake = () => {};
    const pause = (ms?: number) => new Promise<void>((resolve) => {
      const timer = ms === undefined ? undefined : setTimeout(resolve, ms);
      wake = () => { clearTimeout(timer); resolve(); };
    });

    async function learnSession(): Promise<void> {
      const { pages } = await generated.listBrowserPages();
      if (followed) sessionId = pages.find((page) => page.id === id)?.session_id ?? null;
    }

    async function follow(): Promise<void> {
      let seen: string | null = null;
      let retry = FIRST_RETRY_MS;
      while (followed) {
        // Nobody sees a page in a tab at the back. It keeps for a while.
        if (document.hidden) {
          await pause();
          continue;
        }
        try {
          if (sessionId === undefined) await learnSession();
          const next = await generated.viewBrowserPage(id, seen);
          if (!followed) return;
          if (next.stamp !== seen) view = next;
          seen = next.stamp;
          outOfTouch = false;
          retry = FIRST_RETRY_MS;
        } catch (error) {
          if (!followed) return;
          if (error instanceof ApiError && (error.is("not_found") || error.is("validation_error"))) {
            ended = error.is("not_found") ? error.message : "This page is closed.";
            return;
          }
          outOfTouch = true;
          await pause(retry);
          retry = Math.min(retry * 2, LAST_RETRY_MS);
        }
      }
    }

    const cameBack = () => { if (!document.hidden) wake(); };
    document.addEventListener("visibilitychange", cameBack);
    // Followed until the page is left, whatever is learnt on the way.
    untrack(() => void follow());
    return () => {
      followed = false;
      wake();
      document.removeEventListener("visibilitychange", cameBack);
    };
  });

  // The page moves on, and takes the control that had the focus with it. The
  // keyboard goes on from the top of what came in its place.
  let root: HTMLElement | undefined = $state();
  let hadFocus = false;
  $effect.pre(() => {
    void view;
    hadFocus = root?.contains(document.activeElement) ?? false;
  });
  $effect(() => {
    void view;
    if (hadFocus && !root?.contains(document.activeElement)) root?.querySelector<HTMLElement>("#browser-page-parts")?.focus();
  });

  async function close(finished: boolean): Promise<void> {
    closing = true;
    refused = null;
    try {
      // The last thing done may still be on its way, and closing cuts it
      // short. Where it did not reach the page, the step is not finished.
      if (finished) await queue.settled();
      if (refused) return;
      await generated.closeBrowserPage(pageId, { finished });
      onNavigate?.(sessionId ? conversationPath(sessionId) : newBrowserPagePath());
    } catch (error) {
      if (error instanceof ApiError && error.is("not_found")) ended = error.message;
      else refused = error instanceof ApiError ? error.message : "That did not reach Swage. Try again.";
    } finally {
      closing = false;
    }
  }

  function go(event: SubmitEvent): void {
    event.preventDefault();
    const typed = address?.trim();
    if (!typed) return;
    address = null;
    void act({ kind: "open", address: typed });
  }
</script>

<div class="browser-page" bind:this={root}>
  <header>
    <div>
      <h1>{view?.title || "Use a website yourself"}</h1>
      <p class="lead">
        {#if sessionId}
          What you type here goes to the website. The agent sees nothing of the page until you hand it back. It then reads the page as it stands, with what you typed in a password field, or in one the website marks for a code, masked.
        {:else}
          What you type here goes to the website, and no agent sees this page. Once you have signed in, the browser stays signed in.
        {/if}
      </p>
    </div>
    {#if !ended && sessionId !== undefined}
      <div class="way-out">
        {#if sessionId}
          <p id="before-handing-back" class="lead">Finish the step before you hand the page back: the agent may read a password or a code that the page itself still shows.</p>
          <button type="button" class="btn primary" aria-describedby="before-handing-back" disabled={closing} onclick={() => void close(true)}>Hand it back to the agent</button>
          <button type="button" class="btn" disabled={closing} onclick={() => void close(false)}>Close without finishing</button>
        {:else}
          <button type="button" class="btn primary" disabled={closing} onclick={() => void close(true)}>Done</button>
        {/if}
      </div>
    {/if}
  </header>

  {#if ended}
    <p class="notice warning" role="alert"><span>{ended}</span></p>
    <p class="way-out">
      {#if sessionId}
        <button type="button" class="btn" onclick={() => onNavigate?.(conversationPath(sessionId!))}>Go to the session</button>
      {/if}
      <button type="button" class="btn" onclick={() => onNavigate?.(newBrowserPagePath(sessionId))}>Open a website</button>
    </p>
  {:else}
    {#if outOfTouch}
      <p class="notice warning" role="status"><span>Swage is not answering, so this may be out of date. Trying again…</span></p>
    {/if}
    {#if refused}<p class="notice error" role="alert"><span>{refused}</span></p>{/if}
    {#if view?.problem}<p class="notice error" role="alert"><span>{view.problem}</span></p>{/if}
    <!-- The title in the heading changes without being read out. -->
    <p class="sr-only" role="status">{view ? `The page is now ${view.title || view.address}` : "Opening the page…"}</p>

    <form class="address" onsubmit={go}>
      <button type="button" class="icon-btn" aria-label="Back to the page before" title="Back to the page before" onclick={() => void act({ kind: "back" })}><Icon name="back" /></button>
      <button type="button" class="icon-btn" aria-label="Load the page again" title="Load the page again" onclick={() => void act({ kind: "reload" })}><Icon name="retry" /></button>
      <input
        class="input" type="text" inputmode="url" aria-label="Address"
        autocomplete="off" autocapitalize="none" spellcheck="false"
        value={address ?? view?.address ?? ""}
        oninput={(event) => (address = event.currentTarget.value)}
      />
      <button type="submit" class="btn" disabled={!address?.trim()}>Go</button>
    </form>
    {#if view?.popup}
      <p class="notice">
        <span>The website opened this in a window of its own.</span>
        <button type="button" class="btn small" onclick={() => void act({ kind: "close_popup" })}>Close the window</button>
      </p>
    {/if}
    {#if view?.dialog}
      {#key answers}<BrowserPageMessage dialog={view.dialog} onInput={answer} />{/key}
    {/if}

    <BrowserPageScreen picture={view?.picture ?? null} title={view?.title ?? ""} onInput={act} />
    {#if view && !view.dialog}
      <BrowserPageTyping parts={view.parts} onInput={act} />
      <BrowserPageParts parts={view.parts} missing={view.parts_missing} onInput={act} />
    {/if}
    <p class="lead">
      This browser runs on the machine Swage is on, so it can't use a passkey
      kept on your phone or computer. If the website asks for one, look for
      another way to sign in, such as a password or a code.
    </p>
  {/if}
</div>

<style>
  .browser-page {
    display: grid;
    /* Nothing in a page widens Swage's own. */
    grid-template-columns: minmax(0, 1fr);
    gap: var(--space-4);
    max-width: 68rem;
    margin: 0 auto;
    padding: var(--space-5) var(--space-4) var(--space-7);
  }

  header {
    display: flex;
    flex-wrap: wrap;
    align-items: start;
    justify-content: space-between;
    gap: var(--space-3) var(--space-5);
  }

  header > div:first-child {
    flex: 1 1 20rem;
    min-width: 0;
  }

  h1 {
    font-size: var(--font-title-2);
    overflow-wrap: anywhere;
  }

  .lead {
    max-width: var(--measure);
    color: var(--ink-soft);
    font-size: var(--font-body-sm);
  }

  .way-out,
  .address {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2);
  }

  header .way-out {
    flex: 0 1 29rem;
  }

  .way-out .lead {
    flex-basis: 100%;
  }

  .address {
    flex-wrap: nowrap;
  }

  .address .input {
    flex: 1;
    min-width: 0;
  }
</style>
