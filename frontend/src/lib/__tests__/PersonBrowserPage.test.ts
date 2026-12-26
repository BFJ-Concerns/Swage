// @vitest-environment jsdom
/** A page of the gateway's browser as the person uses it: by its controls, by the keyboard, and the ways out of it. */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import PersonBrowserPage from "../components/PersonBrowserPage.svelte";
import { ApiError } from "../api/error";
import * as generated from "../protocol/client";
import type { BrowserPageView } from "../protocol/BrowserPageView";
import type { BrowserPagePart } from "../protocol/BrowserPagePart";

vi.mock("../protocol/client", () => ({
  listBrowserPages: vi.fn(), viewBrowserPage: vi.fn(), useBrowserPage: vi.fn(), closeBrowserPage: vi.fn(),
}));

const field = (over: Partial<Extract<BrowserPagePart, { kind: "field" }>>): BrowserPagePart => ({
  kind: "field", reference: "f1", label: "Password", hint: null, value: null, filled: false, secret: true,
  input_type: "password", autocomplete: "current-password", input_mode: null, multiline: false, required: false,
  disabled: false, invalid: false, focused: false, ...over,
});
const showing = (over: Partial<BrowserPageView>): BrowserPageView => ({
  stamp: "s1", address: "https://example.org/sign-in", title: "Sign in", popup: false,
  picture: { jpeg_base64: "AAAA", width: 800, height: 600 }, parts: [], parts_missing: false,
  dialog: null, problem: null, ...over,
});

// The views the page gives, each once asked for after the one before.
let give: (view: BrowserPageView | Error) => void;
let component: ReturnType<typeof mount> | undefined;
const onNavigate = vi.fn();

beforeEach(() => {
  vi.stubGlobal("ResizeObserver", class {
    observe() {}
    disconnect() {}
  });
  const ready: (BrowserPageView | Error)[] = [];
  let waiting: ((view: BrowserPageView | Error) => void) | null = null;
  give = (view) => {
    if (waiting) waiting(view);
    else ready.push(view);
    waiting = null;
  };
  vi.mocked(generated.viewBrowserPage).mockImplementation(async () => {
    const view = ready.shift() ?? await new Promise<BrowserPageView | Error>((resolve) => { waiting = resolve; });
    if (view instanceof Error) throw view;
    return view;
  });
  vi.mocked(generated.useBrowserPage).mockResolvedValue(undefined as never);
  vi.mocked(generated.closeBrowserPage).mockResolvedValue(undefined as never);
});
afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
  vi.resetAllMocks();
  vi.unstubAllGlobals();
});

async function open(view: BrowserPageView, sessionId: string | null = "session-1"): Promise<void> {
  vi.mocked(generated.listBrowserPages).mockResolvedValue({
    pages: [{ id: "page-1", session_id: sessionId, site: "https://example.org", opened_at: "2026-12-24T10:00:00Z" }],
  });
  give(view);
  component = mount(PersonBrowserPage, { target: document.body, props: { pageId: "page-1", onNavigate } });
  await vi.waitFor(() => expect(document.querySelector("h1")!.textContent).toBe(view.title));
}
const button = (label: string) => Array.from(document.querySelectorAll("button"))
  .find((entry) => (entry.getAttribute("aria-label") ?? entry.textContent)?.trim() === label)!;
const labelled = (label: string) => Array.from(document.querySelectorAll("label"))
  .find((entry) => entry.textContent!.trim() === label)!;
const sent = () => vi.mocked(generated.useBrowserPage).mock.calls.flatMap(([, body]) => body.inputs);
function type(input: HTMLInputElement, value: string): void {
  flushSync(() => {
    input.value = value;
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}
function press(target: Element, key: string): boolean {
  let left = true;
  flushSync(() => { left = target.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true })); });
  return left;
}
const ENTER = { kind: "key", key: "Enter", shift: false, control: false, alt: false, meta: false };

