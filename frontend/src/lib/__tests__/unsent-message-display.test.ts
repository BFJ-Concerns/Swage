// @vitest-environment jsdom
//
// What the conversation says of a message the person has sent and the
// gateway has not yet answered for: one that waits for its connection, and
// one that did not arrive.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import MessageDisplay from "../components/MessageDisplay.svelte";
import { keepsBetweenVisits } from "../kept-in-browser";
import { createConversationStore } from "../stores/conversations";
import { createStreamingStore } from "../stores/streaming";
import * as api from "../api/conversations";
import { listReplyControls } from "../api/plugins";
import { makeConversationDetail } from "./fixtures/conversations";

vi.mock("../api/conversations", () => ({ getConversation: vi.fn(), listBranches: vi.fn(), getThread: vi.fn() }));
vi.mock("../api/plugins", async (importOriginal) => ({
  ...await importOriginal<typeof import("../api/plugins")>(),
  listReplyControls: vi.fn(),
}));

beforeEach(() => {
  vi.mocked(listReplyControls).mockResolvedValue([]);
});

let component: ReturnType<typeof mount> | undefined;
afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
  keepsBetweenVisits.set(false);
  vi.unstubAllGlobals();
  vi.resetAllMocks();
});

// A conversation open in the page, on a connection that takes a message
// only when `connected`.
async function openConversation(connected: boolean) {
  vi.mocked(api.getConversation).mockImplementation(async (id) =>
    makeConversationDetail({ id, root_thread_id: `root-of-${id}`, messages: [] }));
  vi.mocked(api.listBranches).mockResolvedValue([]);
  const connection = { sendMessage: vi.fn(() => connected) };
  const wiring: { streaming?: ReturnType<typeof createStreamingStore> } = {};
  const conversation = createConversationStore((record, threadId, checkMissing) =>
    wiring.streaming!.reconcileWaitingSends(record.id, threadId, record.messages, record.queued, checkMissing));
  const streaming = wiring.streaming = createStreamingStore({ conversationStore: conversation, connectionStore: connection });
  await conversation.selectConversation("conv-1");
  component = mount(MessageDisplay, { target: document.body, props: { store: conversation, streamingStore: streaming } });
  flushSync();
  const lastSent = () => (connection.sendMessage.mock.lastCall as unknown as unknown[])[5] as string;
  return { conversation, streaming, connection, lastSent };
}

function rows(label: string) {
  return Array.from(document.querySelectorAll(`article[aria-label="${label}"]`));
}

function heading(row: Element | undefined) {
  return row?.querySelector("header")?.textContent?.trim().replace(/\s+/g, " ");
}

function announced() {
  return document.querySelector('.message-display [aria-live="polite"]')?.textContent;
}

