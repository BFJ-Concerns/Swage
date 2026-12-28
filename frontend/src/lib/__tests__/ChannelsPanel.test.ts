// @vitest-environment jsdom
import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import SettingsPage from "../components/SettingsPage.svelte";

vi.mock("../api/settings", () => ({
  fetchSettings: vi.fn(async () => { throw new Error("settings unavailable"); }),
  restartGateway: vi.fn(),
  saveSettings: vi.fn(),
}));

const code = "ab12cd34-5678-90ab-cdef-1234567890ab";
const expiry = "2030-07-10T12:34:56Z";
const topic = {
  id: "8a8533d5-7a3a-4f99-925e-a8274c0ff306", name: "Witness links",
  description: "", slug: "witness-links", created_at: "2030-07-09T10:00:00Z",
};
const link = {
  integration: "telegram", account: "assistant-bot", conversation: "chat-42",
  topic_id: "topic-42", agent_id: "assistant", session_id: "session-42",
  home_target: null, linked_at: "2030-07-09T10:00:00Z", updated_at: "2030-07-09T10:00:00Z",
};

function mockLists(
  codes: () => unknown = () => [{ integration: "telegram", link_code: code, expires_at: expiry }],
  links: () => unknown = () => [link],
  status: object = { status: "connected" },
) {
  return vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
    switch (String(input)) {
      case "/api/channels": return Response.json({ channels: [{
        integration: "telegram", route_count: 1, delivery_count: 7,
        last_delivery_at: null, problem: null, ...status,
      }] });
      case "/api/onboarding/channels": return Response.json({ links: links() });
      case "/api/onboarding/channels/link-codes": return Response.json(codes());
      default: throw new Error(`Unexpected request: ${String(input)}`);
    }
  });
}

let component: ReturnType<typeof mount> | undefined;
afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

function openChannels(topicId: string | null = null) {
  component = mount(SettingsPage, {
    target: document.body,
    props: { tab: "channels", topicId, topics: [topic] },
  });
}

function clickButton(name: string) {
  const button = Array.from(document.querySelectorAll("button")).find((b) => b.textContent?.trim() === name);
  expect(button, `Expected a "${name}" button`).toBeDefined();
  expect(button).toBeEnabled();
  flushSync(() => button!.click());
}

function integrationSelect() {
  const label = Array.from(document.querySelectorAll("label")).find((label) => label.textContent?.trim() === "Integration");
  return label?.control instanceof HTMLSelectElement ? label.control : null;
}

