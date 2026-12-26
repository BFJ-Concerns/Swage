// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { findButtonContaining } from "./fixtures/buttons";
import { flushSync, mount, unmount } from "svelte";
import MemoryPanel from "../components/MemoryPanel.svelte";
import { writable, fromStore } from "svelte/store";
import type { Topic } from "../types";

type MountedComponent = ReturnType<typeof mount>;

const EMPTY_MEMORY = "Nothing is remembered yet. The curator writes memory pages from what you say in sessions.";
const TOPIC_ID = "7d0c6f3e-1111-4a2b-9c3d-000000000001";
const SECOND_TOPIC_ID = "7d0c6f3e-1111-4a2b-9c3d-000000000002";
const topics = [
  { id: TOPIC_ID, name: "Garden", slug: "garden" },
  { id: SECOND_TOPIC_ID, name: "Kitchen", slug: "kitchen" },
] as unknown as Topic[];

function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status });
}

// A gateway double: page listings per scope, page bodies by scope and
// reference, and an instruction handler the test supplies.
function gateway(options: {
  general: Array<{ reference: string; summary: string | null }>;
  topic: Array<{ reference: string; summary: string | null }>;
  secondTopic?: Array<{ reference: string; summary: string | null }>;
  bodies: Record<string, string>;
  sources?: Record<string, Array<{ position: number; content: string }>>;
  threads?: Record<string, { session_id: string; messages: Array<{ position: number; content: string }> }>;
  instruct?: (body: unknown) => Response | Promise<Response>;
}) {
  return vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
    const url = new URL(String(input), "http://swage.test");
    const topicId = url.searchParams.get("topic_id");
    if (url.pathname === "/api/memory/pages") {
      if (topicId === SECOND_TOPIC_ID) {
        return json({ scope: { kind: "topic", topic_id: topicId }, pages: options.secondTopic ?? [] });
      }
      return topicId
        ? json({ scope: { kind: "topic", topic_id: topicId }, pages: options.topic })
        : json({ scope: { kind: "general" }, pages: options.general });
    }
    if (url.pathname === "/api/memory/page") {
      const reference = url.searchParams.get("reference") ?? "";
      const body = options.bodies[`${topicId ?? "general"}:${reference}`];
      return body === undefined
        ? json({ error: "not found" }, 404)
        : json({ reference, summary: null, body });
    }
    if (url.pathname.startsWith("/api/conversations/")) {
      const messages = options.sources?.[url.pathname.split("/").at(-1)!];
      return messages ? json({ messages }) : json({ error: "not found" }, 404);
    }
    if (url.pathname.startsWith("/api/threads/")) {
      const thread = options.threads?.[url.pathname.split("/").at(-1)!];
      return thread ? json(thread) : json({ error: "not found" }, 404);
    }
    if (url.pathname === "/api/memory/instructions" && init?.method === "POST") {
      return options.instruct?.(JSON.parse(String(init.body))) ?? json({ error: "unexpected" }, 500);
    }
    return json({ error: `unexpected ${url.pathname}` }, 500);
  });
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((settle) => { resolve = settle; });
  return { promise, resolve };
}

function memoryPage(reference: string) {
  return document.querySelector(`article[aria-label="Memory page ${reference}"]`);
}

function memoryPageBody(reference: string) {
  return memoryPage(reference)?.querySelector("pre");
}

function paragraphWithText(text: string) {
  return Array.from(document.querySelectorAll("p")).find((paragraph) => paragraph.textContent === text);
}

function curatorSubmitButton() {
  const button = Array.from(document.querySelectorAll<HTMLButtonElement>('button[type="submit"]'))
    .find((button) => button.textContent?.trim() === "Send to the curator");
  if (!button) throw new Error('Missing "Send to the curator" button');
  return button;
}

