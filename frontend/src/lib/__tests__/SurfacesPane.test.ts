// @vitest-environment jsdom
/**
 * The surfaces pane's module controls: the person's side of editing a
 * surface together with the agent.
 * Every module offers edit, move and delete; a save names the revision the
 * editor opened at, and a save refused as stale shows the newer version and
 * leaves replacing it as a deliberate second act.
 */
import { describe, it, expect, afterEach, onTestFinished, vi } from "vitest";
import { mount, unmount, flushSync } from "svelte";
import { fromStore, writable } from "svelte/store";
import SurfaceLibrary from "../components/SurfaceLibrary.svelte";
import MessageDisplay from "../components/MessageDisplay.svelte";
import messageDisplaySource from "../components/MessageDisplay.svelte?raw";
import { componentStyles, renderedStyles } from "./rendered-styles";
import { createConversationStore } from "../stores/conversations";
import * as conversationApi from "../api/conversations";
import * as pluginApi from "../api/plugins";
import * as surfacesApi from "../api/surfaces";
import SurfacesPane from "../components/SurfacesPane.svelte";
import surfacesPaneSource from "../components/SurfacesPane.svelte?raw";
import { createSurfacesStore, type SurfacesStore } from "../stores/surfaces";
import type { ReadState } from "../stores/kept-read";
import type { SurfaceResponse } from "../protocol/SurfaceResponse";
import type { LibraryEntryResponse } from "../protocol/LibraryEntryResponse";
import type { LibraryEntrySummary } from "../protocol/LibraryEntrySummary";
import type { SurfaceModuleView } from "../protocol/SurfaceModuleView";

import { MODULE_EDITOR, SESSION_ID, SURFACE_ID, button, fakeStore, module, refusal, settled, stale, surface, written } from "./surface-fakes";
import type { WriteSurfaceModuleResponse } from "../protocol/WriteSurfaceModuleResponse";

type MountedComponent = ReturnType<typeof mount>;

function tableStyles(componentCss = ""): HTMLStyleElement {
  const style = renderedStyles(componentCss);
  // The rule and border tokens themselves refer to colour tokens.
  const theme = getComputedStyle(document.documentElement);
  style.textContent = style.textContent!.replace(
    /var\((--rule-faint|--rule-soft)\)/g,
    (original, token) => theme.getPropertyValue(token).trim() || original,
  );
  return style;
}

const messageDisplayStyles = componentStyles(messageDisplaySource, "MessageDisplay.svelte");
const surfacesPaneStyles = componentStyles(surfacesPaneSource, "SurfacesPane.svelte");

