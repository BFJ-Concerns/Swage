<!--
  A page of the gateway's browser as a picture, used with a pointer, a finger
  or the keyboard as the page itself would be.

  The keyboard goes to the page only once the person has pressed Enter or
  clicked here, and comes back with Escape, so that moving through Swage with
  Tab never ends inside the picture. A phone's keyboard and an input method
  need a field to type in, which `BrowserPageTyping` gives them.
-->
<script lang="ts">
  import { keyInput, pagePoint } from "../browser-page-inputs";
  import type { BrowserPageInput } from "../protocol/BrowserPageInput";
  import type { BrowserPagePicture } from "../protocol/BrowserPagePicture";

  interface Props {
    picture: BrowserPagePicture | null;
    title: string;
    /** Resolves to what the page did not take, once that is known. */
    onInput: (...inputs: BrowserPageInput[]) => Promise<BrowserPageInput[]>;
  }

  let { picture, title, onInput }: Props = $props();

  // How far a finger moves before it is scrolling rather than tapping, in
  // pixels of the screen, and how long it rests before it drags instead.
  const TAP_REACH = 10;
  const HOLD_MS = 450;
  // A wheel that counts in lines moves about this many pixels for each.
  const LINE_HEIGHT = 40;

  let frame: HTMLElement | undefined = $state();
  let drawn: HTMLImageElement | undefined = $state();
  let typing = $state(false);

  type Touch = { id: number; startX: number; startY: number; lastX: number; lastY: number; doing: "tap" | "scroll" | "drag" };
  let touch: Touch | null = null;
  let holding: ReturnType<typeof setTimeout> | undefined;

  $effect(() => () => clearTimeout(holding));

  // The page lays itself out to fit the room there is for it.
  $effect(() => {
    if (!frame) return;
    const measured = frame;
    let settled: ReturnType<typeof setTimeout> | undefined;
    const tell = () => {
      const width = Math.round(measured.clientWidth);
      const height = Math.round(measured.clientHeight);
      if (width > 0 && height > 0) void onInput({ kind: "resize", width, height, scale: window.devicePixelRatio || 1 });
    };
    const observer = new ResizeObserver(() => {
      clearTimeout(settled);
      settled = setTimeout(tell, 200);
    });
    observer.observe(measured);
    return () => {
      clearTimeout(settled);
      observer.disconnect();
    };
  });

  // Listened for by hand: the page scrolls in place of Swage, which a
  // listener added by an attribute cannot be sure to prevent.
  $effect(() => {
    if (!frame) return;
    const over = frame;
    over.addEventListener("wheel", turnWheel, { passive: false });
    return () => over.removeEventListener("wheel", turnWheel);
  });

  function at(event: MouseEvent): { x: number; y: number } | null {
    return picture && drawn ? pagePoint(picture, drawn.getBoundingClientRect(), event) : null;
  }

  function point(event: MouseEvent, ...phases: ("down" | "move" | "up")[]): void {
    const where = at(event);
    if (where) void onInput(...phases.map((phase) => ({ kind: "pointer" as const, phase, ...where })));
  }

  function turnWheel(event: WheelEvent): void {
    // Control and a wheel is the browser's own zoom.
    const where = at(event);
    if (!where || event.ctrlKey) return;
    event.preventDefault();
    const pixels = event.deltaMode === WheelEvent.DOM_DELTA_LINE
      ? LINE_HEIGHT
      : event.deltaMode === WheelEvent.DOM_DELTA_PAGE ? picture!.height : 1;
    void onInput({ kind: "scroll", ...where, across: event.deltaX * pixels, down: event.deltaY * pixels });
  }

  function pointerDown(event: PointerEvent): void {
    if (event.button !== 0) return;
    if (event.pointerType !== "touch") {
      frame?.setPointerCapture(event.pointerId);
      typing = true;
      point(event, "down");
      return;
    }
    // A second finger is zooming Swage's own page.
    if (touch) {
      endTouch(event);
      return;
    }
    touch = {
      id: event.pointerId, doing: "tap",
      startX: event.clientX, startY: event.clientY, lastX: event.clientX, lastY: event.clientY,
    };
    holding = setTimeout(() => {
      if (touch?.doing !== "tap") return;
      touch.doing = "drag";
      point(event, "down");
    }, HOLD_MS);
  }

  function pointerMove(event: PointerEvent): void {
    if (event.pointerType !== "touch") {
      point(event, "move");
      return;
    }
    if (touch?.id !== event.pointerId) return;
    if (touch.doing === "drag") {
      point(event, "move");
      return;
    }
    if (touch.doing === "tap") {
      if (Math.hypot(event.clientX - touch.startX, event.clientY - touch.startY) < TAP_REACH) return;
      clearTimeout(holding);
      touch.doing = "scroll";
    }
    const where = at(event);
    const shown = drawn?.getBoundingClientRect();
    if (!where || !shown || !picture) return;
    const scale = picture.width / shown.width;
    void onInput({
      kind: "scroll", ...where,
      across: (touch.lastX - event.clientX) * scale,
      down: (touch.lastY - event.clientY) * scale,
    });
    touch.lastX = event.clientX;
    touch.lastY = event.clientY;
  }

  function pointerUp(event: PointerEvent): void {
    if (event.pointerType !== "touch") {
      if (event.button === 0) point(event, "up");
      return;
    }
    if (touch?.id !== event.pointerId) return;
    if (touch.doing === "tap") point(event, "down", "up");
    else if (touch.doing === "drag") point(event, "up");
    forgetTouch();
  }

  /** The finger was taken for something else, such as zooming. */
  function endTouch(event: PointerEvent): void {
    if (touch?.doing === "drag") point(event, "up");
    forgetTouch();
  }

  function forgetTouch(): void {
    clearTimeout(holding);
    touch = null;
  }

  function keyDown(event: KeyboardEvent): void {
    if (!typing) {
      if (event.key === "Enter") {
        event.preventDefault();
        typing = true;
      }
      return;
    }
    if (event.key === "Escape") {
      event.preventDefault();
      typing = false;
      return;
    }
    const input = keyInput(event);
    if (!input) return;
    event.preventDefault();
    void type(input);
  }

  /**
   * The keyboard is given back where the page did not take what was typed.
   * What the person's fingers were still to type was for where the cursor was,
   * and they are to see the page before they go on.
   */
  async function type(input: BrowserPageInput): Promise<void> {
    const left = await onInput(input);
    if (left.length > 0) typing = false;
  }

  function paste(event: ClipboardEvent): void {
    const text = typing ? event.clipboardData?.getData("text/plain") : "";
    if (!text) return;
    event.preventDefault();
    void type({ kind: "text", text });
  }
