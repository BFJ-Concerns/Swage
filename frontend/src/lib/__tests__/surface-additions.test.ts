// @vitest-environment jsdom
/**
 * Adding a surface: from the pane's own form, and from the library's page.
 * One request makes one surface, the person is told what it made wherever
 * they are by then, and the form never sends a choice they cannot see.
 */
import { describe, it, expect, afterEach, vi } from "vitest";
import { mount, unmount, flushSync } from "svelte";
import SurfaceLibrary from "../components/SurfaceLibrary.svelte";
import SurfacesPane from "../components/SurfacesPane.svelte";
import { ApiError } from "../api/error";
import type { SurfaceResponse } from "../protocol/SurfaceResponse";
import { SESSION_ID, button, fakeStore, refusal, settled, surface } from "./surface-fakes";

const OTHER_SESSION = "44444444-4444-4444-8444-444444444444";

function entry(id: string, name: string) {
  return { id, name, description: "A plan", tags: [], created_at: "2026-10-01T10:00:00Z", updated_at: "2026-10-01T10:00:00Z", origin_topic_deleted: false };
}

let component: ReturnType<typeof mount> | undefined;
afterEach(() => { if (component) unmount(component); component = undefined; document.body.innerHTML = ""; });

describe("the form that makes a new surface in the pane", () => {
  const form = () => document.querySelector<HTMLFormElement>('form[aria-label="New surface"]');
  const title = () => form()!.querySelector<HTMLInputElement>("label input")!;
  const startFrom = () => form()!.querySelector<HTMLSelectElement>("select");

  function show(store: ReturnType<typeof fakeStore>) {
    component = mount(SurfacesPane, { target: document.body, props: { store, sessionId: SESSION_ID } });
    flushSync();
  }
  function fill(store: ReturnType<typeof fakeStore>): void {
    show(store);
    button("New").click();
    flushSync();
    title().value = "Monday";
    title().dispatchEvent(new Event("input", { bubbles: true }));
    startFrom()!.value = "saved";
    startFrom()!.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
  }

  it("is empty when it is opened again after Cancel: no title, and nothing chosen to start from", () => {
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [entry("saved", "Standup")] });
    fill(store);

    button("Cancel", form()!).click();
    flushSync();
    button("New").click();
    flushSync();

    expect(title().value).toBe("");
    expect(startFrom()!.value).toBe("");
  });

  it("says the entry chosen has left the library, and makes nothing from it until the person chooses again", async () => {
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [entry("saved", "Standup"), entry("other", "Rota")] });
    fill(store);

    // Somebody removed the entry, and the catalogue was read again.
    unmount(component!);
    Object.assign(store, { library: [entry("other", "Rota")] });
    show(store);

    expect(form()!.querySelector('[role="alert"]')?.textContent).toContain("no longer in the library");
    expect(button("Create", form()!).disabled).toBe(true);
    form()!.requestSubmit();
    await settled();
    expect(store.createSurface).not.toHaveBeenCalled();

    startFrom()!.value = "other";
    startFrom()!.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(form()!.querySelector('[role="alert"]')).toBeNull();
    button("Create", form()!).click();
    await settled();
    expect(store.createSurface).toHaveBeenCalledExactlyOnceWith(SESSION_ID, "Monday", "other");
  });

  it("keeps a blank start to choose when the entry chosen was the library's last", async () => {
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [entry("saved", "Standup")] });
    fill(store);

    unmount(component!);
    Object.assign(store, { library: [] });
    show(store);

    // The choice is still on show, with the one thing left to choose.
    expect(Array.from(startFrom()!.options, (option) => option.value)).toContain("");
    expect(button("Create", form()!).disabled).toBe(true);
    startFrom()!.value = "";
    startFrom()!.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    button("Create", form()!).click();
    await settled();
    expect(store.createSurface).toHaveBeenCalledExactlyOnceWith(SESSION_ID, "Monday", undefined);
  });

  it("sends the entry chosen where the library could not be read again to say whether it is still there", async () => {
    const store = fakeStore(surface([]));
    Object.assign(store, { library: [entry("saved", "Standup")] });
    fill(store);

    unmount(component!);
    Object.assign(store, { library: [], libraryRead: "failed" });
    show(store);

    expect(form()!.textContent).not.toContain("this surface will start blank");
    expect(form()!.textContent).not.toContain("no longer in the library");
    button("Create", form()!).click();
    await settled();
    expect(store.createSurface).toHaveBeenCalledExactlyOnceWith(SESSION_ID, "Monday", "saved");
  });
});

