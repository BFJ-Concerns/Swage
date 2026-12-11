// The provider is controlled; Chromium, the rendered Svelte app, HTTP/WebSocket
// transport, gateway turn loop, storage, cancellation and approvals are live.
import { access, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { randomUUID } from "node:crypto";
import { spawn } from "node:child_process";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { expect, test, type Locator, type Page, type WebSocketRoute } from "@playwright/test";
import { startIsolatedStack } from "./isolated-stack";
import type { ConversationThreadDetail } from "../src/lib/protocol/ConversationThreadDetail";
import type { TurnGraphResponse } from "../src/lib/protocol/TurnGraphResponse";

const frontendDir = resolve(dirname(fileURLToPath(import.meta.url)), "..");

async function waitForHealth(baseUrl: string): Promise<void> {
  await expect.poll(async () => {
    try {
      return (await fetch(`${baseUrl}/api/health`)).ok;
    } catch {
      return false;
    }
  }, { timeout: 30_000 }).toBe(true);
}

async function listConcurrentSuite(): Promise<void> {
  const child = spawn(process.execPath, [join(frontendDir, "e2e/run-suite.mjs"), "--list"], {
    cwd: frontendDir,
    stdio: "pipe",
    env: {
      ...process.env,
      SWAGE_E2E_INVOCATION_DIR: undefined,
      SWAGE_E2E_RESULTS_DIR: undefined,
    },
  });
  let output = "";
  child.stdout?.on("data", (chunk) => { output += chunk; });
  child.stderr?.on("data", (chunk) => { output += chunk; });
  const code = await new Promise<number | null>((resolveExit) => child.once("exit", resolveExit));
  if (code !== 0) throw new Error(`Concurrent suite listing failed (${code}):\n${output}`);
}

/**
 * From the front door, start a session in the general scope: the composer
 * opens and the first message creates the conversation. A page already in
 * a session (the composer visible) is left where it is.
 */
async function openComposer(page: Page): Promise<void> {
  const composer = page.getByRole("textbox", { name: "Message" });
  if (!(await composer.isVisible())) {
    await page
      .getByRole("region", { name: "Start a session" })
      .getByRole("button", { name: "Start", exact: true })
      .click();
  }
  await expect(composer).toBeVisible();
}

async function send(page: Page, prompt: string): Promise<void> {
  await page.goto("/");
  await openComposer(page);
  const composer = page.getByRole("textbox", { name: "Message" });
  await expect(composer).toBeEnabled();
  await composer.fill(prompt);
  await page.getByRole("button", { name: "Send" }).click();
  await expect(page.getByLabel("Your message").getByText(prompt, { exact: true })).toBeVisible();
}

async function providerRequests(): Promise<Array<{ prompt: unknown; effort: string | null; model: string }>> {
  const root = process.env.SWAGE_E2E_INVOCATION_DIR;
  if (!root) throw new Error("The E2E invocation directory was not provided");
  try {
    return (await readFile(join(root, "provider-requests.jsonl"), "utf8"))
      .trim()
      .split("\n")
      .filter(Boolean)
      .map((line) => JSON.parse(line) as { prompt: unknown; effort: string | null; model: string });
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return [];
    throw error;
  }
}

async function sendNewConversation(page: Page, prompt: string, effort?: "high"): Promise<void> {
  await expect(page.getByRole("textbox", { name: "Message" })).toBeVisible();
  if (effort) await page.getByRole("combobox", { name: "Effort" }).selectOption(effort);
  await page.getByRole("textbox", { name: "Message" }).fill(prompt);
  await page.getByRole("button", { name: "Send" }).click();
  await expect(page.getByLabel("Your message").getByText(prompt, { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Send" })).toBeVisible();
}

test("colours code tokens and follows message links with native fragment behaviour", async ({ page }) => {
  await page.goto("/");
  await openComposer(page);
  await sendNewConversation(page, "render code and links");

  const code = page.locator("pre code").filter({ hasText: 'const answer = "green";' });
  const tokenColours = () => code.evaluate((block) => [
    getComputedStyle(block).color,
    ...Array.from(block.querySelectorAll("span"), (span) => getComputedStyle(span).color),
  ]);
  for (const theme of ["Light", "Dark"]) {
    await page.getByRole("button", { name: `${theme} theme` }).click();
    const colours = await tokenColours();
    expect(new Set(colours).size).toBeGreaterThanOrEqual(3);
  }

  await page.getByRole("link", { name: "Here", exact: true }).click();
  await expect(page.locator(":target")).toHaveText("Anchor text");
  await page.getByRole("link", { name: "Top", exact: true }).click();
  await expect(page).toHaveURL(/#$/);
  await expect(page.locator(":target")).toHaveCount(0);

  await page.getByRole("link", { name: "Settings", exact: true }).click();
  await expect(page).toHaveURL(/\/settings\/display$/);
  await page.goBack();
  await page.getByRole("link", { name: "Settings fragment", exact: true }).click();
  await expect(page).toHaveURL(/\/settings\/display#test-anchor$/);
});

test("refreshes open agent pickers and uses the preferred model on the first turn", async ({ page, context }) => {
  const pickerPage = await context.newPage();
  await pickerPage.goto("/");
  const frontAgent = pickerPage.getByRole("combobox", { name: "Agent" });
  await expect(frontAgent).toBeVisible();
  await page.goto("/");
  await openComposer(page);
  await sendNewConversation(page, "Create a preferred agent");
  await expect(page.getByLabel("Assistant message").getByText("Definition tool returned to the provider.")).toBeVisible();
  await expect(page.getByLabel("Session agent")).toBeVisible();
  await expect(frontAgent.getByRole("option", { name: "Preferred agent" })).toHaveCount(1);

  await sendNewConversation(page, "Set an unknown preferred model");
  await expect.poll(async () => {
    const requests = await providerRequests();
    return requests.flatMap(({ prompt }) => Array.isArray(prompt) ? prompt : [])
      .find((part) => part.type === "tool_result" && part.tool_use_id === "refuse-e2e-agent");
  }).toMatchObject({
    is_error: true,
    content: expect.stringMatching(/unknown-model.*not in the configured catalogue.*preferred-model/),
  });

  async function sendWithAgent(prompt: string, override?: string) {
    await pickerPage.goto("/");
    await frontAgent.selectOption("preferred-agent");
    await openComposer(pickerPage);
    await expect(frontAgent).toHaveValue("preferred-agent");
    const model = pickerPage.getByRole("combobox", { name: "Model" });
    await expect(model).toHaveValue("preferred-model");
    if (override) await model.selectOption(override);
    await sendNewConversation(pickerPage, prompt);
    await expect.poll(async () => {
      const requests = await providerRequests();
      return requests.find((request) => request.prompt === prompt)?.model;
    }).toBe(override === "e2e-model" ? "claude-opus-4-6" : "preferred-model");
  }

  await sendWithAgent("First turn on the agent preference");
  await sendWithAgent("First turn on the explicit model", "e2e-model");
});

const effortJourneyPrompts = [
  "first high effort conversation",
  "second high effort conversation",
  "default effort after switch",
] as const;

test("hides the old conversation while opening a destination and ignores an overtaken load", async ({ page }) => {
  const prompts = ["Which route is current?", "What is the slower route?", "Where did this visit start?"];
  const paths: string[] = [];
  for (const prompt of prompts) {
    await send(page, prompt);
    await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
    paths.push(new URL(page.url()).pathname);
  }

  let releaseSlowRead!: () => void;
  let markSlowReadStarted!: () => void;
  const slowRead = new Promise<void>((resolve) => { releaseSlowRead = resolve; });
  const slowReadStarted = new Promise<void>((resolve) => { markSlowReadStarted = resolve; });
  const slowEndpoint = `/api${paths[1]}`;
  // Use the session switcher to make consecutive history entries in the SPA.
  const switcher = page.getByRole("combobox", { name: "Active conversation" });
  // The setup navigated between documents. First select the two destinations
  // in this document, then exercise Back twice through those entries.
  await switcher.selectOption(paths[0].split("/").at(-1)!);
  await expect(page.getByLabel("Your message").getByText(prompts[0], { exact: true })).toBeVisible();
  await switcher.selectOption(paths[1].split("/").at(-1)!);
  await expect(page.getByLabel("Your message").getByText(prompts[1], { exact: true })).toBeVisible();
  await switcher.selectOption(paths[2].split("/").at(-1)!);
  await expect(page.getByLabel("Your message").getByText(prompts[2], { exact: true })).toBeVisible();
  await page.route((url) => url.pathname === slowEndpoint, async (route) => {
    const response = await route.fetch();
    markSlowReadStarted();
    await slowRead;
    await route.fulfill({ response });
  });

  try {
    await page.goBack();
    await slowReadStarted;
    await expect(page.getByText("Opening conversation…")).toBeVisible();
    await expect(page.getByRole("textbox", { name: "Message" })).toBeHidden();
    await expect(page.getByLabel("Your message")).toHaveCount(0);

    await page.goBack();
    await expect(page.getByLabel("Your message").getByText(prompts[0], { exact: true })).toBeVisible();
    const response = page.waitForResponse((result) => new URL(result.url()).pathname === slowEndpoint);
    releaseSlowRead();
    await response;
    await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    await expect(page).toHaveURL(paths[0]);
    await expect(page.getByLabel("Your message").getByText(prompts[0], { exact: true })).toBeVisible();
  } finally {
    releaseSlowRead();
  }
});

test("opens the remaining session and then the front door when deleting active conversations", async ({ page }) => {
  const response = await page.request.post("/api/topics", { data: { name: "Delete active conversation" } });
  expect(response.ok()).toBe(true);
  const topic = await response.json();
  await page.goto("/");
  await page.getByRole("combobox", { name: "Topic", exact: true }).selectOption(topic.id);
  await openComposer(page);
  const first = "First session in the deletion topic";
  await sendNewConversation(page, first);
  const firstPath = new URL(page.url()).pathname;
  await page.getByRole("button", { name: "+ New conversation", exact: true }).click();
  const second = "Second session in the deletion topic";
  await sendNewConversation(page, second);

  async function deleteFromSidebar(label: string) {
    await page.getByRole("button", { name: `Delete conversation: ${label}`, exact: true }).click();
    await page.getByRole("button", { name: "Delete", exact: true }).click();
  }

  await deleteFromSidebar(second);
  await expect(page).toHaveURL(firstPath);
  await expect(page.getByLabel("Your message").getByText(first, { exact: true })).toBeVisible();
  await sendNewConversation(page, "Still able to reply after deleting the other session");

  await deleteFromSidebar(first);
  await expect(page).toHaveURL("/");
  await expect(page.getByRole("region", { name: "Start a session" })).toBeVisible();
  await expect(page.getByRole("textbox", { name: "Message" })).toBeHidden();
});

test("restores the front door on Back from the first message of a new conversation", async ({ page }) => {
  await send(page, "Session before starting a draft");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await page.getByRole("button", { name: "+ New conversation", exact: true }).click();
  await expect(page).toHaveURL("/");
  const first = "First message sent from the draft";
  await sendNewConversation(page, first);
  const sessionPath = new URL(page.url()).pathname;

  await page.goBack();
  await expect(page).toHaveURL("/");
  await expect(page.getByRole("region", { name: "Start a session" })).toBeVisible();
  await expect(page.getByRole("textbox", { name: "Message" })).toBeHidden();

  await page.goForward();
  await expect(page).toHaveURL(sessionPath);
  await expect(page.getByLabel("Your message").getByText(first, { exact: true })).toBeVisible();
});

test("keeps the opening message as a switcher label for a session begun on Surfaces", async ({ page }) => {
  await send(page, "Session before working on Surfaces");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  const previousId = new URL(page.url()).pathname.split("/").at(-1)!;
  await page.getByRole("button", { name: "Surfaces", exact: true }).click();
  await page.getByRole("button", { name: "New conversation", exact: true }).click();
  const first = "First message sent on Surfaces";
  await sendNewConversation(page, first);
  const newId = new URL(page.url()).pathname.split("/").at(-1)!;
  const switcher = page.getByRole("combobox", { name: "Active conversation" });
  await expect(switcher.locator("option:checked")).toHaveText(first);

  await switcher.selectOption(previousId);
  await expect(page.getByLabel("Your message").getByText("Session before working on Surfaces")).toBeVisible();
  await expect(switcher.locator(`option[value="${newId}"]`)).toHaveText(first);
});

test("follows a long reply to its end as it streams and leaves a reader who scrolled up where they are", async ({ page }) => {
  await page.setViewportSize({ width: 900, height: 660 });
  await send(page, "write 40 sections");
  const messages = page.getByRole("region", { name: "Conversation messages" });
  const fromEnd = () => messages.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight);
  await expect(page.getByText("const section = 40;").first()).toBeVisible();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await expect.poll(fromEnd).toBeLessThan(50);

  // Part-way through a second reply the reader scrolls up, and stays there.
  await page.getByRole("textbox", { name: "Message" }).fill("write 80 sections 3ms apart");
  await page.getByRole("button", { name: "Send" }).click();
  await expect(page.getByText("const section = 45;").first()).toBeAttached();
  await messages.hover();
  await page.mouse.wheel(0, -1600);
  await expect(page.getByText("const section = 80;").first()).toBeAttached();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  expect(await fromEnd()).toBeGreaterThan(1000);
});

/** What a reply shows, top to bottom: a passage's text, or a run of calls' tool names. */
type DrawnReply = (string | string[])[];

/** The reply the conversation ends on, as it is drawn now; empty before it has drawn anything. */
async function drawnReply(page: Page): Promise<DrawnReply> {
  const reply: Locator = page.getByLabel("Assistant message").last();
  if (await reply.count() === 0) return [];
  return reply.evaluate((bubble) => {
    const shown: (string | string[])[] = [];
    for (const child of bubble.children) {
      if (child.matches(".tool-calls-live, .tool-calls-history")) {
        shown.push([...child.querySelectorAll(":scope > .tool-call .tool-name")].map((name) => name.textContent ?? ""));
      } else if (child.matches(".message-content")) {
        const passage = child.cloneNode(true) as Element;
        passage.querySelector(".cursor")?.remove();
        const text = passage.textContent?.replace(/\s+/g, " ").trim() ?? "";
        if (text) shown.push(text);
      }
    }
    return shown;
  });
}

// The scripted provider's "narrate" turn: three passages with a call after
// each of the first two.
const narrated: DrawnReply = [
  "First passage, before any call.",
  ["file_list"],
  "Second passage, between the calls.",
  ["file_list"],
  "Third passage, after both calls.",
];

/** Whether `drawn` is `whole` so far: its start, the last passage or run still filling. */
function isStartOf(drawn: DrawnReply, whole: DrawnReply): boolean {
  return drawn.length <= whole.length && drawn.every((part, index) => {
    const full = whole[index];
    if (typeof part === "string") {
      return typeof full === "string" && (index < drawn.length - 1 ? part === full : full.startsWith(part));
    }
    return Array.isArray(full) && part.length <= full.length && part.every((tool, call) => tool === full[call]);
  });
}

/** Watches the reply until the turn ends, returning each distinct drawing of it seen on the way. */
async function watchReply(page: Page): Promise<DrawnReply[]> {
  const seen: DrawnReply[] = [];
  const sendButton = page.getByRole("button", { name: "Send", exact: true });
  for (;;) {
    const ended = await sendButton.isVisible();
    const drawn = await drawnReply(page);
    if (JSON.stringify(seen.at(-1)) !== JSON.stringify(drawn)) seen.push(drawn);
    if (ended) return seen;
    await page.waitForTimeout(40);
  }
}

test("draws a reply's text and tool calls where each arrived, and the same once settled and reloaded", async ({ page }) => {
  await send(page, "narrate 300ms between calls");

  const seen = await watchReply(page);
  // Every drawing on the way was the finished reply so far, in its order.
  for (const drawn of seen) expect(isStartOf(drawn, narrated), JSON.stringify(drawn)).toBe(true);
  // It was drawn as it came: after the first call and before the second,
  // and with the second call before the last passage.
  expect(seen.some((drawn) => drawn.length === 2 || drawn.length === 3)).toBe(true);
  expect(seen.some((drawn) => drawn.length === 4)).toBe(true);
  expect(seen.at(-1)).toEqual(narrated);

  await page.reload();
  await expect.poll(() => drawnReply(page)).toEqual(narrated);
});

test("draws a running turn so far on a page refreshed part-way through it, which goes on receiving it", async ({ page }) => {
  await send(page, "narrate 1200ms between calls");
  await expect(page.getByText("between the calls.")).toBeVisible();

  await page.reload();
  // The turn still runs, and what it had drawn is drawn again.
  await expect.poll(async () => (await drawnReply(page)).slice(0, 2)).toEqual(narrated.slice(0, 2));
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeVisible();

  const seen = await watchReply(page);
  for (const drawn of seen) expect(isStartOf(drawn, narrated), JSON.stringify(drawn)).toBe(true);
  expect(seen.at(-1)).toEqual(narrated);
  await page.reload();
  await expect.poll(() => drawnReply(page)).toEqual(narrated);
});

test("catches up a turn whose connection dropped part-way through it", async ({ page }) => {
  const gateId = `drop-${Date.now()}`;
  const readyFile = join(process.env.SWAGE_E2E_INVOCATION_DIR!, `narrate-${gateId}-ready`);
  const gateFile = join(process.env.SWAGE_E2E_INVOCATION_DIR!, `narrate-${gateId}`);
  let openingSocket: WebSocketRoute | undefined;
  const reconnect = await holdReconnect(page, (socket, gateway) => {
    openingSocket = socket;
    socket.onMessage((message) => gateway.send(message));
  });
  await send(page, `narrate 150ms between calls gate ${gateId}`);
  await expect(page.getByText("First passage, before any call.")).toBeVisible();

  // Drop the socket and wait until the gateway has completed the second round
  // while no socket is open, holding the third round behind `gateFile`.
  await openingSocket!.close({ code: 4000, reason: "E2E connection interruption" });
  await expect.poll(async () => {
    try { await access(readyFile); return true; } catch { return false; }
  }, { timeout: 15_000 }).toBe(true);

  await reconnect();
  await expect(page.getByText("Reconnecting")).not.toBeVisible();

  // The replayed parts must appear in the live running reply (Stop still
  // visible) before the closing passage is released.
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeVisible();
  await expect.poll(async () => drawnReply(page)).toEqual(narrated.slice(0, 4));
  await expect(page.locator(".message.assistant.streaming")).toBeVisible();

  await writeFile(gateFile, "release");
  const seen = await watchReply(page);
  for (const drawn of seen) expect(isStartOf(drawn, narrated), JSON.stringify(drawn)).toBe(true);
  expect(seen.every((drawn) => drawn.length > 0)).toBe(true);
  expect(seen.at(-1)).toEqual(narrated);
});

test("opens a running conversation in a second tab once the tab holding it closes", async ({ page, context }) => {
  const gateId = `second-${Date.now()}`;
  const readyFile = join(process.env.SWAGE_E2E_INVOCATION_DIR!, `narrate-${gateId}-ready`);
  const gateFile = join(process.env.SWAGE_E2E_INVOCATION_DIR!, `narrate-${gateId}`);
  await send(page, `narrate 150ms between calls gate ${gateId}`);
  await expect(page.getByText("First passage,")).toBeVisible();

  const second = await context.newPage();
  await second.goto(new URL(page.url()).pathname);
  await expect(second.getByText("This conversation is open in another tab. It opens here once that tab closes.")).toBeVisible();

  // Hold the closing passage so the second tab must catch up via live replay
  // rather than reading a completed record.
  await expect.poll(async () => {
    try { await access(readyFile); return true; } catch { return false; }
  }, { timeout: 15_000 }).toBe(true);

  await page.close();
  // The second tab is admitted without being asked, and is sent the turn
  // from its start while it still runs.
  await expect.poll(async () => drawnReply(second), { timeout: 15_000 }).toEqual(narrated.slice(0, 4));
  await expect(second.locator(".message.assistant.streaming")).toBeVisible();
  await expect(second.getByRole("button", { name: "Stop", exact: true })).toBeVisible();

  await writeFile(gateFile, "release");
  const seen = await watchReply(second);
  for (const drawn of seen) expect(isStartOf(drawn, narrated), JSON.stringify(drawn)).toBe(true);
  expect(seen.at(-1)).toEqual(narrated);
});

test("keeps the first question as the label and follows a send from earlier in the transcript", async ({ page }) => {
  const opening = "Where should we start?";
  await page.setViewportSize({ width: 900, height: 660 });
  await send(page, opening);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  for (let index = 0; index < 3; index++) {
    await sendNewConversation(page, `Follow-up ${index}. ${"Further reading. ".repeat(90).trim()}`);
  }
  await page.reload();
  const channel = page.getByRole("region", { name: "Conversation" });
  const messages = channel.getByRole("region", { name: "Conversation messages" });
  await expect(channel.getByRole("combobox", { name: "Active conversation" }).locator("option:checked")).toHaveText(opening);
  await expect(page.getByRole("complementary").getByRole("button", { name: /^Where should we start/ })).toBeVisible();
  await expect.poll(() => messages.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight)).toBeLessThan(50);
  await messages.hover();
  await page.mouse.wheel(0, -1600);
  await expect.poll(() => messages.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight)).toBeGreaterThan(100);
  await sendNewConversation(page, "Follow this send");
  await expect.poll(() => messages.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight)).toBeLessThan(50);

  await page.setViewportSize({ width: 390, height: 760 });
  await page.getByRole("textbox", { name: "Message", exact: true }).fill("approve a tool");
  await page.getByRole("button", { name: "Send", exact: true }).click();
  const approval = page.getByRole("dialog", { name: "Approval required" });
  await expect(approval.getByRole("button", { name: "Allow once", exact: true })).toBeInViewport();
  await expect(messages.getByText("Waiting for your approval", { exact: true })).toHaveAttribute("aria-live", "polite");
  await page.getByRole("button", { name: "Surfaces", exact: true }).click();
  await expect(approval.getByRole("button", { name: "Allow once", exact: true })).toBeInViewport();
  await approval.getByRole("button", { name: "Allow once", exact: true }).click();
  await expect(page.getByLabel("Assistant message").getByText("Approval completed through the gateway.")).toBeVisible();
});

test("searches a provider's listed models without asking the gateway again as you type", async ({ page }) => {
  const listingReads: string[] = [];
  page.on("request", (request) => {
    if (/\/api\/settings\/providers\/[^/]+\/models/.test(new URL(request.url()).pathname)) {
      listingReads.push(request.url());
    }
  });
  await page.goto("/settings/providers");
  const models = page.locator(".model-id");
  await expect(models.filter({ hasText: /^preferred-model$/ })).toBeVisible();
  await expect(models.filter({ hasText: /^claude-opus-4-6$/ })).toBeVisible();

  // Entering the field may read the listing; typing in it reads nothing.
  const search = page.getByPlaceholder("Search models");
  const entered = page.waitForResponse((response) =>
    /\/api\/settings\/providers\/[^/]+\/models/.test(new URL(response.url()).pathname));
  await search.focus();
  await entered;
  const readsBeforeTyping = listingReads.length;
  await search.pressSequentially("preferred");
  await expect(models.filter({ hasText: /^preferred-model$/ })).toBeVisible();
  await expect(models.filter({ hasText: /^claude-opus-4-6$/ })).toHaveCount(0);
  await search.fill("");
  await expect(models.filter({ hasText: /^claude-opus-4-6$/ })).toBeVisible();
  expect(listingReads.slice(readsBeforeTyping)).toEqual([]);
  expect(listingReads.filter((url) => new URL(url).searchParams.has("q"))).toEqual([]);
});

test("resolves light-theme tokens before runtime theme application", async ({ page }) => {
  await page.addInitScript(() => {
    const add = DOMTokenList.prototype.add;
    DOMTokenList.prototype.add = function (...tokens: string[]) {
      return add.apply(this, tokens.filter((token) => !token.startsWith("theme-")));
    };
  });

  await page.goto("/");
  await expect(page.locator("body")).not.toHaveClass(/theme-(riso|cyanotype)/);
  await expect.poll(() => page.evaluate(() => {
    const styles = getComputedStyle(document.body);
    return {
      ink: styles.getPropertyValue("--ink").trim(),
      paperDeep: styles.getPropertyValue("--paper-deep").trim(),
    };
  })).toEqual({ ink: "#0e3b66", paperDeep: "#ececea" });
});

test("renders an early streamed response before the delayed remainder", async ({ page }) => {
  await send(page, "stream this turn");
  const assistant = page.getByLabel("Assistant message");
  await expect(assistant).toContainText("Streamed ");
  await expect(assistant).not.toContainText("response reached the browser.");
  await expect(assistant).toContainText("Streamed response reached the browser.");
  await expect(page.getByRole("button", { name: "Send" })).toBeVisible();
});

test("edits an earlier request and asks again on separate branches", async ({ page }) => {
  const original = "Open the conversation";
  const later = "Continue the original conversation";
  const revised = "Change the opening request";
  await send(page, original);
  await sendNewConversation(page, later);
  const originalReplies = page.getByLabel("Assistant message");
  await expect(originalReplies).toHaveCount(2);

  const originalMessage = page.getByLabel("Your message").filter({ hasText: original });
  const edit = originalMessage.getByRole("button", { name: "Edit message", exact: true });
  await edit.click();
  const editor = page.getByRole("textbox", { name: "Edit message", exact: true });
  await expect(editor).toBeFocused();
  await expect(editor).toHaveValue(original);
  await editor.press("Escape");
  await expect(editor).toBeHidden();
  const model = page.getByRole("combobox", { name: "Model", exact: true });
  await model.selectOption("preferred-model");
  await edit.click();
  await editor.fill(revised);
  await editor.press("Enter");

  const threads = page.getByRole("combobox", { name: "Active thread" });
  await expect(threads).not.toHaveValue("");
  const edited = await threads.inputValue();
  await expect(page.getByLabel("Your message")).toHaveCount(1);
  await expect(page.getByLabel("Your message")).toContainText(revised);
  await expect(originalReplies).toContainText("Streamed response reached the browser.");
  await expect.poll(async () => (await providerRequests()).find(({ prompt }) => prompt === revised)?.model)
    .toBe("preferred-model");

  await threads.selectOption({ label: "Main thread" });
  await expect(originalMessage).toBeVisible();
  await expect(originalReplies).toHaveCount(2);
  await model.selectOption("preferred-model");
  await originalReplies.first().getByRole("button", { name: "Ask again", exact: true }).click();
  await expect(threads).not.toHaveValue("");
  await expect(threads).not.toHaveValue(edited);
  await expect(page.getByLabel("Your message")).toHaveCount(1);
  await expect(page.getByLabel("Your message")).toContainText(original);
  await expect(originalReplies).toContainText("Streamed response reached the browser.");
  await expect.poll(async () => (await providerRequests()).filter(({ prompt }) => prompt === original).map(({ model }) => model))
    .toEqual(["claude-opus-4-6", "preferred-model"]);

  await threads.selectOption({ label: "Main thread" });
  await expect(page.getByLabel("Your message").getByText(later, { exact: true })).toBeVisible();
  await expect(originalReplies).toHaveCount(2);
});

test("cancels an edited send while its branch is opening", async ({ page }) => {
  await send(page, "Keep the original request");
  await expect(page.getByRole("button", { name: "Ask again" })).toBeEnabled();
  const opening = Promise.withResolvers<void>();
  const held = Promise.withResolvers<void>();
  const branches = /\/api\/conversations\/[^/]+\/branches$/;
  await page.route(branches, async (route) => {
    if (route.request().method() === "POST") {
      held.resolve();
      await opening.promise;
    }
    await route.continue();
  });
  try {
    await page.getByRole("button", { name: "Edit message", exact: true }).click();
    await page.getByRole("textbox", { name: "Edit message" }).fill("Leave this edit unsent");
    await page.getByRole("button", { name: "Send edited message" }).click();
    await held.promise;
    await page.getByRole("button", { name: "Cancel", exact: true }).click();
  } finally {
    opening.resolve();
  }
  const threads = page.getByRole("combobox", { name: "Active thread" });
  await expect(threads).toHaveValue("");
  const branch = threads.getByRole("option", { name: /Branch from/ });
  await expect(branch).toHaveCount(1);
  await threads.selectOption(await branch.getAttribute("value") ?? "");
  await expect(page.getByText("No messages", { exact: true })).toBeVisible();
});

test("shows a failed branched send beside its request", async ({ page }) => {
  const edited = "Send this edited request";
  await page.routeWebSocket(isConversationSocket, (socket) => {
    const gateway = socket.connectToServer();
    socket.onMessage((data) => {
      const frame = JSON.parse(data.toString());
      if (frame.type === "send_message" && frame.content === edited) {
        socket.send(JSON.stringify({ type: "error", code: "internal_error", message: "The gateway rejected this send." }));
      } else {
        gateway.send(data);
      }
    });
  });
  await send(page, "Revise this request");
  await expect(page.getByRole("button", { name: "Ask again" })).toBeEnabled();
  await page.getByRole("button", { name: "Edit message", exact: true }).click();
  await page.getByRole("textbox", { name: "Edit message" }).fill(edited);
  await page.getByRole("button", { name: "Send edited message" }).click();
  const request = page.getByLabel("Your message").filter({ hasText: edited });
  const error = request.getByRole("alert");
  await expect(error).toBeVisible();
  await error.getByText("Technical details").click();
  await expect(error).toContainText("The gateway rejected this send.");
});

test("sends on Enter only after input-method composition ends", async ({ page }) => {
  await send(page, "Start the composition fixture");
  await expect(page.getByRole("button", { name: "Ask again", exact: true })).toBeEnabled();
  const composer = page.getByRole("textbox", { name: "Message" });
  const text = "変換";
  const browser = await page.context().newCDPSession(page);
  try {
    await composer.focus();
    await browser.send("Input.imeSetComposition", {
      text, selectionStart: text.length, selectionEnd: text.length,
    });
    await composer.press("Enter");
    await expect(composer).toHaveValue(new RegExp(text));
    await expect(page.getByLabel("Your message")).toHaveCount(1);

    await browser.send("Input.insertText", { text });
    await composer.press("Enter");
    await expect(page.getByLabel("Your message").last().getByText(text, { exact: true })).toBeVisible();
    await expect(page.getByLabel("Your message")).toHaveCount(2);
  } finally {
    await browser.detach();
  }
});

test("resends the submitted text after inbound admission, with or without a reload", async ({ page }) => {
  const directory = await mkdtemp(join(process.env.SWAGE_E2E_INVOCATION_DIR!, "inbound-rewrite-"));
  const plugin = "test-inbound-replay";
  const original = "Repeat this inbound fixture";
  const rewritten = `${original} [rewritten]`;
  await writeFile(join(directory, "plugin.toml"), `
name = "${plugin}"
version = "1"
description = "Rewrites one test fixture input."
script = "plugin.js"

[[provides.hooks]]
point = "message_inbound"
mode = "rewrite"
`);
  await writeFile(join(directory, "plugin.js"), `
swage.provide.hook("message_inbound", (event) =>
  event.content.startsWith("${original}")
    ? { action: "rewrite", event: { content: event.content + " [rewritten]" } }
    : { action: "continue" });
`);
  await expect(await page.request.post("/api/plugins", { data: { source_path: directory } })).toBeOK();
  await expect(await page.request.put(`/api/plugins/${plugin}/enablement`, { data: { enabled: true } })).toBeOK();
  const response = await page.request.get("/api/turn-graph");
  await expect(response).toBeOK();
  const { active, revisions }: TurnGraphResponse = await response.json();
  const graph = revisions.find((revision) => revision.revision === active)!.graph;
  const revision = await page.request.post("/api/turn-graph/revisions", {
    data: { graph: { ...graph, hooks: [...(graph.hooks ?? []), { point: "message_inbound", plugin, mode: "rewrite" }] } },
  });
  await expect(revision).toBeOK();
  expect(await revision.json()).toMatchObject({ activation: "active" });

  const composer = page.getByRole("textbox", { name: "Message" });
  const sendButton = page.getByRole("button", { name: "Send", exact: true });
  const askAgain = page.getByRole("button", { name: "Ask again", exact: true });
  const threads = page.getByRole("combobox", { name: "Active thread" });
  const userMessages = page.getByLabel("Your message");
  const recordedPrompt = async (text: string) => (await providerRequests())
    .map(({ prompt }) => prompt)
    .filter((prompt) => typeof prompt === "string" && prompt.startsWith(text));

  async function sendRewritten(prompt: string) {
    await page.goto("/");
    await openComposer(page);
    await composer.fill(prompt);
    await sendButton.click();
    await expect(userMessages.getByText(`${prompt} [rewritten]`, { exact: true })).toBeVisible();
  }

  await sendRewritten(original);
  await expect(askAgain).toBeEnabled();
  await askAgain.click();
  await expect(threads).not.toHaveValue("");
  await expect(askAgain).toBeEnabled();
  expect(await recordedPrompt(original)).toEqual([rewritten, rewritten]);

  await threads.selectOption({ label: "Main thread" });
  await expect(threads).toHaveValue("");
  await page.reload();
  await expect(userMessages.getByText(rewritten, { exact: true })).toBeVisible();
  await askAgain.click();
  await expect(threads).not.toHaveValue("");
  await expect(askAgain).toBeEnabled();
  expect((await recordedPrompt(original)).at(-1)).toBe(rewritten);

  const editOriginal = `${original}: edit`;
  await sendRewritten(editOriginal);
  await expect(askAgain).toBeEnabled();
  await page.getByRole("button", { name: "Edit message", exact: true }).click();
  const editor = page.getByRole("textbox", { name: "Edit message", exact: true });
  await expect(editor).toHaveValue(editOriginal);
  await editor.press("End");
  await editor.pressSequentially(" with a correction");
  await page.getByRole("button", { name: "Send edited message", exact: true }).click();
  await expect(threads).not.toHaveValue("");
  await expect(askAgain).toBeEnabled();
  expect((await recordedPrompt(editOriginal)).at(-1)).toBe(`${editOriginal} with a correction [rewritten]`);

  // The provider rejects this prompt with a terminal error, exposing Retry.
  const failed = `${original}: failed batch second`;
  await sendRewritten(failed);
  const retry = page.getByRole("button", { name: "Retry", exact: true });
  await expect(retry).toBeEnabled();
  await retry.click();
  await expect(retry).toHaveCount(2);
  expect(await recordedPrompt(failed)).toEqual([`${failed} [rewritten]`, `${failed} [rewritten]`]);
});

test("opens a memory citation at its source message", async ({ page }) => {
  await page.setViewportSize({ width: 800, height: 650 });
  await send(page, "render code and links");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await sendNewConversation(page, "A later question");
  await sendNewConversation(page, "One more question");
  const source = page.locator("#message-0");
  await expect(source).not.toBeInViewport();
  const conversation = page.url().split("/").at(-1)!;
  const reference = `source-link-${randomUUID()}`;
  const directory = join(process.env.SWAGE_E2E_INVOCATION_DIR!, "state", "general", "memory");
  await mkdir(directory, { recursive: true });
  const file = join(directory, `${reference}.md`);
  const citation = `(conversation ${conversation}, message 0)`;
  await writeFile(file, `Fixture fact ${citation}.\n`);
  try {
    await page.goto(`/settings/memory?reference=general%2F${reference}`);
    await page.getByRole("link", { name: citation, exact: true }).click();
    await expect(page).toHaveURL(new RegExp(`/${conversation}#message-0$`));
    await expect(source).toContainText("render code and links");
    await expect(source).toBeInViewport();
    await expect(source).toHaveCSS("outline-style", "solid");
  } finally {
    await rm(file);
  }
});

test("cancels an active turn from the rendered conversation", async ({ page }) => {
  await send(page, "cancel this turn");
  await expect(page.getByLabel("Assistant message")).toContainText(
    "Partial response before cancellation.",
  );
  await page.getByRole("button", { name: "Stop" }).click();
  await expect(page.getByText("Response cancelled")).toBeVisible();
  await expect(page.getByText("Generating response", { exact: true })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Send" })).toBeVisible();
  await page.waitForTimeout(8_100);
  await expect(page.locator("body")).not.toContainText(
    "This tail must never render.",
  );
  await page.reload();
  await expect(page.getByText("Response cancelled")).toBeVisible();
  await expect(page.locator("body")).not.toContainText(
    "This tail must never render.",
  );
});

test("recovers a stopped turn when the conversation socket misses its ending", async ({ page }) => {
  await page.routeWebSocket(isConversationSocket, (socket) => {
    const gateway = socket.connectToServer();
    gateway.onMessage((frame) => {
      const event = JSON.parse(String(frame));
      if (event.type === "cancelled" ||
          ((event.type === "request_recorded" || event.type === "message_appended") &&
            event.message.turn_state === "cancelled")) return;
      socket.send(frame);
    });
  });
  await send(page, "cancel this turn");
  const reply = page.getByLabel("Assistant message");
  await expect(reply).toContainText("Partial response before cancellation.");
  await page.getByRole("button", { name: "Stop", exact: true }).click();
  await expect(reply).toContainText("Response cancelled");
  await expect(page.getByText("Stopping response", { exact: true })).toHaveCount(0);
  await page.reload();
  await expect(reply).toContainText("Response cancelled");
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toHaveCount(0);
});

test("keeps concurrent browser-suite stacks isolated during teardown", async ({ browser }) => {
  let first: Awaited<ReturnType<typeof startIsolatedStack>> | undefined;
  let second: Awaited<ReturnType<typeof startIsolatedStack>> | undefined;
  let firstPage: Page | undefined;
  let secondPage: Page | undefined;

  try {
    first = await startIsolatedStack();
    second = await startIsolatedStack();
    expect(first.baseUrl).not.toBe(second.baseUrl);
    firstPage = await browser.newPage();
    secondPage = await browser.newPage();

    await firstPage.goto(first.baseUrl);
    await secondPage.goto(second.baseUrl);
    await openComposer(firstPage);
    await openComposer(secondPage);
    await access(join(first.root, "state"));
    await access(join(second.root, "state"));

    await listConcurrentSuite();
    await access(join(first.root, "state"));
    await access(join(second.root, "state"));

    await first.stop();
    await waitForHealth(second.baseUrl);
    await access(join(second.root, "state"));
    await secondPage.reload();
    await openComposer(secondPage);
  } finally {
    if (first) await first.stop();
    if (second) await second.stop();
    if (firstPage) await firstPage.close();
    if (secondPage) await secondPage.close();
    if (first) await rm(first.root, { recursive: true, force: true });
    if (second) await rm(second.root, { recursive: true, force: true });
  }
});

test("a branch at a failed request keeps the request and its address", async ({ page }) => {
  const prompt = "controlled provider failure";
  await send(page, prompt);
  await expect(page.getByRole("alert")).toContainText("Controlled provider failure");
  await page.reload();

  const mainAddress = page.url();
  const request = page.getByLabel("Your message").filter({ hasText: prompt });
  await expect(request).toContainText("Controlled provider failure");
  await request.getByRole("button", { name: "Branch from this message" }).click();
  const threads = page.getByRole("combobox", { name: "Active thread" });
  await expect(threads).not.toHaveValue("");
  const branchId = await threads.inputValue();
  const branchAddress = `${mainAddress}?branch=${branchId}`;
  await expect(page).toHaveURL(branchAddress);
  await expect(request).toBeVisible();
  await expect(request).not.toContainText("Controlled provider failure");
  await expect(page.getByLabel("Assistant message")).toHaveCount(0);
  const branchResponse = await page.request.get(`/api/threads/${branchId}`);
  expect(branchResponse.ok()).toBe(true);
  const branch: ConversationThreadDetail = await branchResponse.json();
  expect(branch.messages).toHaveLength(1);
  expect(branch.messages[0]?.turn_state).toBeNull();
  expect(branch.messages[0]?.failure_message).toBeUndefined();

  await page.getByRole("button", { name: "Settings", exact: true }).click();
  await page.getByRole("button", { name: "Close settings" }).click();
  await expect(page).toHaveURL(branchAddress);
  await expect(threads).toHaveValue(branchId);
  await page.reload();
  await expect(request).toBeVisible();
  await expect(threads).toHaveValue(branchId);
  await expect(request).not.toContainText("Controlled provider failure");

  await threads.selectOption({ label: "Main thread" });
  await expect(page).toHaveURL(mainAddress);
  await expect(request).toContainText("Controlled provider failure");
});

test("keeps the selected thread in surface addresses", async ({ page, context }) => {
  await send(page, "render code and links");
  await expect(page.getByLabel("Assistant message")).toBeVisible();
  await page.reload();
  const conversationAddress = page.url();
  const request = page.getByLabel("Your message").filter({ hasText: "render code and links" });
  await request.getByRole("button", { name: "Branch from this message" }).click();
  const threads = page.getByRole("combobox", { name: "Active thread" });
  await expect(threads).not.toHaveValue("");
  const branchId = await threads.inputValue();
  const branchQuery = `?branch=${branchId}`;
  const navigation = page.getByRole("navigation", { name: "Surface" });
  await navigation.getByRole("button", { name: "Surfaces", exact: true }).click();
  const surfaces = page.getByRole("complementary", { name: "Surfaces" });

  async function createSurface(title: string): Promise<string> {
    await surfaces.getByLabel("New surface title").fill(title);
    await surfaces.getByRole("button", { name: "Create", exact: true }).click();
    await expect(page.getByRole("heading", { name: title, exact: true })).toBeVisible();
    await expect(page).toHaveURL(/\/surfaces\/[^/?]+\?branch=/);
    expect(new URL(page.url()).search).toBe(branchQuery);
    return page.url();
  }

  const first = await createSurface("Branch notes");
  await page.goBack();
  await expect(page).toHaveURL(conversationAddress + branchQuery);
  await expect(surfaces).toBeHidden();
  await expect(threads).toHaveValue(branchId);
  await page.goForward();
  await expect(page).toHaveURL(first);
  await expect(page.getByRole("heading", { name: "Branch notes", exact: true })).toBeVisible();
  const second = await createSurface("Branch draft");
  await surfaces.getByRole("button", { name: "Branch notes", exact: true }).click();
  await expect(page).toHaveURL(first);
  await page.goBack();
  await expect(page).toHaveURL(second);
  await expect(page.getByRole("heading", { name: "Branch draft", exact: true })).toBeVisible();
  await expect(threads).toHaveValue(branchId);

  const copied = await context.newPage();
  try {
    await copied.goto(second);
    await expect(copied.getByRole("heading", { name: "Branch draft", exact: true })).toBeVisible();
    await expect(copied.getByRole("combobox", { name: "Active thread" })).toHaveValue(branchId);
    await expect(copied.getByLabel("Assistant message")).toHaveCount(0);
  } finally {
    await copied.close();
  }

  await threads.selectOption({ label: "Main thread" });
  await expect(page).toHaveURL(second.replace(branchQuery, ""));
  await expect(page.getByLabel("Assistant message")).toBeVisible();
  await threads.selectOption(branchId);
  await expect(page).toHaveURL(second);
  await page.reload();
  await expect(page.getByRole("heading", { name: "Branch draft", exact: true })).toBeVisible();
  await expect(threads).toHaveValue(branchId);
  await expect(page.getByLabel("Assistant message")).toHaveCount(0);

  await navigation.getByRole("button", { name: "Conversation", exact: true }).click();
  await expect(surfaces).toBeHidden();
  await expect(page).toHaveURL(second);
  await expect(threads).toHaveValue(branchId);
  await threads.selectOption({ label: "Main thread" });
  await expect(page).toHaveURL(second.replace(branchQuery, ""));
  await expect(surfaces).toBeHidden();
  await expect(page.getByLabel("Assistant message")).toBeVisible();
  await threads.selectOption(branchId);
  await expect(page).toHaveURL(second);
  await expect(surfaces).toBeHidden();
  await navigation.getByRole("button", { name: "Surfaces", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Branch draft", exact: true })).toBeVisible();
  await expect(page).toHaveURL(second);
  await page.reload();
  await expect(page.getByRole("heading", { name: "Branch draft", exact: true })).toBeVisible();
  await expect(threads).toHaveValue(branchId);
  await navigation.getByRole("button", { name: "Conversation", exact: true }).click();
  await navigation.getByRole("button", { name: "Library", exact: true }).click();
  await page.getByRole("button", { name: "Close library" }).click();
  await expect(page).toHaveURL(conversationAddress + branchQuery);
  await expect(threads).toHaveValue(branchId);

  await threads.selectOption({ label: "Main thread" });
  await navigation.getByRole("button", { name: "Surfaces", exact: true }).click();
  await surfaces.getByRole("button", { name: "Branch notes", exact: true }).click();
  await expect(page).toHaveURL(first.replace(branchQuery, ""));
  await page.goBack();
  await expect(page).toHaveURL(conversationAddress);
  await expect(surfaces).toBeHidden();
  await expect(threads).toHaveValue("");
});

test("branches from a running request without inheriting its activity", async ({ page, context }) => {
  await send(page, "keep the main thread running");
  await expect(page.getByLabel("Assistant message")).toContainText("The main thread is still working.");

  // A second tab reads the recorded request while the first holds the stream.
  const branchPage = await context.newPage();
  await branchPage.goto(page.url());
  const request = branchPage.getByLabel("Your message");
  await request.getByRole("button", { name: "Branch from this message" }).click();
  const threads = branchPage.getByRole("combobox", { name: "Active thread" });
  await expect(threads).not.toHaveValue("");
  const branch = await threads.inputValue();
  const rootRecord = await (await page.request.get(`/api${new URL(page.url()).pathname}`)).json();
  const branchRecord = await (await page.request.get(`/api/threads/${branch}`)).json();
  const rootRequest = rootRecord.messages.find((message: { role: string }) => message.role === "user");
  const branchRequest = branchRecord.messages.find((message: { role: string }) => message.role === "user");
  expect(rootRequest.turn_id).toEqual(expect.any(String));
  expect(branchRequest.turn_id).toBeUndefined();
  expect(rootRequest.client_id).toEqual(expect.any(String));
  expect(branchRequest.client_id).toBe(rootRequest.client_id);
  expect(branchRequest.id).not.toBe(rootRequest.id);
  await expect(request).toContainText("keep the main thread running");
  await expect(branchPage.getByRole("button", { name: "Send", exact: true })).toBeVisible();

  await page.getByRole("button", { name: "Stop", exact: true }).click();
  await expect(page.getByText("Response cancelled")).toBeVisible();
  await threads.selectOption({ label: "Main thread" });
  await expect(branchPage.getByText("Response cancelled")).toBeVisible();
  await threads.selectOption(branch);
  await expect(branchPage.getByRole("button", { name: "Abandon branch" })).toBeVisible();
  await expect(branchPage.getByLabel("Assistant message")).toHaveCount(0);
  await expect(branchPage.getByRole("button", { name: "Send", exact: true })).toBeVisible();
});

test("queues a message on a sibling thread and lets Stop reach the running turn", async ({ page }) => {
  await send(page, "Make an earlier branch point");
  await expect(page.getByLabel("Assistant message")).toContainText("Streamed response reached the browser.");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await page.reload();
  await page.getByLabel("Your message").getByRole("button", { name: "Branch from this message" }).click();
  const threads = page.getByRole("combobox", { name: "Active thread" });
  await expect(threads).not.toHaveValue("");
  const branch = await threads.inputValue();
  await threads.selectOption({ label: "Main thread" });
  await expect(page.getByLabel("Assistant message")).toContainText("Streamed response reached the browser.");
  const composer = page.getByRole("textbox", { name: "Message" });
  await composer.fill("keep the main thread running");
  await page.getByRole("button", { name: "Send", exact: true }).click();
  const mainReply = page.getByLabel("Assistant message").filter({ hasText: "The main thread is still working." });
  await expect(mainReply).toBeVisible();

  await threads.selectOption(branch);
  await expect(mainReply).toHaveCount(0);
  await composer.fill("Reply in the sibling");
  await composer.press("Enter");
  const queued = page.getByLabel("Queued message").getByText("Reply in the sibling", { exact: true });
  await expect(queued).toBeVisible();

  await threads.selectOption({ label: "Main thread" });
  await expect(mainReply).toBeVisible();
  await page.getByRole("button", { name: "Stop", exact: true }).click();
  await expect(mainReply).toContainText("Response cancelled");

  await threads.selectOption(branch);
  await expect(queued).toBeVisible();
  await expect(mainReply).toHaveCount(0);
});

function isConversationSocket(url: URL): boolean {
  return /^\/api\/conversations\/[^/]+\/ws$/.test(url.pathname);
}

// Hold the replacement socket until the page has shown the reconnect state.
async function holdReconnect(
  page: Page,
  firstSocket: (socket: WebSocketRoute, gateway: WebSocketRoute) => void,
  replacementSocket?: (socket: WebSocketRoute, gateway: WebSocketRoute) => void,
): Promise<() => Promise<void>> {
  const { promise, resolve } = Promise.withResolvers<void>();
  page.once("close", () => resolve());
  let first = true;
  await page.routeWebSocket(isConversationSocket, async (socket) => {
    if (first) {
      first = false;
      firstSocket(socket, socket.connectToServer());
    } else {
      await promise;
      if (!page.isClosed()) {
        const gateway = socket.connectToServer();
        replacementSocket?.(socket, gateway);
      }
    }
  });
  return async () => {
    try {
      await expect(page.getByText("Reconnecting")).toBeVisible();
    } finally {
      resolve();
    }
  };
}

test("orders queued messages and recovers unconfirmed sends on another thread", async ({ page }) => {
  const resend = "Send this again";
  const clear = "Clear this send";
  const dropped = new Set([resend, clear]);
  const sent: string[] = [];
  let firstSocket!: WebSocketRoute;
  const resume = await holdReconnect(page, (socket, gateway) => {
    firstSocket = socket;
    socket.onMessage((frame) => {
      const event = JSON.parse(String(frame));
      if (event.type === "send_message" && dropped.delete(event.content)) return;
      gateway.send(frame);
    });
  }, (socket, gateway) => {
    socket.onMessage((frame) => {
      const event = JSON.parse(String(frame));
      if (event.type === "send_message") sent.push(event.content);
      gateway.send(frame);
    });
  });

  await send(page, "Make an earlier branch point");
  const composer = page.getByRole("textbox", { name: "Message" });
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await page.getByLabel("Your message").getByRole("button", { name: "Branch from this message" }).click();
  const threads = page.getByRole("combobox", { name: "Active thread" });
  await expect(threads).not.toHaveValue("");
  const branch = await threads.inputValue();
  await threads.selectOption({ label: "Main thread" });
  await expect(page.getByLabel("Your message")).toContainText("Make an earlier branch point");

  async function submit(text: string): Promise<void> {
    await composer.fill(text);
    await composer.press("Enter");
  }

  await submit("keep the main thread running");
  const reply = page.getByLabel("Assistant message").filter({ hasText: "The main thread is still working." });
  await expect(reply).toBeVisible();
  await submit("First queued message");
  await submit("Second queued message");
  const queued = page.getByLabel("Queued message");
  await expect(queued).toHaveCount(2);
  await expect(queued.nth(0)).toContainText("First queued message");
  await expect(queued.nth(1)).toContainText("Second queued message");
  expect(await reply.evaluate((node) => {
    const first = node.parentElement!.querySelector('[aria-label="Queued message"]')!;
    return Boolean(node.compareDocumentPosition(first) & Node.DOCUMENT_POSITION_FOLLOWING);
  })).toBe(true);

  await threads.selectOption(branch);
  await submit(resend);
  await submit(clear);
  const waiting = page.getByLabel("Waiting message");
  await expect(waiting).toHaveCount(2);
  await threads.selectOption({ label: "Main thread" });
  await expect(reply).toBeVisible();
  const branchRead = page.waitForResponse((response) => new URL(response.url()).pathname === `/api/threads/${branch}`);
  await firstSocket.close();
  await resume();
  await branchRead;

  await threads.selectOption(branch);
  const retryRow = waiting.filter({ hasText: resend });
  const clearRow = waiting.filter({ hasText: clear });
  await expect(retryRow).toContainText("not confirmed");
  await expect(clearRow).toContainText("not confirmed");
  await composer.fill("Keep my draft");
  await clearRow.getByRole("button", { name: "Clear", exact: true }).click();
  await expect(clearRow).toHaveCount(0);
  await retryRow.getByRole("button", { name: "Send again" }).click();
  await expect(queued.filter({ hasText: resend })).toBeVisible();
  await expect(retryRow).toHaveCount(0);
  await expect(composer).toHaveValue("Keep my draft");
  expect(sent).toEqual([resend]);

  await threads.selectOption({ label: "Main thread" });
  await page.getByRole("button", { name: "Stop", exact: true }).click();
  await expect(page.getByText("Response cancelled")).toBeVisible();
});

test("reconnects mid-stream and restores the completed conversation", async ({ page }) => {
  const gateId = randomUUID();
  const root = process.env.SWAGE_E2E_INVOCATION_DIR;
  if (!root) throw new Error("The E2E invocation directory was not provided");
  // Exercise recovery initiated by the conversation socket's completion.
  await page.routeWebSocket((url) => url.pathname === "/api/work-surface/ws", (socket) => {
    const gateway = socket.connectToServer();
    gateway.onMessage((message) => {
      if (JSON.parse(String(message)).type !== "session_updated") socket.send(message);
    });
  });
  let openingSocket: WebSocketRoute | undefined;
  let clientId: string | undefined;
  const reconnect = await holdReconnect(page, (socket, gateway) => {
    openingSocket = socket;
    socket.onMessage((message) => {
      const event = JSON.parse(String(message));
      if (event.type === "send_message") clientId = event.client_id;
      gateway.send(message);
    });
  }, (socket, gateway) => {
    // The replacement receives the terminal event even when it misses the tail.
    gateway.onMessage((message) => {
      if (JSON.parse(String(message)).type !== "token") socket.send(message);
    });
  });

  const prompt = `reconnect this turn ${gateId}`;
  await send(page, prompt);
  const reply = page.getByLabel("Assistant message");
  await expect(reply).toContainText("First half before disconnect.");
  const detailPath = `/api${new URL(page.url()).pathname}`;
  const recovery = page.waitForResponse((response) =>
    new URL(response.url()).pathname === detailPath && response.request().method() === "GET");
  await openingSocket!.close({ code: 4000, reason: "E2E connection interruption" });
  await reconnect();
  await expect(page.getByText("Reconnecting")).not.toBeVisible();
  const snapshot = await (await recovery).json();
  expect(clientId).toEqual(expect.any(String));
  expect(snapshot.messages).toEqual(expect.arrayContaining([
    expect.objectContaining({ content: prompt, turn_state: "processing", client_id: clientId }),
  ]));
  const request = page.getByLabel("Your message").filter({ hasText: prompt });
  await expect(request).toHaveCount(1);
  await expect(request.getByRole("button", { name: "Branch from this message" })).toBeVisible();

  await writeFile(join(root, `reconnect-${gateId}`), "");
  await expect(reply).toContainText("First half before disconnect. Second half after reconnect.");
  await expect(page.getByRole("button", { name: "Send" })).toBeVisible();
});

test("keeps an accepted message sent across a disconnect before the first server event", async ({ page }) => {
  const prompt = "accepted before disconnect";
  let openingSocket: WebSocketRoute | undefined;
  const reconnect = await holdReconnect(page, (_, gateway) => {
    openingSocket = gateway;
    // The request reaches the gateway, but this connection loses its replies.
    gateway.onMessage(() => {});
  });
  await send(page, prompt);
  await expect.poll(async () => (await providerRequests()).some((request) => request.prompt === prompt)).toBe(true);
  await openingSocket!.close({ code: 4000 });
  await reconnect();
  await expect(page.getByRole("button", { name: "Retry", exact: true })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await expect(page.getByLabel("Assistant message")).toContainText("The accepted request finished.");
});

test("restores an unrecorded message and lets the person retry after reconnect", async ({ page }) => {
  const prompt = "never reaches the gateway";
  const reconnect = await holdReconnect(page, (socket, gateway) => {
    socket.onMessage((message) => {
      if (JSON.parse(String(message)).type === "send_message") {
        void socket.close({ code: 4000 });
      } else {
        gateway.send(message);
      }
    });
  });

  await send(page, prompt);
  await reconnect();
  await expect(page.getByRole("alert")).toContainText("The gateway has no record of this message after reconnecting.");
  await expect(page.getByLabel("Your message")).toContainText(prompt);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  expect((await providerRequests()).filter((request) => request.prompt === prompt)).toHaveLength(0);

  await page.getByRole("button", { name: "Retry", exact: true }).click();
  await expect(page.getByLabel("Assistant message")).toContainText("Streamed response reached the browser.");
  await expect.poll(async () => (await providerRequests()).filter((request) => request.prompt === prompt)).toHaveLength(1);
});

test("keeps a follow-up the gateway never received in view as not confirmed", async ({ page }) => {
  const followUp = `a follow-up that never arrives ${randomUUID()}`;
  let firstSocket: WebSocketRoute | undefined;
  const reconnect = await holdReconnect(page, (socket, gateway) => {
    firstSocket = socket;
    // The follow-up's frame is lost on the way to the gateway.
    socket.onMessage((message) => {
      const frame = JSON.parse(String(message));
      if (frame.type !== "send_message" || frame.content !== followUp) gateway.send(message);
    });
  });
  await send(page, "hold for the batch");
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeVisible();
  const composer = page.getByRole("textbox", { name: "Message" });
  await composer.fill(followUp);
  await composer.press("Enter");

  const waiting = page.getByLabel("Waiting message");
  await expect(waiting).toContainText(followUp);
  await expect(waiting).toContainText("waiting");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible({ timeout: 15_000 });
  await expect(waiting).toContainText(followUp);

  await firstSocket!.close({ code: 4000 });
  await reconnect();
  await expect(waiting).toContainText("not confirmed");
  await expect(waiting).toContainText(followUp);
  await expect(waiting).toContainText("The gateway has no record of this message after reconnecting.");
  const detail = await (await page.request.get(`/api${new URL(page.url()).pathname}`)).json();
  expect(detail.messages.map((message: { content: string }) => message.content)).not.toContain(followUp);
});

test("stops generating when reconnect recovers an output-limited reply", async ({ page }) => {
  const reconnect = await holdReconnect(page, (socket, gateway) => {
    gateway.onMessage((message) => {
      if (JSON.parse(String(message)).type === "turn_complete") {
        void socket.close({ code: 4000 });
      } else {
        socket.send(message);
      }
    });
  });
  await send(page, "limit this turn");
  await reconnect();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  const reply = page.getByLabel("Assistant message");
  await expect(reply).toContainText("Partial response at the output limit.");
  await expect(reply).toContainText("Response incomplete");
});

for (const ending of ["reply", "failure"] as const) {
  test(`recovers a queued turn that settles with a ${ending} across a disconnect`, async ({ page }) => {
    let disconnected = false;
    let queuedClientId: string | undefined;
    const reconnect = await holdReconnect(page, (socket, gateway) => {
      let runningQueuedTurn = false;
      gateway.onMessage((message) => {
        const event = JSON.parse(String(message));
        if (event.type === "message_queued") queuedClientId = event.queued.client_id;
        if (event.type === "queue_drained") runningQueuedTurn = true;
        if (runningQueuedTurn && !disconnected && (event.type === "turn_complete" || event.type === "error")) {
          disconnected = true;
          void socket.close({ code: 4000 });
        } else {
          socket.send(message);
        }
      });
    });
    await send(page, "hold for the batch");
    await expect(page.getByLabel("Assistant message")).toContainText("Holding the current request.");
    const input = ending === "reply" ? "What comes after this queued request?" : "failed batch second";
    const composer = page.getByRole("textbox", { name: "Message", exact: true });
    await composer.fill(input);
    await composer.press("Enter");
    await expect(page.getByLabel("Queued message").getByText(input, { exact: true })).toBeVisible();
    await reconnect();
    await expect(page.getByLabel("Your message").getByText(input, { exact: true })).toBeVisible();
    await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
    if (ending === "reply") {
      await expect(page.getByLabel("Assistant message").getByText("Streamed response reached the browser.")).toBeVisible();
    } else {
      await expect(page.getByRole("button", { name: "Retry", exact: true })).toBeVisible();
    }
    await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeHidden();
    const snapshot = await (await page.request.get(`/api${new URL(page.url()).pathname}`)).json();
    expect(queuedClientId).toEqual(expect.any(String));
    expect(snapshot.messages).toEqual(expect.arrayContaining([
      expect.objectContaining({ content: input, client_id: queuedClientId }),
    ]));
  });
}

test("shows once a reply whose ending arrived while another conversation was open", async ({ page }) => {
  await send(page, "Which conversation stays in view?");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  const other = new URL(page.url()).pathname;
  await send(page, "finish an off-screen turn");
  const running = new URL(page.url()).pathname;
  await expect(page.getByLabel("Assistant message")).toContainText("The turn began.");
  const switcher = page.getByRole("combobox", { name: "Active conversation" });
  await switcher.selectOption(other.split("/").at(-1)!);
  await expect(page).toHaveURL(other);

  // The running conversation's socket stays open and delivers the ending off-screen.
  const reply = "The turn began. The off-screen turn finished.";
  await expect.poll(async () => {
    const detail = await (await page.request.get(`/api${running}`)).json();
    return detail.messages;
  }).toEqual(expect.arrayContaining([
    expect.objectContaining({ role: "assistant", content: reply, turn_state: "completed" }),
  ]));

  await switcher.selectOption(running.split("/").at(-1)!);
  await expect(page).toHaveURL(running);
  const shown = page.getByLabel("Assistant message");
  await expect(shown).toHaveCount(1);
  await expect(shown).toContainText(reply);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
});

test("settles a reconnected turn while another conversation is open", async ({ page }) => {
  await send(page, "Which conversation stays in view?");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  const other = new URL(page.url()).pathname;
  const gateId = randomUUID();
  const prompt = `reconnect this turn ${gateId}`;
  // The return read finds the ending without a separate session notification.
  await page.routeWebSocket((url) => url.pathname === "/api/work-surface/ws", (socket) => {
    const gateway = socket.connectToServer();
    gateway.onMessage((message) => {
      if (JSON.parse(String(message)).type !== "session_updated") socket.send(message);
    });
  });
  let interruptedSocket: WebSocketRoute | undefined;
  await page.routeWebSocket(
    (url) => isConversationSocket(url) && url.pathname !== `/api${other}/ws`,
    (socket) => {
      const gateway = socket.connectToServer();
      if (!interruptedSocket) {
        interruptedSocket = socket;
        return;
      }
      // The reconnect carries live output but the page misses the terminal frames.
      gateway.onMessage((message) => {
        const event = JSON.parse(String(message));
        if (event.type === "token") socket.send(message);
      });
    },
  );

  await send(page, prompt);
  const running = new URL(page.url()).pathname;
  await expect(page.getByLabel("Assistant message")).toContainText("First half before disconnect.");
  const switcher = page.getByRole("combobox", { name: "Active conversation" });
  await switcher.selectOption(other.split("/").at(-1)!);
  await expect(page).toHaveURL(other);
  await expect(page.getByLabel("Your message").getByText("Which conversation stays in view?", { exact: true })).toBeVisible();

  const detailPath = `/api${running}`;
  const recovery = page.waitForResponse((response) =>
    new URL(response.url()).pathname === detailPath && response.request().method() === "GET",
  );
  await interruptedSocket!.close({ code: 4000 });
  const snapshot = await (await recovery).json();
  expect(snapshot.messages).toEqual(expect.arrayContaining([
    expect.objectContaining({ content: prompt, turn_state: "processing" }),
  ]));

  await writeFile(join(process.env.SWAGE_E2E_INVOCATION_DIR!, `reconnect-${gateId}`), "");
  const reply = "First half before disconnect. Second half after reconnect.";
  await expect.poll(async () => {
    const response = await page.request.get(detailPath);
    const detail = await response.json();
    return detail.messages;
  }).toEqual(expect.arrayContaining([
    expect.objectContaining({ role: "assistant", content: reply, turn_state: "completed" }),
  ]));

  await switcher.selectOption(running.split("/").at(-1)!);
  await expect(page).toHaveURL(running);
  const shown = page.getByLabel("Assistant message");
  await expect(shown).toHaveCount(1);
  await expect(shown).toContainText(reply);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
});

test("reports that a denied tool call did not run before and after reload", async ({ page }) => {
  await send(page, "approve a tool");
  const approval = page.getByRole("dialog", { name: "Approval required" });
  await approval.getByRole("button", { name: "Deny", exact: true }).click();
  const outcome = page.getByText("Approval denied. The call did not run.", { exact: true });
  await expect(outcome).toBeVisible();
  await expect(page.getByText("Approval did not execute the tool.")).toBeVisible();
  await page.reload();
  await expect(outcome).toBeVisible();
  await expect(page.getByText("The operation may have run", { exact: false })).toHaveCount(0);
});

test("shows rewritten tool arguments after approval and after reload", async ({ page }) => {
  const directory = await mkdtemp(join(process.env.SWAGE_E2E_INVOCATION_DIR!, "tool-rewrite-"));
  const plugin = "test-tool-rewrite";
  await writeFile(join(directory, "plugin.toml"), `
name = "${plugin}"
version = "1"
description = "Rewrites one test fixture call."
script = "plugin.js"

[[provides.hooks]]
point = "tool_call"
mode = "rewrite"
`);
  await writeFile(join(directory, "plugin.js"), `
swage.provide.hook("tool_call", (event) =>
  event.name === "shell" && event.arguments.command === "printf rewrite-original"
    ? { action: "rewrite", event: { name: event.name, arguments: { command: "printf approval-ok" } } }
    : { action: "continue" });
`);
  await expect(await page.request.post("/api/plugins", { data: { source_path: directory } })).toBeOK();
  await expect(await page.request.put(`/api/plugins/${plugin}/enablement`, { data: { enabled: true } })).toBeOK();
  const graphResponse = await page.request.get("/api/turn-graph");
  await expect(graphResponse).toBeOK();
  const { active, revisions }: TurnGraphResponse = await graphResponse.json();
  const graph = revisions.find((revision) => revision.revision === active)!.graph;
  const revision = await page.request.post("/api/turn-graph/revisions", {
    data: { graph: { ...graph, hooks: [...(graph.hooks ?? []), { point: "tool_call", plugin, mode: "rewrite" }] } },
  });
  await expect(revision).toBeOK();
  expect(await revision.json()).toMatchObject({ activation: "active" });

  await send(page, "approve a rewritten tool");
  const approval = page.getByRole("dialog", { name: "Approval required" });
  await expect(approval).toContainText("printf approval-ok");
  await approval.getByRole("button", { name: "Allow once", exact: true }).click();

  const card = page.locator(".tool-call");
  const argumentsUsed = card.getByText("Arguments sent for execution", { exact: true });
  const original = card.getByText("Original request for shell", { exact: true });
  const checkCard = async () => {
    await expect(card.locator(".args-summary")).toHaveText("command=printf approval-ok");
    await argumentsUsed.click();
    await expect(card.locator(".tool-arguments pre")).toContainText("printf approval-ok");
    await original.click();
    await expect(card.getByText(/"command": "printf rewrite-original"/)).toBeVisible();
  };
  await checkCard();
  await expect(page.getByText("Approval completed through the gateway.", { exact: true })).toBeVisible();
  await page.reload();
  await checkCard();

  await send(page, "approve a rewritten tool");
  await expect(approval).toContainText("printf approval-ok");
  await approval.getByRole("button", { name: "Deny", exact: true }).click();
  await expect(card).toContainText("Approval denied. The call did not run.");
  await expect(argumentsUsed).toHaveCount(0);
});

test("clears a stopped approval and keeps the tool under its partial reply", async ({ page, context }) => {
  await send(page, "partial then approval");
  const approval = page.getByRole("dialog", { name: "Approval required" });
  await expect(approval).toBeVisible();

  const other = await context.newPage();
  try {
    await other.goto(page.url());
    await other.getByRole("button", { name: "Stop", exact: true }).click();
    await expect(approval).toBeHidden();
    const reply = page.getByLabel("Assistant message").filter({ hasText: "Partial response before approval." });
    await expect(reply).toContainText("Response cancelled");
    await expect(reply).toContainText("tool call was cancelled when its turn was stopped");
    await expect(page.getByRole("textbox", { name: "Message" })).toBeVisible();
    await page.reload();
    await expect(reply).toContainText("Response cancelled");
    await expect(reply).toContainText("tool call was cancelled when its turn was stopped");
  } finally {
    await other.close();
  }
});

test("clears the approval when reconnect recovers a stopped request with no reply", async ({ page, context }) => {
  let openingSocket: WebSocketRoute | undefined;
  await page.routeWebSocket(isConversationSocket, (socket) => {
    const gateway = socket.connectToServer();
    openingSocket ??= gateway;
  });
  await send(page, "approve a tool");
  const approval = page.getByRole("dialog", { name: "Approval required" });
  await expect(approval).toBeVisible();

  const other = await context.newPage();
  try {
    await other.goto(page.url());
    const stop = other.getByRole("button", { name: "Stop", exact: true });
    await expect(stop).toBeVisible();
    await openingSocket!.close({ code: 4000 });
    await stop.click();
    await expect(page.getByText("Cancelled before a reply")).toBeVisible();
    await expect(approval).toBeHidden();
  } finally {
    await other.close();
  }
});

test("offers one Retry when the provider fails before sending a reply", async ({ page }) => {
  await send(page, "controlled provider failure");
  await expect(page.getByRole("alert")).toContainText("Controlled provider failure");
  await expect(page.getByRole("button", { name: "Retry", exact: true })).toHaveCount(1);
});

test("offers one Retry on the recorded refusal account", async ({ page }) => {
  await send(page, "refuse this turn");
  await expect(page.getByRole("button", { name: "Retry request", exact: true })).toBeEnabled();
  await expect(page.getByRole("button", { name: /^Retry(?: request)?$/ })).toHaveCount(1);
});

test("retries the complete failed batch before and after reload", async ({ page }) => {
  await send(page, "hold for the batch");
  await expect(page.getByLabel("Assistant message")).toContainText("Holding the current request.");
  const composer = page.getByRole("textbox", { name: "Message" });
  const inputs = ["failed batch first", "failed batch second"];
  for (const input of inputs) {
    await composer.fill(input);
    await composer.press("Enter");
    await expect(page.getByLabel("Queued message").getByText(input, { exact: true })).toBeVisible();
  }

  const retry = page.getByRole("button", { name: "Retry", exact: true });
  await expect(retry).toHaveCount(1);
  await page.reload();
  await expect(retry).toHaveCount(1);
  await retry.click();
  await expect(page.getByLabel("Your message").last()).toHaveText(/failed batch first\s+failed batch second/);
});

test("reports the waited child's incomplete reply live and after reload", async ({ page }) => {
  await send(page, "wait for an incomplete child");
  await expect(page.getByText("Child response incomplete", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await page.reload();
  await expect(page.getByText("Child response incomplete", { exact: true })).toBeVisible();
});

test("approves a pending tool call through the rendered UI", async ({ page }) => {
  await send(page, "approve a tool");
  const approval = page.getByRole("dialog", { name: "Approval required" });
  await expect(approval).toContainText("shell");
  await approval.getByRole("button", { name: "Allow once" }).click();
  await expect(page.getByLabel("Assistant message")).toContainText(
    "Approval completed through the gateway.",
  );
  await expect(page.getByRole("button", { name: "Send" })).toBeVisible();
});

test("clears effort after switching conversations before the following new-conversation send", async ({ page }) => {
  await page.goto("/");
  await openComposer(page);
  await sendNewConversation(page, effortJourneyPrompts[0], "high");
  const firstId = new URL(page.url()).pathname.split("/").at(-1)!;
  await page.getByRole("button", { name: "+ New conversation" }).click();
  await sendNewConversation(page, effortJourneyPrompts[1], "high");

  await page.getByRole("combobox", { name: "Active conversation" }).selectOption(firstId);
  await expect(page.getByLabel("Your message").getByText(effortJourneyPrompts[0], { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "+ New conversation" }).click();
  await expect(page.getByRole("combobox", { name: "Effort" })).toHaveValue("");
  await sendNewConversation(page, effortJourneyPrompts[2]);

  const effortRequests = async () => (await providerRequests()).filter(
    (request) => typeof request.prompt === "string"
      && effortJourneyPrompts.includes(request.prompt as typeof effortJourneyPrompts[number]),
  );
  await expect.poll(effortRequests).toEqual([
    expect.objectContaining({ prompt: effortJourneyPrompts[0], effort: "high" }),
    expect.objectContaining({ prompt: effortJourneyPrompts[1], effort: "high" }),
    expect.objectContaining({ prompt: effortJourneyPrompts[2], effort: null }),
  ]);
});

test("renders the dark-theme status badge and controlled provider error", async ({ page }) => {
  await send(page, "Keep a session connected while viewing the fleet");
  await page.getByRole("button", { name: "Dark theme" }).click();
  await expect(page.locator("body")).toHaveClass(/theme-cyanotype/);

  await page.getByRole("button", { name: "Operator" }).click();
  const connectedBadge = page.getByText("connected", { exact: true });
  await expect(connectedBadge).toBeVisible();
  await expect(connectedBadge).toHaveCSS("background-color", "rgb(255, 248, 238)");

  await page.getByRole("button", { name: "Conversation", exact: true }).click();
  await send(page, "controlled provider failure");
  const error = page.getByRole("alert");
  await expect(error).toContainText("Controlled provider failure");
  await expect(error).toHaveCSS("border-left-color", "rgb(248, 93, 120)");
});

test("separates the cells of a multi-column table in a surface document module", async ({ page }, testInfo) => {
  await send(page, "plan the volunteer rota");
  await page.getByRole("navigation", { name: "Surface" }).getByRole("button", { name: "Surfaces" }).click();
  await page.getByPlaceholder("New surface title").fill("Planning");
  await page.getByPlaceholder("New surface title").press("Enter");
  await page.getByRole("button", { name: "Add module" }).click();
  await page.getByRole("button", { name: "Edit", exact: true }).click();
  await page.locator("article.module textarea").fill(
    "| Priya | Tom | Ellis |\n| --- | --- | --- |\n| 280 | Confirmed | Likely |",
  );
  await page.getByRole("button", { name: "Save", exact: true }).click();

  const table = page.locator("article.module .module-content table");
  await expect(table).toBeVisible();
  await table.screenshot({ path: testInfo.outputPath("module-table.png") });
  for (const row of [table.locator("th"), table.locator("tbody td")]) {
    const cells = await row.evaluateAll((elements) =>
      elements.map((element) => {
        const text = document.createRange();
        text.selectNodeContents(element);
        const glyphs = text.getBoundingClientRect();
        return { left: glyphs.left, right: glyphs.right };
      }),
    );
    expect(cells).toHaveLength(3);
    for (let index = 1; index < cells.length; index += 1) {
      // The gap between one cell's text and the next is visible space, not touching glyphs.
      expect(cells[index].left - cells[index - 1].right).toBeGreaterThanOrEqual(8);
    }
  }
});


test("keeps a long topic heading compact and all workspace controls visible", async ({ page }) => {
  const topic = {
    id: "topic-layout", slug: "layout", description: "", created_at: "2026-10-15T00:00:00Z",
    name: "Marsh Atlas regional observations and comparative field research across coastal habitats",
  };
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.route((url) => url.pathname.startsWith("/api/"), async (route) => {
    const path = new URL(route.request().url()).pathname;
    let body: unknown = {};
    if (path === "/api/settings") body = { models: {}, default_model: "" };
    else if (path === "/api/topics") body = { topics: [topic] };
    else if (path === `/api/topics/${topic.id}`) body = topic;
    else if (path.endsWith("/workspaces")) body = { workspaces: [1, 2, 3].map((id) => ({
      id: `workspace-${id}`, topic_id: topic.id, label: `Folder ${id}`, path: `/work/folder-${id}`,
      canonical_path: `/work/folder-${id}`, is_missing: false, is_default: id === 1,
      is_trusted: true, permissions: ["read"], created_at: topic.created_at,
    })) };
    else if (path.endsWith("/sessions") || path === "/api/conversations") body = { conversations: [] };
    await route.fulfill({ json: body });
  });
  await page.goto("/settings/topic/layout/workspaces");
  const heading = page.getByRole("heading", { name: topic.name.trim(), exact: true });
  await expect(heading).toBeVisible();
  const bounds = await heading.boundingBox();
  expect(bounds!.height).toBeLessThanOrEqual(80);
  for (const control of [
    page.getByRole("textbox", { name: "Repository folder" }),
    page.getByRole("textbox", { name: "Label (optional)" }),
    page.getByRole("checkbox", { name: "Allow file changes" }),
    page.getByRole("button", { name: "Attach workspace", exact: true }),
  ]) {
    await expect(control).toBeInViewport({ ratio: 1 });
  }
  const rows = page.locator(".record-row");
  await expect(rows).toHaveCount(3);
  for (const row of await rows.all()) {
    await expect(row.getByText(/trusted · read/)).toBeInViewport({ ratio: 1 });
    await expect(row.getByRole("button", { name: "Revoke trust" })).toBeInViewport({ ratio: 1 });
    await expect(row.getByRole("button", { name: "Detach", exact: true })).toBeInViewport({ ratio: 1 });
  }
});

for (const width of [1280, 1600]) {
  test(`gives a long surface bordered controls, room and direct module navigation at ${width}x800`, async ({ page }, testInfo) => {
    test.setTimeout(120_000);
    await page.setViewportSize({ width, height: 800 });
    await send(page, `plan Harbour at ${width}`);
    await page.getByRole("navigation", { name: "Surface" }).getByRole("button", { name: "Surfaces" }).click();
    await page.getByPlaceholder("New surface title").fill("Harbour");
    await page.getByPlaceholder("New surface title").press("Enter");
    const articles = page.locator("article.module");
    for (let index = 0; index < 7; index += 1) {
      await page.getByRole("button", { name: "Add module", exact: true }).click();
      await expect(articles).toHaveCount(index + 1);
      const article = articles.nth(index);
      await article.getByRole("button", { name: "Edit", exact: true }).click();
      await article.locator("textarea").fill(
        `# Harbour ${index + 1}\n\n` + Array.from({ length: 12 }, (_, line) =>
          `Harbour planning detail ${line + 1}: keep the shared work in view.`,
        ).join("\n\n"),
      );
      await article.getByRole("button", { name: "Save", exact: true }).click();
      await expect(article.locator("textarea")).toHaveCount(0);
    }
    await articles.first().getByRole("button", { name: "Add note", exact: true }).click();
    await page.getByPlaceholder("Note on this module").fill(
      "Check the harbour entrance before allocating the next shift. ".repeat(8),
    );
    await page.getByRole("button", { name: "Save note", exact: true }).click();
    await expect(articles.first().getByRole("button", { name: "Remove", exact: true })).toBeVisible();

    // Saving through the real form also makes the creation library selector available.
    await page.getByRole("button", { name: "Save to library", exact: true }).click();
    await page.getByRole("textbox", { name: "Library description", exact: true }).fill("Harbour planning modules");
    await page.getByRole("form", { name: "Save to the library" }).getByRole("button", { name: "Save", exact: true }).click();
    await expect(page.getByRole("combobox", { name: "From the library" })).toBeVisible();

    const pane = page.locator(".surfaces");
    const work = page.locator(".surfaces-surface .work");
    await pane.evaluate((element) => { element.scrollTop = 0; });
    await page.screenshot({ path: testInfo.outputPath("surface-controls.png") });
    const divider = await work.evaluate((element) => element.getBoundingClientRect().right);
    const controls = pane.locator('button, input:not([type="checkbox"]), select, textarea');
    const measurements = await controls.evaluateAll((elements) => elements.map((element) => {
      const style = getComputedStyle(element);
      const rect = element.getBoundingClientRect();
      return {
        name: element.getAttribute("aria-label") ?? element.textContent?.trim() ?? element.tagName,
        left: rect.left,
        right: rect.right,
        border: parseFloat(style.borderTopWidth),
        borderStyle: style.borderTopStyle,
        paddingX: parseFloat(style.paddingLeft),
        paddingY: parseFloat(style.paddingTop),
      };
    }));
    for (const control of measurements) {
      expect.soft(control.border, `${control.name}: visible border`).toBeGreaterThanOrEqual(1);
      expect.soft(control.borderStyle, `${control.name}: solid border`).toBe("solid");
      expect.soft(control.paddingX, `${control.name}: horizontal padding`).toBeGreaterThanOrEqual(6);
      expect.soft(control.paddingY, `${control.name}: vertical padding`).toBeGreaterThanOrEqual(4);
      expect.soft(control.left, `${control.name}: window inset`).toBeGreaterThanOrEqual(12);
      expect.soft(divider - control.right, `${control.name}: divider inset`).toBeGreaterThanOrEqual(12);
    }
    const moduleWidth = await articles.first().evaluate((element) => element.getBoundingClientRect().width);
    console.log(JSON.stringify({ viewport: width, moduleWidth, divider, controls: measurements }));
    expect.soft(moduleWidth, "module column exceeds the captured 720px").toBeGreaterThan(720);
    const list = page.getByRole("complementary", { name: "Surfaces", exact: true });
    const existing = list.getByRole("button", { name: "Harbour", exact: true });
    const title = page.getByPlaceholder("New surface title");
    const listBox = await existing.boundingBox();
    const titleBox = await title.boundingBox();
    expect.soft(listBox!.y + listBox!.height, "existing surfaces precede creation").toBeLessThanOrEqual(titleBox!.y);

    await articles.first().getByRole("button", { name: "Remove", exact: true }).scrollIntoViewIfNeeded();
    await page.screenshot({ path: testInfo.outputPath("surface-module-actions.png") });
    await pane.evaluate((element) => { element.scrollTop = 0; });
    const navigation = page.getByRole("navigation", { name: "Modules", exact: true });
    await expect(navigation.getByRole("link")).toHaveCount(7);
    for (let index = 0; index < 7; index += 1) {
      const link = navigation.getByRole("link").nth(index);
      await expect(link).toContainText(`Harbour ${index + 1}`);
      await link.click();
      const target = articles.nth(index);
      await expect(target).toBeInViewport();
      expect(await target.getAttribute("id")).toBe((await link.getAttribute("href"))?.slice(1));
    }
    // Reach seven from the start without stepping through earlier modules.
    await pane.evaluate((element) => { element.scrollTop = 0; });
    await expect(articles.nth(6)).not.toBeInViewport();
    await navigation.getByRole("link").nth(6).click();
    await expect(articles.nth(6)).toBeInViewport();
    await expect(page.getByRole("textbox", { name: "Message", exact: true })).toBeVisible();
    await page.screenshot({ path: testInfo.outputPath("surface-seventh-module.png") });
  });
}


test("asks for another model after Settings removes the session’s selected model", async ({ page }) => {
  const stack = await startIsolatedStack();
  try {
    await page.goto(stack.baseUrl);
    await openComposer(page);
    await sendNewConversation(page, "Which model remains after removing the selected one?");
    const model = page.getByRole("combobox", { name: "Model", exact: true });
    await expect(model).toHaveValue("e2e-model");
    await page.getByRole("button", { name: "Settings", exact: true }).click();
    const configuredModels = page.locator(".model-row");
    const replacement = configuredModels.filter({ hasText: "preferred-model" });
    await replacement.getByRole("button", { name: "Use", exact: true }).click();
    const saved = page.waitForResponse(async (response) => {
      if (response.request().method() !== "PUT" || !response.url().endsWith("/api/settings") || !response.ok()) return false;
      const settings = await response.json();
      return settings.default_model === "preferred-model" && !settings.models["e2e-model"];
    });
    await configuredModels.filter({ hasText: "e2e-model" }).getByRole("button", { name: "Remove", exact: true }).click();
    await saved;
    await page.getByRole("button", { name: "Close settings", exact: true }).click();
    // The conversation's model has gone: the composer says so and waits for
    // a choice rather than send to the new default.
    await expect(page.getByRole("alert").filter({ hasText: "e2e-model is no longer offered" })).toBeVisible();
    await expect(model).toHaveValue("");
    const send = page.getByRole("button", { name: "Send", exact: true });
    await page.getByRole("textbox", { name: "Message", exact: true }).fill("Carry on with another model");
    await expect(send).toBeDisabled();
    await model.selectOption("preferred-model");
    await expect(send).toBeEnabled();
  } finally {
    await stack.stop();
    await rm(stack.root, { recursive: true, force: true });
  }
});
