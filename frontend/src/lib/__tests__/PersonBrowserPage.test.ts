// @vitest-environment jsdom
/** A page of the gateway's browser as the person uses it: by its controls, by the keyboard, and the ways out of it. */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import PersonBrowserPage from "../components/PersonBrowserPage.svelte";
import { ApiError } from "../api/error";
import * as generated from "../protocol/client";
import type { BrowserPageView } from "../protocol/BrowserPageView";
import type { BrowserPageInputResponse } from "../protocol/BrowserPageInputResponse";
import type { BrowserPagePart } from "../protocol/BrowserPagePart";

vi.mock("../protocol/client", () => ({
  listBrowserPages: vi.fn(), viewBrowserPage: vi.fn(), useBrowserPage: vi.fn(), closeBrowserPage: vi.fn(),
}));

const field = (over: Partial<Extract<BrowserPagePart, { kind: "field" }>>): BrowserPagePart => ({
  kind: "field", reference: "f1", label: "Password", hint: null, value: null, filled: false, secret: true,
  input_type: "password", autocomplete: "current-password", input_mode: null, multiline: false, required: false,
  disabled: false, invalid: false, focused: false, place: null, ...over,
});
const showing = (over: Partial<BrowserPageView>): BrowserPageView => ({
  stamp: "s1", address: "https://example.org/sign-in", title: "Sign in", window: "w1", popup: false,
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
  vi.mocked(generated.useBrowserPage).mockImplementation(async (_id, body) => ({ done: body.inputs.length, typed: 0 }));
  vi.mocked(generated.closeBrowserPage).mockResolvedValue({ agent_pictures_withheld: false });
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
function type(input: HTMLInputElement | HTMLTextAreaElement, value: string): void {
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
const refuse = (stopped: string, typed = 0): Promise<BrowserPageInputResponse> => Promise.resolve({ done: 0, typed, stopped });
const typingField = () => document.querySelector<HTMLInputElement>("#browser-page-typing")!;
const settle = async () => { await new Promise((resolve) => setTimeout(resolve, 0)); flushSync(); };
const ENTER = { kind: "key", key: "Enter", shift: false, control: false, alt: false, meta: false };

describe("a page as controls", () => {
  it("tells the person when the agent can no longer get pictures, while keeping their own picture", async () => {
    await open(showing({}));
    expect(document.body.textContent).not.toContain("no pictures");
    give(showing({ stamp: "s2", agent_pictures_withheld: true }));
    await vi.waitFor(() => expect(document.body.textContent).toContain("no pictures until this page closes"));
    expect(document.querySelector("img")).not.toBeNull();
    expect(button("Hand back to agent").disabled).toBe(false);
  });

  it("keeps the keyboard's place when the page moves on", async () => {
    await open(showing({ parts: [field({})] }));
    (document.getElementById(labelled("Password").getAttribute("for")!) as HTMLInputElement).focus();

    give(showing({ stamp: "s2", title: "Enter your code", parts: [field({ reference: "f2", label: "Code", secret: false })] }));
    await vi.waitFor(() => expect(document.activeElement?.textContent).toBe("Page controls"));

    // It stays where it is while what it is on does.
    const code = document.getElementById(labelled("Code").getAttribute("for")!) as HTMLInputElement;
    code.focus();
    give(showing({ stamp: "s3", title: "Still here", parts: [field({ reference: "f2", label: "Code", secret: false, value: "4" })] }));
    await vi.waitFor(() => expect(document.querySelector("h1")!.textContent).toBe("Still here"));
    expect(document.activeElement).toBe(code);

    // A message takes it, and gives it back.
    give(showing({ stamp: "s4", dialog: { id: 1, site: "https://example.org", kind: "alert", message: "Hello", suggestion: null } }));
    await vi.waitFor(() => expect(document.activeElement?.getAttribute("role")).toBe("alertdialog"));
    give(showing({ stamp: "s5", parts: [field({})] }));
    await vi.waitFor(() => expect(document.activeElement?.textContent).toBe("Page controls"));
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

  it("tells fields the page gives no names by their place, and says which has the cursor", async () => {
    const box = (number: number, focused = false) => field({ reference: `b${number}`, label: "", secret: false, focused, place: { number, of: 3 } });
    await open(showing({ parts: [box(1), box(2, true), box(3)] }));
    const names = () => Array.from(document.querySelectorAll(".field label"), (label) => label.textContent);
    expect(names()).toEqual(["Unnamed field 1 of 3", "Unnamed field 2 of 3 (has the cursor)", "Unnamed field 3 of 3"]);
    expect(labelled("Type in “Unnamed field 2 of 3” on the page")).toBeDefined();
  });

  it("keeps what is typed where it did not reach the page, and sends it again", async () => {
    await open(showing({ parts: [field({})] }));
    const input = document.getElementById(labelled("Password").getAttribute("for")!) as HTMLInputElement;
    vi.mocked(generated.useBrowserPage).mockRejectedValueOnce(new Error("offline"));
    type(input, "correct-horse");
    press(input, "Enter");
    await vi.waitFor(() => expect(document.querySelector("[role=alert]")?.textContent).toContain("may not have reached the page"));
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

  it("hides what is typed in a field of several lines that the page hides", async () => {
    const notes = { label: "Recovery words", reference: "f3", multiline: true, input_type: "text" };
    await open(showing({ parts: [field(notes)] }));
    const input = document.getElementById(labelled("Recovery words").getAttribute("for")!) as HTMLTextAreaElement;
    expect(input.classList).toContain("secret");
    expect(input.getAttribute("spellcheck")).toBe("false");
    // The page shows it for a while, and what is being typed stays hidden.
    type(input, "correct horse");
    give(showing({ stamp: "s2", title: "Shown", parts: [field({ ...notes, secret: false, value: "" })] }));
    await vi.waitFor(() => expect(document.querySelector("h1")!.textContent).toBe("Shown"));
    expect(input.value).toBe("correct horse");
    expect(input.classList).toContain("secret");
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
    await open(showing({ picture: null, dialog: { id: 4, site: "https://example.org", kind: "confirm", message: "Share your name?", suggestion: null } }));
    const asked = document.querySelector<HTMLElement>("[role=alertdialog]")!;
    expect(asked.textContent).toContain("https://example.org says");
    expect(asked.textContent).toContain("Share your name?");
    expect(document.activeElement).toBe(asked);
    expect(document.querySelector("#browser-page-parts")).toBeNull();
    button("OK").click();
    await vi.waitFor(() => expect(sent()).toEqual([{ kind: "answer_dialog", id: 4, accept: true, text: null }]));
  });

  it("warns when the site asking the question is unknown", async () => {
    await open(showing({ picture: null, dialog: { id: 1, site: null, kind: "alert", message: "Hello", suggestion: null } }));
    const asked = document.querySelector<HTMLElement>("[role=alertdialog]")!;
    expect(asked.textContent).toContain("Message from an unknown site");
    expect(asked.textContent).not.toContain("example.org");
  });

  it("says which website asks, and leaves the page's own address alone", async () => {
    await open(showing({ picture: null, dialog: { id: 1, site: "https://embedded.test", kind: "alert", message: "Hello", suggestion: null } }));
    expect(document.querySelector("[role=alertdialog]")!.textContent).toContain("https://embedded.test says");
    expect(document.querySelector<HTMLInputElement>("[aria-label=Address]")!.value).toBe("https://example.org/sign-in");
  });

  it.each(["Grace", ""])("keeps an interrupted answer of %j with its own question", async (draft) => {
    const answer = () => document.querySelector<HTMLInputElement>("[aria-label='Your answer']")!;
    const prompt = (id: number, suggestion: string) => showing({
      stamp: String(id), picture: null,
      dialog: { id, site: "https://example.org", kind: "prompt", message: "Name?", suggestion },
    });
    await open(prompt(1, "Ada"));
    type(answer(), draft);
    give(prompt(2, "Lin"));
    await vi.waitFor(() => expect(answer().value).toBe("Lin"));
    button("OK").click();
    await vi.waitFor(() => expect(sent().at(-1)).toEqual({ kind: "answer_dialog", id: 2, accept: true, text: "Lin" }));
    give(prompt(1, "Ada"));
    await vi.waitFor(() => expect(answer().value).toBe(draft));
    button("OK").click();
    await vi.waitFor(() => expect(sent().at(-1)).toEqual({ kind: "answer_dialog", id: 1, accept: true, text: draft }));
  });

  it("asks a second question afresh, and keeps an answer that did not arrive", async () => {
    const answer = () => document.querySelector<HTMLInputElement>("[aria-label='Your answer']")!;
    const asks = (id: number, message: string, suggestion: string | null) =>
      showing({ stamp: `s${id}`, picture: null, dialog: { id, site: "https://example.org", kind: "prompt", message, suggestion } });
    await open(asks(1, "Your name?", null));
    vi.mocked(generated.useBrowserPage).mockRejectedValueOnce(new Error("offline"));
    type(answer(), "Ada");
    button("OK").click();
    await vi.waitFor(() => expect(document.body.textContent).toContain("may not have reached the page"));
    await settle();
    expect(answer().value).toBe("Ada");
    // Nor does one the page did not take hold the message shut.
    vi.mocked(generated.useBrowserPage).mockReturnValueOnce(refuse("The page did not take your answer. Try again."));
    button("OK").click();
    await vi.waitFor(() => expect(document.body.textContent).toContain("did not take your answer"));
    await vi.waitFor(() => expect(button("OK").disabled).toBe(false));
    expect(answer().value).toBe("Ada");
    // The next question is there before the first is known to be answered.
    let taken = () => {};
    vi.mocked(generated.useBrowserPage).mockReturnValueOnce(new Promise((resolve) => { taken = () => resolve({ done: 1, typed: 0 }); }));
    button("OK").click();
    give(asks(2, "Your town?", "London"));
    await vi.waitFor(() => expect(document.body.textContent).toContain("Your town?"));
    taken();
    await vi.waitFor(() => expect(answer().value).toBe("London"));
    expect(document.activeElement?.getAttribute("role")).toBe("alertdialog");
    button("OK").click();
    await vi.waitFor(() => expect(sent().at(-1)).toEqual({ kind: "answer_dialog", id: 2, accept: true, text: "London" }));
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

  it("gives the keyboard back when the page did not take what was typed", async () => {
    await open(showing({}));
    picture().focus();
    press(picture(), "Enter");
    vi.mocked(generated.useBrowserPage).mockReturnValueOnce(refuse("Typing stopped because the field lost the cursor.", 1));
    for (const key of ["h", "u", "n"]) press(picture(), key);
    await vi.waitFor(() => expect(document.querySelector("[role=alert]")?.textContent).toContain("lost the cursor"));
    await settle();
    // The fingers go on, and nothing of it reaches the page.
    for (const key of ["t", "e", "r"]) press(picture(), key);
    await settle();
    expect(sent()).toEqual([{ kind: "text", text: "hun" }]);
    press(picture(), "Enter");
    press(picture(), "2");
    await vi.waitFor(() => expect(sent()).toEqual([{ kind: "text", text: "hun" }, { kind: "text", text: "2" }]));
  });

  it("gives the keyboard back when the page did not take a key after typing", async () => {
    await open(showing({}));
    picture().focus();
    press(picture(), "Enter");
    vi.mocked(generated.useBrowserPage).mockResolvedValueOnce({ done: 1, typed: 0, stopped: "The key was not pressed." });
    press(picture(), "7");
    press(picture(), "Enter");
    await vi.waitFor(() => expect(document.querySelector("[role=alert]")?.textContent).toContain("not pressed"));
    await settle();
    expect(sent()).toEqual([{ kind: "text", text: "7" }, ENTER]);
    press(picture(), "8");
    await settle();
    expect(sent()).toHaveLength(2);
  });

  it("sends each thing to the window it was done on", async () => {
    await open(showing({ parts: [{ kind: "button", reference: "b", text: "Finish", disabled: false }], window: "w2", popup: true }));
    let finished = () => {};
    vi.mocked(generated.useBrowserPage).mockReturnValueOnce(new Promise((resolve) => { finished = () => resolve({ done: 1, typed: 0 }); }));
    button("Finish").click();
    await settle();
    const enter = () => Array.from(document.querySelectorAll("button")).find((one) => one.textContent === "Enter")!;
    enter().click();
    give(showing({ stamp: "s2", title: "Beneath" }));
    await vi.waitFor(() => expect(document.querySelector("h1")!.textContent).toBe("Beneath"));
    enter().click();
    finished();
    await vi.waitFor(() => expect(generated.useBrowserPage).toHaveBeenCalledTimes(3));
    expect(vi.mocked(generated.useBrowserPage).mock.calls.map(([, body]) => body)).toEqual([
      { window: "w2", inputs: [{ kind: "press", reference: "b" }] },
      { window: "w2", inputs: [ENTER] },
      { window: "w1", inputs: [ENTER] },
    ]);
  });

  it("gives a phone's keyboard a field of its own", async () => {
    await open(showing({ parts: [field({ focused: true })] }));
    const input = document.querySelector<HTMLInputElement>("#browser-page-typing")!;
    expect(labelled("Type in “Password” on the page")).toBeDefined();
    expect(input.type).toBe("password");
    type(input, "correct-horse");
    button("Send").click();
    await vi.waitFor(() => expect(sent()).toEqual([{ kind: "text", text: "correct-horse", into: "f1" }]));
    expect(input.value).toBe("");

    // Not taken by the page, it is given back to send again.
    vi.mocked(generated.useBrowserPage).mockRejectedValueOnce(new Error("offline"));
    type(input, "battery");
    button("Send").click();
    await vi.waitFor(() => expect(document.querySelector("[role=alert]")?.textContent).toContain("may not have reached the page"));
    await vi.waitFor(() => expect(input.value).toBe("battery"));
  });

  it("keeps what is typed for its own field when the page's cursor moves on", async () => {
    const password = field({ focused: true });
    const name = field({ reference: "f2", label: "Name", secret: false, input_type: "text", value: "" });
    await open(showing({ parts: [password, name] }));
    type(typingField(), "correct-horse");
    give(showing({ stamp: "s2", title: "Moved on", parts: [field({}), { ...name, focused: true } as BrowserPagePart] }));
    await vi.waitFor(() => expect(document.querySelector("h1")!.textContent).toBe("Moved on"));
    expect(typingField().type).toBe("password");
    expect(labelled("Type in “Password” on the page")).toBeDefined();

    // Given back once the cursor has moved, it is as hidden, and for as long.
    vi.mocked(generated.useBrowserPage).mockReturnValueOnce(refuse("The page did not take all of what you typed.", 8));
    button("Send").click();
    await vi.waitFor(() => expect(typingField().value).toBe("horse"));
    expect(typingField().type).toBe("password");
    button("Send").click();
    await vi.waitFor(() => expect(sent()).toEqual([
      { kind: "text", text: "correct-horse", into: "f1" }, { kind: "text", text: "horse", into: "f1" },
    ]));
    // The next thing typed is for where the cursor is now.
    await vi.waitFor(() => expect(labelled("Type in “Name” on the page")).toBeDefined());
    expect(typingField().type).toBe("text");
  });

  it("keeps a draft hidden once the page has hidden its field, though only for a while", async () => {
    const name = field({ label: "Answer", secret: false, input_type: "text", value: "", focused: true });
    await open(showing({ parts: [name] }));
    type(typingField(), "maiden name");
    expect(typingField().type).toBe("text");
    give(showing({ stamp: "s2", title: "Hidden", parts: [{ ...name, secret: true, value: null } as BrowserPagePart] }));
    await vi.waitFor(() => expect(typingField().type).toBe("password"));
    give(showing({ stamp: "s3", title: "Shown", parts: [name] }));
    await vi.waitFor(() => expect(document.querySelector("h1")!.textContent).toBe("Shown"));
    expect(typingField().type).toBe("password");
    give(showing({ stamp: "s4", title: "Gone", parts: [] }));
    await vi.waitFor(() => expect(document.querySelector("h1")!.textContent).toBe("Gone"));
    expect(typingField().value).toBe("maiden name");
    expect(typingField().type).toBe("password");
    // The next thing typed is hidden only if its own field is.
    button("Clear").click();
    flushSync();
    type(typingField(), "x");
    expect(typingField().type).toBe("text");
  });

  it("goes on with a code in the box it had reached", async () => {
    const boxes = [1, 2, 3, 4].map((at) => field({ reference: `f${at}`, label: `Digit ${at}`, secret: false, input_type: "text", focused: at === 1 }));
    await open(showing({ parts: boxes }));
    vi.mocked(generated.useBrowserPage).mockResolvedValueOnce({ done: 0, typed: 2, resume: "f3", stopped: "The page showed a message." });
    type(typingField(), "4938");
    button("Send").click();
    await vi.waitFor(() => expect(typingField().value).toBe("38"));
    expect(labelled("Type in “Digit 3” on the page")).toBeDefined();
    button("Send").click();
    await vi.waitFor(() => expect(sent()).toEqual([
      { kind: "text", text: "4938", into: "f1" }, { kind: "text", text: "38", into: "f3" },
    ]));
  });

  it("types what was meant for a field nowhere else once the field is gone", async () => {
    await open(showing({ parts: [field({ focused: true })] }));
    type(typingField(), "correct-horse");
    const code = field({ reference: "f2", label: "Code", secret: false, input_type: "text", focused: true });
    give(showing({ stamp: "s2", title: "Enter your code", parts: [code] }));
    await vi.waitFor(() => expect(document.body.textContent).toContain("no longer shows the field this was typed for"));
    expect(button("Send").disabled).toBe(true);
    expect(typingField().type).toBe("password");
    button("Clear").click();
    flushSync();
    expect(typingField().value).toBe("");
    expect(labelled("Type in “Code” on the page")).toBeDefined();
    expect(sent()).toEqual([]);
  });

  it("puts what two sendings did not take back in the order it was typed", async () => {
    await open(showing({ parts: [field({ focused: true })] }));
    let fail = () => {};
    vi.mocked(generated.useBrowserPage).mockReturnValueOnce(new Promise((_resolve, reject) => { fail = () => reject(new Error("offline")); }));
    for (const word of ["one ", "two "]) {
      type(typingField(), word);
      button("Send").click();
      await settle();
    }
    type(typingField(), "three");
    fail();
    await vi.waitFor(() => expect(typingField().value).toBe("one two three"));
  });

  it("keeps a draft while the page shows a message", async () => {
    await open(showing({ parts: [field({ focused: true })] }));
    type(typingField(), "correct-horse");
    give(showing({ stamp: "s2", dialog: { id: 1, site: "https://example.org", kind: "alert", message: "Hello", suggestion: null } }));
    await vi.waitFor(() => expect(document.body.textContent).toContain("Hello"));
    expect(typingField().closest("[hidden]")).not.toBeNull();
    give(showing({ stamp: "s3", parts: [field({ focused: true })] }));
    await vi.waitFor(() => expect(typingField().closest("[hidden]")).toBeNull());
    expect(typingField().value).toBe("correct-horse");
  });
});

describe("the page's address", () => {
  const address = () => document.querySelector<HTMLInputElement>("[aria-label=Address]")!;

  const problem = "There is no website at exmaple.org. Check the address.";

  it("is there to put right when it did not open", async () => {
    await open(showing({}));
    type(address(), "exmaple.org");
    button("Go").click();
    await vi.waitFor(() => expect(sent()).toEqual([{ kind: "open", address: "exmaple.org" }]));
    give(showing({ stamp: "s2", address: "https://exmaple.org/", problem }));
    await vi.waitFor(() => expect(document.body.textContent).toContain(problem));
    expect(address().value).toBe("exmaple.org");

    document.querySelector<HTMLButtonElement>("[aria-label=Back]")!.click();
    give(showing({ stamp: "s3" }));
    await vi.waitFor(() => expect(address().value).toBe("https://example.org/sign-in"));
  });

  it("keeps the failed address when the notice arrives before the error page, until it opens", async () => {
    await open(showing({}));
    type(address(), "exmaple.org");
    button("Go").click();
    give(showing({ stamp: "s2", problem }));
    await vi.waitFor(() => expect(document.body.textContent).toContain(problem));
    give(showing({ stamp: "s3", address: "https://exmaple.org/", problem }));
    await settle();
    expect(address().value).toBe("exmaple.org");

    button("Reload").click();
    give(showing({ stamp: "s4", address: "https://exmaple.org/" }));
    await vi.waitFor(() => expect(address().value).toBe("https://exmaple.org/"));
    expect(document.body.textContent).not.toContain(problem);
  });

  it("leaves a correction alone when the error page catches up", async () => {
    await open(showing({}));
    type(address(), "exmaple.org");
    button("Go").click();
    give(showing({ stamp: "s2", problem }));
    await vi.waitFor(() => expect(document.body.textContent).toContain(problem));
    type(address(), "example.org");
    give(showing({ stamp: "s3", address: "https://exmaple.org/", problem }));
    await settle();
    expect(address().value).toBe("example.org");
  });

  it("gives way to where the page went", async () => {
    await open(showing({}));
    type(address(), "example.com");
    button("Go").click();
    give(showing({ stamp: "s2", address: "https://example.com/", title: "There" }));
    await vi.waitFor(() => expect(address().value).toBe("https://example.com/"));
  });

  it("tells where the page is when it moves while another is being typed", async () => {
    await open(showing({}));
    type(address(), "examp");
    expect(document.body.textContent).not.toContain("The page is now at");
    give(showing({ stamp: "s2", address: "https://elsewhere.test/", title: "Elsewhere" }));
    await vi.waitFor(() => expect(document.body.textContent).toContain("The page is now at https://elsewhere.test/"));
    expect(address().value).toBe("examp");
    button("Show that address").click();
    flushSync();
    expect(address().value).toBe("https://elsewhere.test/");
  });
});

describe("the ways out", () => {
  it("hands a session's page back to its agent", async () => {
    await open(showing({}));
    expect(document.body.textContent).toContain("The agent sees nothing of the page until you hand it back. It then reads the page as it stands");
    const told = document.getElementById(button("Hand back to agent").getAttribute("aria-describedby")!);
    expect(told?.textContent).toContain("the agent may read a password or a code that the page itself still shows");
    button("Hand back to agent").click();
    await vi.waitFor(() => expect(onNavigate).toHaveBeenCalledWith("/conversations/session-1"));
    expect(generated.closeBrowserPage).toHaveBeenCalledWith("page-1", { finished: true });
  });

  it("hands the page back once the last thing done has reached it", async () => {
    await open(showing({ parts: [{ kind: "button", reference: "b", text: "Sign in", disabled: false }] }));
    let reached = () => {};
    vi.mocked(generated.useBrowserPage).mockReturnValueOnce(new Promise((resolve) => { reached = () => resolve({ done: 1, typed: 0 }); }));
    button("Sign in").click();
    button("Hand back to agent").click();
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
    vi.mocked(generated.useBrowserPage).mockReturnValueOnce(refuse("Try again."));
    button("Sign in").click();
    button("Hand back to agent").click();
    await vi.waitFor(() => expect(document.querySelector("[role=alert]")?.textContent).toContain("Try again."));
    expect(generated.closeBrowserPage).not.toHaveBeenCalled();
    expect(button("Hand back to agent").disabled).toBe(false);
  });

  it("closes a session's page as not done", async () => {
    await open(showing({}));
    button("Close without finishing").click();
    await vi.waitFor(() => expect(generated.closeBrowserPage).toHaveBeenCalledWith("page-1", { finished: false }));
  });

  it("closes a page whose last action is never answered, and not a second time", async () => {
    await open(showing({ parts: [{ kind: "button", reference: "b", text: "Sign in", disabled: false }] }));
    let reached = () => {};
    vi.mocked(generated.useBrowserPage).mockReturnValueOnce(new Promise((resolve) => { reached = () => resolve({ done: 1, typed: 0 }); }));
    button("Sign in").click();
    button("Hand back to agent").click();
    await settle();
    expect(generated.closeBrowserPage).not.toHaveBeenCalled();
    button("Close without finishing").click();
    await vi.waitFor(() => expect(generated.closeBrowserPage).toHaveBeenCalledWith("page-1", { finished: false }));
    reached();
    await settle();
    expect(generated.closeBrowserPage).toHaveBeenCalledOnce();
    expect(onNavigate).toHaveBeenCalledOnce();
  });

  it("offers no way to take back a page that is being handed back", async () => {
    await open(showing({}));
    let answered = () => {};
    vi.mocked(generated.closeBrowserPage).mockReturnValueOnce(new Promise((_, reject) => { answered = () => reject(new Error("offline")); }));
    button("Hand back to agent").click();
    await vi.waitFor(() => expect(button("Close without finishing").disabled).toBe(true));
    button("Close without finishing").click();
    await settle();
    expect(vi.mocked(generated.closeBrowserPage).mock.calls).toEqual([["page-1", { finished: true }]]);
    // It can be closed again where that came to nothing.
    answered();
    await vi.waitFor(() => expect(button("Close without finishing").disabled).toBe(false));
  });

  it("does what was done on a page to that page, though another is shown", async () => {
    await open(showing({ parts: [{ kind: "button", reference: "b", text: "Sign in", disabled: false }] }));
    let reached = () => {};
    vi.mocked(generated.useBrowserPage).mockReturnValueOnce(new Promise((resolve) => { reached = () => resolve({ done: 1, typed: 0 }); }));
    button("Sign in").click();
    button("Hand back to agent").click();
    await settle();
    await unmount(component!);
    component = undefined;
    reached();
    await settle();
    expect(vi.mocked(generated.useBrowserPage).mock.calls.map(([id]) => id)).toEqual(["page-1"]);
    expect(generated.closeBrowserPage).not.toHaveBeenCalled();
    expect(onNavigate).not.toHaveBeenCalled();
  });

  it("only finishes with a page that no agent asked about", async () => {
    await open(showing({}), null);
    expect(button("Hand back to agent")).toBeUndefined();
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
    button("Go to session").click();
    expect(onNavigate).toHaveBeenCalledWith("/conversations/session-1");
  });

  it("says why something done did not reach the page", async () => {
    await open(showing({ parts: [{ kind: "button", reference: "b", text: "Sign in", disabled: false }] }));
    vi.mocked(generated.useBrowserPage).mockReturnValueOnce(
      refuse("That part of the page has just changed. Check the page and try again."),
    );
    button("Sign in").click();
    await vi.waitFor(() => expect(document.querySelector("[role=alert]")?.textContent).toContain("has just changed"));
  });
});