function enterInstruction(text: string, topicId?: string) {
  flushSync(() => {
    if (topicId !== undefined) {
      const scope = document.querySelector<HTMLSelectElement>('select[aria-label="Memory to instruct about"]')!;
      scope.value = topicId;
      scope.dispatchEvent(new Event("change"));
    }
    const input = document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Instruction to the curator"]')!;
    input.value = text;
    input.dispatchEvent(new Event("input"));
  });
  flushSync(() => curatorSubmitButton().click());
}

describe("MemoryPanel", () => {
  let component: MountedComponent | undefined;

  afterEach(() => {
    if (component) unmount(component);
    component = undefined;
    document.body.replaceChildren();
    vi.restoreAllMocks();
  });

  it("announces loading memory until the page listing arrives", async () => {
    const listing = deferred<Response>();
    vi.spyOn(globalThis, "fetch").mockReturnValue(listing.promise);
    component = mount(MemoryPanel, { target: document.body, props: { topics: [], page: null } });

    await vi.waitFor(() =>
      expect(document.querySelector('[role="status"]')?.textContent).toBe("Loading memory…"),
    );
    listing.resolve(json({ scope: { kind: "general" }, pages: [] }));
    await vi.waitFor(() => expect(paragraphWithText(EMPTY_MEMORY)).toBeDefined());
    expect(document.querySelector('[role="status"]')).toBeNull();
  });

  it("links a recorded citation and preserves the rest of the memory page as text", async () => {
    const citation = "(conversation 594632a2-1afb-4e1f-a7ab-5d7975ea1677, message 12)";
    const text = `<b>Fact</b> ${citation}
(settings instruction, 2026-12-07)
(conversation invalid, message 0)`;
    const requests = gateway({
      general: [{ reference: "general/profile", summary: null }],
      topic: [],
      bodies: { "general:general/profile": text },
      sources: { "594632a2-1afb-4e1f-a7ab-5d7975ea1677": [{ position: 12, content: "I label beds north to south." }] },
    });
    component = mount(MemoryPanel, {
      target: document.body, props: { topics, page: { scope: "general", reference: "general/profile" } },
    });
    await vi.waitFor(() => expect(memoryPageBody("general/profile")?.textContent)
      .toBe(text.replace(citation, "I label beds north to south.")));
    expect(requests.mock.calls.filter(([url]) => String(url).includes("/api/conversations/"))).toHaveLength(1);
    const links = memoryPageBody("general/profile")!.querySelectorAll("a");
    expect(links).toHaveLength(1);
    expect(links[0]?.textContent).toBe("I label beds north to south.");
    expect(links[0]?.getAttribute("href")).toBe("/conversations/594632a2-1afb-4e1f-a7ab-5d7975ea1677?branch=main#message-12");
  });

  it("links and labels two sources at the same position on different threads", async () => {
    const conversationId = "594632a2-1afb-4e1f-a7ab-5d7975ea1677";
    const branchId = "594632a2-1afb-4e1f-a7ab-5d7975ea1678";
    const reference = "general/profile";
    gateway({
      general: [{ reference, summary: null }],
      topic: [],
      bodies: {
        [`general:${reference}`]: `(conversation ${conversationId}, message 12)
(conversation ${conversationId}, branch ${branchId}, message 12)`,
      },
      sources: { [conversationId]: [{ position: 12, content: "I take Fridays off." }] },
      threads: {
        [branchId]: {
          session_id: conversationId,
          messages: [{ position: 12, content: "I take Mondays off." }],
        },
      },
    });
    component = mount(MemoryPanel, {
      target: document.body, props: { topics, page: { scope: "general", reference } },
    });
    const links = () => Array.from(memoryPageBody(reference)?.querySelectorAll("a") ?? []);
    await vi.waitFor(() => expect(links().map(link => link.textContent)).toEqual([
      "I take Fridays off.", "I take Mondays off.",
    ]));
    expect(links().map(link => link.getAttribute("href"))).toEqual([
      `/conversations/${conversationId}?branch=main#message-12`,
      `/conversations/${conversationId}?branch=${branchId}#branch-${branchId}-message-12`,
    ]);
  });

  it("lists every page of the general scope and of each topic, and opens one to read", async () => {
    gateway({
      general: [
        { reference: "general/profile", summary: "Who the operator is." },
        { reference: "general/people/alice", summary: "Alice, the operator's sister." },
      ],
      topic: [{ reference: "topic/conventions", summary: "How beds are labelled." }],
      secondTopic: [{ reference: "topic/stock", summary: "What the pantry holds." }],
      bodies: { [`${TOPIC_ID}:topic/conventions`]: "Beds are labelled north to south." },
    });
    component = mount(MemoryPanel, { target: document.body, props: { topics, page: null } });
    await vi.waitFor(() => expect(document.body.textContent).toContain("topic/conventions"));

    const general = document.querySelector('[aria-label="General memory pages"]');
    const garden = document.querySelector('[aria-label="Garden memory pages"]');
    expect(general?.textContent).toContain("general/profile");
    expect(general?.textContent).toContain("general/people/alice");
    expect(garden?.textContent).toContain("topic/conventions");
    expect(garden?.textContent).toContain("How beds are labelled.");
    const kitchen = document.querySelector('[aria-label="Kitchen memory pages"]');
    expect(kitchen?.textContent).toContain("topic/stock");
    expect(kitchen?.textContent).not.toContain("topic/conventions");
    expect(garden?.textContent).not.toContain("topic/stock");

    flushSync(() => findButtonContaining("topic/conventions")?.click());
    await vi.waitFor(() =>
      expect(memoryPage("topic/conventions")?.textContent)
        .toContain("Beds are labelled north to south."),
    );
    const page = memoryPage("topic/conventions");
    expect(page?.querySelector("input, textarea, [contenteditable]")).toBeNull();
  });

  it("opens the page a notice link names", async () => {
    gateway({
      general: [
        { reference: "general/profile", summary: null },
        { reference: "general/people/alice", summary: null },
      ],
      topic: [],
      bodies: {
        "general:general/profile": "Ben works in Leeds.",
        "general:general/people/alice": "Alice is the operator's sister (conversation abc, 2026-10-04).",
      },
    });
    component = mount(MemoryPanel, {
      target: document.body,
      props: { topics, page: { scope: null, reference: "general/people/alice" } },
    });

    await vi.waitFor(() =>
      expect(memoryPage("general/people/alice")?.textContent)
        .toContain("Alice is the operator's sister"),
    );
    expect(document.body.textContent).not.toContain("Ben works in Leeds.");
  });

  it("opens a notice link's page from the scope it names when two topics share the reference", async () => {
    gateway({
      general: [],
      topic: [{ reference: "topic/conventions", summary: null }],
      secondTopic: [{ reference: "topic/conventions", summary: null }],
      bodies: {
        [`${TOPIC_ID}:topic/conventions`]: "Beds are labelled north to south.",
        [`${SECOND_TOPIC_ID}:topic/conventions`]: "Jars are labelled with the date opened.",
      },
    });
    component = mount(MemoryPanel, {
      target: document.body,
      props: { topics, page: { scope: SECOND_TOPIC_ID, reference: "topic/conventions" } },
    });

    await vi.waitFor(() =>
      expect(memoryPage("topic/conventions")?.textContent)
        .toContain("Jars are labelled with the date opened."),
    );
    expect(document.body.textContent).not.toContain("Beds are labelled north to south.");
  });

  it.each([false, true].flatMap((changedTarget) =>
    [false, true].map((refreshFirst) => ({ changedTarget, refreshFirst })),
  ))("opens a pending notice after curation ($changedTarget, $refreshFirst)", async ({ changedTarget, refreshFirst }) => {
    const listing = deferred<Response>();
    const refresh = deferred<Response>();
    const instruction = deferred<Response>();
    let listings = 0;
    const fetch = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = new URL(String(input), "http://swage.test");
      if (url.pathname === "/api/memory/instructions" && init?.method === "POST") return instruction.promise;
      if (url.pathname === "/api/memory/pages") {
        listings += 1;
        return listings === 1 ? listing.promise : refresh.promise;
      }
      if (url.pathname === "/api/memory/page") return json({ reference: "general/profile", body: "Notice target body", summary: null });
      return json({ error: "unexpected request" }, 500);
    });
    const targetStore = writable<{ scope: string; reference: string } | null>(changedTarget ? null : { scope: "general", reference: "general/profile" });
    const target = fromStore(targetStore);
    component = mount(MemoryPanel, {
      target: document.body,
      props: { topics: [], get page() { return target.current; } },
    });
    await vi.waitFor(() => expect(listings).toBe(1));
    if (changedTarget) {
      listing.resolve(json({ pages: [] }));
      await vi.waitFor(() => expect(paragraphWithText(EMPTY_MEMORY)).toBeDefined());
    }
    enterInstruction("Check my profile");
    await vi.waitFor(() => expect(fetch.mock.calls.some(([input]) => String(input).includes("/instructions"))).toBe(true));
    // The new target arrives while the instruction is still in flight.
    const pending = changedTarget ? deferred<Response>() : listing;
    const refreshed = changedTarget ? deferred<Response>() : refresh;
    if (changedTarget) {
      fetch.mockImplementation(async (input) => {
        const url = new URL(String(input), "http://swage.test");
        if (url.pathname === "/api/memory/pages") return ++listings === 2 ? pending.promise : refreshed.promise;
        return json({ reference: "general/profile", body: "Notice target body", summary: null });
      });
      flushSync(() => targetStore.set({ scope: "general", reference: "general/profile" }));
      await vi.waitFor(() => expect(listings).toBe(2));
    }
    instruction.resolve(json({ reply: "Checked", pages_changed: [] }));
    await vi.waitFor(() => expect(listings).toBe(changedTarget ? 3 : 2));
    const pages = [{ reference: "general/profile", summary: null }];
    (refreshFirst ? refreshed : pending).resolve(json({ pages }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    (refreshFirst ? pending : refreshed).resolve(json({ pages }));
    await vi.waitFor(() => expect(memoryPageBody("general/profile")?.textContent).toBe("Notice target body"));
  });

  it("sends an instruction to the curator for the chosen scope and shows its reply and the changed page", async () => {
    let sent: unknown;
    const topicPages = [{ reference: "topic/conventions", summary: null as string | null }];
    gateway({
      general: [{ reference: "general/profile", summary: null }],
      topic: topicPages,
      bodies: { "general:general/profile": "Ben takes Fridays off." },
      instruct: (body) => {
        sent = body;
        topicPages.push({ reference: "topic/harvest", summary: null });
        return json({
          reply: "Removed the note about Fridays.",
          pages_changed: [
            { reference: "topic/conventions", summary: null, body: "Beds are labelled south to north." },
            { reference: "topic/harvest", summary: null, body: "Beans are picked in August." },
          ],
          curator_session_id: "7d0c6f3e-1111-4a2b-9c3d-0000000000aa",
          turn_id: "7d0c6f3e-1111-4a2b-9c3d-0000000000bb",
        });
      },
    });
    component = mount(MemoryPanel, { target: document.body, props: { topics, page: null } });
    await vi.waitFor(() => expect(document.body.textContent).toContain("topic/conventions"));

    enterInstruction("Beds run south to north now", TOPIC_ID);

    await vi.waitFor(() => expect(paragraphWithText("Removed the note about Fridays.")).toBeDefined());
    expect(sent).toEqual({
      scope: { kind: "topic", topic_id: TOPIC_ID },
      instruction: "Beds run south to north now",
    });
    const changed = document.querySelector('[aria-label="Pages the curator changed"]');
    expect(changed?.textContent).toContain("topic/conventions");
    expect(changed?.textContent).toContain("Beds are labelled south to north.");
    expect(changed?.textContent).toContain("Beans are picked in August.");
    // Each changed page is shown under its own reference.
    const articles = Array.from(changed?.querySelectorAll("article") ?? []).map((article) => [
      article.querySelector("h3")?.textContent,
      article.querySelector("pre")?.textContent,
    ]);
    expect(articles).toEqual([
      ["topic/conventions", "Beds are labelled south to north."],
      ["topic/harvest", "Beans are picked in August."],
    ]);
    // A page the instruction created joins the listing without a reload.
    await vi.waitFor(() =>
      expect(document.querySelector('[aria-label="Garden memory pages"]')?.textContent).toContain("topic/harvest"),
    );
  });

  it("says when an instruction changed no page, and shows a refused instruction's error", async () => {
    let calls = 0;
    gateway({
      general: [],
      topic: [],
      bodies: {},
      instruct: () => {
        calls += 1;
        return calls === 1
          ? json({ reply: "Nothing matched.", pages_changed: [], curator_session_id: "a", turn_id: "b" })
          : json({ error: "curator pass failed" }, 502);
      },
    });
    component = mount(MemoryPanel, { target: document.body, props: { topics: [], page: null } });
    await vi.waitFor(() => expect(paragraphWithText(EMPTY_MEMORY)).toBeDefined());

    enterInstruction("forget my birthday");
    await vi.waitFor(() => expect(paragraphWithText("Nothing matched.")).toBeDefined());
    expect(paragraphWithText("No page changed.")).toBeDefined();

    enterInstruction("forget my birthday");
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')).not.toBeNull());
    expect(document.querySelector('[role="alert"]')?.textContent).toMatch(/curator pass failed|502/);
  });
  it.each([200, 502])("ignores an older page read completing with status %s after a newer selection", async (status) => {
    const late = deferred<Response>();
    const fetch = gateway({
      general: [{ reference: "general/profile", summary: null }],
      topic: [{ reference: "topic/conventions", summary: null }],
      bodies: { [`${TOPIC_ID}:topic/conventions`]: "Current selection" },
    });
    const serve = fetch.getMockImplementation()!;
    fetch.mockImplementation((input, init) => {
      const url = new URL(String(input), "http://swage.test");
      return url.pathname === "/api/memory/page" && url.searchParams.get("reference") === "general/profile"
        ? late.promise : serve(input, init);
    });
    component = mount(MemoryPanel, { target: document.body, props: { topics, page: null } });
    await vi.waitFor(() => expect(findButtonContaining("general/profile")).toBeDefined());
    flushSync(() => findButtonContaining("general/profile")!.click());
    flushSync(() => findButtonContaining("topic/conventions")!.click());
    await vi.waitFor(() => expect(memoryPageBody("topic/conventions")?.textContent).toBe("Current selection"));
    late.resolve(json(status === 200
      ? { reference: "general/profile", body: "Obsolete selection" }
      : { error: "Obsolete read failed" }, status));
    await late.promise;
    await new Promise((resolve) => setTimeout(resolve, 20));
    flushSync();
    expect(memoryPageBody("topic/conventions")?.textContent).toBe("Current selection");
    expect(memoryPage("general/profile")).toBeNull();
    expect(document.querySelector('[role="alert"]')).toBeNull();
  });

  it("invalidates an in-flight read when a notice target changes", async () => {
    const late = deferred<Response>();
    const fetch = gateway({
      general: [{ reference: "general/profile", summary: null }],
      topic: [{ reference: "topic/conventions", summary: null }],
      bodies: { [`${TOPIC_ID}:topic/conventions`]: "Notice target" },
    });
    const serve = fetch.getMockImplementation()!;
    fetch.mockImplementation((input, init) => String(input).includes("/api/memory/page?") && String(input).includes("general%2Fprofile")
      ? late.promise : serve(input, init));
    const targetStore = writable({ scope: "general", reference: "general/profile" });
    const target = fromStore(targetStore);
    component = mount(MemoryPanel, {
      target: document.body,
      props: { topics, get page() { return target.current; } },
    });
    await vi.waitFor(() => expect(fetch.mock.calls.some(([input]) => String(input).includes("general%2Fprofile"))).toBe(true));
    flushSync(() => { targetStore.set({ scope: TOPIC_ID, reference: "topic/conventions" }); });
    await vi.waitFor(() => expect(memoryPageBody("topic/conventions")?.textContent).toBe("Notice target"));
    late.resolve(json({ reference: "general/profile", body: "Obsolete notice" }));
    await late.promise;
    await new Promise((resolve) => setTimeout(resolve, 20));
    flushSync();
    expect(memoryPageBody("topic/conventions")?.textContent).toBe("Notice target");
    expect(memoryPage("general/profile")).toBeNull();
  });

  it("keeps successful curation and its open page when the following listing fails", async () => {
    let curated = false;
    const fetch = gateway({
      general: [{ reference: "general/profile", summary: null }], topic: [],
      bodies: { "general:general/profile": "Old profile" },
      instruct: () => {
        curated = true;
        return json({ reply: "Updated successfully", pages_changed: [{ reference: "general/profile", body: "Current profile" }] });
      },
    });
    const serve = fetch.getMockImplementation()!;
    fetch.mockImplementation((input, init) => curated && new URL(String(input), "http://swage.test").pathname === "/api/memory/pages"
      ? Promise.resolve(json({ error: "Listing unavailable" }, 503)) : serve(input, init));
    component = mount(MemoryPanel, { target: document.body, props: { topics: [], page: { scope: "general", reference: "general/profile" } } });
    await vi.waitFor(() => expect(memoryPageBody("general/profile")?.textContent).toBe("Old profile"));
    enterInstruction("Update my profile");
    await vi.waitFor(() => expect(document.body.textContent).toContain("Listing unavailable"));
    expect(paragraphWithText("Updated successfully")).toBeDefined();
    expect(memoryPageBody("general/profile")?.textContent).toBe("Current profile");
    expect(document.querySelector('[role="alert"]')?.textContent).toContain("General");
  });

  it("refreshes an open general page changed by an instruction sent to a topic", async () => {
    let sent: unknown;
    gateway({
      general: [{ reference: "general/profile", summary: null }], topic: [],
      bodies: { "general:general/profile": "Old profile" },
      instruct: (body) => {
        sent = body;
        return json({ reply: "Updated", pages_changed: [{ reference: "general/profile", body: "Current profile" }] });
      },
    });
    component = mount(MemoryPanel, { target: document.body, props: { topics, page: { scope: "general", reference: "general/profile" } } });
    await vi.waitFor(() => expect(memoryPageBody("general/profile")?.textContent).toBe("Old profile"));
    enterInstruction("Update my profile", TOPIC_ID);
    await vi.waitFor(() => expect(paragraphWithText("Updated")).toBeDefined());
    expect(sent).toEqual({ scope: { kind: "topic", topic_id: TOPIC_ID }, instruction: "Update my profile" });
    await vi.waitFor(() => expect(memoryPageBody("general/profile")?.textContent).toBe("Current profile"));
  });

  it("shows healthy scope listings when another scope fails", async () => {
    const fetch = gateway({
      general: [{ reference: "general/profile", summary: null }],
      topic: [], secondTopic: [{ reference: "topic/stock", summary: null }], bodies: {},
    });
    const serve = fetch.getMockImplementation()!;
    fetch.mockImplementation((input, init) => new URL(String(input), "http://swage.test").searchParams.get("topic_id") === TOPIC_ID
      ? Promise.resolve(json({ error: "Garden unavailable" }, 503)) : serve(input, init));
    component = mount(MemoryPanel, { target: document.body, props: { topics, page: null } });
    await vi.waitFor(() => expect(document.querySelector('[role="alert"]')?.textContent).toContain("Garden unavailable"));
    expect(document.querySelector('[aria-label="General memory pages"]')?.textContent ?? "").toContain("general/profile");
    expect(document.querySelector('[aria-label="Kitchen memory pages"]')?.textContent ?? "").toContain("topic/stock");
    expect(paragraphWithText(EMPTY_MEMORY)).toBeUndefined();
  });

  it.each([false, true])("targets the opened page's scope for instructions (notice: %s)", async (notice) => {
    let sent: unknown;
    gateway({
      general: [], topic: [{ reference: "topic/conventions", summary: null }],
      bodies: { [`${TOPIC_ID}:topic/conventions`]: "Topic page" },
      instruct: (body) => { sent = body; return json({ reply: "Done", pages_changed: [] }); },
    });
    component = mount(MemoryPanel, { target: document.body, props: { topics, page: notice ? { scope: TOPIC_ID, reference: "topic/conventions" } : null } });
    await vi.waitFor(() => expect(findButtonContaining("topic/conventions")).toBeDefined());
    if (!notice) flushSync(() => findButtonContaining("topic/conventions")!.click());
    await vi.waitFor(() => expect(memoryPageBody("topic/conventions")?.textContent).toBe("Topic page"));
    enterInstruction("Change this convention");
    await vi.waitFor(() => expect(sent).toBeDefined());
    expect(sent).toEqual({ scope: { kind: "topic", topic_id: TOPIC_ID }, instruction: "Change this convention" });
  });

  it("keeps a curated page when a read started before the edit finishes later", async () => {
    const late = deferred<Response>();
    const fetch = gateway({
      general: [{ reference: "general/profile", summary: null }], topic: [], bodies: {},
      instruct: () => json({ reply: "Updated", pages_changed: [{ reference: "general/profile", body: "Current profile" }] }),
    });
    const serve = fetch.getMockImplementation()!;
    fetch.mockImplementation((input, init) => new URL(String(input), "http://swage.test").pathname === "/api/memory/page"
      ? late.promise : serve(input, init));
    component = mount(MemoryPanel, { target: document.body, props: { topics: [], page: null } });
    await vi.waitFor(() => expect(findButtonContaining("general/profile")).toBeDefined());
    flushSync(() => findButtonContaining("general/profile")!.click());
    enterInstruction("Update my profile");
    await vi.waitFor(() => expect(paragraphWithText("Updated")).toBeDefined());
    late.resolve(json({ reference: "general/profile", body: "Before the edit" }));
    await late.promise;
    await new Promise((resolve) => setTimeout(resolve, 20));
    flushSync();
    expect(memoryPageBody("general/profile")?.textContent).toBe("Current profile");
  });

  it("returns instruction targeting to general memory when a general page is selected", async () => {
    let sent: unknown;
    gateway({
      general: [{ reference: "general/profile", summary: null }],
      topic: [{ reference: "topic/conventions", summary: null }],
      bodies: { "general:general/profile": "General page", [`${TOPIC_ID}:topic/conventions`]: "Topic page" },
      instruct: (body) => { sent = body; return json({ reply: "Done", pages_changed: [] }); },
    });
    component = mount(MemoryPanel, { target: document.body, props: { topics, page: null } });
    await vi.waitFor(() => expect(findButtonContaining("topic/conventions")).toBeDefined());
    // An explicit topic choice predates opening the general page.
    flushSync(() => {
      const scope = document.querySelector<HTMLSelectElement>('select[aria-label="Memory to instruct about"]')!;
      scope.value = TOPIC_ID;
      scope.dispatchEvent(new Event("change"));
      findButtonContaining("general/profile")!.click();
    });
    await vi.waitFor(() => expect(memoryPageBody("general/profile")?.textContent).toBe("General page"));
    enterInstruction("Update this profile");
    await vi.waitFor(() => expect(sent).toBeDefined());
    expect(sent).toEqual({ scope: { kind: "general" }, instruction: "Update this profile" });
  });

});