describe("a page as controls", () => {
  it("keeps the keyboard's place when the page moves on", async () => {
    await open(showing({ parts: [field({})] }));
    (document.getElementById(labelled("Password").getAttribute("for")!) as HTMLInputElement).focus();

    give(showing({ stamp: "s2", title: "Enter your code", parts: [field({ reference: "f2", label: "Code", secret: false })] }));
    await vi.waitFor(() => expect(document.activeElement?.textContent).toBe("The page as a list"));

    // It stays where it is while what it is on does.
    const code = document.getElementById(labelled("Code").getAttribute("for")!) as HTMLInputElement;
    code.focus();
    give(showing({ stamp: "s3", title: "Still here", parts: [field({ reference: "f2", label: "Code", secret: false, value: "4" })] }));
    await vi.waitFor(() => expect(document.querySelector("h1")!.textContent).toBe("Still here"));
    expect(document.activeElement).toBe(code);

    // A message takes it, and gives it back.
    give(showing({ stamp: "s4", dialog: { kind: "alert", message: "Hello", suggestion: null } }));
    await vi.waitFor(() => expect(document.activeElement?.getAttribute("role")).toBe("alertdialog"));
    give(showing({ stamp: "s5", parts: [field({})] }));
    await vi.waitFor(() => expect(document.activeElement?.textContent).toBe("The page as a list"));
  });

  it("offers each field by its own name and sends what is typed with Enter", async () => {
    await open(showing({ parts: [field({ hint: "At least eight characters." })] }));
    const input = document.getElementById(labelled("Password").getAttribute("for")!) as HTMLInputElement;
    expect(input.type).toBe("password");
    expect(input.getAttribute("autocomplete")).toBe("off");
    expect(document.getElementById(input.getAttribute("aria-describedby")!)!.textContent).toContain("At least eight");

    type(input, "correct-horse");
    expect(sent()).toEqual([]);
    press(input, "Enter");
    await vi.waitFor(() => expect(sent()).toEqual([
      { kind: "fill", reference: "f1", text: "correct-horse" }, ENTER,
    ]));
  });

  it("keeps what is typed where it did not reach the page, and sends it again", async () => {
    await open(showing({ parts: [field({})] }));
    const input = document.getElementById(labelled("Password").getAttribute("for")!) as HTMLInputElement;
    vi.mocked(generated.useBrowserPage).mockRejectedValueOnce(new Error("offline"));
    type(input, "correct-horse");
    press(input, "Enter");
    await vi.waitFor(() => expect(document.querySelector("[role=alert]")?.textContent).toContain("did not reach the page"));
    await new Promise((resolve) => setTimeout(resolve, 0));
    flushSync();
    expect(input.value).toBe("correct-horse");
    press(input, "Enter");
    const fill = { kind: "fill", reference: "f1", text: "correct-horse" };
    await vi.waitFor(() => expect(sent()).toEqual([fill, ENTER, fill, ENTER]));
    await vi.waitFor(() => expect(input.value).toBe(""));
  });

  it("presses Enter in a field that has nothing left to send", async () => {
    await open(showing({ parts: [field({ filled: true })] }));
    const input = document.getElementById(labelled("Password").getAttribute("for")!) as HTMLInputElement;
    press(input, "Enter");
    await vi.waitFor(() => expect(sent()).toEqual([{ kind: "press", reference: "f1" }]));
  });

  it("keeps the focus and what is being typed while the page changes round it", async () => {
    const code = field({ reference: "f2", label: "Code", secret: false, value: "", input_type: "text", autocomplete: "one-time-code", input_mode: "numeric" });
    await open(showing({ parts: [code] }));
    const input = document.getElementById(labelled("Code").getAttribute("for")!) as HTMLInputElement;
    expect(input.getAttribute("autocomplete")).toBe("one-time-code");
    expect(input.getAttribute("inputmode")).toBe("numeric");
    input.focus();
    type(input, "4938");
    give(showing({ stamp: "s2", parts: [{ kind: "alert", text: "That code is wrong." }, code] }));
    await vi.waitFor(() => expect(document.querySelector("[role=alert]")?.textContent).toBe("That code is wrong."));
    expect(document.activeElement).toBe(input);
    expect(input.value).toBe("4938");
  });

  it("uses links, buttons, checkboxes and lists where they stand", async () => {
    await open(showing({ parts: [
      { kind: "link", reference: "l", text: "Forgotten it?" },
      { kind: "button", reference: "b", text: "Sign in", disabled: false },
      { kind: "check", reference: "c", label: "Remember me", checked: false, single: false, disabled: false },
      { kind: "choice", reference: "s", label: "Country", disabled: false, options: [
        { text: "France", chosen: true, disabled: false }, { text: "Ghana", chosen: false, disabled: false },
      ] },
    ] }));
    button("Forgotten it?").click();
    button("Sign in").click();
    const box = document.querySelector<HTMLInputElement>("input[type=checkbox]")!;
    box.click();
    // The mark moves when the page moves its own.
    expect(box.checked).toBe(false);
    const list = document.querySelector<HTMLSelectElement>("select")!;
    list.value = "1";
    list.dispatchEvent(new Event("change", { bubbles: true }));
    await vi.waitFor(() => expect(sent()).toEqual([
      { kind: "press", reference: "l" }, { kind: "press", reference: "b" }, { kind: "press", reference: "c" },
      { kind: "choose", reference: "s", position: 1 },
    ]));
  });

  it("puts the page's own question to the person and holds the rest back", async () => {
    await open(showing({ picture: null, dialog: { kind: "confirm", message: "Share your name?", suggestion: null } }));
    const asked = document.querySelector<HTMLElement>("[role=alertdialog]")!;
    expect(asked.textContent).toContain("Share your name?");
    expect(document.activeElement).toBe(asked);
    expect(document.querySelector("#browser-page-parts")).toBeNull();
    button("OK").click();
    await vi.waitFor(() => expect(sent()).toEqual([{ kind: "answer_dialog", accept: true, text: null }]));
  });

  it("asks a second question afresh, and keeps an answer that did not arrive", async () => {
    const answer = () => document.querySelector<HTMLInputElement>("[aria-label='Your answer']")!;
    const asks = (stamp: string, message: string, suggestion: string | null) =>
      showing({ stamp, picture: null, dialog: { kind: "prompt", message, suggestion } });
    await open(asks("s1", "Your name?", null));
    vi.mocked(generated.useBrowserPage).mockRejectedValueOnce(new Error("offline"));
    type(answer(), "Ada");
    button("OK").click();
    await vi.waitFor(() => expect(document.body.textContent).toContain("That did not reach the page."));
    expect(answer().value).toBe("Ada");
    // The next question is there before the first is known to be answered.
    let taken = () => {};
    vi.mocked(generated.useBrowserPage).mockReturnValueOnce(new Promise((resolve) => { taken = () => resolve(undefined as never); }));
    button("OK").click();
    give(asks("s2", "Your town?", "London"));
    await vi.waitFor(() => expect(document.body.textContent).toContain("Your town?"));
    taken();
    await vi.waitFor(() => expect(answer().value).toBe("London"));
    expect(document.activeElement?.getAttribute("role")).toBe("alertdialog");
    button("OK").click();
    await vi.waitFor(() => expect(sent().at(-1)).toEqual({ kind: "answer_dialog", accept: true, text: "London" }));
  });
});