describe("SurfacesPane module controls", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.innerHTML = "";
  });

  it("opens the library and hides the surfaces pane from the header", () => {
    const onOpenLibrary = vi.fn();
    const onClose = vi.fn();
    component = mount(SurfacesPane, {
      target: document.body,
      props: { store: fakeStore(surface([])), sessionId: SESSION_ID, onOpenLibrary, onClose },
    });
    flushSync();

    button("Library").click();
    expect(onOpenLibrary).toHaveBeenCalledOnce();
    expect(onClose).not.toHaveBeenCalled();

    button("Hide surfaces").click();
    expect(onClose).toHaveBeenCalledOnce();
    expect(onOpenLibrary).toHaveBeenCalledOnce();
  });

  it("opens and cancels the new surface form, then creates a named surface", async () => {
    const store = fakeStore(surface([]));
    const created = { ...surface([]), id: "new-surface", title: "Boreal plan" };
    store.createSurface.mockResolvedValueOnce(created);
    const onOpenSurface = vi.fn();
    component = mount(SurfacesPane, {
      target: document.body,
      props: { store, sessionId: SESSION_ID, onOpenSurface },
    });
    flushSync();

    const newSurface = button("New");
    const form = () => document.querySelector<HTMLFormElement>('form[aria-label="New surface"]');
    expect(newSurface.getAttribute("aria-expanded")).toBe("false");
    expect(form()).toBeNull();

    newSurface.click();
    flushSync();
    expect(newSurface.getAttribute("aria-expanded")).toBe("true");
    expect(button("Create", form()!).disabled).toBe(true);

    button("Cancel", form()!).click();
    flushSync();
    expect(form()).toBeNull();
    expect(newSurface.getAttribute("aria-expanded")).toBe("false");
    expect(store.createSurface).not.toHaveBeenCalled();

    newSurface.click();
    flushSync();
    const title = form()!.querySelector<HTMLInputElement>("label input")!;
    expect(title.labels?.[0]?.textContent?.trim()).toBe("New surface title");
    title.value = "  Boreal plan  ";
    title.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    button("Create", form()!).click();
    await settled();

    expect(store.createSurface).toHaveBeenCalledExactlyOnceWith(SESSION_ID, "Boreal plan", undefined);
    expect(store.openSurface).toHaveBeenCalledExactlyOnceWith(created);
    expect(onOpenSurface).toHaveBeenCalledExactlyOnceWith(created.id);
    expect(newSurface.getAttribute("aria-expanded")).toBe("false");
    expect(form()).toBeNull();
  });

  it("keeps a refused title and library choice ready to retry", async () => {
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [{ id: "saved", name: "Planning" }] });
    const pending = Promise.withResolvers<SurfaceResponse>();
    store.createSurface.mockReturnValueOnce(pending.promise).mockResolvedValueOnce(surface([]));
    component = mount(SurfacesPane, { target: document.body, props: { store, sessionId: SESSION_ID } });
    flushSync();
    button("New").click();
    flushSync();
    const form = document.querySelector<HTMLFormElement>('form[aria-label="New surface"]')!;
    const title = form.querySelector("input")!;
    const entry = form.querySelector("select")!;
    title.value = "Monday";
    title.dispatchEvent(new Event("input", { bubbles: true }));
    entry.value = "saved";
    entry.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    const submit = button("Create", form);
    submit.click();
    flushSync();
    expect(submit.disabled).toBe(true);
    pending.reject(refusal("This template is unavailable"));
    await settled();
    expect(form.querySelector('[role="alert"]')?.textContent).toBe("This template is unavailable");
    expect(title.value).toBe("Monday");
    expect(entry.value).toBe("saved");
    submit.click();
    await settled();
    expect(store.createSurface).toHaveBeenNthCalledWith(2, SESSION_ID, "Monday", "saved");
    expect(form.isConnected).toBe(false);
  });

  it("names the schedule and run that delivered a module, and says nothing on one written by hand", async () => {
    const delivered: SurfaceModuleView = {
      ...module("m-1", "DELIVERY-SURFACE-OK", 0),
      delivery: {
        by: "schedule_run",
        run_id: "44444444-4444-4444-8444-444444444444",
        schedule_id: "22222222-2222-4222-8222-222222222222",
        delivered_at: "2026-10-04T10:05:00Z",
      },
    };
    const store = fakeStore(surface([delivered, module("m-2", "# Mine", 1)]));
    component = mount(SurfacesPane, {
      target: document.body,
      props: { store, sessionId: SESSION_ID },
    });
    flushSync();

    const [deliveredArticle, manualArticle] = document.querySelectorAll("article");
    const times = document.querySelectorAll<HTMLTimeElement>("article time");
    expect(times).toHaveLength(1);
    const [time] = times;
    expect(deliveredArticle.contains(time)).toBe(true);
    expect(time.dateTime).toBe("2026-10-04T10:05:00Z");
    expect(time.parentElement?.textContent?.replace(/\s+/g, " ").trim()).toBe(
      `Written by schedule 22222222, run 44444444, ${new Date(time.dateTime).toLocaleString()}`,
    );
    expect(manualArticle.querySelector("time")).toBeNull();
    expect(manualArticle.textContent).not.toContain("Written by schedule");
  });

  it("offers move and delete on every module, and calls the store with the module's place", async () => {
    const store = fakeStore(surface([module("m-1", "# First", 0), module("m-2", "# Second", 1)]));
    component = mount(SurfacesPane, {
      target: document.body,
      props: { store, sessionId: SESSION_ID },
    });
    flushSync();

    const articles = document.querySelectorAll("article");
    expect(articles).toHaveLength(2);
    expect(button("Move module up", articles[0]).disabled).toBe(true);
    expect(button("Move module down", articles[1]).disabled).toBe(true);

    button("Move module down", articles[0]).click();
    await settled();
    expect(store.moveModule).toHaveBeenCalledWith(SURFACE_ID, "m-1", 1);

    button("Delete module", articles[1]).click();
    await settled();
    expect(store.deleteModule).toHaveBeenCalledWith(SURFACE_ID, "m-2");
  });

  describe("what was removed", () => {
    const note = {
      id: "n-1", module_id: "m-2", author: "ada", body: "Check the tide", tags: [],
      created_at: "2026-10-04T10:00:00Z", updated_at: "2026-10-04T10:00:00Z",
    };
    const first = module("m-1", "# First", 0);
    const second = { ...module("m-2", "# Second", 1), annotations: [note] };
    const third = module("m-3", "# Third", 2);

    /** A store whose removals and undos change what the surface holds. */
    function keeping(modules: SurfaceModuleView[]) {
      const store = fakeStore(surface(modules));
      const removed = new Set<string>();
      const show = () => store.setActive(surface(modules.filter((entry) => !removed.has(entry.id)).map((entry) => ({
        ...entry, annotations: entry.annotations.filter((held) => !removed.has(held.id)),
      }))));
      store.deleteModule.mockImplementation(async (_surface, id) => { removed.add(id); show(); });
      store.removeAnnotation.mockImplementation(async (_surface, id) => { removed.add(id); show(); });
      store.restoreModule.mockImplementation(async (_surface, id) => { removed.delete(id); show(); });
      store.restoreAnnotation.mockImplementation(async (_surface, id) => { removed.delete(id); show(); });
      return store;
    }
    function show(store: ReturnType<typeof fakeStore>): void {
      component = mount(SurfacesPane, { target: document.body, props: { store, sessionId: SESSION_ID } });
      flushSync();
    }
    const articles = () => Array.from(document.querySelectorAll("article"));
    const offers = () => Array.from(document.querySelectorAll('[role="status"]'));
    /** The surface from top to bottom: each module's heading, each offer in full. */
    const order = () => Array.from(document.querySelectorAll('article h1, [role="status"] > span')).map((entry) => entry.textContent);

    it("offers a deleted module back in its place, and puts it back with its notes", async () => {
      const store = keeping([first, second, third]);
      show(store);
      const bin = button("Delete module", articles()[1]);
      bin.focus();
      bin.click();
      await settled();

      expect(order()).toEqual(["First", "“Second” was deleted, with its note.", "Third"]);
      // The keyboard, whose button has gone, is on the way back.
      expect(document.activeElement).toBe(button("Undo"));

      button("Undo").click();
      await settled();
      expect(store.restoreModule).toHaveBeenCalledExactlyOnceWith(SURFACE_ID, "m-2");
      expect(order()).toEqual(["First", "Second", "Third"]);
      expect(articles()[1].textContent).toContain("Check the tide");
      expect(document.activeElement).toBe(articles()[1]);
    });

    it("keeps an offer for each of several deletions, and drops the one dismissed", async () => {
      const store = keeping([first, second, third]);
      show(store);
      button("Delete module", articles()[0]).click();
      await settled();
      button("Delete module", articles()[1]).click();
      await settled();
      expect(order()).toEqual(["“First” was deleted.", "Second", "“Third” was deleted."]);

      button("Dismiss", offers()[1]).click();
      flushSync();
      expect(order()).toEqual(["“First” was deleted.", "Second"]);
      button("Undo").click();
      await settled();
      expect(order()).toEqual(["First", "Second"]);
      expect(store.restoreModule).toHaveBeenCalledExactlyOnceWith(SURFACE_ID, "m-1");
    });

    it("still offers a deleted module back after the pane was closed", async () => {
      const store = keeping([first]);
      show(store);
      button("Delete module").click();
      await settled();
      unmount(component!);
      show(store);
      button("Undo").click();
      await settled();
      expect(order()).toEqual(["First"]);
    });

    it("says why a module could not be put back, and still offers it", async () => {
      const store = keeping([first]);
      show(store);
      button("Delete module").click();
      await settled();
      store.restoreModule.mockRejectedValueOnce(refusal("the surface is archived"));
      button("Undo").click();
      await settled();
      expect(document.querySelector('[role="alert"]')!.textContent).toContain("the surface is archived");
      button("Undo").click();
      await settled();
      expect(order()).toEqual(["First"]);
      expect(document.querySelector('[role="alert"]')).toBeNull();
    });

    it("asks once for a module whose bin is pressed twice", async () => {
      const store = keeping([first]);
      const pending = Promise.withResolvers<void>();
      store.deleteModule.mockReturnValueOnce(pending.promise);
      show(store);
      const bin = button("Delete module");
      bin.click();
      bin.click();
      pending.resolve();
      await settled();
      expect(store.deleteModule).toHaveBeenCalledOnce();
    });

    it("offers a removed note back on its module", async () => {
      const store = keeping([first, second]);
      show(store);
      button("Remove", articles()[1]).click();
      await settled();
      expect(articles()[1].textContent).not.toContain("Check the tide");
      button("Undo", articles()[1]).click();
      await settled();
      expect(store.restoreAnnotation).toHaveBeenCalledExactlyOnceWith(SURFACE_ID, "n-1");
      expect(articles()[1].textContent).toContain("Check the tide");
      expect(offers()).toEqual([]);
    });
  });

  it("links every module in order to its own article, including the seventh", () => {
    const modules = Array.from({ length: 7 }, (_, index) =>
      module(`m-${index + 1}`, `# Harbour ${index + 1}`, index),
    );
    const store = fakeStore(surface(modules));
    component = mount(SurfacesPane, {
      target: document.body,
      props: { store, sessionId: SESSION_ID },
    });
    flushSync();

    const links = Array.from(document.querySelectorAll<HTMLAnchorElement>(
      'nav[aria-label="Modules"] a',
    ));
    expect.soft(links).toHaveLength(7);
    for (const index of modules.keys()) {
      const article = document.querySelectorAll("article")[index];
      const link = links[index];
      expect.soft(link?.textContent ?? "").toContain(`Harbour ${index + 1}`);
      expect.soft(link?.getAttribute("href")).toBe(`#${article.id || "missing-target"}`);
      if (link) expect(document.getElementById(link.hash.slice(1))).toBe(article);
      expect(button("Edit", article)).toBeInstanceOf(HTMLButtonElement);
      expect(button("Add note", article)).toBeInstanceOf(HTMLButtonElement);
    }

    // The links follow the rendered order when the shared surface changes.
    store.setActive(surface([modules[6], modules[0]]));
    flushSync();
    const reordered = document.querySelectorAll('nav[aria-label="Modules"] a');
    expect.soft(reordered).toHaveLength(2);
    expect.soft(reordered[0]?.textContent ?? "").toContain("Harbour 7");
    expect.soft(reordered[1]?.textContent ?? "").toContain("Harbour 1");
  });

  it("moves the second module up and deletes the first by its own ID", async () => {
    const store = fakeStore(surface([module("m-1", "# First", 0), module("m-2", "# Second", 1)]));
    component = mount(SurfacesPane, {
      target: document.body,
      props: { store, sessionId: SESSION_ID },
    });
    flushSync();

    const articles = document.querySelectorAll("article");
    expect(articles).toHaveLength(2);
    expect(button("Move module up", articles[1]).disabled).toBe(false);

    button("Move module up", articles[1]).click();
    await settled();
    expect(store.moveModule).toHaveBeenCalledWith(SURFACE_ID, "m-2", 0);

    button("Delete module", articles[0]).click();
    await settled();
    expect(store.deleteModule).toHaveBeenCalledWith(SURFACE_ID, "m-1");
  });

  it("continues typing at the same selection when the agent removes the module", async () => {
    const store = fakeStore(surface([module("m-1", "My work", 0)]));
    component = mount(SurfacesPane, { target: document.body, props: { store, sessionId: SESSION_ID } });
    flushSync();
    button("Edit").click();
    flushSync();
    const editor = document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)!;
    editor.focus();
    editor.setSelectionRange(3, 7);
    store.setActive(surface([]));
    await settled();
    const draft = document.querySelector<HTMLTextAreaElement>('[aria-label="Draft of a removed module"] textarea')!;
    expect(document.activeElement).toBe(draft);
    draft.setRangeText("plan");
    draft.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    button("Add as new module").click();
    await settled();
    expect(store.writeModule).toHaveBeenCalledWith(SURFACE_ID, null, "My plan", null);
  });

  it("keeps a draft whose module was removed meanwhile, as a new module or discarded", async () => {
    const opened = module("m-1", "# Mine", 0);
    const store = fakeStore(surface([opened]));
    // The save is refused because the module changed; by the time the store
    // refetches, the other party has removed the module altogether.
    store.writeModule.mockImplementationOnce(async () => {
      store.setActive(surface([]));
      return stale({ ...opened, source: "# Theirs", revision: 1 });
    });
    component = mount(SurfacesPane, {
      target: document.body,
      props: { store, sessionId: SESSION_ID },
    });
    flushSync();

    button("Edit").click();
    flushSync();
    const textarea = document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)!;
    textarea.value = "# Mine, edited";
    textarea.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    button("Save").click();
    await settled();

    const orphan = document.querySelector('[aria-label="Draft of a removed module"]');
    expect(orphan).not.toBeNull();
    expect((orphan!.querySelector("textarea") as HTMLTextAreaElement).value).toBe("# Mine, edited");

    button("Add as new module").click();
    await settled();
    expect(store.writeModule).toHaveBeenLastCalledWith(SURFACE_ID, null, "# Mine, edited", null);
    expect(document.querySelector('[aria-label="Draft of a removed module"]')).toBeNull();
  });

  it("keeps an edit the gateway refused, says why beside it, and reads the surface again", async () => {
    const store = fakeStore(surface([module("m-1", "# Gone soon", 0)]));
    store.writeModule.mockRejectedValueOnce(refusal("no module m-1 on surface"));
    component = mount(SurfacesPane, {
      target: document.body,
      props: { store, sessionId: SESSION_ID },
    });
    flushSync();

    button("Edit").click();
    flushSync();
    const editor = document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)!;
    editor.value = "# Typed and refused";
    editor.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    button("Save").click();
    await settled();

    const article = document.querySelector("article.module")!;
    expect(article.querySelector('[role="alert"]')?.textContent).toContain("no module m-1 on surface");
    expect(document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)?.value).toBe("# Typed and refused");
    expect(button("Save", article).disabled).toBe(false);
    expect(store.openSurface).toHaveBeenCalledWith(SURFACE_ID);

    button("Cancel", article).click();
    flushSync();
    store.deleteModule.mockRejectedValueOnce(refusal("surface belongs to another session"));
    button("Delete module").click();
    await settled();
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("another session");
    expect(store.openSurface).toHaveBeenCalledTimes(2);
  });

  it("saves against the revision the editor opened at, shows the newer version when refused, and replaces only on a second deliberate act", async () => {
    const opened = { ...module("m-1", "# Mine, as opened", 0), revision: 3 };
    const store = fakeStore(surface([opened]));
    const newer = { ...opened, source: "# The agent's, meanwhile", revision: 4 };
    store.writeModule.mockResolvedValueOnce(stale(newer));
    component = mount(SurfacesPane, {
      target: document.body,
      props: { store, sessionId: SESSION_ID },
    });
    flushSync();

    button("Edit").click();
    flushSync();
    const textarea = document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)!;
    textarea.value = "# Mine, edited";
    textarea.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    button("Save").click();
    await settled();

    expect(store.writeModule).toHaveBeenCalledWith(SURFACE_ID, "m-1", "# Mine, edited", 3);
    const notice = document.querySelector('[role="alert"]');
    expect(notice?.textContent).toContain("changed while you were editing");
    expect(notice?.textContent).toContain("The agent's, meanwhile");
    expect(document.querySelector(MODULE_EDITOR)).not.toBeNull();
    expect(
      Array.from(document.querySelectorAll("article button")).some(
        (candidate) => candidate.textContent?.trim() === "Save",
      ),
    ).toBe(false);

    button("Replace with my edit").click();
    await settled();
    expect(store.writeModule).toHaveBeenLastCalledWith(SURFACE_ID, "m-1", "# Mine, edited", 4);
    expect(document.querySelector("article textarea")).toBeNull();
  });

  // The first styles jsdom works out in a file are its slowest, and slower
  // still while other work shares the machine.
  it("updates conversation and surface cells through one shared table rule", { timeout: 15_000 }, async () => {
    const source = "| Name | Shift |\n| --- | --- |\n| Priya | Morning |";
    const conversations = createConversationStore();
    vi.spyOn(conversationApi, "getConversation").mockResolvedValue({
      id: SESSION_ID, agent_id: "gateway", agent_display_name: "Swage default",
      topic_id: null, created_at: "2026-10-20T12:00:00Z", last_activity: "2026-10-20T12:00:00Z",
      messages: [{ role: "assistant", content: source, timestamp: "2026-10-20T12:00:00Z", turn_state: "completed" }],
    });
    vi.spyOn(conversationApi, "listBranches").mockResolvedValue([]);
    vi.spyOn(pluginApi, "listReplyControls").mockResolvedValue([]);
    onTestFinished(() => { vi.restoreAllMocks(); });
    await conversations.selectConversation(SESSION_ID);
    const conversation = mount(MessageDisplay, { target: document.body, props: { store: conversations } });
    onTestFinished(() => unmount(conversation));
    component = mount(SurfacesPane, {
      target: document.body,
      props: { store: fakeStore(surface([module("m-1", source, 0)])), sessionId: SESSION_ID },
    });
    flushSync();
    const shared = tableStyles([
      messageDisplayStyles(document.querySelector(".message-display")!),
      surfacesPaneStyles(document.querySelector(".module-content")!),
    ].join("\n"));
    onTestFinished(() => shared.remove());
    const conversationCells = document.querySelectorAll(".message-display table :is(th, td)");
    const surfaceCells = document.querySelectorAll('section[aria-label="Surface"] table :is(th, td)');
    expect(conversationCells).toHaveLength(4);
    expect(surfaceCells).toHaveLength(4);
    const cells = [...conversationCells, ...surfaceCells];
    for (const cell of cells) {
      expect(getComputedStyle(cell).borderBottomStyle).toBe("solid");
      expect(getComputedStyle(cell).borderBottomWidth).toBe("1px");
    }
    // Change the production stylesheet's shared cell rule, never a rule
    // supplied by this test. Independently owned rules will not follow it.
    for (const rule of shared.sheet!.cssRules) {
      if (rule instanceof CSSStyleRule && rule.selectorText.includes(".prose-tables td")) {
        rule.style.setProperty("padding", "17px");
      }
    }
    shared.textContent = [...shared.sheet!.cssRules].map((rule) => rule.cssText).join("\n");
    for (const cell of cells) expect(getComputedStyle(cell).paddingRight).toBe("17px");
  });

  it("renders document tables as padded, separated cells", () => {
    const rota = "| Name | Shift | Cost | Status |\n| --- | --- | --- | --- |\n| Priya | Morning | 280 | Confirmed |";
    const store = fakeStore(surface([module("m-1", rota, 0)]));
    component = mount(SurfacesPane, {
      target: document.body,
      props: { store, sessionId: SESSION_ID },
    });
    flushSync();

    const content = document.querySelector("article .module-content");
    const table = document.querySelector("article table");
    expect(table).not.toBeNull();
    expect(Array.from(table!.querySelectorAll("th")).map((cell) => cell.textContent)).toEqual([
      "Name", "Shift", "Cost", "Status",
    ]);

    // Apply the shared rules and the pane's scoped stylesheet, as the
    // application does. Vitest does not apply either of them by default.
    const style = tableStyles(surfacesPaneStyles(content!));
    try {
      for (const cell of table!.querySelectorAll("th, td")) {
        const computed = getComputedStyle(cell);
        expect(computed.borderBottomStyle).toBe("solid");
        expect(computed.borderBottomWidth).toBe("1px");
        expect(computed.paddingRight).toBe("0.75rem");
        expect(computed.paddingTop).toBe("0.4rem");
        expect(computed.paddingBottom).toBe("0.4rem");
      }
    } finally {
      style.remove();
    }
  });
});


