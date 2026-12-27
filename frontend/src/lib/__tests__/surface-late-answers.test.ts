// @vitest-environment jsdom
/**
 * An answer that comes back late, in the surfaces pane. A save is out, the
 * person drops what they sent and begins again in its place, and the answer
 * to the save then arrives: it is the dropped draft's answer, and settles
 * nothing of the one begun since.
 */
import { describe, it, expect, afterEach } from "vitest";
import { mount, unmount, flushSync } from "svelte";
import SurfacesPane from "../components/SurfacesPane.svelte";
import type { SurfacesStore } from "../stores/surfaces";
import type { WriteSurfaceModuleResponse } from "../protocol/WriteSurfaceModuleResponse";
import { MODULE_EDITOR, SESSION_ID, SURFACE_ID, button, fakeStore, module, refusal, settled, stale, surface, written } from "./surface-fakes";

describe("a save's answer settles only the draft it was sent from", () => {
  let component: ReturnType<typeof mount> | undefined;
  afterEach(() => { if (component) unmount(component); component = undefined; document.body.innerHTML = ""; });

  const at = "2026-10-01T10:00:00Z";
  const opened = { ...module("m", "# Plan", 0), revision: 3 };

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
  function press(label: string, within: ParentNode = document): void {
    button(label, within).click();
    flushSync();
  }
  const editor = () => document.querySelector<HTMLTextAreaElement>(MODULE_EDITOR);

  /** Send a module's edit, drop it while the save is out, and begin another in its place. */
  function editSendDropAndBeginAgain(store: ReturnType<typeof fakeStore>, sent: string, begun: string) {
    const pending = Promise.withResolvers<WriteSurfaceModuleResponse>();
    store.writeModule.mockReturnValueOnce(pending.promise);
    show(store);
    press("Edit");
    type(editor()!, sent);
    press("Save");
    press("Cancel");
    press("Edit");
    type(editor()!, begun);
    return pending;
  }

  it("leaves a module's edit begun afresh without the failure of the save before it", async () => {
    const store = fakeStore(surface([opened]));
    const pending = editSendDropAndBeginAgain(store, "# First go", "# Second go");
    pending.reject(refusal("The surface is locked."));
    await settled();

    expect(editor()?.value).toBe("# Second go");
    expect(document.querySelector("article.module [role=alert]")).toBeNull();
    expect(button("Save").disabled).toBe(false);
  });

  it("leaves a module's edit begun afresh open when the save before it lands with the same words", async () => {
    const store = fakeStore(surface([opened]));
    const pending = editSendDropAndBeginAgain(store, "# First go", "# First go");
    pending.resolve(written({ ...opened, source: "# First go", revision: 4 }));
    await settled();

    expect(editor()?.value).toBe("# First go");
  });

  it("saves a module's edit begun afresh against the revision it opened at, not the one the save before it wrote", async () => {
    const store = fakeStore(surface([opened]));
    const pending = editSendDropAndBeginAgain(store, "# First go", "# Second go");
    // The first save landed, and the module is read back as it left it.
    const saved = { ...opened, source: "# First go", revision: 4 };
    store.setActive(surface([saved]));
    pending.resolve(written(saved));
    await settled();
    expect(editor()?.value).toBe("# Second go");

    press("Save");
    await settled();
    // It began from the module as it was before that save, and says so:
    // the gateway then shows what it would write over.
    expect(store.writeModule).toHaveBeenLastCalledWith(SURFACE_ID, "m", "# Second go", 3);
  });

  it("leaves a module's edit begun afresh without the newer version the save before it was refused over", async () => {
    const store = fakeStore(surface([opened]));
    const pending = editSendDropAndBeginAgain(store, "# First go", "# Second go");
    pending.resolve(stale({ ...opened, source: "# The agent's", revision: 4 }));
    await settled();

    expect(editor()?.value).toBe("# Second go");
    expect(document.body.textContent).not.toContain("This module changed while you were editing it.");
    expect(button("Save").isConnected).toBe(true);
  });

  it.each(["fails", "lands"] as const)("leaves a note begun afresh alone when the save of the one before it %s", async (answer) => {
    const store = fakeStore(surface([module("m", "# Plan", 0)]));
    const pending = Promise.withResolvers<void>();
    store.annotate.mockReturnValueOnce(pending.promise);
    show(store);
    press("Add note");
    type(field("Note on this module")!, "Check the dates");
    press("Save note");
    press("Cancel");
    press("Add note");
    type(field("Note on this module")!, "Check the dates");
    if (answer === "fails") pending.reject(refusal("Notes are unavailable"));
    else pending.resolve();
    await settled();

    expect(field("Note on this module")?.value, answer).toBe("Check the dates");
    expect(document.querySelector("article.module [role=alert]"), answer).toBeNull();
    expect(button("Save note").disabled, answer).toBe(false);
  });

  it.each(["fails", "lands"] as const)("leaves a rewording begun afresh alone when the save of the one before it %s", async (answer) => {
    const plan = module("m", "# Plan", 0);
    plan.annotations = [{ id: "note", module_id: "m", body: "Act on this", tags: [], author: "user", created_at: at, updated_at: at }];
    const store = fakeStore(surface([plan]));
    const pending = Promise.withResolvers<void>();
    store.updateAnnotation.mockReturnValueOnce(pending.promise);
    show(store);
    const reword = () => press("Edit", document.querySelector(".annotation-actions")!);
    const form = () => document.querySelector<HTMLFormElement>('form[aria-label="Edit note"]')!;
    reword();
    type(field("Note text")!, "Act on this today");
    press("Save", form());
    press("Cancel", form());
    reword();
    type(field("Note text")!, "Act on this today");
    if (answer === "fails") pending.reject(refusal("Notes are unavailable"));
    else pending.resolve();
    await settled();

    expect(field("Note text")?.value, answer).toBe("Act on this today");
    expect(document.querySelector('[data-annotation-id="note"] [role="alert"]'), answer).toBeNull();
    expect(button("Save", form()).disabled, answer).toBe(false);
  });

  it.each(["fails", "lands"] as const)("leaves a new name begun afresh alone when the save of the one before it %s", async (answer) => {
    const store = fakeStore(surface([]));
    const pending = Promise.withResolvers<void>();
    store.renameSurface.mockReturnValueOnce(pending.promise);
    show(store);
    press("Rename surface");
    type(field("Surface title")!, "Planning, second go");
    press("Save title");
    press("Cancel");
    press("Rename surface");
    type(field("Surface title")!, "Planning, second go");
    if (answer === "fails") pending.reject(refusal("That title is taken"));
    else pending.resolve();
    await settled();

    expect(field("Surface title")?.value, answer).toBe("Planning, second go");
    expect(button("Save title").disabled, answer).toBe(false);
    // The name was not saved, and nothing on show is the form that sent
    // it: it is said of the surface, and not as the new form's failure.
    expect(document.querySelector(".surface-head + [role=alert]"), answer).toBeNull();
  });

  it.each(["fails", "lands"] as const)("leaves a library form begun afresh alone when the save of the one before it %s", async (answer) => {
    const store = fakeStore(surface([]));
    const pending = Promise.withResolvers<void>();
    store.saveToLibrary.mockReturnValueOnce(pending.promise);
    show(store);
    const form = () => document.querySelector<HTMLFormElement>('form[aria-label="Save to the library"]');
    press("Save to library");
    type(field("Library description")!, "A plan for the north");
    press("Save", form()!);
    press("Cancel", form()!);
    press("Save to library");
    type(field("Library description")!, "A plan for the north");
    if (answer === "fails") pending.reject(refusal("The library refused this name"));
    else pending.resolve();
    await settled();

    expect(form()?.isConnected, answer).toBe(true);
    expect(field("Library description")?.value, answer).toBe("A plan for the north");
    expect(form()!.querySelector('[role="alert"]'), answer).toBeNull();
    expect(button("Save", form()!).disabled, answer).toBe(false);
    // The entry it made is in the library whichever form is on show, and
    // is said, so that the form begun since is not sent to make a second.
    expect(document.querySelector('[role="status"] span')?.textContent)
      .toBe(answer === "lands" ? "Saved to the library as “Planning”." : undefined);
  });

  it.each([
    "the surface could not be read again",
    "another surface is on show",
  ])("goes on from the revision its own save wrote where %s", async (how) => {
    const store = fakeStore(surface([opened]));
    const pending = Promise.withResolvers<WriteSurfaceModuleResponse>();
    store.writeModule.mockReturnValueOnce(pending.promise);
    show(store);
    press("Edit");
    type(editor()!, "# Plan, first save");
    press("Save");
    type(editor()!, "# Plan, first save, and more");
    const saved = { ...opened, source: "# Plan, first save", revision: 4 };
    if (how === "another surface is on show") {
      // The person looked at another surface while the save was out, and
      // came back to this one after it had answered.
      store.setActive({ ...surface([]), id: "22222222-2222-4222-8222-222222222222", title: "Other" });
      await settled();
      pending.resolve(written(saved));
      await settled();
      store.setActive(surface([saved]));
      await settled();
    } else {
      // The write landed, and the read after it failed: the module on show
      // is still as it was before the save.
      pending.resolve(written(saved));
      await settled();
    }
    expect(editor()?.value).toBe("# Plan, first save, and more");

    press("Save");
    await settled();
    // Named against the revision before its own save, this would be refused
    // as written over somebody else's change: the person's own.
    expect(store.writeModule).toHaveBeenLastCalledWith(SURFACE_ID, "m", "# Plan, first save, and more", 4);
    expect(document.body.textContent).not.toContain("This module changed while you were editing it.");
  });

  it("is refused as stale, and shown what it would write over, where somebody else wrote after its own save", async () => {
    const store = fakeStore(surface([opened]));
    const pending = Promise.withResolvers<WriteSurfaceModuleResponse>();
    const theirs = { ...opened, source: "# The agent's", revision: 5 };
    store.writeModule.mockReturnValueOnce(pending.promise).mockResolvedValueOnce(stale(theirs));
    show(store);
    press("Edit");
    type(editor()!, "# Plan, first save");
    press("Save");
    type(editor()!, "# Plan, first save, and more");
    pending.resolve(written({ ...opened, source: "# Plan, first save", revision: 4 }));
    await settled();

    press("Save");
    await settled();
    expect(store.writeModule).toHaveBeenLastCalledWith(SURFACE_ID, "m", "# Plan, first save, and more", 4);
    expect(document.body.textContent).toContain("This module changed while you were editing it.");
    expect(editor()?.value).toBe("# Plan, first save, and more");
  });
});
