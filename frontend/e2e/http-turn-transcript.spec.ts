import { randomUUID } from "node:crypto";
import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { expect, test, type APIRequestContext, type Page } from "@playwright/test";

const prefix = "First half before disconnect.";
const reply = `${prefix} Second half after reconnect.`;

async function conversation(request: APIRequestContext): Promise<string> {
  const response = await request.post("/api/conversations", { data: {} });
  expect(response.status()).toBe(201);
  return (await response.json()).id;
}

async function openConversation(page: Page, id: string): Promise<void> {
  const ready = page.waitForEvent("websocket", {
    predicate: socket => new URL(socket.url()).pathname === `/api/conversations/${id}/ws`,
  }).then(socket => socket.waitForEvent("framereceived", {
    predicate: frame => JSON.parse(String(frame.payload)).type === "subscribed",
  }));
  await page.goto(`/conversations/${id}`);
  await ready;
}

function heldReply() {
  const root = process.env.SWAGE_E2E_INVOCATION_DIR;
  if (!root) throw new Error("The E2E invocation directory was not provided");
  const gate = randomUUID();
  return {
    prompt: `reconnect this turn ${gate}`,
    release: () => writeFile(join(root, `reconnect-${gate}`), ""),
  };
}

async function submit(request: APIRequestContext, id: string, message: string): Promise<void> {
  const response = await request.post("/api/turns", {
    data: { conversation_id: id, message },
  });
  expect(response.status()).toBe(202);
  expect(await response.json()).toMatchObject({ status: "pending" });
}

test("shows an HTTP request and reply in the open conversation", async ({ page, request }) => {
  const id = await conversation(request);
  await openConversation(page, id);
  const provider = heldReply();
  await submit(request, id, provider.prompt);
  const prompt = page.getByLabel("Your message").filter({ hasText: provider.prompt });
  const answer = page.getByLabel("Assistant message");
  try {
    await expect(answer).toContainText(prefix);
    await expect(prompt).toHaveCount(1);
  } finally {
    await provider.release();
  }
  await expect(answer).toContainText(reply);
  await expect(prompt).toHaveCount(1);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
});

test("shows the saved whole reply when opened after the first token", async ({ page, request, baseURL }) => {
  const id = await conversation(request);
  const provider = heldReply();
  const url = new URL(`/api/conversations/${id}/ws`, baseURL);
  url.protocol = "ws:";
  const script = new WebSocket(url);
  try {
    const acknowledged = new Promise<void>(resolve => {
      script.addEventListener("message", event => {
        if (JSON.parse(String(event.data)).type === "subscribed") resolve();
      });
    });
    const firstToken = new Promise<string>(resolve => {
      script.addEventListener("message", event => {
        const frame = JSON.parse(String(event.data));
        if (frame.type === "token") resolve(frame.content);
      });
    });
    script.addEventListener("open", () => {
      script.send(JSON.stringify({ type: "subscribe", channels: [] }));
    }, { once: true });
    await acknowledged;
    await submit(request, id, provider.prompt);
    expect(await firstToken).toContain(prefix);
    const closed = new Promise<CloseEvent>(resolve => script.addEventListener("close", resolve, { once: true }));
    script.close(1000, "finished watching");
    expect(await closed).toMatchObject({ code: 1000, reason: "finished watching", wasClean: true });

    await openConversation(page, id);
    await expect(page.getByLabel("Your message")).toContainText(provider.prompt);
    await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeVisible();
  } finally {
    if (script.readyState < WebSocket.CLOSING) script.close();
    await provider.release();
  }
  const answer = page.getByLabel("Assistant message");
  await expect(answer).toHaveCount(1);
  await expect(answer).toContainText(reply);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
});
