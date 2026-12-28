// What the person does to the picture of a page, as the inputs the gateway
// carries out on the page itself.
import type { BrowserPageInput } from "./protocol/BrowserPageInput";
import type { BrowserPageInputResponse } from "./protocol/BrowserPageInputResponse";
import type { BrowserPagePicture } from "./protocol/BrowserPagePicture";

/** Keys that type nothing and go to the page. Any other stays with the person's own browser, or with what draws the page. */
const PAGE_KEYS = new Set([
  "Enter", "Tab", "Backspace", "Delete", "Home", "End", "PageUp", "PageDown",
  "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight",
]);

/** Letters that, with Control, edit the text of a field: select all, undo and redo. */
const EDITING_LETTERS = new Set(["a", "z", "y"]);

/**
 * The input a key press makes on the page, or `null` for one the person's own
 * browser keeps, such as a new tab. The page's browser takes Control where a
 * Mac has Command.
 */
export function keyInput(event: KeyboardEvent): BrowserPageInput | null {
  if (event.isComposing) return null;
  const { key, shiftKey, altKey } = event;
  // Alt Gr, which types, is reported as Control and Alt held together. On a
  // Mac, Option alone does the same.
  const altTypes = /Mac|iP(hone|ad|od)/.test(navigator.platform);
  const typing = !event.metaKey
    && (event.getModifierState("AltGraph") || (!event.ctrlKey && (!altKey || altTypes)));
  if ([...key].length === 1 && typing) return { kind: "text", text: key };
  const control = event.ctrlKey || event.metaKey;
  if (PAGE_KEYS.has(key) || (control && !altKey && EDITING_LETTERS.has(key.toLowerCase()))) {
    return { kind: "key", key, shift: shiftKey, control, alt: altKey, meta: false };
  }
  return null;
}

/** The point of the page under a point of the screen. */
export function pagePoint(
  picture: Pick<BrowserPagePicture, "width" | "height">,
  drawn: Pick<DOMRect, "left" | "top" | "width" | "height">,
  at: { clientX: number; clientY: number },
): { x: number; y: number } {
  const along = (offset: number, shown: number, whole: number) =>
    shown === 0 ? 0 : Math.min(Math.max((offset / shown) * whole, 0), whole - 1);
  return {
    x: along(at.clientX - drawn.left, drawn.width, picture.width),
    y: along(at.clientY - drawn.top, drawn.height, picture.height),
  };
}

/** `next` as part of `last`, where the page would see no difference. */
function merged(last: BrowserPageInput, next: BrowserPageInput): BrowserPageInput | null {
  if (last.kind === "text" && next.kind === "text" && (last.into ?? null) === (next.into ?? null)) {
    return { ...last, text: last.text + next.text };
  }
  if (last.kind === "pointer" && next.kind === "pointer" && last.phase === "move" && next.phase === "move") return next;
  if (last.kind === "scroll" && next.kind === "scroll") {
    return { ...next, across: last.across + next.across, down: last.down + next.down };
  }
  if (last.kind === "resize" && next.kind === "resize") return next;
  return null;
}

/** What one caller did, among all that waits to be sent. */
interface Asked {
  inputs: { input: BrowserPageInput; at: number; textBefore: number }[];
  tell: (left: BrowserPageInput[]) => void;
}

/** What was done on one window, which goes to the page in one request. */
interface Batch {
  window: string | undefined;
  inputs: BrowserPageInput[];
  asked: Asked[];
}

const lengthOf = (text: string) => [...text].length;

/** What the page did not take of `asked`, by how far it says it got. */
function leftOf(asked: Asked, { done, typed, resume }: BrowserPageInputResponse): BrowserPageInput[] {
  return asked.inputs.flatMap(({ input, at, textBefore }) => {
    if (at < done) return [];
    if (at > done || input.kind !== "text") return [input];
    const text = [...input.text].slice(Math.max(typed - textBefore, 0)).join("");
    if (!text) return [];
    // A code may have got as far as a later one of its boxes.
    return [{ ...input, text, into: input.into == null ? input.into : resume ?? input.into }];
  });
}

/**
 * Sends inputs in the order they were made, one request at a time. What is
 * done while a request is on its way goes together in the next, so that a
 * slow connection falls no further behind.
 */
export class InputQueue {
  #waiting: Batch[] = [];
  #sending: Promise<void> | null = null;
  readonly #send: (inputs: BrowserPageInput[], window: string | undefined) => Promise<BrowserPageInputResponse>;
  readonly #failed: (error: unknown) => void;
  readonly #window: () => string | undefined;

  /**
   * `failed` is told why inputs were not carried out: the page's own reason as
   * a string, or the error of a request that had no answer. `window` names the
   * window the person is looking at, which is the one an input is for.
   */
  constructor(
    send: (inputs: BrowserPageInput[], window: string | undefined) => Promise<BrowserPageInputResponse>,
    failed: (error: unknown) => void,
    window: () => string | undefined = () => undefined,
  ) {
    this.#send = send;
    this.#failed = failed;
    this.#window = window;
  }

  /**
   * Resolves to the inputs that were not carried out, once that is known, with
   * no more of a text than the page did not take.
   */
  add(...inputs: BrowserPageInput[]): Promise<BrowserPageInput[]> {
    const window = this.#window();
    let batch = this.#waiting.at(-1);
    if (!batch || batch.window !== window) {
      batch = { window, inputs: [], asked: [] };
      this.#waiting.push(batch);
    }
    const waiting = batch.inputs;
    const placed = inputs.map((input) => {
      const last = waiting.at(-1);
      const both = last && merged(last, input);
      const textBefore = both && last.kind === "text" ? lengthOf(last.text) : 0;
      if (both) waiting[waiting.length - 1] = both;
      else waiting.push(input);
      return { input, at: waiting.length - 1, textBefore };
    });
    const { asked } = batch;
    const left = new Promise<BrowserPageInput[]>((tell) => asked.push({ inputs: placed, tell }));
    this.#sending ??= this.#drain();
    return left;
  }

  /** Resolves once everything added has been carried out, or could not be. */
  settled(): Promise<void> {
    return this.#sending ?? Promise.resolve();
  }

  async #drain(): Promise<void> {
    // What is done at once goes in one request.
    await null;
    for (let batch = this.#waiting.shift(); batch; batch = this.#waiting.shift()) {
      let got: BrowserPageInputResponse = { done: 0, typed: 0 };
      let failed: unknown;
      try {
        got = await this.#send(batch.inputs, batch.window);
        failed = got.stopped;
      } catch (error) {
        failed = error;
      }
      let dropped: Asked[] = [];
      if (failed != null) {
        // What was done after it was meant for a page that took it.
        dropped = this.#waiting.flatMap(({ asked }) => asked);
        this.#waiting = [];
        this.#failed(failed);
      }
      // The last is told first, so that each puts what it is given back
      // before all that was done after it.
      for (const { inputs, tell } of dropped.reverse()) tell(inputs.map(({ input }) => input));
      for (const one of batch.asked.reverse()) one.tell(leftOf(one, got));
    }
    this.#sending = null;
  }
}