function selectOption(select: HTMLSelectElement, value: string) {
  flushSync(() => {
    select.value = value;
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

function linkDestination() {
  return document.querySelector('[aria-label="Link destination"]')?.textContent?.trim();
}

describe("Channels settings", () => {
  it("reads statuses, links and Telegram commands with local expiry", async () => {
    const fetchSpy = mockLists();
    openChannels();
    flushSync();
    expect(document.querySelector('[aria-label="Channel inventory"] [role="status"]')?.textContent).toBe("Loading channels…");
    await vi.waitFor(() => expect(document.querySelector("code")?.textContent).toBe(`/link ${code}`));
    const statuses = document.querySelector('[aria-label="Channel statuses"]');
    expect(statuses?.querySelector("article h3")?.textContent).toBe("Telegram");
    expect(Array.from(statuses?.querySelectorAll("dt") ?? [], (label) => [
      label.textContent, label.nextElementSibling?.textContent,
    ])).toEqual([
      ["Status", "connected"], ["Routes", "1"], ["Deliveries", "7"], ["Last delivery", "None"],
    ]);
    const links = document.querySelector('[aria-label="Channel links"]');
    expect(links?.querySelector("article h3")?.textContent).toBe("Telegram · chat-42");
    expect(Array.from(links?.querySelectorAll("dd") ?? [], (field) => field.textContent)).toEqual([
      "assistant-bot", "topic-42", "assistant", "session-42", new Date(link.linked_at).toLocaleString(),
    ]);
    expect(document.querySelector("time")?.getAttribute("datetime")).toBe(expiry);
    expect(document.querySelector("time")?.textContent).toBe(new Date(expiry).toLocaleString());
    expect(document.body.textContent).not.toContain("Non-functional");
    expect(integrationSelect()).toHaveAccessibleName("Integration");
    expect(fetchSpy.mock.calls).toEqual([
      ["/api/channels", { method: "GET" }],
      ["/api/onboarding/channels", { method: "GET" }],
      ["/api/onboarding/channels/link-codes", { method: "GET" }],
    ]);
  });

  it("says why a channel's messages are not being read", async () => {
    const problem = "Telegram at https://api.telegram.org refused the bot token (HTTP 401 Unauthorized).";
    mockLists(undefined, undefined, { status: "degraded", problem });
    openChannels();
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Channel statuses"] article')).not.toBeNull());
    expect(Array.from(document.querySelectorAll('[aria-label="Channel statuses"] dt'), (label) => [
      label.textContent, label.nextElementSibling?.textContent,
    ]).slice(0, 2)).toEqual([["Status", "degraded"], ["Problem", problem]]);
  });

  it("distinguishes unconfirmed replies from the connection and confirmed deliveries", async () => {
    mockLists(undefined, undefined, {
      status: "polling",
      uncertain_replies: { count: 2, latest_at: link.linked_at, conversation: "chat-42" },
    });
    openChannels();
    await vi.waitFor(() => expect(document.body).toHaveTextContent("polling"));
    const statuses = document.querySelector('[aria-label="Channel statuses"]');
    expect(statuses).toHaveTextContent("Deliveries7");
    expect(statuses).toHaveTextContent("Unconfirmed replies2");
    expect(statuses).toHaveTextContent("chat-42");
    expect(statuses).toHaveTextContent(new Date(link.linked_at).toLocaleString());
    expect(statuses).toHaveTextContent(/may have arrived/i);
  });

  it("follows recovery and loss of contact while a link code stays on screen", async () => {
    vi.useFakeTimers();
    const status = { status: "degraded", problem: "Token refused" };
    const requests = mockLists(undefined, undefined, status);
    openChannels();
    await vi.waitFor(() => expect(document.body).toHaveTextContent("Token refused"));
    const expectLinkCommand = () => {
      const command = document.querySelector('[aria-label="Unredeemed link codes"] code');
      expect(command).toBeVisible();
      expect(command?.textContent).toBe(`/link ${code}`);
    };
    expectLinkCommand();
    Object.assign(status, { status: "polling", problem: null });
    await vi.advanceTimersByTimeAsync(10_000);
    expect(document.body).toHaveTextContent("polling");
    expect(document.body).not.toHaveTextContent("Token refused");
    expectLinkCommand();
    requests.mockRejectedValueOnce(new Error("offline"));
    await vi.advanceTimersByTimeAsync(5_000);
    expect(document.body).toHaveTextContent("Could not check the connection");
    expect(document.body).not.toHaveTextContent("polling");
    expectLinkCommand();
    Object.assign(status, { status: "degraded", problem: "Contact lost" });
    await vi.advanceTimersByTimeAsync(10_000);
    expect(document.body).toHaveTextContent("Contact lost");
    expect(document.body).not.toHaveTextContent("polling");
    expectLinkCommand();
  });

  it("re-reads after reopening and removes a previously displayed code on refresh", async () => {
    let listedCodes = [{ integration: "telegram", link_code: code, expires_at: expiry }];
    const fetchSpy = mockLists(() => listedCodes);
    openChannels();
    await vi.waitFor(() => expect(document.querySelector("code")?.textContent).toBe(`/link ${code}`));
    unmount(component!);
    component = undefined;
    openChannels();
    await vi.waitFor(() => expect(fetchSpy).toHaveBeenCalledTimes(6));
    await vi.waitFor(() => expect(document.querySelector("code")?.textContent).toBe(`/link ${code}`));
    listedCodes = [];
    clickButton("Refresh");
    await vi.waitFor(() => expect(document.body.textContent).toContain("No pending link codes."));
    expect(document.querySelector("code")).toBeNull();
    expect(document.body.textContent).not.toContain(code);
    expect(fetchSpy).toHaveBeenCalledTimes(9);
  });

  it.each(["opening", "refreshing", "reloading"])("resumes after %s fails without another click", async (stage) => {
    vi.useFakeTimers();
    const status = { status: "degraded", problem: "Token refused" };
    const requests = mockLists(undefined, undefined, status);
    if (stage === "refreshing") {
      openChannels();
      await vi.waitFor(() => expect(document.body).toHaveTextContent("Token refused"));
    }
    requests.mockRejectedValueOnce(new Error("Channel service unavailable"));
    if (stage === "refreshing") clickButton("Refresh");
    else openChannels();
    await vi.waitFor(() => expect(document.body).toHaveTextContent("Channel service unavailable"));
    if (stage === "reloading") {
      requests.mockRejectedValueOnce(new Error("Still unavailable"));
      clickButton("Reload");
      await vi.waitFor(() => expect(document.body).toHaveTextContent("Still unavailable"));
    }
    requests.mockRejectedValueOnce(new Error("Offline"));
    await vi.advanceTimersByTimeAsync(5_000);
    expect(document.querySelector("code")).toBeNull();
    Object.assign(status, { status: "polling", problem: null });
    await vi.advanceTimersByTimeAsync(5_000);
    expect(document.body).toHaveTextContent("polling");
    expect(document.body).not.toHaveTextContent("Token refused");
    expect(document.body).toHaveTextContent(`/link ${code}`);
    Object.assign(status, { status: "degraded", problem: "Contact lost" });
    await vi.advanceTimersByTimeAsync(5_000);
    expect(document.body).toHaveTextContent("Contact lost");
  });

  it.each(["links", "codes"])("retries an unavailable list of %s along with status", async (list) => {
    vi.useFakeTimers();
    let offline = true;
    function read<T>(value: T) {
      if (offline) throw new Error("List unavailable");
      return value;
    }
    mockLists(
      list === "codes" ? () => read([{ integration: "telegram", link_code: code, expires_at: expiry }]) : undefined,
      list === "links" ? () => read([link]) : undefined,
    );
    openChannels();
    await vi.waitFor(() => expect(document.body).toHaveTextContent("List unavailable"));
    offline = false;
    await vi.advanceTimersByTimeAsync(5_000);
    expect(document.body).toHaveTextContent("connected");
    expect(document.body).toHaveTextContent(link.conversation);
    expect(document.body).toHaveTextContent(`/link ${code}`);
  });

  it("reports a listing failure and retries without showing stale codes", async () => {
    const fetchSpy = mockLists();
    openChannels();
    await vi.waitFor(() => expect(document.querySelector("code")?.textContent).toBe(`/link ${code}`));
    fetchSpy.mockRejectedValueOnce(new Error("channel service unavailable"));
    clickButton("Refresh");
    await vi.waitFor(() => expect(document.querySelector('[aria-label="Channel inventory"] [role="alert"] span')?.textContent).toBe("channel service unavailable"));
    expect(document.querySelector("code")).toBeNull();
    clickButton("Reload");
    await vi.waitFor(() => expect(document.querySelector("code")?.textContent).toBe(`/link ${code}`));
    expect(document.querySelector('[aria-label="Channel inventory"] [role="alert"]')).toBeNull();
  });
});


describe("Channel linking controls", () => {
  it.each([
    ["the selected topic", topic.id, topic.name],
    ["General", null, "General"],
  ] as const)("issues in %s and identifies that scope before submission", async (_scope, topicId, scopeName) => {
    const fetchSpy = mockLists();
    openChannels(topicId);
    await vi.waitFor(() => expect(linkDestination()).toBe(
      `Link a chat on a messaging service to ${scopeName}.`,
    ));
    fetchSpy.mockImplementationOnce(async () => Response.json({ integration: "telegram", link_code: "scoped-code", expires_at: expiry }));
    clickButton("Create link code");
    await vi.waitFor(() => expect(fetchSpy.mock.calls.some(([, options]) => options?.method === "POST")).toBe(true));
    const [, options] = fetchSpy.mock.calls.find(([, options]) => options?.method === "POST")!;
    expect(JSON.parse(options!.body as string)).toEqual({
      integration: "telegram", ...(topicId ? { topic_id: topicId } : {}),
    });
    await vi.waitFor(() => expect(document.body.textContent).toContain("/link scoped-code"));
  });

  it("changes the destination and issues in the topic chosen in settings", async () => {
    const fetchSpy = mockLists(() => [], () => [{ ...link, topic_id: topic.id }]);
    openChannels();
    await vi.waitFor(() => expect(linkDestination()).toContain("Link a chat on a messaging service to General."));

    const scope = document.querySelector<HTMLSelectElement>('select[aria-label="Whose settings are shown"]');
    expect(scope).toHaveAccessibleName("Whose settings are shown");
    expect(scope?.selectedOptions[0]?.textContent).toBe("General");
    const topicOption = Array.from(scope!.options).find((option) => option.textContent === "The topic Witness links");
    expect(topicOption?.value).toBe(topic.id);
    selectOption(scope!, topicOption!.value);
    expect(linkDestination()).toContain("Link a chat on a messaging service to Witness links.");
    const linkedChat = document.querySelector('[aria-label="Channel links"] article');
    const topicLabel = Array.from(linkedChat?.querySelectorAll("dt") ?? []).find((label) => label.textContent === "Topic");
    expect(topicLabel?.nextElementSibling?.textContent).toBe("Witness links");

    fetchSpy.mockImplementationOnce(async () => Response.json({ integration: "telegram", link_code: "chosen-topic-code", expires_at: expiry, topic_id: topic.id }));
    clickButton("Create link code");
    await vi.waitFor(() => expect(document.querySelector("code")?.textContent).toBe("/link chosen-topic-code"));
    const issued = document.querySelector('[aria-label="Unredeemed link codes"] article');
    expect(issued?.textContent).toContain("link your chat to Witness links.");
    expect(fetchSpy).toHaveBeenLastCalledWith("/api/onboarding/channels/link-codes", expect.objectContaining({
      method: "POST",
      body: JSON.stringify({ integration: "telegram", topic_id: topic.id }),
    }));
  });

  it("offers a code only for an integration that redeems one", async () => {
    mockLists();
    openChannels();
    await vi.waitFor(() => expect(integrationSelect()).toHaveAccessibleName("Integration"));
    expect(Array.from(integrationSelect()!.options, (option) => option.value)).toEqual(["telegram"]);
  });

  it("shows each code with instructions for its own integration", async () => {
    mockLists(() => [
      { integration: "telegram", link_code: "telegram-code", expires_at: expiry },
      { integration: "dev_dm", link_code: "dm-code", expires_at: expiry },
      { integration: "dev_thread", link_code: "thread-code", expires_at: expiry },
    ]);
    openChannels();
    await vi.waitFor(() => expect(document.querySelectorAll('[aria-label="Unredeemed link codes"] article')).toHaveLength(3));
    const articles = Array.from(document.querySelectorAll('[aria-label="Unredeemed link codes"] article'));
    expect(articles.map((article) => article.querySelector("h3")?.textContent)).toEqual([
      "Telegram", "Development direct messages", "Development threads",
    ]);
    expect(articles[0].querySelector("code")?.textContent).toBe("/link telegram-code");
    expect(articles[0].textContent).toContain("Telegram bot to link your chat to General.");
    expect(articles[1].textContent).toContain("development direct-message integration");
    expect(articles[2].textContent).toContain("development thread integration");
    for (const article of articles.slice(1)) {
      expect(article.textContent).not.toContain("/link");
      expect(article.textContent).not.toContain("Telegram");
    }
  });

  it("updates distinct colon-containing link tuples independently", async () => {
    let links = [
      { ...link, account: "a:b", conversation: "c", agent_id: "first-agent" },
      { ...link, account: "a", conversation: "b:c", agent_id: "second-agent" },
    ];
    mockLists(() => [], () => links);
    openChannels();
    await vi.waitFor(() => expect(document.querySelectorAll('[aria-label="Channel links"] article')).toHaveLength(2));
    links = [{ ...links[1], agent_id: "updated-second" }, { ...links[0], agent_id: "updated-first" }];
    clickButton("Refresh");
    await vi.waitFor(() => {
      const rows = document.querySelectorAll('[aria-label="Channel links"] article');
      expect(rows).toHaveLength(2);
      expect(rows[0].textContent).toContain("updated-second");
      expect(rows[1].textContent).toContain("updated-first");
      expect(rows[0].textContent).not.toContain("updated-first");
      expect(rows[1].textContent).not.toContain("updated-second");
    });
  });
});