</script>

<!-- The picture takes the pointer and the keyboard for the page it shows, as an application does. The page's own controls follow it. -->
<!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
<div
  class="frame"
  class:typing
  bind:this={frame}
  role="application"
  tabindex="0"
  aria-label={`Picture of ${title || "the page"}`}
  aria-describedby="browser-picture-keys"
  onpointerdown={pointerDown}
  onpointermove={pointerMove}
  onpointerup={pointerUp}
  onpointercancel={endTouch}
  onkeydown={keyDown}
  onpaste={paste}
  onblur={() => (typing = false)}
  oncontextmenu={(event) => event.preventDefault()}
>
  {#if picture}
    <img
      bind:this={drawn}
      src={`data:image/jpeg;base64,${picture.jpeg_base64}`}
      width={picture.width}
      height={picture.height}
      alt=""
      draggable="false"
    />
  {/if}
</div>
<p class="keys" id="browser-picture-keys" role="status">
  {typing
    ? "The keyboard is typing on the page. Press Escape to stop."
    : "Click the picture, or press Enter on it, to type on the page."}
</p>

<style>
  .frame {
    height: min(62vh, 50rem);
    min-height: 17.5rem;
    overflow: hidden;
    border: var(--border-strong);
    border-radius: var(--radius);
    background: var(--surface);
    /* A drag scrolls the page in the picture, and two fingers still zoom. */
    touch-action: pinch-zoom;
    user-select: none;
    -webkit-touch-callout: none;
  }

  .frame.typing {
    border-color: var(--focus);
    outline: 2px solid var(--focus);
    outline-offset: 1px;
  }

  img {
    display: block;
    max-width: 100%;
    max-height: 100%;
    width: auto;
    height: auto;
  }

  .keys {
    padding-top: var(--space-1);
    color: var(--ink-mute);
    font-size: var(--font-body-sm);
  }

  /* A finger has no Enter to press: it taps the page, and types below, in a
     field that shows without scrolling to it. */
  @media (hover: none) {
    .frame {
      height: 45vh;
    }

    .keys {
      display: none;
    }
  }
</style>