describe("what the surfaces pane says of a list or a library it could not read", () => {
  let component: MountedComponent | undefined;
  afterEach(() => { if (component) unmount(component); component = undefined; document.body.innerHTML = ""; });

  // A session none of whose surfaces are on show, with the list's read as given.
  function show(listRead: ReadState, overrides: Record<string, unknown> = {}) {
    const store = fakeStore(surface([]));
    Object.assign(store, { surfaces: [], listRead, ...overrides });
    store.setActive(null);
    const onOpenSurface = vi.fn();
    component = mount(SurfacesPane, { target: document.body, props: { store, sessionId: SESSION_ID, onOpenSurface } });
    flushSync();
    return { store, onOpenSurface };
  }
  const form = () => document.querySelector<HTMLFormElement>('form[aria-label="New surface"]');

  it("says the surfaces could not be loaded and offers to load them again, in place of saying there are none", () => {
    const { store } = show("failed");
    expect(document.body.textContent).not.toContain("This session has no surfaces yet");
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("Could not load this session's surfaces.");
    // Nothing offers to make a first surface the session may already have.
    expect(form()).toBeNull();
    expect(store.loadSurfaces).toHaveBeenCalledTimes(1);
    button("Try again").click();
    expect(store.loadSurfaces).toHaveBeenCalledTimes(2);
    expect(store.loadSurfaces).toHaveBeenLastCalledWith(SESSION_ID);
    // A surface can still be asked for.
    button("New").click();
    flushSync();
    expect(form()).not.toBeNull();
    expect(form()!.textContent).not.toContain("This session has no surfaces yet");
    expect(() => button("Cancel", form()!)).not.toThrow();
  });

  it("says the surfaces could not be loaded beside a surface made since, which is not the whole list", () => {
    show("failed", {
      surfaces: [{ id: SURFACE_ID, title: "Made since", updated_at: "2026-10-04T10:00:00Z" }],
    });
    expect(() => button("Made since")).not.toThrow();
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("Could not load this session's surfaces.");
    expect(() => button("Try again")).not.toThrow();
    expect(document.body.textContent).not.toContain("This session has no surfaces yet");
  });

  it("says the surfaces are loading until the list has been read", () => {
    show("pending");
    expect(document.querySelector('[role="status"]')?.textContent).toBe("Loading surfaces…");
    expect(document.body.textContent).not.toContain("This session has no surfaces yet");
    expect(form()).toBeNull();
  });

  it("offers to make the first surface where the list was read and is empty", () => {
    show("read");
    expect(form()!.textContent).toContain("This session has no surfaces yet");
    expect(document.querySelector('[role="alert"]')).toBeNull();
  });

  it("says the library could not be loaded where a new surface would be started from it", () => {
    const { store } = show("read", { libraryRead: "failed" });
    expect(form()!.querySelector("select")).toBeNull();
    expect(form()!.textContent).toContain("Could not load the library, so this surface will start blank.");
    button("Try again", form()!).click();
    expect(store.refreshLibrary).toHaveBeenCalledOnce();
  });

  it("warns beside the last library choices when a refresh fails", () => {
    show("read", { libraryRead: "failed", library: [{ id: "entry", name: "Standup" }] });
    expect(form()!.querySelector("select")?.textContent).toContain("Standup");
    expect(form()!.textContent).toContain("Could not refresh the library.");
    expect(form()!.textContent).not.toContain("will start blank");
  });

  it("says nothing of the library where it was read and holds nothing", () => {
    show("read");
    expect(form()!.textContent).not.toContain("Could not load the library");
  });

  it("opens nothing when a creation finishes after the person has left the pane", async () => {
    const { store, onOpenSurface } = show("read");
    const pending = Promise.withResolvers<SurfaceResponse>();
    store.createSurface.mockReturnValueOnce(pending.promise);
    const title = form()!.querySelector<HTMLInputElement>("label input")!;
    title.value = "Boreal plan";
    title.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    button("Create", form()!).click();
    flushSync();
    expect(store.createSurface).toHaveBeenCalledOnce();

    // The person goes to the library or to Settings: the pane is gone.
    unmount(component!);
    component = undefined;
    pending.resolve({ ...surface([]), id: "new-surface", title: "Boreal plan" });
    await settled();
    expect(store.openSurface).not.toHaveBeenCalled();
    expect(onOpenSurface).not.toHaveBeenCalled();
  });
});

describe("surface workspace corrections", () => {
  let component: MountedComponent | undefined;
  afterEach(() => { if (component) unmount(component); component = undefined; document.body.innerHTML = ""; });
  function show(store: SurfacesStore) {
    component = mount(SurfacesPane, { target: document.body, props: { store, sessionId: SESSION_ID } });
    flushSync();
  }
  it.each([true, false])("offers to retry the selected surface (previous version available: %s)", (hasVersion) => {
    const store = fakeStore(surface([]));
    store.activeRead = "failed";
    if (!hasVersion) store.setActive(null);
    show(store);
    expect(document.querySelector('[role="alert"]')?.textContent).toContain(
      hasVersion ? "Showing the last version." : "Could not load this surface.",
    );
    expect(document.body.textContent).not.toContain("Choose a surface above");
    expect(document.querySelector(".surface-head h3")?.textContent).toBe(hasVersion ? "Planning" : undefined);
    button("Try again").click();
    expect(store.openSurface).toHaveBeenCalledExactlyOnceWith(SURFACE_ID);
  });

  it("keeps visible save labels and reviewable values with a preservation statement", async () => {
    show(fakeStore(surface([])));
    button("Save to library").click(); await settled();
    const form = document.querySelector('form[aria-label="Save to the library"]')!;
    for (const [name, label, value] of [
      ["Library name", "Name", "Planning"],
      ["Library description", "Description", ""],
      ["Tag to add", "Add a tag", ""],
    ]) {
      const field = form.querySelector<HTMLInputElement | HTMLTextAreaElement>(`[aria-label="${name}"]`);
      expect(field?.labels?.[0]?.textContent?.trim(), name).toBe(label);
      expect(field?.value, name).toBe(value);
    }
    expect(form.querySelector('[aria-label="Library description"]')).toBeInstanceOf(HTMLTextAreaElement);
    expect(document.body.textContent).toContain("Notes stay with this session");
  });
  it("explains that a repeated name creates a separate library entry", async () => {
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [{ id: "saved", name: "Planning", description: "Plan", tags: [], created_at: "2026-10-01T10:00:00Z", updated_at: "2026-10-01T10:00:00Z", origin_topic_deleted: false }] });
    show(store); button("Save to library").click(); await settled();
    const description = document.querySelector<HTMLTextAreaElement>('[aria-label="Library description"]')!;
    description.value = "A plan"; description.dispatchEvent(new Event("input", { bubbles: true }));
    await settled(); button("Save").click(); await settled();
    expect(store.saveToLibrary).toHaveBeenCalledWith(SURFACE_ID, "Planning", "A plan", []);
    expect(document.querySelector('[role="status"] span')?.textContent).toBe(
      "Saved to the library as a second entry named “Planning”. The earlier one is unchanged.",
    );
    expect(document.querySelector('form[aria-label="Save to the library"]')).toBeNull();
    button("Dismiss").click(); await settled();
    expect(document.querySelector('[role="status"]')).toBeNull();
  });
  it("explains shape-only seeding but does not label a populated copy as empty", async () => {
    const store = fakeStore(Object.assign(surface([]), { shape_only: true, seeded_from_name: "Atlas" }));
    show(store);
    expect(document.body.textContent).toContain("start empty");
    store.setActive(Object.assign(surface([module("m", "# Saved content", 0)]), { shape_only: false, seeded_from_name: "Atlas" }));
    await settled(); expect(document.body.textContent).not.toContain("start empty");
    expect(document.body.textContent).toContain("Saved content");
  });
  it("renames from the header through the store", async () => {
    const renameSurface = vi.fn(async () => {});
    const store = Object.assign(fakeStore(surface([])), { renameSurface });
    show(store);
    const renameButton = button("Rename surface");
    expect(renameButton.textContent?.trim()).toBe("Rename");
    renameButton.click();
    await settled();
    const title = document.querySelector('[aria-label="Surface title"]') as HTMLInputElement;
    title.value = "Boreal plan"; title.dispatchEvent(new Event("input", { bubbles: true }));
    await settled(); button("Save title").click(); await settled();
    expect(renameSurface).toHaveBeenCalledWith(SURFACE_ID, "Boreal plan");
    button("Rename surface").click(); await settled();
    store.setActive({ ...surface([]), id: "other" }); await settled();
    expect(document.querySelector('[aria-label="Surface title"]')).toBeNull();
    expect(renameSurface).toHaveBeenCalledTimes(1);
  });
  it("ticks rendered checklists through the revision-guarded save", async () => {
    const store = fakeStore(surface([module("m", "- [ ] Draft approved by Maya\n- [x] Retain this", 0)]));
    show(store);
    const checkbox = document.querySelector('input[type="checkbox"]') as HTMLInputElement;
    expect(checkbox.disabled).toBe(false); checkbox.click(); await settled();
    expect(store.writeModule).toHaveBeenCalledWith(SURFACE_ID, "m", "- [x] Draft approved by Maya\n- [x] Retain this", 0);
  });
  it("says a tick was not saved when the module changed first, and opens no editor over it", async () => {
    const original = module("m", "- [ ] Draft approved by Maya", 0);
    const store = fakeStore(surface([original]));
    const newer = { ...original, source: "- [ ] Newer wording", revision: 1 };
    // The store reads the surface again whenever a write is refused as stale.
    store.writeModule.mockImplementationOnce(async () => {
      store.setActive(surface([newer]));
      return stale(newer);
    });
    show(store); (document.querySelector('input[type="checkbox"]') as HTMLInputElement).click(); await settled();
    expect(document.querySelector('[role="alert"]')?.textContent ?? "").toContain("changed before your tick was saved");
    expect(document.body.textContent).toContain("Newer wording");
    expect(document.querySelector(MODULE_EDITOR)).toBeNull();
    expect(store.writeModule).toHaveBeenCalledTimes(1);
  });
  it("saves a tick on one module while another is being edited, and leaves the edit alone", async () => {
    const store = fakeStore(surface([module("a", "# Being rewritten", 0), module("b", "- [ ] Tick me", 1)]));
    show(store);
    button("Edit").click(); await settled();
    const editor = document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)!;
    editor.value = "# Half written"; editor.dispatchEvent(new Event("input", { bubbles: true }));
    await settled();
    (document.querySelector('input[type="checkbox"]') as HTMLInputElement).click(); await settled();
    expect(store.writeModule).toHaveBeenCalledExactlyOnceWith(SURFACE_ID, "b", "- [x] Tick me", 0);
    expect(document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)?.value).toBe("# Half written");
  });
  it("names who edited a note beside who left it", async () => {
    const plan = module("m", "# Plan", 0);
    const at = "2026-10-01T10:00:00Z";
    plan.annotations = [
      { id: "changed", module_id: "m", body: "Reworded", tags: [], author: "user", edited_by: "gateway", created_at: at, updated_at: at },
      { id: "own", module_id: "m", body: "As left", tags: [], author: "user", edited_by: "user", created_at: at, updated_at: at },
    ];
    show(fakeStore(surface([plan])));
    await settled();
    const authors = [...document.querySelectorAll(".annotation-author")].map((author) => author.textContent);
    expect(authors).toEqual(["user, edited by gateway", "user"]);
  });
  it.each(["rename", "resolution"] as const)("preserves module and note drafts after a failed %s", async (operation) => {
    const plan = module("m", "# Plan", 0);
    plan.annotations = [
      { id: "note", module_id: "m", body: "Act on this", tags: [], author: "gateway", created_at: "2026-10-01T10:00:00Z", updated_at: "2026-10-01T10:00:00Z" },
    ];
    const initial = surface([plan]);
    const store = fakeStore(initial);
    const failure = refusal(`${operation} temporarily unavailable`);
    if (operation === "rename") store.renameSurface.mockRejectedValueOnce(failure);
    else store.resolveAnnotation.mockRejectedValueOnce(failure);
    store.openSurface.mockImplementationOnce(async () => {
      store.setActive({ ...initial, modules: [{ ...plan, source: "# Refreshed plan", revision: 1 }] });
    });
    show(store);
    button("Add note").click();
    await settled();
    const note = document.querySelector('input[aria-label="Note on this module"]') as HTMLInputElement;
    note.value = "Unsaved note";
    note.dispatchEvent(new Event("input", { bubbles: true }));
    button("Edit", document.querySelector(".module-actions")!).click();
    await settled();
    const editor = document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)!;
    editor.value = "# Unsaved module edit";
    editor.dispatchEvent(new Event("input", { bubbles: true }));
    await settled();

    if (operation === "rename") {
      button("Rename surface").click();
      await settled();
      const title = document.querySelector('[aria-label="Surface title"]') as HTMLInputElement;
      title.value = "Renamed plan";
      title.dispatchEvent(new Event("input", { bubbles: true }));
      await settled();
      button("Save title").click();
    } else button("Resolve").click();
    await settled();

    expect(document.querySelector('[role="alert"]')?.textContent).toContain(failure.message);
    expect(store.openSurface).toHaveBeenCalledWith(SURFACE_ID);
    expect.soft(document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)?.value, "module draft").toBe("# Unsaved module edit");
    expect.soft(document.querySelector<HTMLInputElement>('input[aria-label="Note on this module"]')?.value, "note draft").toBe("Unsaved note");
    expect(store.writeModule).not.toHaveBeenCalled();
    expect(store.annotate).not.toHaveBeenCalled();
  });

  it("preserves an open note draft after a failed checklist toggle", async () => {
    const initial = surface([module("m", "- [ ] Draft approved by Maya", 0)]);
    const store = fakeStore(initial);
    store.writeModule.mockRejectedValueOnce(refusal("Checklist save unavailable"));
    store.openSurface.mockImplementationOnce(async () => { store.setActive({ ...initial }); });
    show(store);
    button("Add note").click(); await settled();
    const note = document.querySelector<HTMLInputElement>('input[aria-label="Note on this module"]')!;
    note.value = "Unsaved checklist note";
    note.dispatchEvent(new Event("input", { bubbles: true }));
    await settled();
    document.querySelector<HTMLInputElement>('input[type="checkbox"]')!.click();
    await settled();
    expect(store.writeModule).toHaveBeenCalledWith(SURFACE_ID, "m", "- [x] Draft approved by Maya", 0);
    expect(store.openSurface).toHaveBeenCalledWith(SURFACE_ID);
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("Checklist save unavailable");
    expect(document.querySelector<HTMLInputElement>('input[aria-label="Note on this module"]')?.value, "open note draft").toBe("Unsaved checklist note");
  });

  it.each(["rename", "resolution"] as const)("clears the failure notice after a successful %s retry", async (operation) => {
    const plan = module("m", "# Plan", 0);
    plan.annotations = [{ id: "note", module_id: "m", body: "Act on this", tags: [], author: "gateway", created_at: "2026-10-01T10:00:00Z", updated_at: "2026-10-01T10:00:00Z" }];
    const store = fakeStore(surface([plan]));
    const mutation = operation === "rename" ? store.renameSurface : store.resolveAnnotation;
    mutation.mockRejectedValueOnce(refusal("The change was not applied."));
    show(store);
    if (operation === "rename") { button("Rename surface").click(); await settled(); }
    const submit = () => button(operation === "rename" ? "Save title" : "Resolve").click();
    submit(); await settled();
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("The change was not applied.");
    submit(); await settled();
    expect(mutation).toHaveBeenCalledTimes(2);
    expect(document.querySelector('[role="alert"]'), "successful retry failure notice").toBeNull();
  });

  it("requests resolution of an open note and filters recorded resolved notes", async () => {
    const m = module("m", "# Plan", 0);
    m.annotations = [
      { id: "note", module_id: "m", body: "Act on this", tags: [], author: "gateway", created_at: "2026-10-01T10:00:00Z", updated_at: "2026-10-01T10:00:00Z" },
      { id: "resolved", module_id: "m", body: "Already acted on", tags: [], author: "user", resolved_at: "2026-10-15T10:00:00Z", created_at: "2026-10-01T10:00:00Z", updated_at: "2026-10-15T10:00:00Z" },
    ];
    const resolveAnnotation = vi.fn(async () => {});
    const store = Object.assign(fakeStore(surface([m])), { resolveAnnotation });
    show(store); expect(document.body.textContent).toContain("Resolve"); button("Resolve").click(); await settled();
    expect(resolveAnnotation).toHaveBeenCalledWith(SURFACE_ID, "note");
    expect(document.body.textContent).toContain("Act on this");
    expect(document.body.textContent).not.toContain("Already acted on");
  });

  it("does not toggle a matching task example inside a nested code block", async () => {
    const source = "- [x] Parent\n\n  ```md\n  - [ ] Nested\n  ```\n\n  - [ ] Nested";
    const store = fakeStore(surface([module("m", source, 0)]));
    show(store);
    const boxes = document.querySelectorAll<HTMLInputElement>('input[type="checkbox"]');
    expect(boxes).toHaveLength(2);
    boxes[1].click(); await settled();
    expect(store.writeModule).toHaveBeenCalledWith(SURFACE_ID, "m", source.slice(0, source.lastIndexOf("[ ]")) + source.slice(source.lastIndexOf("[ ]")).replace("[ ]", "[x]"), 0);
  });
  it("maps quoted tasks without changing a later unquoted task", async () => {
    const source = "> - [ ] Quoted task\n\n- [ ] Later task";
    const store = fakeStore(surface([module("m", source, 0)]));
    show(store);
    const boxes = document.querySelectorAll<HTMLInputElement>('input[type="checkbox"]');
    expect(boxes).toHaveLength(2);
    boxes[0].click(); await settled();
    expect(store.writeModule).toHaveBeenCalledWith(SURFACE_ID, "m", "> - [x] Quoted task\n\n- [ ] Later task", 0);
  });
  it("preserves CRLF and Unicode when unticking a later task", async () => {
    const source = "- [ ] Café 🌿\r\n- [x] Retain";
    const store = fakeStore(surface([module("m", source, 0)]));
    show(store);
    document.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')[1].click(); await settled();
    expect(store.writeModule).toHaveBeenCalledWith(SURFACE_ID, "m", source.replace("[x] Retain", "[ ] Retain"), 0);
  });
  it("maps nested and ordered tasks to source while leaving code examples alone", async () => {
    const source = "```md\n- [ ] Example\n```\n\n- [x] First\n  - [ ] Nested\n\n1. [ ] Ordered";
    const store = fakeStore(surface([module("m", source, 0)]));
    show(store);
    const boxes = document.querySelectorAll<HTMLInputElement>('input[type="checkbox"]');
    expect(boxes).toHaveLength(3);
    boxes[1].click(); await settled();
    expect(store.writeModule).toHaveBeenLastCalledWith(SURFACE_ID, "m", source.replace("- [ ] Nested", "- [x] Nested"), 0);
    document.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')[0].click(); await settled();
    expect(store.writeModule).toHaveBeenLastCalledWith(SURFACE_ID, "m", source.replace("- [x] First", "- [ ] First"), 0);
    document.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')[2].click(); await settled();
    expect(store.writeModule).toHaveBeenLastCalledWith(SURFACE_ID, "m", source.replace("1. [ ] Ordered", "1. [x] Ordered"), 0);
  });

});