describe("a page as a picture", () => {
  const picture = () => document.querySelector<HTMLElement>("[role=application]")!;

  it("takes the keyboard on Enter and gives it back on Escape", async () => {
    await open(showing({}));
    picture().focus();
    // Moving through Swage with Tab goes past it.
    expect(press(picture(), "Tab")).toBe(true);
    press(picture(), "Enter");
    expect(press(picture(), "h")).toBe(false);
    expect(press(picture(), "Tab")).toBe(false);
    press(picture(), "Escape");
    expect(press(picture(), "Tab")).toBe(true);
    await vi.waitFor(() => expect(sent()).toEqual([
      { kind: "text", text: "h" }, { ...ENTER, key: "Tab" },
    ]));
  });

  it("gives a phone's keyboard a field of its own", async () => {
    await open(showing({ parts: [field({ focused: true })] }));
    const input = document.querySelector<HTMLInputElement>("#browser-page-typing")!;
    expect(labelled("Type in “Password” on the page")).toBeDefined();
    expect(input.type).toBe("password");
    type(input, "correct-horse");
    button("Type it").click();
    await vi.waitFor(() => expect(sent()).toEqual([{ kind: "text", text: "correct-horse" }]));
    expect(input.value).toBe("");

    // Not taken by the page, it is given back to send again.
    vi.mocked(generated.useBrowserPage).mockRejectedValueOnce(new Error("offline"));
    type(input, "battery");
    button("Type it").click();
    await vi.waitFor(() => expect(document.querySelector("[role=alert]")?.textContent).toContain("did not reach the page"));
    await vi.waitFor(() => expect(input.value).toBe("battery"));
  });
});