describe("adding a library entry to a session from the library's page", () => {
  const row = (name: string) =>
    Array.from(document.querySelectorAll<HTMLElement>("li.entry")).find((item) => item.querySelector(".entry-name")?.textContent === name)!;
  const add = (name: string) => row(name).querySelector<HTMLButtonElement>(".entry-actions .btn")!;
  const made = (id: string, title: string): SurfaceResponse => ({ ...surface([]), id, title });

  function show(store: ReturnType<typeof fakeStore>, props: Partial<Parameters<typeof SurfaceLibrary>[1]> = {}) {
    component = mount(SurfaceLibrary, { target: document.body, props: { store, sessionId: SESSION_ID, ...props } });
    flushSync();
  }
  function library(...entries: ReturnType<typeof entry>[]) {
    const store = fakeStore(surface([]));
    Object.assign(store, { library: entries });
    return store;
  }

  it("shows the surface an entry made to someone still there, and keeps nothing more of it", async () => {
    const store = library(entry("first", "Plan"));
    const surfaceMade = made("new-surface", "Plan");
    store.createSurface.mockResolvedValueOnce(surfaceMade);
    const onSurfaceAdded = vi.fn();
    show(store, { onSurfaceAdded });

    add("Plan").click();
    await settled();

    expect(store.createSurface).toHaveBeenCalledExactlyOnceWith(SESSION_ID, "Plan", "first");
    expect(store.openSurface).toHaveBeenCalledExactlyOnceWith(surfaceMade);
    expect(onSurfaceAdded).toHaveBeenCalledExactlyOnceWith("new-surface");
    expect(add("Plan").disabled).toBe(false);
    expect(row("Plan").querySelector('[role="status"]')).toBeNull();
  });

  it("keeps each entry busy until its own surface is made, whatever is added beside it", async () => {
    const store = library(entry("first", "Plan"), entry("second", "Rota"));
    const first = Promise.withResolvers<SurfaceResponse>();
    const second = Promise.withResolvers<SurfaceResponse>();
    store.createSurface.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
    show(store);

    add("Plan").click();
    flushSync();
    add("Rota").click();
    flushSync();
    expect(add("Plan").disabled).toBe(true);
    expect(add("Plan").textContent?.trim()).toBe("Adding…");
    expect(add("Rota").disabled).toBe(true);
    // Pressed again while it is out, it makes no second copy.
    add("Plan").click();
    expect(store.createSurface).toHaveBeenCalledTimes(2);

    second.reject(refusal("no library entry with id second"));
    await settled();
    expect(add("Plan").disabled).toBe(true);
    expect(add("Rota").disabled).toBe(false);
    expect(row("Rota").querySelector('[role="alert"] span')?.textContent).toBe("no library entry with id second");
    expect(row("Plan").querySelector('[role="alert"]')).toBeNull();
  });

  it("is still busy for someone who left the library and came back before the surface was made", async () => {
    const store = library(entry("first", "Plan"));
    const pending = Promise.withResolvers<SurfaceResponse>();
    store.createSurface.mockReturnValueOnce(pending.promise);
    show(store);
    add("Plan").click();
    flushSync();

    unmount(component!);
    show(store);

    expect(add("Plan").disabled).toBe(true);
    add("Plan").click();
    expect(store.createSurface).toHaveBeenCalledOnce();
  });

  it("opens the copy made while away even after its library entry was deleted", async () => {
    const store = library(entry("first", "Plan"));
    const pending = Promise.withResolvers<SurfaceResponse>();
    store.createSurface.mockReturnValueOnce(pending.promise);
    show(store);
    add("Plan").click();
    flushSync();
    unmount(component!);
    Object.assign(store, { library: [] });
    pending.resolve(made("copy", "Plan"));
    await settled();
    const onSurfaceAdded = vi.fn();
    show(store, { onSurfaceAdded });
    expect(document.body.textContent).toContain("Plan");
    button("Open it").click();
    flushSync();
    expect(onSurfaceAdded).toHaveBeenCalledExactlyOnceWith("copy");
    expect(document.body.textContent).not.toContain("Open it");
  });

  it("says beside the entry what was made while the person was away, and takes them to it only when asked", async () => {
    const store = library(entry("first", "Plan"));
    const pending = Promise.withResolvers<SurfaceResponse>();
    store.createSurface.mockReturnValueOnce(pending.promise);
    const onSurfaceAdded = vi.fn();
    show(store, { onSurfaceAdded });
    add("Plan").click();
    flushSync();
    unmount(component!);
    component = undefined;
    pending.resolve(made("new-surface", "Plan"));
    await settled();
    expect(onSurfaceAdded).not.toHaveBeenCalled();
    expect(store.openSurface).not.toHaveBeenCalled();

    show(store, { onSurfaceAdded });
    const said = row("Plan").querySelector<HTMLElement>('[role="status"]')!;
    expect(said.querySelector("span")?.textContent).toBe("Added to the session as “Plan”.");
    expect(add("Plan").disabled).toBe(false);

    button("Open it", said).click();
    flushSync();
    expect(onSurfaceAdded).toHaveBeenCalledExactlyOnceWith("new-surface");
    expect(row("Plan").querySelector('[role="status"]')).toBeNull();
  });

  it("says beside the entry that it could not be added, to someone who was away when that was learned", async () => {
    const store = library(entry("first", "Plan"));
    const pending = Promise.withResolvers<SurfaceResponse>();
    store.createSurface.mockReturnValueOnce(pending.promise);
    show(store);
    add("Plan").click();
    flushSync();
    unmount(component!);
    component = undefined;
    pending.reject(new TypeError("Failed to fetch"));
    await settled();

    show(store);
    const said = row("Plan").querySelector<HTMLElement>('[role="alert"]')!;
    expect(said.querySelector("span")?.textContent).toBe("Could not add this surface to the session.");
    button("Dismiss", said).click();
    flushSync();
    expect(row("Plan").querySelector('[role="alert"]')).toBeNull();
  });

  it("says what was added to one session on that session's library, and not on another's", async () => {
    const store = library(entry("first", "Plan"));
    const pending = Promise.withResolvers<SurfaceResponse>();
    store.createSurface.mockReturnValueOnce(pending.promise);
    show(store);
    add("Plan").click();
    flushSync();
    unmount(component!);
    component = undefined;
    pending.resolve(made("new-surface", "Plan"));
    await settled();

    show(store, { sessionId: OTHER_SESSION });
    expect(row("Plan").querySelector('[role="status"]')).toBeNull();
    expect(add("Plan").disabled).toBe(false);
  });

  it("tells the page a session is gone when the gateway has none to add to, in place of offering it again", async () => {
    const store = library(entry("first", "Plan"));
    store.createSurface.mockRejectedValueOnce(new ApiError(404, "not_found", `conversation ${SESSION_ID} not found`));
    const onSessionGone = vi.fn();
    show(store, { onSessionGone });

    add("Plan").click();
    await settled();

    expect(onSessionGone).toHaveBeenCalledExactlyOnceWith(SESSION_ID);
  });
});