describe("what a person is writing in the surfaces pane stays, on what they wrote it for", () => {
  let component: MountedComponent | undefined;
  afterEach(() => { if (component) unmount(component); component = undefined; document.body.innerHTML = ""; });

  const OTHER_SURFACE = "22222222-2222-4222-8222-222222222222";
  const OTHER_SESSION = "44444444-4444-4444-8444-444444444444";
  const at = "2026-10-01T10:00:00Z";

  function show(store: SurfacesStore) {
    component = mount(SurfacesPane, { target: document.body, props: { store, sessionId: SESSION_ID } });
    flushSync();
  }
  function type(field: HTMLInputElement | HTMLTextAreaElement, text: string): void {
    field.value = text;
    field.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
  }
  function field(label: string): HTMLInputElement | null {
    return document.querySelector<HTMLInputElement>(`[aria-label="${label}"]`);
  }
  const newSurfaceForm = () => document.querySelector<HTMLFormElement>('form[aria-label="New surface"]');
  const libraryForm = () => document.querySelector<HTMLFormElement>('form[aria-label="Save to the library"]');
  const other = (modules: SurfaceModuleView[] = []): SurfaceResponse => ({ ...surface(modules), id: OTHER_SURFACE, title: "Other" });

  it("keeps a new surface's title, a new name and a library form when the conversation is replaced by a message", async () => {
    const store = fakeStore(surface([]));
    // As the app hands the pane its session: the id, read out of a
    // conversation that is replaced whole at every message.
    const conversation = writable({ id: SESSION_ID, messages: 0 });
    const shown = fromStore(conversation);
    component = mount(SurfacesPane, {
      target: document.body,
      props: { store, get sessionId() { return shown.current.id; } },
    });
    flushSync();
    button("New").click();
    flushSync();
    type(newSurfaceForm()!.querySelector("input")!, "Boreal plan");
    button("Save to library").click();
    flushSync();
    type(field("Library description")!, "A plan for the north");
    button("Rename surface").click();
    flushSync();
    type(field("Surface title")!, "Planning, second go");

    conversation.set({ id: SESSION_ID, messages: 1 });
    await settled();

    expect(newSurfaceForm()?.querySelector("input")?.value).toBe("Boreal plan");
    expect(field("Library description")?.value).toBe("A plan for the north");
    expect(field("Surface title")?.value).toBe("Planning, second go");
    // The list is the store's to read again when something changes in it.
    expect(store.loadSurfaces).toHaveBeenCalledOnce();
  });

  it("keeps the form for a new surface with its own session", async () => {
    const store = fakeStore(surface([]));
    const session = writable(SESSION_ID);
    const shown = fromStore(session);
    component = mount(SurfacesPane, {
      target: document.body,
      props: { store, get sessionId() { return shown.current; } },
    });
    flushSync();
    button("New").click();
    flushSync();
    type(newSurfaceForm()!.querySelector("input")!, "Boreal plan");

    session.set(OTHER_SESSION);
    await settled();
    expect(newSurfaceForm()).toBeNull();
    expect(store.loadSurfaces).toHaveBeenLastCalledWith(OTHER_SESSION);

    session.set(SESSION_ID);
    await settled();
    expect(newSurfaceForm()?.querySelector("input")?.value).toBe("Boreal plan");
  });

  it("empties the form of a surface that was made after the person left, so it is not made twice", async () => {
    const store = fakeStore(surface([]));
    Object.assign(store, { surfaces: [] });
    store.setActive(null);
    const pending = Promise.withResolvers<SurfaceResponse>();
    store.createSurface.mockReturnValueOnce(pending.promise);
    show(store);
    type(newSurfaceForm()!.querySelector("input")!, "Boreal plan");
    button("Create", newSurfaceForm()!).click();
    flushSync();
    unmount(component!);
    component = undefined;
    pending.resolve({ ...surface([]), id: "new-surface", title: "Boreal plan" });
    await settled();

    show(store);
    expect(newSurfaceForm()?.querySelector("input")?.value).toBe("");
    expect(button("Create", newSurfaceForm()!).textContent?.trim()).toBe("Create");
  });

  it("shows an edit only on the surface it was written for, and has it there on coming back", async () => {
    const first = surface([module("m-1", "# First", 0)]);
    const store = fakeStore(first);
    show(store);
    button("Edit").click();
    flushSync();
    type(document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)!, "# Half written");

    store.setActive(other([module("m-2", "# Second", 0)]));
    await settled();
    expect(document.body.textContent).not.toContain("has been removed");
    expect(document.querySelector('[aria-label="Draft of a removed module"]')).toBeNull();
    expect(document.querySelector(MODULE_EDITOR)).toBeNull();
    expect(document.body.textContent).toContain("Second");

    store.setActive(first);
    await settled();
    expect(document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)?.value).toBe("# Half written");
  });

  it("saves to the library the surface its form was opened on, and offers the form afresh on another", async () => {
    const store = fakeStore(surface([]));
    show(store);
    button("Save to library").click();
    flushSync();
    type(field("Library description")!, "The first one");

    store.setActive(other());
    await settled();
    expect(libraryForm()).toBeNull();
    expect(button("Save to library").isConnected).toBe(true);

    store.setActive(surface([]));
    await settled();
    expect(field("Library name")?.value).toBe("Planning");
    expect(field("Library description")?.value).toBe("The first one");
    button("Save", libraryForm()!).click();
    await settled();
    expect(store.saveToLibrary).toHaveBeenCalledExactlyOnceWith(SURFACE_ID, "Planning", "The first one", []);
  });

  it("says a save to the library was refused, beside the form as it was filled in", async () => {
    const store = fakeStore(surface([]));
    store.saveToLibrary.mockRejectedValueOnce(refusal("The library refused this name"));
    show(store);
    button("Save to library").click();
    flushSync();
    type(field("Library description")!, "A plan");
    const form = libraryForm()!;
    const tags = () => Array.from(form.querySelectorAll('[aria-label="Library tags"] li > span'), (tag) => tag.textContent);
    type(field("Tag to add")!, "plans");
    button("Add tag", form).click();
    flushSync();
    // A second, typed and not added before Save is pressed.
    type(field("Tag to add")!, "north");
    button("Save", form).click();
    await settled();

    expect(form.isConnected).toBe(true);
    expect(form.querySelector('[role="alert"]')?.textContent).toBe("The library refused this name");
    expect(field("Library description")?.value).toBe("A plan");
    expect(tags()).toEqual(["plans"]);
    expect(field("Tag to add")?.value).toBe("north");
    expect(document.querySelector('[role="status"]')).toBeNull();

    button("Save", form).click();
    await settled();
    expect(store.saveToLibrary).toHaveBeenLastCalledWith(SURFACE_ID, "Planning", "A plan", ["plans", "north"]);
    expect(form.isConnected).toBe(false);
    expect(document.querySelector('[role="status"] span')?.textContent).toBe("Saved to the library as “Planning”.");
  });

  it("shows a tag in the lower case the library keeps it in, and does not add another spelling of it", async () => {
    const store = fakeStore(surface([]));
    show(store);
    button("Save to library").click();
    flushSync();
    type(field("Library description")!, "A plan");
    const form = libraryForm()!;
    const tags = () => Array.from(form.querySelectorAll('[aria-label="Library tags"] li > span'), (tag) => tag.textContent);

    type(field("Tag to add")!, " Research ");
    button("Add tag", form).click();
    flushSync();
    expect(tags()).toEqual(["research"]);
    type(field("Tag to add")!, "RESEARCH");
    button("Add tag", form).click();
    flushSync();
    expect(tags()).toEqual(["research"]);
    // One typed and not yet added goes the same way with the save.
    type(field("Tag to add")!, "Daily");
    button("Save", form).click();
    await settled();

    expect(store.saveToLibrary).toHaveBeenLastCalledWith(SURFACE_ID, "Planning", "A plan", ["research", "daily"]);
  });

  it("saves a surface to the library with each tag as it was added, a comma in one included", async () => {
    const store = fakeStore(surface([]));
    show(store);
    button("Save to library").click();
    flushSync();
    type(field("Library description")!, "A plan");
    const form = libraryForm()!;
    const tags = () => Array.from(form.querySelectorAll('[aria-label="Library tags"] li > span'), (tag) => tag.textContent);
    const submitted = vi.fn();
    form.addEventListener("submit", submitted);

    // Enter adds the tag being typed, and does not send the form.
    type(field("Tag to add")!, "  plans, 2026 ");
    const enter = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
    field("Tag to add")!.dispatchEvent(enter);
    flushSync();
    expect(enter.defaultPrevented).toBe(true);
    expect(submitted).not.toHaveBeenCalled();
    expect(tags()).toEqual(["plans, 2026"]);
    expect(field("Tag to add")?.value).toBe("");
    // With nothing typed, Enter is the form's own.
    const bare = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
    field("Tag to add")!.dispatchEvent(bare);
    expect(bare.defaultPrevented).toBe(false);

    type(field("Tag to add")!, "north");
    button("Add tag", form).click();
    flushSync();
    // A tag it has already is not added twice.
    type(field("Tag to add")!, "north");
    button("Add tag", form).click();
    flushSync();
    type(field("Tag to add")!, "draft");
    button("Add tag", form).click();
    flushSync();
    button("Remove tag draft", form).click();
    flushSync();
    expect(tags()).toEqual(["plans, 2026", "north"]);

    button("Save", form).click();
    await settled();
    expect(store.saveToLibrary).toHaveBeenCalledExactlyOnceWith(SURFACE_ID, "Planning", "A plan", ["plans, 2026", "north"]);
    expect(libraryForm()).toBeNull();
  });

  it("keeps a tag added to the library form while its save was out, with the form", async () => {
    const store = fakeStore(surface([]));
    const pending = Promise.withResolvers<void>();
    store.saveToLibrary.mockReturnValueOnce(pending.promise);
    show(store);
    button("Save to library").click();
    flushSync();
    type(field("Library description")!, "A plan");
    const form = libraryForm()!;
    button("Save", form).click();
    flushSync();
    type(field("Tag to add")!, "north");
    button("Add tag", form).click();
    flushSync();
    pending.resolve();
    await settled();

    expect(form.isConnected).toBe(true);
    expect(form.querySelector('[aria-label="Library tags"] li > span')?.textContent).toBe("north");
    expect(button("Save", form).disabled).toBe(false);
    expect(document.querySelector('[role="status"] span')?.textContent).toBe("Saved to the library as “Planning”.");
  });

  it("keeps a note that could not be saved in its box, with the reason beside it", async () => {
    const store = fakeStore(surface([module("m", "# Plan", 0)]));
    store.annotate.mockRejectedValueOnce(refusal("Notes are unavailable"));
    show(store);
    button("Add note").click();
    await settled();
    type(field("Note on this module")!, "Check the dates");
    button("Save note").click();
    await settled();

    expect(field("Note on this module")?.value).toBe("Check the dates");
    expect(document.querySelector('article.module [role="alert"]')?.textContent).toBe("Notes are unavailable");

    button("Save note").click();
    await settled();
    expect(store.annotate).toHaveBeenLastCalledWith(SURFACE_ID, "m", "Check the dates");
    expect(field("Note on this module")).toBeNull();
    expect(document.querySelector('[role="alert"]')).toBeNull();
  });

  it("says what could not be saved when the gateway gave no answer, in place of the browser's words", async () => {
    const store = fakeStore(surface([module("m", "# Plan", 0)]));
    store.annotate.mockRejectedValueOnce(new TypeError("Failed to fetch"));
    show(store);
    button("Add note").click();
    await settled();
    type(field("Note on this module")!, "Check the dates");
    button("Save note").click();
    await settled();

    expect(field("Note on this module")?.value).toBe("Check the dates");
    expect(document.querySelector('article.module [role="alert"]')?.textContent).toBe("Could not save this note.");
  });

  it("keeps a rewording that could not be saved, with the reason beside it", async () => {
    const plan = module("m", "# Plan", 0);
    plan.annotations = [{ id: "note", module_id: "m", body: "Act on this", tags: ["plan"], author: "user", created_at: at, updated_at: at }];
    const store = fakeStore(surface([plan]));
    store.updateAnnotation.mockRejectedValueOnce(refusal("Notes are unavailable"));
    show(store);
    button("Edit", document.querySelector(".annotation-actions")!).click();
    await settled();
    type(field("Note text")!, "Act on this today");
    button("Save", document.querySelector('form[aria-label="Edit note"]')!).click();
    await settled();

    expect(field("Note text")?.value).toBe("Act on this today");
    expect(document.querySelector('[data-annotation-id="note"] [role="alert"]')?.textContent).toBe("Notes are unavailable");

    button("Save", document.querySelector('form[aria-label="Edit note"]')!).click();
    await settled();
    expect(store.updateAnnotation).toHaveBeenLastCalledWith(SURFACE_ID, "note", "Act on this today", ["plan"]);
    expect(field("Note text")).toBeNull();
  });

  it("keeps what is typed into a note while its save is out", async () => {
    const store = fakeStore(surface([module("m", "# Plan", 0)]));
    const pending = Promise.withResolvers<void>();
    store.annotate.mockReturnValueOnce(pending.promise);
    show(store);
    button("Add note").click();
    await settled();
    type(field("Note on this module")!, "First thought");
    button("Save note").click();
    flushSync();
    expect(button("Save note").disabled).toBe(true);
    type(field("Note on this module")!, "First thought, and a second");
    pending.resolve();
    await settled();

    expect(store.annotate).toHaveBeenCalledExactlyOnceWith(SURFACE_ID, "m", "First thought");
    expect(field("Note on this module")?.value).toBe("First thought, and a second");
    expect(button("Save note").disabled).toBe(false);
  });

  it("goes on from its own save when more was typed into a module while the save was out", async () => {
    const opened = { ...module("m", "# Plan", 0), revision: 3 };
    const store = fakeStore(surface([opened]));
    const pending = Promise.withResolvers<WriteSurfaceModuleResponse>();
    store.writeModule.mockReturnValueOnce(pending.promise);
    show(store);
    button("Edit").click();
    flushSync();
    const editor = () => document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)!;
    type(editor(), "# Plan, first save");
    button("Save").click();
    flushSync();
    type(editor(), "# Plan, first save, and more");
    // The write landed, and the store has read the module back as saved.
    const saved = { ...opened, source: "# Plan, first save", revision: 4 };
    store.setActive(surface([saved]));
    pending.resolve(written(saved));
    await settled();
    expect(editor().value).toBe("# Plan, first save, and more");

    button("Save").click();
    await settled();
    expect(store.writeModule).toHaveBeenLastCalledWith(SURFACE_ID, "m", "# Plan, first save, and more", 4);
    expect(document.querySelector(MODULE_EDITOR)).toBeNull();
  });

  it("has an edit and a note waiting when the pane is closed and opened again", async () => {
    const store = fakeStore(surface([module("m", "# Plan", 0)]));
    show(store);
    button("Add note").click();
    await settled();
    type(field("Note on this module")!, "Check the dates");
    button("Edit").click();
    flushSync();
    type(document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)!, "# Half written");

    // To the library, to Settings, or the pane hidden: it is gone.
    unmount(component!);
    show(store);
    await settled();
    expect(document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR)?.value).toBe("# Half written");
    expect(field("Note on this module")?.value).toBe("Check the dates");
    // The note was asked for before. Shown again, it takes the keyboard from nowhere.
    expect(document.activeElement).toBe(document.body);
  });

  it("gives the keyboard to a note as it is asked for, and again when it is asked for a second time", async () => {
    const store = fakeStore(surface([module("m", "# Plan", 0)]));
    show(store);
    button("Add note").click();
    await settled();
    expect(document.activeElement).toBe(field("Note on this module"));
    type(field("Note on this module")!, "Check the dates");
    field("Note on this module")!.blur();

    button("Add note").click();
    await settled();
    expect(document.activeElement).toBe(field("Note on this module"));
    expect(field("Note on this module")?.value).toBe("Check the dates");
  });

  it("shows a note whose module was removed, for the person to drop", async () => {
    const store = fakeStore(surface([module("m", "# Plan", 0)]));
    show(store);
    button("Add note").click();
    await settled();
    type(field("Note on this module")!, "Check the dates");

    store.setActive(surface([]));
    await settled();
    const orphan = document.querySelector('[aria-label="Note for a removed module"]')!;
    expect(orphan.textContent).toContain("The module this note was for has been removed.");
    expect(orphan.querySelector("input")?.value).toBe("Check the dates");
    button("Discard note", orphan).click();
    flushSync();
    expect(document.querySelector('[aria-label="Note for a removed module"]')).toBeNull();
  });

  it("shows a rewording whose note was resolved meanwhile, for the person to drop", async () => {
    const plan = module("m", "# Plan", 0);
    const note = { id: "note", module_id: "m", body: "Act on this", tags: [], author: "gateway", created_at: at, updated_at: at };
    plan.annotations = [note];
    const store = fakeStore(surface([plan]));
    show(store);
    button("Edit", document.querySelector(".annotation-actions")!).click();
    await settled();
    type(field("Note text")!, "Act on this today");

    store.setActive(surface([{ ...plan, annotations: [{ ...note, resolved_at: at }] }]));
    await settled();
    const orphan = document.querySelector('[aria-label="Rewording of a note that is gone"]')!;
    expect(orphan.querySelector("input")?.value).toBe("Act on this today");
    button("Discard wording", orphan).click();
    flushSync();
    expect(document.querySelector('[aria-label="Rewording of a note that is gone"]')).toBeNull();
  });
});

