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
  import type { BrowserPagePart } from "../protocol/BrowserPagePart";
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
    onPageOpened?: (sessionId: string | null, pageId: string) => void;
    onPicturesWithheld?: (sessionId: string, pageId: string) => void;
  }

  let { pageId, onNavigate, onPageOpened, onPicturesWithheld }: Props = $props();

  // One of these is for one page, whatever the address bar goes on to: what
  // is done here never reaches another. A new page is given a new one.
  const id = untrack(() => pageId);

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
  // What the person has typed in place of the page's address, where the page
  // was then, whether they have asked for it, and whether it did not open.
  let address = $state.raw<{ typed: string; from: string; sent: boolean; failed: boolean } | null>(null);
  // How the person is ending their use of the page, if they are.
  let ending = $state<"finish" | "close" | null>(null);
  // Whether Swage has been told. Nothing takes that back.
  let told = $state(false);
  // The page's controls, which wait where they are while it shows a message.
  let parts = $state.raw<{ parts: BrowserPagePart[]; missing: boolean } | null>(null);
  const moved = $derived(address !== null && !!view?.address && view.address !== address.from);

  // Another window can interrupt a prompt. Drafts belong only to this
  // page and are forgotten when the box is answered or no boxes remain.
  let drafts = $state<Record<number, string>>({});

  const queue = new InputQueue(
    (inputs, window) => generated.useBrowserPage(id, { inputs, window }),
    (error) => {
      if (typeof error === "string") refused = error;
      else if (error instanceof ApiError) refused = error.message;
      else refused = "Swage did not answer, so that may not have reached the page. Check the page before you try again.";
    },
    () => view?.window,
  );

  /** Resolves to what the page did not take, once that is known. */
  function act(...inputs: BrowserPageInput[]): Promise<BrowserPageInput[]> {
    // The page is on its way out of the person's hands.
    if (ending) return Promise.resolve(inputs);
    // The page's size is told as it is measured, which answers nothing the
    // person did.
    if (inputs.some((input) => input.kind !== "resize" && !(input.kind === "pointer" && input.phase === "move"))) {
      refused = null;
    }
    return queue.add(...inputs);
  }

  function show(next: BrowserPageView): void {
    if (!next.dialog) {
      drafts = {};
      parts = { parts: next.parts, missing: next.parts_missing };
    }
    // One that did not open is kept to be put right. The notice can come
    // before the page has left where it was.
    if (address?.sent) {
      if (next.problem) address = { ...address, from: next.address, failed: true };
      else if (address.failed || next.address !== address.from) address = null;
    }
    view = next;
  }

  $effect(() => {
    let followed = true;
    // Ends a wait early: the page came back into view, or is left.
    let wake = () => {};
    const pause = (ms?: number) => new Promise<void>((resolve) => {
      const timer = ms === undefined ? undefined : setTimeout(resolve, ms);
      wake = () => { clearTimeout(timer); resolve(); };
    });

    async function learnSession(): Promise<void> {
      const { pages } = await generated.listBrowserPages();
      if (!followed) return;
      sessionId = pages.find((page) => page.id === id)?.session_id ?? null;
      onPageOpened?.(sessionId, id);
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
          if (next.stamp !== seen) show(next);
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

  let left = false;
  $effect(() => () => { left = true; });

  async function close(how: "finish" | "close"): Promise<void> {
    ending = how;
    refused = null;
    // Closing takes the place of a finish that is still waiting.
    const overtaken = () => left || ending !== how;
    try {
      // The last thing done may still be on its way, and closing cuts it
      // short. Where it did not reach the page, the step is not finished.
      if (how === "finish") await queue.settled();
      if (refused || overtaken()) return;
      told = true;
      const closed = await generated.closeBrowserPage(id, { finished: how === "finish" });
      if (overtaken()) return;
      if (sessionId && closed.agent_pictures_withheld) onPicturesWithheld?.(sessionId, id);
      onNavigate?.(sessionId ? conversationPath(sessionId) : newBrowserPagePath());
    } catch (error) {
      if (overtaken()) return;
      if (error instanceof ApiError && error.is("not_found")) ended = error.message;
      else refused = error instanceof ApiError ? error.message : "Swage did not answer. Try again.";
    } finally {
      if (ending === how) {
        ending = null;
        told = false;
      }
    }
  }

  function go(event: SubmitEvent): void {
    event.preventDefault();
    const typed = address?.typed.trim();
    if (!typed) return;
    address = { typed, from: view?.address ?? "", sent: true, failed: false };
    void act({ kind: "open", address: typed });
  }

  function back(): void {
    if (address?.sent) address = null;
    void act({ kind: "back" });
  }

  function writeAddress(typed: string): void {
    const from = address && !address.sent ? address.from : view?.address ?? "";
    address = { typed, from, sent: false, failed: false };
  }

  function dropAddress(): void {
    address = null;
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
          {#if view?.agent_pictures_withheld}
            <p class="notice" role="status">To protect what you typed, the agent gets no pictures until this page closes. It can still read the text. A page opened afresh can be pictured.</p>
          {/if}
          <button type="button" class="btn primary" aria-describedby="before-handing-back" disabled={ending !== null} onclick={() => void close("finish")}>Hand back to agent</button>
          <button type="button" class="btn" disabled={told} onclick={() => void close("close")}>Close without finishing</button>
        {:else}
          <button type="button" class="btn primary" disabled={ending !== null} onclick={() => void close("finish")}>Done</button>
          {#if ending}<button type="button" class="btn" disabled={told} onclick={() => void close("close")}>Close it now</button>{/if}
        {/if}
      </div>
    {/if}
  </header>

  {#if ended}
    <p class="notice warning" role="alert"><span>{ended}</span></p>
    <p class="way-out">
      {#if sessionId}
        <button type="button" class="btn" onclick={() => onNavigate?.(conversationPath(sessionId!))}>Go to session</button>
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
      <button type="button" class="icon-btn" aria-label="Back" title="Back" onclick={back}><Icon name="back" /></button>
      <button type="button" class="icon-btn" aria-label="Reload" title="Reload" onclick={() => void act({ kind: "reload" })}><Icon name="retry" /></button>
      <input
        class="input" type="text" inputmode="url" aria-label="Address"
        autocomplete="off" autocapitalize="none" spellcheck="false"
        value={address?.typed ?? view?.address ?? ""}
        oninput={(event) => writeAddress(event.currentTarget.value)}
        onkeydown={(event) => { if (event.key === "Escape") dropAddress(); }}
      />
      <button type="submit" class="btn" disabled={!address?.typed.trim()}>Go</button>
    </form>
    {#if moved}
      <p class="notice">
        <span>The page is now at {view?.address}</span>
        <button type="button" class="btn small" onclick={dropAddress}>Show that address</button>
      </p>
    {/if}
    {#if view?.popup}
      <p class="notice">
        <span>The website opened this in a window of its own.</span>
        <button type="button" class="btn small" onclick={() => void act({ kind: "close_popup" })}>Close window</button>
      </p>
    {/if}
    {#if view?.dialog}
      <!-- A page may ask something else as soon as it is answered. That is a
           new message, with none of the last answer in it. -->
      {#key view.dialog.id}
        {@const dialog = view.dialog}
        <BrowserPageMessage {dialog} onInput={act} bind:written={drafts[dialog.id]} />
      {/key}
    {/if}

    <BrowserPageScreen picture={view?.picture ?? null} title={view?.title ?? ""} onInput={act} />
    {#if parts}
      <div class="controls" hidden={Boolean(view?.dialog)}>
        <BrowserPageTyping parts={parts.parts} onInput={act} />
        <BrowserPageParts parts={parts.parts} missing={parts.missing} onInput={act} />
      </div>
    {/if}
    <p class="lead">
      This browser runs on the machine Swage is on, so it can't use a passkey
      kept on your phone or computer. If the website asks for one, look for
      another way to sign in, such as a password or a code.
    </p>
  {/if}
</div>

<style>
  .browser-page,
  .controls:not([hidden]) {
    display: grid;
    /* Nothing in a page widens Swage's own. */
    grid-template-columns: minmax(0, 1fr);
    gap: var(--space-4);
  }

  .browser-page {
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