describe("the ways out", () => {
  it("hands a session's page back to its agent", async () => {
    await open(showing({}));
    expect(document.body.textContent).toContain("The agent sees nothing of the page until you hand it back. It then reads the page as it stands");
    const told = document.getElementById(button("Hand it back to the agent").getAttribute("aria-describedby")!);
    expect(told?.textContent).toContain("the agent may read a password or a code that the page itself still shows");
    button("Hand it back to the agent").click();
    await vi.waitFor(() => expect(onNavigate).toHaveBeenCalledWith("/conversations/session-1"));
    expect(generated.closeBrowserPage).toHaveBeenCalledWith("page-1", { finished: true });
  });

  it("hands the page back once the last thing done has reached it", async () => {
    await open(showing({ parts: [{ kind: "button", reference: "b", text: "Sign in", disabled: false }] }));
    let reached = () => {};
    vi.mocked(generated.useBrowserPage).mockReturnValueOnce(new Promise<void>((resolve) => { reached = resolve; }) as never);
    button("Sign in").click();
    button("Hand it back to the agent").click();
    await vi.waitFor(() => expect(sent()).toHaveLength(1));
    // Nothing more goes to a page that is being handed back.
    button("Sign in").click();
    expect(generated.closeBrowserPage).not.toHaveBeenCalled();
    reached();
    await vi.waitFor(() => expect(generated.closeBrowserPage).toHaveBeenCalledWith("page-1", { finished: true }));
    expect(sent()).toHaveLength(1);
  });

  it("keeps the page where the last thing done did not reach it", async () => {
    await open(showing({ parts: [{ kind: "button", reference: "b", text: "Sign in", disabled: false }] }));
    vi.mocked(generated.useBrowserPage).mockRejectedValueOnce(new ApiError(422, "validation_error", "Try again."));
    button("Sign in").click();
    button("Hand it back to the agent").click();
    await vi.waitFor(() => expect(document.querySelector("[role=alert]")?.textContent).toContain("Try again."));
    expect(generated.closeBrowserPage).not.toHaveBeenCalled();
    expect(button("Hand it back to the agent").disabled).toBe(false);
  });

  it("closes a session's page as not done", async () => {
    await open(showing({}));
    button("Close without finishing").click();
    await vi.waitFor(() => expect(generated.closeBrowserPage).toHaveBeenCalledWith("page-1", { finished: false }));
  });

  it("only finishes with a page that no agent asked about", async () => {
    await open(showing({}), null);
    expect(button("Hand it back to the agent")).toBeUndefined();
    button("Done").click();
    await vi.waitFor(() => expect(onNavigate).toHaveBeenCalledWith("/browser"));
  });

  it("says that the page closed, and stops asking about it", async () => {
    await open(showing({}));
    give(new ApiError(404, "not_found", "The browser stopped, and this page closed with it. Open it again to carry on."));
    await vi.waitFor(() => expect(document.querySelector("[role=alert]")?.textContent).toContain("The browser stopped"));
    const asked = vi.mocked(generated.viewBrowserPage).mock.calls.length;
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(generated.viewBrowserPage).toHaveBeenCalledTimes(asked);
    button("Go to the session").click();
    expect(onNavigate).toHaveBeenCalledWith("/conversations/session-1");
  });

  it("says why something done did not reach the page", async () => {
    await open(showing({ parts: [{ kind: "button", reference: "b", text: "Sign in", disabled: false }] }));
    vi.mocked(generated.useBrowserPage).mockRejectedValueOnce(
      new ApiError(422, "validation_error", "That part of the page has just changed. Check the page and try again."),
    );
    button("Sign in").click();
    await vi.waitFor(() => expect(document.querySelector("[role=alert]")?.textContent).toContain("has just changed"));
  });
});