describe("what the library page says of a catalogue it could not read", () => {
  let component: ReturnType<typeof mount> | undefined;
  afterEach(() => { if (component) unmount(component); component = undefined; document.body.innerHTML = ""; });

  it("says the library could not be loaded and offers to load it again, in place of saying nothing is saved", () => {
    const store = fakeStore(surface([]));
    Object.assign(store, { libraryRead: "failed" });
    component = mount(SurfaceLibrary, { target: document.body, props: { store, sessionId: null } });
    flushSync();
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("Could not load the library.");
    expect(document.querySelector(".empty-title")).toBeNull();
    expect(store.refreshLibrary).toHaveBeenCalledTimes(1);
    button("Try again").click();
    expect(store.refreshLibrary).toHaveBeenCalledTimes(2);
  });

  it("keeps earlier entries visible with a retry and makes no claim about a filtered list", () => {
    const store = fakeStore(surface([]));
    Object.assign(store, { libraryRead: "failed", library: [{ id: "saved", name: "Plan", description: "A plan", tags: [], created_at: "2026-10-01T10:00:00Z", updated_at: "2026-10-01T10:00:00Z", origin_topic_deleted: false }] });
    component = mount(SurfaceLibrary, { target: document.body, props: { store, sessionId: null } });
    flushSync();
    expect(document.querySelector(".entry-name")?.textContent).toBe("Plan");
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("Could not refresh");
    const filter = document.querySelector<HTMLInputElement>('input[type="search"]')!;
    filter.value = "New plan";
    filter.dispatchEvent(new Event("input"));
    flushSync();
    expect(document.querySelector(".entry-name")).toBeNull();
    expect(document.body.textContent).not.toContain("Nothing in the library matches");
    button("Try again").click();
    expect(store.refreshLibrary).toHaveBeenCalledTimes(2);
  });

  it("says the library is loading until it has been read, then that nothing is saved", () => {
    const store = fakeStore(surface([]));
    Object.assign(store, { libraryRead: "pending" });
    component = mount(SurfaceLibrary, { target: document.body, props: { store, sessionId: null } });
    flushSync();
    expect(document.querySelector('[role="status"]')?.textContent).toBe("Loading library…");
    expect(document.querySelector(".empty-title")).toBeNull();
    unmount(component);
    component = mount(SurfaceLibrary, { target: document.body, props: { store: fakeStore(surface([])), sessionId: null } });
    flushSync();
    expect(document.querySelector(".empty-title")).not.toBeNull();
  });

  it("opens nothing when an entry finishes being added after the person has left the library", async () => {
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [{ id: "saved", name: "Plan", description: "A plan", tags: [], created_at: "2026-10-01T10:00:00Z", updated_at: "2026-10-01T10:00:00Z", origin_topic_deleted: false }] });
    const pending = Promise.withResolvers<SurfaceResponse>();
    store.createSurface.mockReturnValueOnce(pending.promise);
    const onSurfaceAdded = vi.fn();
    component = mount(SurfaceLibrary, { target: document.body, props: { store, sessionId: SESSION_ID, onSurfaceAdded } });
    flushSync();
    button("Add to session").click();
    flushSync();
    unmount(component);
    component = undefined;
    pending.resolve({ ...surface([]), id: "new-surface" });
    await settled();
    expect(store.createSurface).toHaveBeenCalledExactlyOnceWith(SESSION_ID, "Plan", "saved");
    expect(store.openSurface).not.toHaveBeenCalled();
    expect(onSurfaceAdded).not.toHaveBeenCalled();
  });
});