describe("a message that waits for its connection", () => {
  it("copies the text alone before dispatch, while sending and after a missing delivery", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    const { streaming, connection, lastSent } = await openConversation(true);
    flushSync(() => streaming.startTurn("First message"));
    flushSync(() => streaming.handleServerEvent({
      type: "turn_started", turn_id: "turn-1", thread_id: "root-of-conv-1", client_id: lastSent(),
    }, "conv-1"));
    connection.sendMessage.mockReturnValue(false);
    const text = "**Follow-up**\nNext line";
    flushSync(() => streaming.startTurn(text));
    const id = lastSent();
    function copy(expected: string) {
      const [row] = rows("Waiting message");
      expect(heading(row)).toBe(expected);
      const button = [...row.querySelectorAll("button")].find(b => b.textContent === "Copy message");
      button!.click();
    }
    copy("You not sent yet");
    flushSync(() => streaming.messagesWritten("conv-1", [id]));
    copy("You sending");
    flushSync(() => streaming.reconcileWaitingSends("conv-1", null, [], [], new Set([id])));
    copy("You not sent");
    expect(writeText.mock.calls).toEqual([[text], [text], [text]]);
    expect(connection.sendMessage).toHaveBeenCalledTimes(2);
  });

  it("says the message has not gone, and prepares no reply until it has", async () => {
    keepsBetweenVisits.set(true);
    const { streaming, lastSent } = await openConversation(false);
    flushSync(() => streaming.startTurn("First message"));

    const [request] = rows("Your message");
    expect(heading(request)).toBe("You not sent yet");
    expect(request.querySelector(".waiting-note")?.textContent).toBe(
      "Not sent yet. It will send when connected, or stay saved in this browser for you to send again if it cannot. Click Stop to cancel sending it.",
    );
    expect(rows("Assistant message")).toHaveLength(0);
    expect(document.body.textContent).not.toContain("Preparing reply");
    expect(announced()).toBe("Your message has not been sent yet");

    flushSync(() => streaming.messagesWritten("conv-1", [lastSent()]));
    expect(heading(rows("Your message")[0])).not.toContain("not sent yet");
    expect(document.querySelector(".waiting-note")).toBeNull();
    expect(rows("Assistant message").map(heading)).toEqual(["Assistant preparing"]);
  });

  it("says so of a message sent behind a running turn, which no Stop takes back alone", async () => {
    const { streaming, connection, lastSent } = await openConversation(true);
    flushSync(() => streaming.startTurn("First message"));
    flushSync(() => streaming.handleServerEvent({
      type: "turn_started", turn_id: "turn-1", thread_id: "root-of-conv-1", client_id: lastSent(),
    }, "conv-1"));
    // The connection has dropped under the turn: the next message waits for it.
    connection.sendMessage.mockReturnValue(false);
    flushSync(() => streaming.startTurn("Follow-up"));

    const [waiting] = rows("Waiting message");
    expect(heading(waiting)).toBe("You not sent yet");
    // No storage was opened here, as in a browser that offers none: the
    // message is not said to be saved.
    expect(waiting.querySelector(".waiting-note")?.textContent).toBe(
      "Not sent yet. It will send when connected, or be given back here for you to send again if it cannot. This browser is storing nothing for Swage, so the message is lost if this page is closed or reloaded before then.",
    );
    flushSync(() => keepsBetweenVisits.set(true));
    expect(waiting.querySelector(".waiting-note")?.textContent).toBe(
      "Not sent yet. It will send when connected, or stay saved in this browser for you to send again if it cannot.",
    );

    flushSync(() => streaming.messagesWritten("conv-1", [lastSent()]));
    expect(heading(rows("Waiting message")[0])).toBe("You sending");
    expect(rows("Waiting message")[0].querySelector(".waiting-note")).toBeNull();
  });

  it("is still in the conversation when the person looks at another and comes back", async () => {
    const { conversation, streaming } = await openConversation(false);
    flushSync(() => streaming.startTurn("Sent while connecting"));

    await conversation.selectConversation("conv-2");
    flushSync();
    expect(document.body.textContent).not.toContain("Sent while connecting");

    await conversation.selectConversation("conv-1");
    flushSync();
    const [request] = rows("Your message");
    expect(request?.textContent).toContain("Sent while connecting");
    expect(heading(request)).toBe("You not sent yet");
  });
});

describe("a message that did not arrive", () => {
  it("stands below the conversation as the person's to send again or clear, and is no failed request", async () => {
    const { streaming, lastSent } = await openConversation(true);
    flushSync(() => streaming.startTurn("Lost on the way"));
    const clientId = lastSent();
    // The connection came back, and the record read then knows nothing of it.
    flushSync(() => streaming.reconcileAfterReconnect(streaming.activeTurnGeneration, "conv-1", [], [], true));

    expect(rows("Your message")).toHaveLength(0);
    const [unsent] = rows("Waiting message");
    expect(heading(unsent)).toBe("You not sent");
    expect(unsent.textContent).toContain("Lost on the way");
    expect(unsent.querySelector(".waiting-note")?.textContent).toBe("This message did not arrive: Swage has no record of it.");
    expect(Array.from(unsent.querySelectorAll("button"), (button) => button.textContent?.trim())).toEqual(["Copy message", "Send again", "Clear"]);
    expect(document.body.textContent).not.toContain("The request failed");
    expect(document.body.textContent).not.toContain("Provider settings");
    expect(document.body.textContent).not.toContain("Preparing reply");

    flushSync(() => Array.from(unsent.querySelectorAll("button")).find((button) => button.textContent?.trim() === "Send again")!.click());
    expect(rows("Waiting message")).toHaveLength(0);
    expect(rows("Your message").map((row) => row.querySelector(".message-content")?.textContent?.trim())).toEqual(["Lost on the way"]);
    expect(lastSent()).not.toBe(clientId);
  });
});