describe("changing a library entry from the library page", () => {
  let component: ReturnType<typeof mount> | undefined;
  afterEach(() => { if (component) unmount(component); component = undefined; document.body.innerHTML = ""; });

  function showEntry(tags: string[] = ["ops"]) {
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [{ id: "saved", name: "Plan", description: "A plan", tags, created_at: "2026-10-01T10:00:00Z", updated_at: "2026-10-01T10:00:00Z", origin_topic_deleted: false }] });
    component = mount(SurfaceLibrary, { target: document.body, props: { store, sessionId: null } });
    flushSync();
    return { store, ...openEntry() };
  }

  function openEntry() {
    button("Edit").click();
    flushSync();
    const form = document.querySelector<HTMLFormElement>('form[aria-label="Edit Plan"]')!;
    const field = (label: string) => form.querySelector<HTMLInputElement | HTMLTextAreaElement>(`[aria-label="${label}"]`)!;
    const type = (label: string, value: string) => {
      field(label).value = value;
      field(label).dispatchEvent(new Event("input", { bubbles: true }));
      flushSync();
    };
    return { form, field, type };
  }

  async function editingLiveEntry(tags = ["ops"]) {
    const initial: LibraryEntrySummary = {
      id: "saved", name: "Plan", description: "A plan", tags, origin_topic_deleted: false,
      created_at: "2026-10-01T10:00:00Z", updated_at: "2026-10-01T10:00:00Z",
    };
    const saved = { ...initial, tags: ["ops", "daily"], updated_at: "2026-10-02T10:00:00.000001Z", modules: [] };
    const pending = Promise.withResolvers<LibraryEntryResponse>();
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry").mockReturnValueOnce(pending.promise)
      .mockResolvedValue(saved);
    // Hold the read after Save so it cannot mask a row overwritten by a late answer.
    const list = vi.spyOn(surfacesApi, "listLibrary").mockResolvedValueOnce({ entries: [initial] })
      .mockImplementation(() => new Promise(() => {}));
    const store = createSurfacesStore({
      channelFactory: () => ({ onSignal() {}, onReconnect() {}, close() {} }),
    });
    onTestFinished(() => {
      store.stopListening();
      list.mockRestore();
      update.mockRestore();
    });
    component = mount(SurfaceLibrary, { target: document.body, props: { store, sessionId: null } });
    await settled();
    async function refresh(entry: LibraryEntrySummary) {
      list.mockResolvedValueOnce({ entries: [entry] });
      await store.refreshLibrary();
      flushSync();
    }
    return { store, pending, update, saved, refresh, ...openEntry() };
  }

  it.each(["confirm input", "remove and re-add", "remove refreshed input and re-add"])(
    "keeps a tag confirmed during a save after a live refresh (%s)", async (action) => {
      const { form, type, pending, update, saved, refresh } = await editingLiveEntry();
      type("Tag to add", "daily");
      if (action === "remove and re-add") {
        button("Add tag", form).click();
        flushSync();
      }
      button("Save", form).click();
      await refresh(saved);
      if (action !== "confirm input") {
        button("Remove tag daily", form).click();
        flushSync();
        expect(form.textContent).not.toContain("daily");
        type("Tag to add", " DAILY ");
      }
      button("Add tag", form).click();
      flushSync();
      type("Entry description", "Morning");
      pending.resolve(saved);
      await settled();
      expect(button("Remove tag daily", form)).toBeTruthy();
      button("Save", form).click();
      await settled();
      expect(update).toHaveBeenLastCalledWith("saved", { description: "Morning" });
    },
  );

  it("keeps a pending removal when the tag is put back and taken off after refresh", async () => {
    const { form, type, pending, update, saved, refresh } = await editingLiveEntry(["ops", "daily"]);
    button("Remove tag daily", form).click();
    flushSync();
    button("Save", form).click();
    const withoutDaily = { ...saved, tags: ["ops"] };
    await refresh(withoutDaily);
    type("Tag to add", "daily");
    button("Add tag", form).click();
    flushSync();
    button("Remove tag daily", form).click();
    flushSync();
    type("Entry description", "Morning");
    pending.resolve(withoutDaily);
    await settled();
    expect(form.textContent).not.toContain("daily");
    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", { description: "Morning" });
  });

  for (const action of ["add", "remove"] as const) {
    it.each([true, false])(`respects a newer reversal of a pending ${action} unless chosen again (chosen again: %s)`, async (again) => {
      const adding = action === "add";
      const initial = adding ? ["ops"] : ["ops", "daily"];
      const { form, type, pending, update, saved, refresh } = await editingLiveEntry(initial);
      if (adding) type("Tag to add", "daily");
      else button("Remove tag daily", form).click();
      flushSync();
      button("Save", form).click();
      const committed = { ...saved, tags: adding ? ["ops", "daily"] : ["ops"] };
      await refresh(committed);
      await refresh({ ...saved, tags: [...initial, "north"], updated_at: "2026-10-03T10:00:00Z" });
      if (again) {
        if (!adding) type("Tag to add", "daily");
        button("Add tag", form).click();
        flushSync();
        if (!adding) button("Remove tag daily", form).click();
        flushSync();
      }
      type("Entry description", "Morning");
      pending.resolve(committed);
      await settled();
      expect(form.textContent?.includes("daily")).toBe(again ? adding : !adding);
      expect(form.textContent).toContain("north");
      button("Save", form).click();
      await settled();
      expect(update).toHaveBeenLastCalledWith("saved", {
        description: "Morning",
        ...(again ? { [adding ? "add_tags" : "remove_tags"]: ["daily"] } : {}),
      });
    });
  }

  const lostReplyOrders = [
    ["undo", "refresh", "fail"],
    ["undo", "fail", "refresh"],
    ["fail", "undo", "refresh"],
    ["fail", "refresh", "undo"],
    ["refresh", "fail", "undo"],
    ["refresh", "undo", "fail"],
  ] as const;

  for (const key of ["name", "description"] as const) {
    it.each(lostReplyOrders)(`retries the restored ${key} alone (%s, %s, %s)`, async (...order) => {
      const { form, field, type, pending, update, saved, refresh } = await editingLiveEntry();
      const label = "Entry " + key;
      const original = field(label).value;
      type(label, "Changed");
      button("Save", form).click();
      flushSync();
      for (const step of order) {
        if (step === "undo") type(label, original);
        if (step === "refresh") await refresh({ ...saved, name: "Another name", description: "Another description", [key]: "Changed" });
        if (step === "fail") {
          pending.reject(new TypeError("Failed to fetch"));
          await settled();
        }
      }
      expect(field(label).value).toBe(original);
      button("Save", form).click();
      await settled();
      expect(update).toHaveBeenLastCalledWith("saved", { [key]: original });
    });
  }

  for (const action of ["input", "chip", "removal"] as const) {
    it.each(lostReplyOrders)(`keeps an undo of a pending ${action} (%s, %s, %s)`, async (...order) => {
      const removing = action === "removal";
      const { form, type, pending, update, saved, refresh } = await editingLiveEntry(removing ? ["ops", "daily"] : ["ops"]);
      if (removing) button("Remove tag daily", form).click();
      else type("Tag to add", "daily");
      if (action === "chip") button("Add tag", form).click();
      flushSync();
      button("Save", form).click();
      flushSync();
      for (const step of order) {
        if (step === "undo") {
          if (removing) {
            type("Tag to add", "daily");
            button("Add tag", form).click();
          } else if (action === "input") type("Tag to add", "");
          else button("Remove tag daily", form).click();
          flushSync();
        }
        if (step === "refresh") await refresh({ ...saved, tags: removing ? ["ops"] : ["ops", "daily"] });
        if (step === "fail") {
          pending.reject(new TypeError("Failed to fetch"));
          await settled();
        }
      }
      expect(form.querySelector('[role="alert"]')).not.toBeNull();
      expect(form.textContent?.includes("daily")).toBe(removing);
      button("Save", form).click();
      await settled();
      expect(update).toHaveBeenLastCalledWith("saved", { [removing ? "add_tags" : "remove_tags"]: ["daily"] });
    });
  }

  it("keeps an uncertain write through a refused retry, then clears it on success", async () => {
    const { form, type, pending, update, saved } = await editingLiveEntry();
    type("Entry name", "Changed");
    type("Tag to add", "daily");
    button("Save", form).click();
    pending.reject(new TypeError("Failed to fetch"));
    await settled();
    update.mockRejectedValueOnce(refusal("Retry refused"));
    button("Save", form).click();
    await settled();
    type("Entry name", "Plan");
    type("Tag to add", "");
    const retry = Promise.withResolvers<LibraryEntryResponse>();
    update.mockReturnValueOnce(retry.promise);
    button("Save", form).click();
    flushSync();
    expect(update).toHaveBeenLastCalledWith("saved", { name: "Plan", remove_tags: ["daily"] });
    type("Entry description", "Morning");
    retry.resolve({ ...saved, tags: ["ops"] });
    await settled();
    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", { description: "Morning" });
  });

  it("does not resend a name restored after a definite refusal", async () => {
    const { form, type, pending, update } = await editingLiveEntry();
    type("Entry name", "Changed");
    button("Save", form).click();
    pending.reject(refusal("Change refused"));
    await settled();
    type("Entry name", "Plan");
    type("Entry description", "Morning");
    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", { description: "Morning" });
  });

  it.each(["success", "lost reply"])("can undo a tag restored directly in the input (%s)", async (result) => {
    const { form, type, pending, update, saved } = await editingLiveEntry(["ops", "daily"]);
    button("Remove tag daily", form).click();
    flushSync();
    type("Tag to add", " Daily ");
    type("Entry description", "Changed");
    button("Save", form).click();
    flushSync();
    type("Tag to add", "");
    if (result === "success") pending.resolve({ ...saved, description: "Changed" });
    else pending.reject(new TypeError("Failed to fetch"));
    await settled();
    expect(form.isConnected).toBe(true);
    expect(form.textContent).not.toContain("daily");
    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", {
      remove_tags: ["daily"], ...(result === "success" ? {} : { description: "Changed" }),
    });
  });

  it("retries a lost removal with the tag restored straight from the input before any refresh", async () => {
    const { form, type, pending, update } = await editingLiveEntry(["ops", "daily"]);
    button("Remove tag daily", form).click();
    flushSync();
    button("Save", form).click();
    pending.reject(new TypeError("Failed to fetch"));
    await settled();
    type("Tag to add", "daily");
    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", { add_tags: ["daily"] });
  });

  it("keeps a replacement typed during a save whose reply is lost", async () => {
    const { form, type, pending, update, saved, refresh } = await editingLiveEntry();
    type("Tag to add", "daily");
    button("Save", form).click();
    flushSync();
    type("Tag to add", "weekly");
    await refresh(saved);
    pending.reject(new TypeError("Failed to fetch"));
    await settled();
    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", { add_tags: ["weekly"], remove_tags: ["daily"] });
  });

  it("keeps the confirmed tag for retry when the save fails", async () => {
    const { form, type, pending, update } = await editingLiveEntry();
    type("Tag to add", "daily");
    button("Save", form).click();
    flushSync();
    button("Add tag", form).click();
    flushSync();
    pending.reject(refusal("Could not save"));
    await settled();
    expect(form.querySelector('[role="alert"]')).not.toBeNull();
    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", { add_tags: ["daily"] });
  });

  it("can undo a tag sent straight from the input without losing a newer catalogue row", async () => {
    const { store, form, field, type, refresh, pending, update, saved } = await editingLiveEntry();
    type("Tag to add", " Daily ");
    button("Save", form).click();
    flushSync();
    type("Tag to add", "");
    const latest = { ...saved, name: "Later", tags: ["ops", "daily", "north"], updated_at: "2026-10-02T10:00:00.000002Z" };
    await refresh(latest);
    pending.resolve(saved);
    await settled();
    expect(store.library[0]).toMatchObject({ name: "Later", tags: ["ops", "daily", "north"] });
    expect(document.querySelector(".entry-name")?.textContent).toBe("Later");
    expect(field("Entry name").value).toBe("Later");
    expect(Array.from(form.querySelectorAll('[aria-label="Tags"] li > span'), tag => tag.textContent)).toEqual(["ops", "north"]);
    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", { remove_tags: ["daily"] });
  });

  it("changes an entry's tags on the entry itself, sending only what the person altered", async () => {
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry").mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { store, form, field, type } = showEntry();
    expect(field("Entry name").value).toBe("Plan");
    expect(field("Entry description").value).toBe("A plan");
    expect(Array.from(form.querySelectorAll('[aria-label="Tags"] li > span'), (tag) => tag.textContent)).toEqual(["ops"]);
    expect(field("Tag to add").value).toBe("");

    // A live rename while editing must survive the change to tags.
    Object.assign(store.library[0]!, { name: "Updated elsewhere" });
    type("Tag to add", "planning");
    button("Save", form).click();
    await settled();

    expect(update).toHaveBeenCalledExactlyOnceWith("saved", { name: undefined, description: undefined, add_tags: ["planning"] });
    // The catalogue is read again, after its read as the page opened.
    expect(store.refreshLibrary).toHaveBeenCalledTimes(2);
    expect(store.saveToLibrary).not.toHaveBeenCalled();
    expect(document.querySelector('form[aria-label="Edit Plan"]')).toBeNull();
  });

  it("renames and redescribes an entry, and will not save one without a name or a description", async () => {
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry").mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form, type } = showEntry();
    type("Entry name", "  ");
    expect(button("Save", form).disabled).toBe(true);
    type("Entry name", "Morning plan");
    type("Entry description", "");
    expect(button("Save", form).disabled).toBe(true);
    type("Entry description", "For the morning call");
    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenCalledExactlyOnceWith("saved", { name: "Morning plan", description: "For the morning call", tags: undefined });
  });

  it("keeps the edit open and says why when the change is refused", async () => {
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry").mockRejectedValue(refusal("no library entry with id saved"));
    onTestFinished(() => update.mockRestore());
    const { form, field, type } = showEntry();
    type("Tag to add", "planning");
    button("Save", form).click();
    await settled();
    expect(form.querySelector('[role="alert"]')?.textContent).toBe("no library entry with id saved");
    expect(form.isConnected).toBe(true);
    expect(field("Tag to add").value).toBe("planning");
    expect(button("Save", form).disabled).toBe(false);
  });

  it("keeps a tag that holds a comma whole, one the entry has and one that is added", async () => {
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry").mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form, type } = showEntry(["ops", "plans, north"]);
    const kept = Array.from(form.querySelectorAll('[aria-label="Tags"] li > span'), (tag) => tag.textContent);
    expect(kept).toEqual(["ops", "plans, north"]);
    // A new tag is added as it was typed, and is not cut at its comma.
    type("Tag to add", "daily, weekly");
    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenCalledExactlyOnceWith("saved", {
      name: undefined, description: undefined, add_tags: ["daily, weekly"],
    });
  });

  it("keeps a tag somebody else added while the form was open, when another is added beside it", async () => {
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry").mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { store, form, type } = showEntry();
    // Added elsewhere, and the catalogue was read again on the signal.
    Object.assign(store.library[0]!, { tags: ["ops", "north"], updated_at: "2026-10-02T10:00:00Z" });
    type("Tag to add", "daily");
    button("Save", form).click();
    await settled();

    expect(update).toHaveBeenCalledExactlyOnceWith("saved", { name: undefined, description: undefined, add_tags: ["daily"] });
  });

  it("keeps a tag somebody else added during a save, when a further tag was typed while it was out", async () => {
    const pending = Promise.withResolvers<LibraryEntryResponse>();
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry")
      .mockReturnValueOnce(pending.promise)
      .mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form, field, type } = showEntry();
    type("Entry name", "Morning plan");
    button("Save", form).click();
    flushSync();
    type("Tag to add", "daily");
    // Somebody else added "north" meanwhile. The rename left the tags
    // alone, and answers with the entry as it now stands. The catalogue on
    // this page has not been read again since.
    pending.resolve({
      name: "Morning plan", description: "A plan", tags: ["ops", "north"], updated_at: "2026-10-02T10:00:00Z",
    } as LibraryEntryResponse);
    await settled();

    expect(form.isConnected).toBe(true);
    expect(Array.from(form.querySelectorAll('[aria-label="Tags"] li > span'), (tag) => tag.textContent)).toEqual(["ops", "north"]);
    expect(field("Tag to add").value).toBe("daily");

    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", { name: undefined, description: undefined, add_tags: ["daily"] });
  });

  it("keeps a tag the person's own save added, when a further one is added before the catalogue is read again", async () => {
    const pending = Promise.withResolvers<LibraryEntryResponse>();
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry")
      .mockReturnValueOnce(pending.promise)
      .mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form, type } = showEntry();
    type("Tag to add", "daily");
    button("Save", form).click();
    flushSync();
    type("Entry description", "For the morning call");
    pending.resolve({
      name: "Plan", description: "A plan", tags: ["ops", "daily"], updated_at: "2026-10-02T10:00:00Z",
    } as LibraryEntryResponse);
    await settled();
    // The catalogue still lists the entry as it was before that save.
    type("Tag to add", "weekly");
    button("Save", form).click();
    await settled();

    expect(update).toHaveBeenLastCalledWith("saved", {
      name: undefined, description: "For the morning call", add_tags: ["weekly"],
    });
  });

  it("gives the catalogue the entry as it was just saved, for a change begun before the catalogue is read again", async () => {
    const { store, form, type, pending, saved } = await editingLiveEntry();
    type("Tag to add", "daily");
    button("Save", form).click();
    pending.resolve(saved);
    await settled();
    expect(form.isConnected).toBe(false);
    expect(store.library[0]?.tags).toEqual(["ops", "daily"]);
    expect(button("Remove tag daily", openEntry().form)).toBeTruthy();
  });

  it("adds no second spelling of a tag the entry has", async () => {
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry").mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form, type } = showEntry(["research"]);
    type("Tag to add", "Research");
    button("Add tag", form).click();
    flushSync();
    expect(Array.from(form.querySelectorAll('[aria-label="Tags"] li > span'), (tag) => tag.textContent)).toEqual(["research"]);
    type("Entry name", "Morning plan");
    button("Save", form).click();
    await settled();

    expect(update).toHaveBeenCalledExactlyOnceWith("saved", { name: "Morning plan", description: undefined, tags: undefined });
  });

  it("leaves the tags alone where one taken off is put back before saving", async () => {
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry").mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form, type } = showEntry(["ops", "plans, north"]);
    button("Remove tag plans, north", form).click();
    flushSync();
    type("Tag to add", "plans, north");
    button("Add tag", form).click();
    flushSync();
    type("Entry name", "Morning plan");
    button("Save", form).click();
    await settled();

    expect(update).toHaveBeenCalledExactlyOnceWith("saved", { name: "Morning plan", description: undefined, tags: undefined });
  });

  it("adds a tag again that was taken off, saved so, and put back while that save was out", async () => {
    const pending = Promise.withResolvers<LibraryEntryResponse>();
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry")
      .mockReturnValueOnce(pending.promise)
      .mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form, type } = showEntry(["ops", "daily"]);
    button("Remove tag ops", form).click();
    flushSync();
    button("Save", form).click();
    flushSync();
    // The person thinks better of it before the save answers.
    type("Tag to add", "ops");
    button("Add tag", form).click();
    flushSync();
    pending.resolve({
      name: "Plan", description: "A plan", tags: ["daily"], updated_at: "2026-10-02T10:00:00Z",
    } as LibraryEntryResponse);
    await settled();

    // The entry was saved without the tag. The form still shows it, and is
    // not closed as though nothing were left to save.
    expect(form.isConnected).toBe(true);
    expect(Array.from(form.querySelectorAll('[aria-label="Tags"] li > span'), (tag) => tag.textContent)).toEqual(["daily", "ops"]);

    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", { name: undefined, description: undefined, add_tags: ["ops"] });
  });

  it("takes a tag off again that was added, saved so, and taken off while that save was out", async () => {
    const pending = Promise.withResolvers<LibraryEntryResponse>();
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry")
      .mockReturnValueOnce(pending.promise)
      .mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form, type } = showEntry();
    type("Tag to add", "daily");
    button("Add tag", form).click();
    flushSync();
    button("Save", form).click();
    flushSync();
    button("Remove tag daily", form).click();
    flushSync();
    pending.resolve({
      name: "Plan", description: "A plan", tags: ["ops", "daily"], updated_at: "2026-10-02T10:00:00Z",
    } as LibraryEntryResponse);
    await settled();

    expect(form.isConnected).toBe(true);
    expect(Array.from(form.querySelectorAll('[aria-label="Tags"] li > span'), (tag) => tag.textContent)).toEqual(["ops"]);

    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", { name: undefined, description: undefined, remove_tags: ["daily"] });
  });

  it("takes one tag off an entry and leaves the rest as they were", async () => {
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry").mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form } = showEntry(["ops", "plans, north"]);
    button("Remove tag ops", form).click();
    flushSync();
    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenCalledExactlyOnceWith("saved", { name: undefined, description: undefined, remove_tags: ["ops"] });
  });

  it("sends no tags when none was added or taken off", async () => {
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry").mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form, type } = showEntry(["ops", "plans, north"]);
    type("Entry description", "A plan for the north");
    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenCalledExactlyOnceWith("saved", { name: undefined, description: "A plan for the north", tags: undefined });
  });

  it("keeps what is typed while a save is out, and sends it alone the next time", async () => {
    const pending = Promise.withResolvers<LibraryEntryResponse>();
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry")
      .mockReturnValueOnce(pending.promise)
      .mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form, field, type } = showEntry();
    type("Entry name", "Morning plan");
    type("Tag to add", "daily");
    button("Save", form).click();
    flushSync();
    expect(button("Saving…", form).disabled).toBe(true);
    type("Entry description", "For the morning call");
    pending.resolve({ updated_at: "2026-10-02T10:00:00Z", name: "Morning plan", description: "A plan", tags: ["ops", "daily"] } as LibraryEntryResponse);
    await settled();

    expect(update).toHaveBeenCalledExactlyOnceWith("saved", { name: "Morning plan", description: undefined, add_tags: ["daily"] });
    expect(form.isConnected).toBe(true);
    expect(field("Entry description").value).toBe("For the morning call");
    // What was saved is the entry's now: the tag that was added is one it keeps.
    expect(field("Tag to add").value).toBe("");
    expect(form.querySelector('[aria-label="Tags"]')?.textContent).toContain("daily");

    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", { name: undefined, description: "For the morning call", tags: undefined });
    expect(document.querySelector('form[aria-label="Edit Plan"]')).toBeNull();
  });

  it("leaves a name somebody else changed alone, on the save after one that left the form open", async () => {
    const pending = Promise.withResolvers<LibraryEntryResponse>();
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry")
      .mockReturnValueOnce(pending.promise)
      .mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form, field, type } = showEntry();
    type("Tag to add", "daily");
    button("Save", form).click();
    flushSync();
    type("Entry description", "For the morning call");
    // The entry was renamed elsewhere while the form was open: the save of
    // its tags left the name alone, and answers with the name it now has.
    pending.resolve({ updated_at: "2026-10-02T10:00:00Z", name: "Renamed elsewhere", description: "A plan", tags: ["ops", "daily"] } as LibraryEntryResponse);
    await settled();

    expect(field("Entry name").value).toBe("Renamed elsewhere");
    expect(field("Entry description").value).toBe("For the morning call");

    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", { name: undefined, description: "For the morning call", tags: undefined });
  });

  it("keeps a name put back as it was while its save was out, and saves it the next time", async () => {
    const pending = Promise.withResolvers<LibraryEntryResponse>();
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry")
      .mockReturnValueOnce(pending.promise)
      .mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form, field, type } = showEntry();
    type("Entry name", "Morning plan");
    button("Save", form).click();
    flushSync();
    // Second thoughts, before the save has answered.
    type("Entry name", "Plan");
    pending.resolve({ updated_at: "2026-10-02T10:00:00Z", name: "Morning plan", description: "A plan", tags: ["ops"] } as LibraryEntryResponse);
    await settled();

    expect(form.isConnected).toBe(true);
    expect(field("Entry name").value).toBe("Plan");

    button("Save", form).click();
    await settled();
    expect(update).toHaveBeenLastCalledWith("saved", { name: "Plan", description: undefined, tags: undefined });
  });

  it("leaves a form opened afresh alone when the save of the one before it answers", async () => {
    const pending = Promise.withResolvers<LibraryEntryResponse>();
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry")
      .mockReturnValueOnce(pending.promise)
      .mockResolvedValue({ ...entry("saved", "Plan"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const { form, type } = showEntry();
    type("Entry name", "Morning plan");
    button("Save", form).click();
    flushSync();
    // Cancelled while the save was out, and opened again before it answered:
    // the page still shows the entry as it was.
    button("Cancel", form).click();
    flushSync();
    button("Edit").click();
    flushSync();
    const reopened = document.querySelector<HTMLFormElement>('form[aria-label="Edit Plan"]')!;
    const description = reopened.querySelector<HTMLTextAreaElement>('[aria-label="Entry description"]')!;
    description.value = "For the morning call";
    description.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    pending.resolve({ updated_at: "2026-10-02T10:00:00Z", name: "Morning plan", description: "A plan", tags: ["ops"] } as LibraryEntryResponse);
    await settled();

    expect(reopened.isConnected).toBe(true);
    expect(description.value).toBe("For the morning call");
    button("Save", reopened).click();
    await settled();
    // The name that was saved is not sent back as it was before.
    expect(update).toHaveBeenLastCalledWith("saved", { name: undefined, description: "For the morning call", tags: undefined });
  });

  it("closes the edit without saving on Cancel", () => {
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry");
    onTestFinished(() => update.mockRestore());
    const { form } = showEntry();
    button("Cancel", form).click();
    flushSync();
    expect(document.querySelector('form[aria-label="Edit Plan"]')).toBeNull();
    expect(update).not.toHaveBeenCalled();
  });

  const entry = (id: string, name: string) => ({
    id, name, description: `About ${name}`, tags: ["ops"], created_at: "2026-10-01T10:00:00Z", updated_at: "2026-10-01T10:00:00Z", origin_topic_deleted: false,
  });
  function showLibrary(store: SurfacesStore) {
    component = mount(SurfaceLibrary, { target: document.body, props: { store, sessionId: null } });
    flushSync();
  }
  const row = (name: string) =>
    Array.from(document.querySelectorAll<HTMLElement>("li.entry")).find((li) => li.querySelector(".entry-name")?.textContent === name)!;
  const editForm = (name: string) => document.querySelector<HTMLFormElement>(`form[aria-label="Edit ${name}"]`);
  function typeInto(form: HTMLFormElement, label: string, value: string): void {
    const field = form.querySelector<HTMLInputElement | HTMLTextAreaElement>(`[aria-label="${label}"]`)!;
    field.value = value;
    field.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
  }
  const typed = (form: HTMLFormElement | null, label: string) =>
    form?.querySelector<HTMLInputElement | HTMLTextAreaElement>(`[aria-label="${label}"]`)?.value;

  it("keeps what was typed for one entry when a second is changed, and saves each as its own", async () => {
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry").mockResolvedValue({ ...entry("second", "Night rota"), modules: [] });
    onTestFinished(() => update.mockRestore());
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [entry("first", "Plan"), entry("second", "Rota")] });
    showLibrary(store);

    button("Edit", row("Plan")).click();
    flushSync();
    typeInto(editForm("Plan")!, "Entry description", "A plan for the north");
    button("Edit", row("Rota")).click();
    flushSync();
    typeInto(editForm("Rota")!, "Entry name", "Night rota");

    expect(typed(editForm("Plan"), "Entry description")).toBe("A plan for the north");
    expect(typed(editForm("Rota"), "Entry name")).toBe("Night rota");

    button("Save", editForm("Rota")!).click();
    await settled();
    expect(update).toHaveBeenCalledExactlyOnceWith("second", { name: "Night rota", description: undefined, tags: undefined });
    expect(editForm("Rota")).toBeNull();
    expect(typed(editForm("Plan"), "Entry description")).toBe("A plan for the north");
  });

  it("says a refused change in the form it was made in, and nowhere else", async () => {
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry").mockRejectedValue(refusal("The library refused this name"));
    onTestFinished(() => update.mockRestore());
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [entry("first", "Plan"), entry("second", "Rota")] });
    showLibrary(store);
    button("Edit", row("Plan")).click();
    button("Edit", row("Rota")).click();
    flushSync();
    typeInto(editForm("Rota")!, "Entry name", "Plan");
    button("Save", editForm("Rota")!).click();
    await settled();

    expect(Array.from(document.querySelectorAll('[role="alert"]'), (alert) => alert.textContent)).toEqual(["The library refused this name"]);
    expect(editForm("Rota")!.querySelector('[role="alert"]')).not.toBeNull();
    expect(typed(editForm("Rota"), "Entry name")).toBe("Plan");
  });

  it("says a change could not be saved when the gateway gave no answer, and keeps it", async () => {
    const update = vi.spyOn(surfacesApi, "updateLibraryEntry").mockRejectedValue(new TypeError("Failed to fetch"));
    onTestFinished(() => update.mockRestore());
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [entry("first", "Plan")] });
    showLibrary(store);
    button("Edit", row("Plan")).click();
    flushSync();
    typeInto(editForm("Plan")!, "Entry description", "A plan for the north");
    button("Save", editForm("Plan")!).click();
    await settled();

    expect(editForm("Plan")!.querySelector('[role="alert"]')?.textContent).toBe("Could not save this change.");
    expect(typed(editForm("Plan"), "Entry description")).toBe("A plan for the north");
  });

  it("has a change waiting when the person leaves the library and comes back", () => {
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [entry("first", "Plan")] });
    showLibrary(store);
    button("Edit", row("Plan")).click();
    flushSync();
    typeInto(editForm("Plan")!, "Entry description", "A plan for the north");
    typeInto(editForm("Plan")!, "Tag to add", "north");

    // Back to the session, and to the library again.
    unmount(component!);
    showLibrary(store);
    expect(typed(editForm("Plan"), "Entry description")).toBe("A plan for the north");
    expect(typed(editForm("Plan"), "Tag to add")).toBe("north");
  });

  it("shows a change whose entry was removed meanwhile, for the person to drop", () => {
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [entry("first", "Plan"), entry("second", "Rota")] });
    showLibrary(store);
    button("Edit", row("Plan")).click();
    flushSync();
    typeInto(editForm("Plan")!, "Entry description", "A plan for the north");

    // Somebody else removed it, and the catalogue was read again.
    unmount(component!);
    Object.assign(store, { library: [entry("second", "Rota")] });
    showLibrary(store);
    const kept = document.querySelector<HTMLElement>('[aria-label="Your change to Plan, which was removed"]')!;
    expect(kept.textContent).toContain("“Plan” was removed from the library while you were changing it.");
    expect(kept.textContent).toContain("A plan for the north");
    button("Discard", kept).click();
    flushSync();
    expect(document.querySelector('[aria-label="Your change to Plan, which was removed"]')).toBeNull();
    expect(store.drafts.entries.all).toEqual({});
  });

  it("drops the change to an entry the person removes, with the entry", async () => {
    const removed = vi.spyOn(surfacesApi, "deleteLibraryEntry").mockResolvedValue();
    onTestFinished(() => removed.mockRestore());
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [entry("first", "Plan")] });
    showLibrary(store);
    button("Edit", row("Plan")).click();
    flushSync();
    typeInto(editForm("Plan")!, "Entry description", "A plan for the north");
    button("Remove…", row("Plan")).click();
    flushSync();
    button("Remove", row("Plan")).click();
    await settled();

    expect(removed).toHaveBeenCalledExactlyOnceWith("first");
    expect(store.drafts.entries.all).toEqual({});
  });
});

it("distinguishes identical library cards by their recorded save times", () => {
  const store = fakeStore(surface([]));
  const times = ["2026-10-01T10:00:00Z", "2026-10-02T10:00:00Z"];
  // Each was renamed later, on one day: only the day it was saved tells them apart.
  Object.assign(store, { library: times.map((created_at, i) => ({ id: String(i), name: "Plan", description: "Plan", tags: [], created_at, updated_at: "2026-11-05T09:00:00Z", origin_topic_deleted: false })) });
  const component = mount(SurfaceLibrary, { target: document.body, props: { store, sessionId: null, generalName: "Everyday" } });
  flushSync();
  try {
    const cards = Array.from(document.querySelectorAll('section[aria-label="Surface library"] li'));
    expect(cards).toHaveLength(times.length);
    cards.forEach((card, index) => {
      expect(card.textContent).toContain("Saved from Everyday");
      const savedAt = card.querySelector("time");
      expect(savedAt?.dateTime, `save time on card ${index}`).toBe(times[index]);
      expect(savedAt?.textContent).toBe(
        new Date(times[index]).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" }),
      );
    });
  }
  finally { unmount(component); document.body.innerHTML = ""; }
});
