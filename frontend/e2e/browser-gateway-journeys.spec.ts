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
import type { SkillItem } from "../src/lib/protocol/SkillItem";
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

function sessionRow(page: Page, opening: string): Locator {
  return page.getByRole("region", { name: "Sessions", exact: true })
    .getByRole("list").getByRole("button").filter({ hasText: opening });
}

function place(page: Page, name: string): Locator {
  return page.getByRole("navigation", { name: "Places", exact: true })
    .getByRole("button", { name, exact: true });
}

async function chooseTheme(page: Page, theme: string): Promise<void> {
  await place(page, "Settings").click();
  await page.getByRole("navigation", { name: "Settings pages" })
    .getByRole("link", { name: "Appearance", exact: true }).click();
  await page.getByRole("group", { name: /^Theme / }).getByRole("button", { name: theme, exact: true }).click();
  await place(page, "Sessions").click();
}

function showSurfaces(page: Page): Locator {
  const session = page.getByRole("region", { name: "Session", exact: true });
  return session.getByRole("button", { name: /^(?:Surfaces|(?:Show|Hide) this session's surfaces)$/ });
}

async function expandToolCalls(scope: Page | Locator): Promise<void> {
  const group = scope.getByRole("button", { name: /^Tool calls\./ });
  await expect(group).toBeVisible();
  if (await group.getAttribute("aria-expanded") === "false") await group.click();
}

async function openComposer(page: Page): Promise<void> {
  await expect(page.getByRole("textbox", { name: "Message", exact: true })).toBeVisible();
}

/** Sends `prompt` from a new conversation; `beforeSending` runs once it is typed. */
async function send(page: Page, prompt: string, beforeSending?: () => Promise<void>): Promise<void> {
  await page.goto("/");
  await openComposer(page);
  const composer = page.getByRole("textbox", { name: "Message" });
  await expect(composer).toBeEnabled();
  await composer.fill(prompt);
  await beforeSending?.();
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect(page.getByLabel("Your message").getByText(prompt, { exact: true })).toBeVisible();
}

async function providerRequests(): Promise<Array<{ prompt: unknown; system: unknown; messages: unknown; effort: string | null; model: string }>> {
  const root = process.env.SWAGE_E2E_INVOCATION_DIR;
  if (!root) throw new Error("The E2E invocation directory was not provided");
  try {
    return (await readFile(join(root, "provider-requests.jsonl"), "utf8"))
      .trim()
      .split("\n")
      .filter(Boolean)
      .map((line) => JSON.parse(line) as { prompt: unknown; system: unknown; messages: unknown; effort: string | null; model: string });
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return [];
    throw error;
  }
}

async function sendNewConversation(page: Page, prompt: string, effort?: "high"): Promise<void> {
  await expect(page.getByRole("textbox", { name: "Message" })).toBeVisible();
  if (effort) await page.getByRole("combobox", { name: "Effort" }).selectOption(effort);
  await page.getByRole("textbox", { name: "Message" }).fill(prompt);
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect(page.getByLabel("Your message").getByText(prompt, { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
}

test("discovers slash commands and shows loaded skills live and after reload", async ({ page, request }) => {
  await page.goto("/");
  await openComposer(page);
  const composer = page.getByRole("textbox", { name: "Message", exact: true });
  const menu = page.getByRole("listbox", { name: "Skills" });
  const { skills } = await (await request.get("/api/skills?agent_id=gateway")).json();
  await composer.press("/");
  const switchedOn = skills.filter((skill: SkillItem) => skill.switched_on);
  await expect(menu.getByRole("option")).toHaveCount(switchedOn.length);
  await composer.pressSequentially("rese");
  await expect(menu.getByRole("option")).toHaveCount(1);
  await composer.press("Enter");
  await expect(composer).toHaveValue("/research ");
  await expect(menu).toHaveCount(0);
  const gate = randomUUID();
  const question = `reconnect this turn ${gate}`;
  await composer.pressSequentially(question);
  await composer.press("Enter");
  const loaded = page.getByRole("button", { name: "Loaded research", exact: true });
  await expect(loaded).toBeVisible();
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeVisible();
  await loaded.click();
  await expect(page.getByText("Loaded skill research into this turn’s context")).toBeVisible();
  await writeFile(join(process.env.SWAGE_E2E_INVOCATION_DIR!, `reconnect-${gate}`), "release");
  await expect(page.getByText(/Second half after reconnect/)).toBeVisible();
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeHidden();
  await expect(loaded).toHaveAttribute("aria-expanded", "true");
  const sent = (await providerRequests()).find(({ prompt }) => prompt === `/research ${question}`);
  expect(JSON.stringify(sent?.system)).toContain("Active skill: research.");
  await page.reload();
  await loaded.click();
  await expect(page.getByText("Loaded skill research into this turn’s context")).toBeVisible();
  await page.getByLabel("Assistant message").getByRole("button", { name: "Branch from this message" }).click();
  await expect(page).toHaveURL(/\?branch=/);
  await page.reload();
  await expect(loaded).toBeVisible();
});

test("completes a skill inside a draft and sends the whole sentence with its instructions", async ({ page }) => {
  await page.goto("/");
  const composer = page.getByRole("textbox", { name: "Message", exact: true });
  await composer.fill("Please use for this comparison.");
  await composer.evaluate((field: HTMLTextAreaElement) => field.setSelectionRange(11, 11));
  await composer.pressSequentially("/rese");
  const menu = page.getByRole("listbox", { name: "Skills" });
  await expect(menu.getByRole("option")).toHaveCount(1);
  await composer.press("Tab");
  await composer.pressSequentially("sources ");
  const prompt = "Please use /research sources for this comparison.";
  await expect(composer).toHaveValue(prompt);
  await composer.press("Enter");
  await expect(page.getByRole("button", { name: "Loaded research", exact: true })).toBeVisible();
  await expect(page.getByText("Streamed response reached the browser.")).toBeVisible();
  const sent = (await providerRequests()).find((entry) => entry.prompt === prompt);
  expect(JSON.stringify(sent?.system)).toContain("Active skill: research.");
});

test("an agent can load instructions on demand and keep them for the next turn", async ({ page }) => {
  await send(page, "load the research skill");
  await expect(page.getByText("Received the research instructions.")).toBeVisible();
  const first = (await providerRequests()).find(({ prompt }) => prompt === "load the research skill");
  const initial = JSON.stringify(first?.system);
  expect(initial).toContain("research —");
  expect(initial).toContain("skill_activate");
  expect(initial).not.toContain("A research sweep turns a subject");
  await page.reload();
  await expandToolCalls(page);
  await expect(page.getByRole("button", { name: /skill_activate.*research/ }).last()).toBeVisible();
  await sendNewConversation(page, "continue researching");
  await expect(page.getByRole("button", { name: "Loaded research", exact: true })).toBeVisible();
  // A conversation goes on opening as its first turn sent it, so the
  // instructions reach the next turn where the call that loaded them left
  // them, and the opening does not gain them.
  const next = (await providerRequests()).find(({ prompt }) => prompt === "continue researching");
  expect(JSON.stringify(next?.system)).toBe(initial);
  expect(JSON.stringify(next?.messages)).toContain("A research sweep turns a subject");
});

test("General keeps its own settings and supplies only trusted folders to new chats", async ({ page, request }) => {
  const { general } = await (await request.get("/api/topics")).json();
  const base = `/api/topics/${general.id}`;
  const folder = await mkdtemp(join(process.env.SWAGE_E2E_INVOCATION_DIR!, "general-folder-"));
  const description = "Plan the garden together.";
  const sessions: string[] = [];
  const tab = (name: string) => page.getByRole("navigation", { name: "This topic’s settings" })
    .getByRole("button", { name, exact: true });
  const start = async (prompt: string) => {
    await page.goto("/");
    const picker = page.getByRole("combobox", { name: "Topic", exact: true });
    await expect(picker).toHaveValue("");
    await expect(picker.locator("option:checked")).toHaveText("Everyday (default)");
    await expect(picker.locator(`option[value="${general.id}"]`)).toHaveCount(0);
    await sendNewConversation(page, prompt);
    const id = new URL(page.url()).pathname.split("/").at(-1)!;
    sessions.push(id);
    const session = await (await request.get(`/api/conversations/${id}`)).json();
    expect(session.topic_id ?? null).toBeNull();
    const recorded = (await providerRequests()).find((entry) => entry.prompt === prompt);
    expect(recorded).toBeDefined();
    return JSON.stringify(recorded!.system);
  };
  try {
    await page.goto("/settings/providers");
    await page.getByRole("link", { name: "General", exact: true }).click();
    await expect(page.getByRole("heading", { name: "General", exact: true })).toBeVisible();
    await expect(page.getByRole("button", { name: "Delete topic…" })).toHaveCount(0);
    await page.locator("#topic-name").fill("Everyday");
    await page.getByLabel("Topic about text").fill(description);
    await page.getByRole("button", { name: "Save", exact: true }).click();
    await expect(page.getByRole("heading", { name: "Everyday", exact: true })).toBeVisible();
    await tab("Folders").click();
    await page.locator("#workspace-path").fill(folder);
    await page.getByRole("checkbox", { name: "Agents may change files in it" }).uncheck();
    await page.getByRole("button", { name: "Attach folder" }).click();
    const row = page.getByRole("listitem").filter({ hasText: folder });
    await expect(row).toContainText("agents may only read");
    await page.reload();
    await expect(row).toContainText("the working folder");

    const trusted = await start("Which directory holds the garden plans?");
    expect(trusted).toContain(`Topic: Everyday — ${description}`);
    expect(trusted).toContain(`Working directory: ${folder}`);
    expect(trusted).toContain(`Workspace: ${folder} — read-only`);
    await page.getByRole("button", { name: "Everyday", exact: true }).click();
    await expect(page.getByLabel("Topic about text")).toHaveValue(description);
    await tab("Folders").click();
    await row.getByRole("button", { name: "Stop trusting" }).click();
    await expect(row).toContainText("Not trusted");
    const untrusted = await start("Where can we work on the garden now?");
    expect(untrusted).not.toContain(folder);
    expect(untrusted).toContain("No workspace is attached.");
    await page.getByRole("button", { name: "Everyday", exact: true }).click();
    await tab("Folders").click();
    await row.getByRole("button", { name: "Detach" }).click();
    await expect(page.getByText("No folders attached.")).toBeVisible();
  } finally {
    for (const id of sessions) await request.delete(`/api/conversations/${id}`);
    const { workspaces } = await (await request.get(`${base}/workspaces`)).json();
    for (const workspace of workspaces) {
      if (workspace.path === folder) await request.delete(`${base}/workspaces/${workspace.id}`);
    }
    await request.put(base, { data: { name: general.name, description: general.description } });
    await rm(folder, { recursive: true, force: true });
  }
});

test("colours code tokens and follows message links with native fragment behaviour", async ({ page }) => {
  await page.goto("/");
  await sendNewConversation(page, "render code and links");

  const code = page.locator("pre code").filter({ hasText: 'const answer = "green";' });
  const tokenColours = () => code.evaluate((block) => [
    getComputedStyle(block).color,
    ...Array.from(block.querySelectorAll("span"), (span) => getComputedStyle(span).color),
  ]);
  for (const theme of ["Light", "Dark"]) {
    await chooseTheme(page, theme);
    await expect(code).toBeVisible();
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
  // Use the session list to make consecutive history entries in the app.
  // The setup navigated between documents. First select the two destinations
  // in this document, then exercise Back twice through those entries.
  await sessionRow(page, prompts[0]).click();
  await expect(page.getByLabel("Your message").getByText(prompts[0], { exact: true })).toBeVisible();
  await sessionRow(page, prompts[1]).click();
  await expect(page.getByLabel("Your message").getByText(prompts[1], { exact: true })).toBeVisible();
  await sessionRow(page, prompts[2]).click();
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
    await expect(page.getByText("Opening session…")).toBeVisible();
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

test("opens the remaining session and then a draft when deleting active conversations", async ({ page }) => {
  const response = await page.request.post("/api/topics", { data: { name: "Delete active conversation" } });
  expect(response.ok()).toBe(true);
  const topic = await response.json();
  await page.goto("/");
  await page.getByRole("combobox", { name: "Topic", exact: true }).selectOption(topic.id);
  const first = "First session in the deletion topic";
  await sendNewConversation(page, first);
  const firstPath = new URL(page.url()).pathname;
  await page.getByRole("button", { name: "New session", exact: true }).click();
  const second = "Second session in the deletion topic";
  await sendNewConversation(page, second);

  // A branch made outside this page goes with the session too.
  const conversation = `/api${new URL(page.url()).pathname}`;
  const detail = await (await page.request.get(conversation)).json();
  const created = await page.request.post(`${conversation}/branches`, {
    data: { thread_id: detail.root_thread_id, from_message_id: detail.messages[0].id },
  });
  expect(created.ok()).toBe(true);
  const branch = await created.json();

  async function deleteActiveSession(label: string) {
    await expect(page.getByRole("heading", { name: label, exact: true })).toBeVisible();
    await page.getByRole("button", { name: "Session actions", exact: true }).click();
    await page.getByRole("button", { name: "Delete session…", exact: true }).click();
    const confirm = page.getByRole("button", { name: "Delete session", exact: true });
    await expect(confirm).toBeEnabled();
    const warning = page.getByText(/branch(?:es)? will be deleted with this session/);
    if (label === second) await expect(warning).toContainText("1 branch");
    else await expect(warning).toHaveCount(0);
    await confirm.click();
  }

  await deleteActiveSession(second);
  await expect(page).toHaveURL(firstPath);
  expect((await page.request.get(`/api/threads/${branch.child_thread_id}`)).status()).toBe(404);
  await expect(page.getByLabel("Your message").getByText(first, { exact: true })).toBeVisible();
  await sendNewConversation(page, "Still able to reply after deleting the other session");

  await deleteActiveSession(first);
  await expect(page).toHaveURL("/");
  await expect(page.getByRole("heading", { name: "New session", exact: true })).toBeVisible();
  await expect(page.getByRole("textbox", { name: "Message" })).toBeVisible();
  await expect(page.getByLabel("Your message")).toHaveCount(0);
});

test("restores the draft on Back from the first message of a new conversation", async ({ page }) => {
  await send(page, "Session before starting a draft");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await page.getByRole("button", { name: "New session", exact: true }).click();
  await expect(page).toHaveURL("/");
  const first = "First message sent from the draft";
  await sendNewConversation(page, first);
  const sessionPath = new URL(page.url()).pathname;

  await page.goBack();
  await expect(page).toHaveURL("/");
  await expect(page.getByRole("heading", { name: "New session", exact: true })).toBeVisible();
  await expect(page.getByRole("textbox", { name: "Message" })).toBeVisible();
  await expect(page.getByLabel("Your message")).toHaveCount(0);

  await page.goForward();
  await expect(page).toHaveURL(sessionPath);
  await expect(page.getByLabel("Your message").getByText(first, { exact: true })).toBeVisible();
});

test("keeps the session list and navigation usable beside a surface in a narrow window", async ({ page }) => {
  const opening = "Session with a surface on a narrow screen";
  await send(page, opening);
  await showSurfaces(page).click();
  const pane = page.getByRole("complementary", { name: "Surfaces", exact: true });
  await expect(pane).toBeVisible();
  await page.setViewportSize({ width: 860, height: 840 });
  const navigation = page.getByRole("navigation", { name: "Places" });
  const bottom = await pane.evaluate(element => element.getBoundingClientRect().bottom);
  expect(await navigation.evaluate(element => element.getBoundingClientRect().top)).toBeGreaterThanOrEqual(bottom);
  await page.getByRole("button", { name: "Session list", exact: true }).click();
  await expect(sessionRow(page, opening)).toBeInViewport();
});

test("keeps the opening message in the session list when starting a draft from an open surface pane", async ({ page }) => {
  await send(page, "Session before working on Surfaces");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await showSurfaces(page).click();
  await expect(page.getByRole("complementary", { name: "Surfaces", exact: true })).toBeVisible();
  await page.getByRole("button", { name: "New session", exact: true }).click();
  const first = "First message sent on Surfaces";
  await sendNewConversation(page, first);
  await expect(sessionRow(page, first)).toHaveAttribute("aria-current", "true");

  await sessionRow(page, "Session before working on Surfaces").click();
  await expect(page.getByLabel("Your message").getByText("Session before working on Surfaces")).toBeVisible();
  await expect(sessionRow(page, first)).toBeVisible();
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
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect(page.getByText("const section = 45;").first()).toBeAttached();
  await messages.hover();
  await page.mouse.wheel(0, -1600);
  await expect(page.getByText("const section = 80;").first()).toBeAttached();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  expect(await fromEnd()).toBeGreaterThan(1000);
});

/** What a reply shows, top to bottom: a passage's text, or a run of calls' tool names. */
type DrawnReply = (string | string[])[];

/** What a reply's bubble shows. Runs inside the page, so it names nothing from this file. */
function drawBubble(bubble: Element | undefined): DrawnReply {
  const shown: DrawnReply = [];
  for (const child of bubble?.querySelectorAll(":scope > .body > *") ?? []) {
    if (child.matches(".tool-run")) {
      shown.push([...child.querySelectorAll(":scope > button .tool")].map((name) => name.textContent ?? ""));
    } else if (child.matches(".message-content")) {
      const passage = child.cloneNode(true) as Element;
      passage.querySelector(".cursor")?.remove();
      const text = passage.textContent?.replace(/\s+/g, " ").trim() ?? "";
      if (text) shown.push(text);
    }
  }
  return shown;
}

/** The reply the conversation ends on, as the document holds it now; empty before it has drawn anything. */
async function drawnReply(page: Page): Promise<DrawnReply> {
  return page.evaluate(`(${drawBubble.toString()})([...document.querySelectorAll('[aria-label="Assistant message"]')].at(-1))`);
}

// The scripted provider's "narrate" turn: three passages with a call after
// each of the first two.
const narrated: DrawnReply = [
  "First passage, before any call.",
  ["shell_read_only"],
  "Second passage, between the calls.",
  ["shell_read_only"],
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

type ReplyWatch = (onDrawing?: (drawn: DrawnReply) => Promise<void>) => Promise<DrawnReply[]>;

/**
 * Starts recording the reply the conversation ends on, and returns what waits
 * for the turn to end and gives each distinct drawing of it from now on. The
 * page records a drawing on every change to its document, so none is missed
 * however slowly this process polls; `onDrawing` sees each one in order, at
 * most one poll after the page drew it. A reply already in the document when
 * `newReply` is set is not the one recorded.
 */
async function startWatchingReply(page: Page, { newReply = false } = {}): Promise<ReplyWatch> {
  const watch = `replyDrawings-${randomUUID()}`;
  await page.evaluate(`(() => {
    const draw = ${drawBubble.toString()};
    const bubbles = () => [...document.querySelectorAll('[aria-label="Assistant message"]')];
    const earlier = new Set(${newReply} ? bubbles() : []);
    const seen = [];
    const record = () => {
      const last = bubbles().at(-1);
      const drawn = draw(last && !earlier.has(last) ? last : undefined);
      if (JSON.stringify(seen.at(-1)) !== JSON.stringify(drawn)) seen.push(drawn);
    };
    record();
    const observer = new MutationObserver(record);
    observer.observe(document.body, { subtree: true, childList: true, characterData: true, attributes: true });
    window[${JSON.stringify(watch)}] = { seen, stop: () => { observer.disconnect(); record(); } };
  })()`);
  return async (onDrawing) => {
    const seen: DrawnReply[] = [];
    const sendButton = page.getByRole("button", { name: "Send", exact: true });
    for (;;) {
      const ended = await sendButton.isVisible();
      const drawings = await page.evaluate(([key, ended, from]) => {
        const watched = (window as unknown as Record<string, { seen: DrawnReply[]; stop(): void }>)[key];
        if (ended) watched.stop();
        return watched.seen.slice(from);
      }, [watch, ended, seen.length] as const);
      for (const drawn of drawings) {
        seen.push(drawn);
        await onDrawing?.(drawn);
      }
      if (ended) return seen;
      await page.waitForTimeout(40);
    }
  };
}

/** Watches the reply from now until the turn ends; see `startWatchingReply`. */
async function watchReply(page: Page, onDrawing?: (drawn: DrawnReply) => Promise<void>): Promise<DrawnReply[]> {
  return (await startWatchingReply(page))(onDrawing);
}

test("shows reasoning and answer fragments before either finishes and keeps them separate on reload", async ({ page }) => {
  const gate = randomUUID();
  const release = (part: string) => writeFile(join(process.env.SWAGE_E2E_INVOCATION_DIR!, `${part}-${gate}`), "release");
  await send(page, `stream reasoning ${gate}`);
  const live = page.locator(".assistant.streaming");
  await expect(live.locator(".preparation")).toHaveText(/Preparing reply… \d+:\d{2}/);
  await release("preparing");
  await expect(live.getByText("Compare the entries", { exact: true })).toBeVisible();
  await expect(live.locator(".preparation")).toHaveCount(0);
  await page.reload();
  await expect(live.getByText("Compare the entries", { exact: true })).toBeVisible();
  await release("thinking");
  await expect(live.locator(".assistant-content")).toHaveText("One result");
  await expect(live.getByRole("button", { name: "Reasoning" })).toHaveAttribute("aria-expanded", "false");
  await live.getByText("Reasoning", { exact: true }).click();
  await expect(live.getByText("Compare the entries in order.")).toBeVisible();
  await expect(live).not.toContainText("opaque-signature");
  await release("answer");
  await expect(live).toHaveCount(0);
  const settled = page.getByLabel("Assistant message").last();
  await expect(settled.locator(".assistant-content")).toHaveText("One result matches.");
  await expect(settled.getByRole("button", { name: "Reasoning" })).toBeVisible();
  await page.reload();
  await expect(settled.locator(".assistant-content")).toHaveText("One result matches.");
  await settled.getByText("Reasoning", { exact: true }).click();
  await expect(settled.getByText("Compare the entries in order.")).toBeVisible();
  await expect(settled).not.toContainText("opaque-signature");
});

test("shows reasoning inside the tool results in the running and saved conversation", async ({ page }) => {
  const gate = randomUUID();
  const release = (part: string) => writeFile(join(process.env.SWAGE_E2E_INVOCATION_DIR!, `${part}-${gate}`), "release");
  await send(page, `stream reasoning ${gate} after a tool`);
  const live = page.locator(".assistant.streaming");
  await expect(live.locator(".preparation")).toHaveText(/Preparing shell_read_only/);
  await expect(live.locator(".tool-run")).toHaveCount(0);
  const received: string[] = [];
  const requests: string[] = [];
  page.on("websocket", (ws) => {
    ws.on("framereceived", ({ payload }) => {
      const frame = JSON.parse(payload.toString());
      if (frame.type === "tool_arguments") received.push(frame.content);
    });
    ws.on("framesent", ({ payload }) => {
      const frame = JSON.parse(payload.toString());
      if (frame.channels?.includes("tool_arguments")) requests.push(frame.type);
    });
  });
  await page.reload();
  const summary = live.locator(".preparation summary");
  const preview = live.locator(".preparation pre");
  await expect(summary).toHaveText(/Preparing shell_read_only/);
  await expect(preview).toHaveCount(0);
  expect(received).toEqual([]);
  await summary.click();
  await expect(preview).toHaveText('{"co');
  await release("more-arguments");
  await expect(preview).toHaveText('{"comman');
  await summary.click();
  await expect.poll(() => requests).toEqual(["subscribe", "unsubscribe"]);
  await release("folded-arguments");
  // Reattach while folded. The replay must carry only the tool name.
  await page.reload();
  await expect(summary).toHaveText(/Preparing shell_read_only/);
  expect(received).toEqual(['{"co', 'mman']);
  await summary.click();
  await expect(preview).toHaveText('{"command":"ls"');
  expect(received.at(-1)).toBe('{"command":"ls"');
  await release("arguments");
  await expect(live.locator(".run-line")).toContainText("Ran shell_read_only");
  await release("preparing");
  await expect(live.locator(".run-calls details[open]")).toContainText("Compare the entries");
  await release("thinking");
  await expect(live.locator(".assistant-content")).toHaveText("One result");
  const run = page.getByLabel("Assistant message").last().locator(".tool-run");
  await expect(run.locator(".run-line")).toHaveAttribute("aria-expanded", "false");
  await expect(run.locator(".run-line")).toContainText("Reasoning");
  await release("answer");
  await expect(live).toHaveCount(0);
  for (const reload of [false, true]) {
    if (reload) await page.reload();
    await run.locator(".run-line").click();
    await expect(run.locator(".run-calls > .tool-call + details")).toHaveCount(1);
    await run.locator("summary").filter({ hasText: "Reasoning" }).click();
    await expect(run.getByText("Compare the entries in order.")).toBeVisible();
    await expect(run).not.toContainText("opaque-signature");
  }
});

test("keeps details opened during reasoning in view through the answer", async ({ page }) => {
  const gate = randomUUID();
  const release = (part: string) => writeFile(join(process.env.SWAGE_E2E_INVOCATION_DIR!, `${part}-${gate}`), "release");
  await send(page, `stream reasoning ${gate} after a tool`);
  for (const part of ["more-arguments", "folded-arguments", "arguments", "preparing"]) await release(part);
  const run = page.locator(".tool-run");
  await expect(run.locator("details[open]")).toContainText("Compare the entries");
  await run.locator(".tool-header").click();
  await expect(run.locator(".detail")).toBeVisible();
  await release("thinking");
  await expect(page.locator(".assistant.streaming .assistant-content")).toHaveText("One result");
  await expect(run.locator(".detail")).toBeVisible();
  await release("answer");
  await expect(page.locator(".assistant.streaming")).toHaveCount(0);
  await expect(run.locator(".detail")).toBeVisible();
});

test("says a change of permissions stopped the reply, including after reload", async ({ page }) => {
  const gate = randomUUID();
  await send(page, `stream reasoning ${gate}`, async () => {
    await page.getByLabel("Permissions").selectOption("takes_what_it_needs");
  });
  await expect(page.locator(".assistant.streaming .preparation")).toBeVisible();
  await page.getByLabel("Permissions").selectOption("workspace");
  const explanation = page.getByText("Stopped because this conversation's permissions were changed.", { exact: true });
  await expect(explanation).toBeVisible();
  await page.reload();
  await expect(explanation).toBeVisible();
});

test("draws a reply's text and tool calls where each arrived, and the same once settled and reloaded", async ({ page }) => {
  const gateId = randomUUID();
  const gateFile = join(process.env.SWAGE_E2E_INVOCATION_DIR!, `narrate-${gateId}`);
  // Record from before the message is sent, so no drawing precedes the record.
  let watchFromSending: ReplyWatch | undefined;
  await send(page, `narrate 300ms between calls gate ${gateId}`, async () => {
    watchFromSending = await startWatchingReply(page, { newReply: true });
  });

  const seen = await watchFromSending!(async (drawn) => {
    if (drawn.length === 4) await writeFile(gateFile, "release");
  });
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
  const channel = page.getByRole("region", { name: "Session", exact: true });
  const messages = channel.getByRole("region", { name: "Conversation messages" });
  await expect(channel.getByRole("heading", { name: opening, exact: true })).toBeVisible();
  await expect(sessionRow(page, opening)).toHaveAttribute("aria-current", "true");
  await expect.poll(() => messages.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight)).toBeLessThan(50);
  await messages.hover();
  await page.mouse.wheel(0, -1600);
  await expect.poll(() => messages.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight)).toBeGreaterThan(100);
  await sendNewConversation(page, "Follow this send");
  await expect.poll(() => messages.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight)).toBeLessThan(50);

  await page.setViewportSize({ width: 390, height: 760 });
  await page.getByRole("textbox", { name: "Message", exact: true }).fill("approve a tool");
  await page.getByRole("button", { name: "Send", exact: true }).click();
  const approval = page.getByRole("dialog", { name: "Your answer is needed" });
  await expect(approval.getByRole("button", { name: "Allow", exact: true })).toBeInViewport();
  await expect(messages.getByText("Waiting for your answer", { exact: true })).toHaveAttribute("aria-live", "polite");
  await showSurfaces(page).click();
  await expect(approval.getByRole("button", { name: "Allow", exact: true })).toBeInViewport();
  await approval.getByRole("button", { name: "Allow", exact: true }).click();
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
  // Every provider's section starts closed, and opening one reads its listing.
  const opened = page.waitForResponse((response) =>
    /\/api\/settings\/providers\/[^/]+\/models/.test(new URL(response.url()).pathname));
  await page.getByRole("button", { name: /^Provider .+ — expand$/ }).click();
  await opened;
  const models = page.locator(".model-id");
  await expect(models.filter({ hasText: /^preferred-model$/ })).toBeVisible();
  await expect(models.filter({ hasText: /^claude-opus-4-6$/ })).toBeVisible();

  // The list filters locally as the search term changes.
  const search = page.getByRole("searchbox", { name: /Search .+'s models/ });
  const readsBeforeTyping = listingReads.length;
  await search.focus();
  await search.pressSequentially("preferred");
  await expect(models.filter({ hasText: /^preferred-model$/ })).toBeVisible();
  await expect(models.filter({ hasText: /^claude-opus-4-6$/ })).toHaveCount(0);
  await search.fill("");
  await expect(models.filter({ hasText: /^claude-opus-4-6$/ })).toBeVisible();
  expect(listingReads.slice(readsBeforeTyping)).toEqual([]);
  expect(listingReads.filter((url) => new URL(url).searchParams.has("q"))).toEqual([]);
});

test("resolves default theme tokens before runtime theme application", async ({ page }) => {
  await page.addInitScript(() => {
    const add = DOMTokenList.prototype.add;
    DOMTokenList.prototype.add = function (...tokens: string[]) {
      return add.apply(this, tokens.filter((token) => !token.startsWith("theme-")));
    };
  });

  await page.goto("/");
  await expect(page.locator("body")).not.toHaveClass(/theme-(light|dark)/);
  await expect.poll(() => page.evaluate(() => {
    const styles = getComputedStyle(document.body);
    return {
      ink: styles.getPropertyValue("--ink").trim(),
      ground: styles.getPropertyValue("--ground").trim(),
    };
  })).toEqual({ ink: "#e9ecf1", ground: "#0d0f12" });
});

test("renders an early streamed response before the delayed remainder", async ({ page }) => {
  await send(page, "stream this turn");
  const assistant = page.getByLabel("Assistant message");
  await expect(assistant).toContainText("Streamed ");
  await expect(assistant).not.toContainText("response reached the browser.");
  await expect(assistant).toContainText("Streamed response reached the browser.");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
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

test("follow-ups keep the same branch and its creation label across reload", async ({ page }) => {
  await send(page, "Choose a name for my cat");
  const branchHere = page.getByLabel("Assistant message").getByRole("button", { name: "Branch from this message" });
  await expect(branchHere).toBeEnabled();
  const main = await (await page.request.get(`/api${new URL(page.url()).pathname}`)).json();
  const originalTurn = main.messages.find((message: { role: string }) => message.role === "assistant").turn_id;
  await branchHere.click();
  const threads = page.getByRole("combobox", { name: "Active thread" });
  await expect(threads).not.toHaveValue("");
  const branch = await threads.inputValue();
  const options = threads.getByRole("option");
  await expect(options).toHaveCount(2);
  const labels = await options.allTextContents();

  await sendNewConversation(page, "Consider short names");
  await page.clock.setSystemTime(new Date(Date.now() + 12 * 60_000));
  await sendNewConversation(page, "Try a second choice");
  await expect(threads).toHaveValue(branch);
  await expect(options).toHaveText(labels);

  await page.reload();
  await expect(threads).toHaveValue(branch);
  await expect(options).toHaveText(labels);
  await expect(page.getByLabel("Your message")).toHaveText([
    /Choose a name for my cat/, /Consider short names/, /Try a second choice/,
  ]);
  const report = page.waitForResponse(response =>
    new URL(response.url()).pathname === `/api/turns/${originalTurn}/context`);
  await page.getByLabel("Assistant message").first().getByRole("button", { name: "Turn context" }).click();
  expect((await report).ok()).toBe(true);
  const inspector = page.getByRole("complementary", { name: "Turn context" });
  await expect(inspector.getByRole("heading", { name: "Context for the original turn" })).toBeVisible();
  await expect(inspector).toContainText("request total");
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
  const branch = threads.getByRole("option", { name: /Branch 1 from/ });
  await expect(branch).toHaveCount(1);
  await threads.selectOption(await branch.getAttribute("value") ?? "");
  await expect(page.getByText("No messages yet", { exact: true })).toBeVisible();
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
  // The page looks in the conversation's record before it says so.
  const request = page.getByLabel("Waiting message").filter({ hasText: edited });
  await expect(request).toContainText("This message did not arrive: Swage has no record of it.");
  const error = page.getByRole("alert").filter({ hasText: "Full error" });
  await error.getByText("Full error", { exact: true }).click();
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
  test.slow();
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
    data: { graph: { ...graph, hooks: [...(graph.hooks ?? []), { point: "message_inbound", plugin, mode: "rewrite" }] }, replaces: active },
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

  // The provider rejects this prompt with a terminal error, which offers another try.
  const failed = `${original}: failed batch second`;
  await sendRewritten(failed);
  const failures = page.getByRole("alert");
  const retry = page.getByRole("button", { name: "Try again", exact: true });
  await expect(failures).toHaveCount(1);
  await expect(retry).toHaveCount(1);
  await expect(retry).toBeEnabled();
  await retry.click();
  await expect(failures).toHaveCount(2);
  await expect(retry).toHaveCount(1);
  await expect(retry).toBeEnabled();
  expect(await recordedPrompt(failed)).toEqual([`${failed} [rewritten]`, `${failed} [rewritten]`]);
  await page.reload();
  await expect(failures).toHaveCount(2);
  await expect(retry).toHaveCount(1);
  await expect(retry).toBeEnabled();
  await retry.click();
  await expect(failures).toHaveCount(3);
  await expect(retry).toHaveCount(1);
  await expect(retry).toBeEnabled();
  expect(await recordedPrompt(failed)).toEqual(Array(3).fill(`${failed} [rewritten]`));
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
    await page.getByRole("region", { name: "Memory", exact: true })
      .getByRole("link", { name: "render code and links", exact: true }).click();
    await expect(page).toHaveURL(new RegExp(`/${conversation}\\?branch=main#message-0$`));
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
  await page.getByRole("button", { name: "Stop", exact: true }).click();
  await expect(page.getByText("Stopped before the reply was finished.")).toBeVisible();
  await expect(page.getByText("Writing a reply", { exact: true })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await page.waitForTimeout(8_100);
  await expect(page.locator("body")).not.toContainText(
    "This tail must never render.",
  );
  await page.reload();
  await expect(page.getByText("Stopped before the reply was finished.")).toBeVisible();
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
  await expect(reply).toContainText("Stopped before the reply was finished.");
  await expect(page.getByText("Stopping the reply", { exact: true })).toHaveCount(0);
  await page.reload();
  await expect(reply).toContainText("Stopped before the reply was finished.");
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
    await expect(firstPage.getByRole("textbox", { name: "Message" })).toBeVisible();
    await expect(secondPage.getByRole("textbox", { name: "Message" })).toBeVisible();
    await access(join(first.root, "state"));
    await access(join(second.root, "state"));

    await listConcurrentSuite();
    await access(join(first.root, "state"));
    await access(join(second.root, "state"));

    await first.stop();
    await waitForHealth(second.baseUrl);
    await access(join(second.root, "state"));
    await secondPage.reload();
    await expect(secondPage.getByRole("textbox", { name: "Message" })).toBeVisible();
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
  await place(page, "Sessions").click();
  await expect(page).toHaveURL(branchAddress);
  await expect(threads).toHaveValue(branchId);
  await page.reload();
  await expect(request).toBeVisible();
  await expect(threads).toHaveValue(branchId);
  await expect(request).not.toContainText("Controlled provider failure");

  // Chosen by hand, the main thread is named in the address, so a reload
  // stays on it though the branch is where something last happened.
  await threads.selectOption({ label: "Main thread" });
  await expect(page).toHaveURL(`${mainAddress}?branch=main`);
  await expect(request).toContainText("Controlled provider failure");
  await page.reload();
  await expect(threads).toHaveValue("");
  await expect(request).toContainText("Controlled provider failure");

  // An address that names no thread opens where something last happened.
  await page.goto(mainAddress);
  await expect(threads).toHaveValue(branchId);
  await expect(page).toHaveURL(branchAddress);
  await expect(request).not.toContainText("Controlled provider failure");
});

test("keeps the selected thread in surface addresses", async ({ page, context }) => {
  test.slow();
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
  await showSurfaces(page).click();
  const surfaces = page.getByRole("complementary", { name: "Surfaces" });

  async function createSurface(title: string): Promise<string> {
    const add = surfaces.getByRole("button", { name: "New", exact: true });
    if (await add.isVisible()) await add.click();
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
  await expect(page).toHaveURL(second.replace(branchQuery, "?branch=main"));
  await expect(page.getByLabel("Assistant message")).toBeVisible();
  await threads.selectOption(branchId);
  await expect(page).toHaveURL(second);
  await page.reload();
  await expect(page.getByRole("heading", { name: "Branch draft", exact: true })).toBeVisible();
  await expect(threads).toHaveValue(branchId);
  await expect(page.getByLabel("Assistant message")).toHaveCount(0);

  await surfaces.getByRole("button", { name: "Hide surfaces", exact: true }).click();
  await expect(surfaces).toBeHidden();
  await expect(page).toHaveURL(conversationAddress + branchQuery);
  await expect(threads).toHaveValue(branchId);
  await threads.selectOption({ label: "Main thread" });
  await expect(page).toHaveURL(`${conversationAddress}?branch=main`);
  await expect(surfaces).toBeHidden();
  await expect(page.getByLabel("Assistant message")).toBeVisible();
  await threads.selectOption(branchId);
  await expect(page).toHaveURL(conversationAddress + branchQuery);
  await expect(surfaces).toBeHidden();
  await showSurfaces(page).click();
  await surfaces.getByRole("button", { name: "Branch draft", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Branch draft", exact: true })).toBeVisible();
  await expect(page).toHaveURL(second);
  await page.reload();
  await expect(page.getByRole("heading", { name: "Branch draft", exact: true })).toBeVisible();
  await expect(threads).toHaveValue(branchId);
  await surfaces.getByRole("button", { name: "Library", exact: true }).click();
  await page.getByRole("button", { name: "Close library" }).click();
  await expect(page).toHaveURL(conversationAddress + branchQuery);
  await expect(threads).toHaveValue(branchId);

  await threads.selectOption({ label: "Main thread" });
  await expect(surfaces).toBeVisible();
  await surfaces.getByRole("button", { name: "Branch notes", exact: true }).click();
  await expect(page).toHaveURL(first.replace(branchQuery, "?branch=main"));
  await page.goBack();
  await expect(page).toHaveURL(`${conversationAddress}?branch=main`);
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
  await expect(page.getByText("Stopped before the reply was finished.")).toBeVisible();
  await threads.selectOption({ label: "Main thread" });
  await expect(branchPage.getByText("Stopped before the reply was finished.")).toBeVisible();
  await threads.selectOption(branch);
  await expect(branchPage.getByRole("button", { name: "Abandon branch" })).toBeVisible();
  await expect(branchPage.getByLabel("Assistant message")).toHaveCount(0);
  await expect(branchPage.getByRole("button", { name: "Send", exact: true })).toBeVisible();
});

test("interrupt sends first once even when the connection drops before acknowledgement", async ({ page }) => {
  const first = `Inspect the directory ${randomUUID()}`;
  const earlier = `Separate assignment ${randomUUID()}`;
  const urgent = `Change direction ${randomUUID()}`;
  const reconnect = await holdReconnect(page, (socket, gateway) => {
    gateway.onMessage((message) => {
      const event = JSON.parse(String(message));
      if (event.type === "message_queued" && event.queued.content === urgent) {
        void socket.close({ code: 4000 });
      } else {
        socket.send(message);
      }
    });
  });
  await send(page, first);
  const composer = page.getByRole("textbox", { name: "Message", exact: true });
  await expect.poll(async () => (await providerRequests()).some(r => r.prompt === first)).toBe(true);
  await composer.fill(earlier);
  await page.getByRole("button", { name: "Queue", exact: true }).click();
  await expect(page.getByLabel("Queued message")).toContainText(earlier);
  await composer.fill(urgent);
  await expect(page.getByRole("button", { name: "Interrupt and send" })).toBeEnabled();
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeEnabled();
  await composer.press("Alt+Shift+Enter");
  await reconnect();
  await expect(page.getByText("Separate assignment complete.", { exact: true })).toBeVisible();
  await expect(page.getByLabel("Waiting message")).toHaveCount(0);
  await page.reload();
  const inputs = page.getByLabel("Your message");
  await expect(inputs).toHaveCount(3);
  await expect(inputs.nth(1)).toContainText(urgent);
  await expect(inputs.nth(2)).toContainText(earlier);
  // The provider groups consecutive user inputs when Stop left no reply.
  const requests = (await providerRequests()).filter(r => JSON.stringify(r.messages).includes(first));
  expect(requests).toHaveLength(3);
  expect(requests[0].prompt).toEqual(first);
  expect(String(requests[1].prompt).split(urgent)).toHaveLength(2);
  expect(JSON.stringify(requests[1].messages)).not.toContain(earlier);
  expect(requests[2].prompt).toEqual(earlier);
});

test("interrupt sends allow as a new request and cancels the pending call", async ({ page }) => {
  await send(page, "partial then approval");
  const approval = page.getByRole("dialog", { name: "Your answer is needed" });
  await expect(approval).toBeVisible();
  await page.getByRole("textbox", { name: "Message", exact: true }).fill("allow");
  await page.getByRole("button", { name: "Interrupt and send" }).click();
  await expect(approval).toBeHidden();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  const reply = page.getByLabel("Assistant message").filter({ hasText: "Partial response before approval." });
  await expandToolCalls(reply);
  await expect(reply.locator(".tool-call.stopped")).toContainText("Stopped");
  expect((await providerRequests()).at(-1)?.prompt).toEqual("allow");
  await expect(page.getByLabel("Your message").last()).toContainText("allow");
});

test("interrupt arriving after normal completion gives back the draft and leaves the next turn running", async ({ page }) => {
  const first = randomUUID();
  const next = randomUUID();
  const later = `Inspect the directory ${next}`;
  const urgent = `Check this picture ${randomUUID()}`;
  let deliver: (() => void) | undefined;
  await page.routeWebSocket(isConversationSocket, (socket) => {
    const gateway = socket.connectToServer();
    socket.onMessage((message) => {
      const event = JSON.parse(String(message));
      if (event.type === "send_message" && event.content === urgent && !deliver) {
        deliver = () => gateway.send(message);
      } else gateway.send(message);
    });
  });
  await send(page, `Inspect the directory ${first}`);
  const composer = page.getByRole("textbox", { name: "Message", exact: true });
  await expect(page.getByRole("button", { name: "Steer", exact: true })).toBeVisible();
  await composer.fill(later);
  await page.getByRole("button", { name: "Queue", exact: true }).click();
  await expect(page.getByLabel("Queued message")).toContainText(later);
  await composer.fill(urgent);
  await attachPicture(page);
  await page.getByRole("button", { name: "Interrupt and send" }).click();
  await expect.poll(() => Boolean(deliver)).toBe(true);
  await writeFile(join(process.env.SWAGE_E2E_INVOCATION_DIR!, `inspect-${first}`), "");
  await expect.poll(async () => (await providerRequests()).some(r => r.prompt === later)).toBe(true);
  deliver!();
  await expect(composer).toHaveValue(urgent);
  await expect(page.getByRole("list", { name: "Attachments" }).getByRole("listitem")).toHaveCount(1);
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeEnabled();
  await writeFile(join(process.env.SWAGE_E2E_INVOCATION_DIR!, `inspect-${next}`), "");
  await expect(page.getByText("Inspection complete.", { exact: true })).toHaveCount(2);
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect(page.getByLabel("Your message").filter({ hasText: urgent })).toHaveCount(1);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  const sent = (await providerRequests()).filter(r => JSON.stringify(r.prompt).includes(urgent));
  expect(sent).toHaveLength(1);
  expect(JSON.stringify(sent[0].prompt)).toContain(PICTURE.toString("base64"));
});

test("steers the running turn and queues another assignment with either saved default", async ({ page }) => {
  for (const choice of ["Queue", "Steer"]) {
    await page.goto("/settings/messages");
    const setting = page.getByRole("region", { name: "Sending messages" })
      .getByRole("button", { name: choice, exact: true });
    await setting.click();
    await expect(page.getByText(/^Saved\. Your choice/)).toBeVisible();
    await page.reload();
    await expect(setting).toHaveAttribute("aria-pressed", "true");

    const id = randomUUID();
    const opening = `Inspect the directory ${id}`;
    const correction = `Include hidden files ${id}`;
    const other = `Separate assignment ${id}`;
    await send(page, opening);
    const composer = page.getByRole("textbox", { name: "Message", exact: true });
    const main = page.locator('button[aria-keyshortcuts="Enter"]');
    await expect(main).toHaveText(choice);
    await expect(page.locator('button[aria-keyshortcuts="Alt+Enter"]')).toHaveText(choice === "Steer" ? "Queue" : "Steer");
    await composer.fill(other);
    await composer.press(choice === "Queue" ? "Enter" : "Alt+Enter");
    await expect(page.getByLabel("Queued message").filter({ hasText: other })).toBeVisible();
    await page.reload();
    await expect(main).toHaveText(choice);
    await expect(page.locator('button[aria-keyshortcuts="Alt+Enter"]')).toHaveText(choice === "Steer" ? "Queue" : "Steer");
    await composer.fill(correction);
    await composer.press(choice === "Steer" ? "Enter" : "Alt+Enter");
    await expect(page.getByLabel("Queued message").filter({ hasText: correction })).toBeVisible();
    await writeFile(join(process.env.SWAGE_E2E_INVOCATION_DIR!, `inspect-${id}`), "");
    await expect(page.getByText("Separate assignment complete.", { exact: true })).toBeVisible();
    await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();

    const reads = (await providerRequests()).filter(r => JSON.stringify(r.messages).includes(id));
    expect(reads).toHaveLength(3);
    expect(JSON.stringify(reads[0].messages)).not.toContain(correction);
    for (const request of reads.slice(1)) {
      const sent = JSON.stringify(request.messages);
      expect(sent).toContain("tool_result");
      expect(sent.indexOf(correction)).toBeGreaterThan(sent.indexOf("tool_result"));
      expect(sent.split(correction)).toHaveLength(2);
    }
    expect(JSON.stringify(reads[1].messages)).not.toContain(other);
    expect(reads[2].prompt).toEqual(other);
    await page.reload();
    const inputs = page.getByLabel("Your message");
    await expect(inputs).toHaveCount(3);
    await expect(inputs.nth(0)).toContainText(opening);
    await expect(inputs.nth(0).getByRole("button", { name: /^Tool calls\./ })).toBeVisible();
    await expect(inputs.nth(1)).toContainText(correction);
    await expect(inputs.nth(2)).toContainText(other);

    if (choice !== "Steer") continue;
    // Edit the correction away, then branch again after the revised reply.
    // The first turn now has neither a correction nor a reply to carry its work.
    const revised = `Compare the file sizes ${id}`;
    await inputs.nth(1).getByRole("button", { name: "Edit message", exact: true }).click();
    const editor = page.getByRole("textbox", { name: "Edit message", exact: true });
    await editor.fill(revised);
    await editor.press("Enter");
    const threads = page.getByRole("combobox", { name: "Active thread" });
    await expect(threads).not.toHaveValue("");
    const edit = await threads.inputValue();
    await expect(inputs).toHaveCount(2);
    await expect(inputs.nth(1)).toContainText(revised);
    const reply = page.getByLabel("Assistant message");
    await expect(reply).toContainText("Inspection complete.");
    await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
    await reply.getByRole("button", { name: "Branch from this message" }).click();
    await expect(threads).not.toHaveValue(edit);
    await expect(threads).not.toHaveValue("");
    await page.reload();
    await expect(inputs).toHaveCount(2);
    await expect(inputs.first()).toContainText(opening);
    await expect(inputs.first().getByRole("button", { name: /^Tool calls\./ })).toBeVisible();
    await expect(inputs.last()).toContainText(revised);

    const followup = `What did you find ${id}?`;
    await sendNewConversation(page, followup);
    const next = (await providerRequests()).find(r => JSON.stringify(r.messages).includes(followup));
    expect(next).toBeDefined();
    const history = JSON.stringify(next!.messages);
    expect(history).toContain("inspect-files");
    expect(history).toContain("tool_result");
    expect(history).toContain(revised);
    expect(history).not.toContain(correction);
    expect(history).not.toContain(other);
  }
});

test("steers the running turn past a question without giving permission", async ({ page }) => {
  await send(page, "approve a tool");
  await expect(page.getByRole("dialog", { name: "Your answer is needed" })).toBeVisible();
  await page.getByRole("textbox", { name: "Message", exact: true }).fill("allow");
  await page.getByRole("button", { name: "Steer", exact: true }).click();
  await expect(page.getByText("Approval did not execute the tool.", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  const sent = JSON.stringify((await providerRequests()).at(-1)?.messages);
  expect(sent).toContain("tool_result");
  expect(sent.lastIndexOf('"allow"')).toBeGreaterThan(sent.indexOf("tool_result"));
  await page.reload();
  const inputs = page.getByLabel("Your message");
  await expect(inputs).toHaveCount(2);
  await expect(inputs.last().getByText("allow", { exact: true })).toBeVisible();
  await expect(page.getByText("Approval did not execute the tool.", { exact: true })).toBeVisible();
});

test("steers the running turn too late and gets one reply from the queue", async ({ page }) => {
  const correction = `Late correction ${randomUUID()}`;
  await send(page, "hold for the batch");
  await expect(page.getByLabel("Assistant message")).toContainText("Holding the current request.");
  await page.getByRole("textbox", { name: "Message", exact: true }).fill(correction);
  await page.getByRole("button", { name: "Steer", exact: true }).click();
  const message = page.getByLabel("Your message").filter({ hasText: correction });
  await expect(message).toContainText("Sent from the queue");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  expect((await providerRequests()).filter(r => r.prompt === correction)).toHaveLength(1);
  await page.reload();
  await expect(message).toHaveCount(1);
  await expect(message).toContainText("Sent from the queue");
  const replies = page.getByLabel("Assistant message");
  await expect(replies).toHaveCount(2);
  await replies.last().getByRole("button", { name: "Branch from this message" }).click();
  await expect(page.getByRole("combobox", { name: "Active thread" })).not.toHaveValue("");
  await page.reload();
  await expect(message).toContainText("Sent from the queue");
  await expect(replies).toHaveCount(2);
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
  await expect(mainReply).toContainText("Stopped before the reply was finished.");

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
  test.slow();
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
  await expect(retryRow).toContainText("not sent");
  await expect(clearRow).toContainText("not sent");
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
  await expect(page.getByText("Stopped before the reply was finished.")).toBeVisible();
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
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
});

test("keeps an accepted message sent across a disconnect before the first server event", async ({ page }) => {
  const prompt = "accepted before disconnect";
  let openingSocket: WebSocketRoute | undefined;
  const reconnect = await holdReconnect(page, (socket, gateway) => {
    openingSocket = gateway;
    // The page sends once the gateway says it holds the session. The request
    // reaches the gateway, but this connection loses every reply to it.
    gateway.onMessage((message) => {
      if (JSON.parse(String(message)).type === "attached") socket.send(message);
    });
  });
  await send(page, prompt);
  await expect.poll(async () => (await providerRequests()).some((request) => request.prompt === prompt)).toBe(true);
  await openingSocket!.close({ code: 4000 });
  await reconnect();
  await expect(page.getByRole("button", { name: "Try again", exact: true })).toHaveCount(0);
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
  // It is the person's message to send again, and no failed request: the
  // page speaks of the message, and offers nothing about a provider.
  const unsent = page.getByLabel("Waiting message");
  await expect(unsent).toContainText(prompt);
  await expect(unsent).toContainText("not sent");
  await expect(unsent).toContainText("This message did not arrive: Swage has no record of it.");
  await expect(page.getByText("The request failed")).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Provider settings" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  expect((await providerRequests()).filter((request) => request.prompt === prompt)).toHaveLength(0);

  await unsent.getByRole("button", { name: "Send again", exact: true }).click();
  await expect(page.getByLabel("Assistant message")).toContainText("Streamed response reached the browser.");
  await expect.poll(async () => (await providerRequests()).filter((request) => request.prompt === prompt)).toHaveLength(1);
});

test("keeps a follow-up the gateway never received in view as not sent", async ({ page }) => {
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
  await expect(waiting).toContainText("sending");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible({ timeout: 15_000 });
  await expect(waiting).toContainText(followUp);

  await firstSocket!.close({ code: 4000 });
  await reconnect();
  await expect(waiting).toContainText("not sent");
  await expect(waiting).toContainText(followUp);
  await expect(waiting).toContainText("This message did not arrive: Swage has no record of it.");
  const detail = await (await page.request.get(`/api${new URL(page.url()).pathname}`)).json();
  expect(detail.messages.map((message: { content: string }) => message.content)).not.toContain(followUp);
});

// ---- What a person has written, until it is sent ----

const PICTURE = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
  "base64",
);

async function attachPicture(page: Page): Promise<void> {
  await page.getByLabel("Attach images or files").setInputFiles({ name: "picture.png", mimeType: "image/png", buffer: PICTURE });
  await expect(page.getByRole("list", { name: "Attachments" }).getByText("picture.png")).toBeVisible();
}

/** The session this journey opened: another journey may have opened one with the same words. */
function latestSession(page: Page, opening: string): Locator {
  return sessionRow(page, opening).first();
}

/** An idle conversation, reloaded onto a connection that `route` decides. */
async function reopenOn(page: Page, route: (socket: WebSocketRoute) => void | Promise<void>): Promise<void> {
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await page.routeWebSocket(isConversationSocket, route);
  await page.reload();
  await expect(page.getByRole("textbox", { name: "Message", exact: true })).toBeEnabled();
}

test("keeps what is being written for its session, pictures included, across other pages and a reload", async ({ page }) => {
  await send(page, "a session with a draft");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  const composer = page.getByRole("textbox", { name: "Message", exact: true });
  const pictures = page.getByRole("list", { name: "Attachments" }).getByRole("listitem");
  await composer.fill("half a thought");
  await attachPicture(page);

  await place(page, "Settings").click();
  await place(page, "Sessions").click();
  await expect(composer).toHaveValue("half a thought");
  await expect(pictures).toHaveCount(1);

  // The session not yet started has a draft of its own.
  await page.getByRole("button", { name: "New session", exact: true }).click();
  await expect(composer).toHaveValue("");
  await expect(pictures).toHaveCount(0);
  await composer.fill("for a new session");
  await latestSession(page, "a session with a draft").click();
  await expect(composer).toHaveValue("half a thought");
  await expect(pictures).toHaveCount(1);

  await page.reload();
  await expect(composer).toHaveValue("half a thought");
  await expect(pictures).toHaveCount(1);
  await page.getByRole("button", { name: "New session", exact: true }).click();
  await expect(composer).toHaveValue("for a new session");

  // What the person clears stays cleared.
  await latestSession(page, "a session with a draft").click();
  await expect(composer).toHaveValue("half a thought");
  await composer.fill("");
  await place(page, "Settings").click();
  await place(page, "Sessions").click();
  await expect(composer).toHaveValue("");
  await page.reload();
  await expect(page.getByLabel("Your message").getByText("a session with a draft", { exact: true })).toBeVisible();
  await expect(composer).toHaveValue("");
  await expect(pictures).toHaveCount(1);
});

test("keeps what was being written on a branch that is abandoned from elsewhere", async ({ page }) => {
  await send(page, "a conversation to branch");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  const conversation = `/api${new URL(page.url()).pathname}`;
  const detail = await (await page.request.get(conversation)).json();
  const branch = await (await page.request.post(`${conversation}/branches`, {
    data: { thread_id: detail.root_thread_id, from_message_id: detail.messages[0].id },
  })).json();
  await page.reload();
  const threads = page.getByLabel("Active thread");
  await threads.selectOption(branch.child_thread_id);
  const composer = page.getByRole("textbox", { name: "Message", exact: true });
  const pictures = page.getByRole("list", { name: "Attachments" }).getByRole("listitem");
  await composer.fill("written on the branch");
  await attachPicture(page);

  // An agent, or the person in another tab, sets the branch aside.
  expect((await page.request.post(`/api/threads/${branch.child_thread_id}/abandon`)).ok()).toBe(true);
  await expect(page.getByText("This branch is closed to new messages.")).toBeVisible();
  await expect(page.getByText("Your draft is kept and moves with you.")).toBeVisible();
  await expect(composer).toHaveValue("written on the branch");
  await expect(pictures).toHaveCount(1);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeDisabled();

  await threads.selectOption({ label: "Main thread" });
  await expect(composer).toHaveValue("written on the branch");
  await expect(pictures).toHaveCount(1);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
});

test("says a message has not gone while it waits for its connection, and Stop takes it back", async ({ page }) => {
  const prompt = `sent before the connection ${randomUUID()}`;
  await send(page, "an idle conversation");
  await reopenOn(page, () => { /* the gateway never admits it */ });
  // No connection was made, so none dropped.
  await expect(page.getByText("Connecting to the gateway…")).toBeVisible();
  await expect(page.getByText("The connection to the gateway dropped.")).toHaveCount(0);

  const composer = page.getByRole("textbox", { name: "Message", exact: true });
  await composer.fill(prompt);
  await composer.press("Enter");
  const request = page.getByLabel("Your message").filter({ hasText: prompt });
  await expect(request).toContainText("not sent yet");
  await expect(request).toContainText("Not sent yet.");
  await expect(page.getByText("Preparing reply")).toHaveCount(0);
  // Only the reply to the session's first message: none is being drawn for this one.
  await expect(page.getByLabel("Assistant message")).toHaveCount(1);

  await page.getByRole("button", { name: "Stop", exact: true }).click();
  await expect(composer).toHaveValue(prompt);
  await expect(page.getByRole("alert").filter({ hasText: "Your message was not sent, because you pressed Stop." })).toBeVisible();
  await expect(request).toHaveCount(0);
});

test("gives back after a reload a message that had not gone, and sends nothing for it", async ({ page }) => {
  const prompt = `waiting at the reload ${randomUUID()}`;
  await send(page, "an idle conversation");
  await reopenOn(page, () => { /* the gateway never admits it */ });
  const composer = page.getByRole("textbox", { name: "Message", exact: true });
  await composer.fill(prompt);
  await composer.press("Enter");
  await expect(page.getByLabel("Your message").filter({ hasText: prompt })).toContainText("not sent yet");

  await page.reload();
  await expect(composer).toHaveValue(prompt);
  await expect(page.getByRole("alert").filter({
    hasText: "Your message was not sent. Swage has no record of it. Send it again.",
  })).toBeVisible();
  const detail = await (await page.request.get(`/api${new URL(page.url()).pathname}`)).json();
  expect(detail.messages.map((message: { content: string }) => message.content)).not.toContain(prompt);
  expect((await providerRequests()).filter((request) => request.prompt === prompt)).toHaveLength(0);
});

test("keeps a message sent while connecting in view when the person looks at another session and comes back", async ({ page }) => {
  const prompt = `sent while connecting ${randomUUID()}`;
  await send(page, "the other conversation");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await send(page, "the conversation that waits");
  const { promise: admitted, resolve: admit } = Promise.withResolvers<void>();
  page.once("close", () => admit());
  await reopenOn(page, async (socket) => {
    await admitted;
    if (!page.isClosed()) socket.connectToServer();
  });
  const composer = page.getByRole("textbox", { name: "Message", exact: true });
  await composer.fill(prompt);
  await composer.press("Enter");
  const request = page.getByLabel("Your message").filter({ hasText: prompt });
  await expect(request).toContainText("not sent yet");

  await latestSession(page, "the other conversation").click();
  await expect(page.getByLabel("Your message").getByText("the other conversation", { exact: true })).toBeVisible();
  await latestSession(page, "the conversation that waits").click();
  await expect(request).toContainText("not sent yet");

  admit();
  await expect(page.getByLabel("Assistant message").last()).toContainText("Streamed response reached the browser.");
  await expect(request).toHaveCount(1);
  await expect(request).not.toContainText("not sent yet");
  await expect.poll(async () => (await providerRequests()).filter((sent) => sent.prompt === prompt)).toHaveLength(1);
});

test("tells the person in another session of a message refused where they sent it", async ({ page }) => {
  const followUp = `a follow-up that is refused ${randomUUID()}`;
  const reason = "The chosen model is switched off in Settings.";
  await send(page, "the other conversation");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await send(page, "hold for the batch");
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeVisible();
  const { promise: left, resolve: leave } = Promise.withResolvers<void>();
  page.once("close", () => leave());
  // The gateway refuses the follow-up once the person has gone elsewhere.
  await page.routeWebSocket(isConversationSocket, (socket) => {
    const gateway = socket.connectToServer();
    socket.onMessage(async (message) => {
      const frame = JSON.parse(String(message));
      if (frame.type !== "send_message" || frame.content !== followUp) return gateway.send(message);
      await left;
      if (!page.isClosed()) {
        socket.send(JSON.stringify({ type: "message_refused", client_id: frame.client_id, code: "request_failed", message: reason }));
      }
    });
  });
  await page.reload();
  const composer = page.getByRole("textbox", { name: "Message", exact: true });
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeVisible();
  await composer.fill(followUp);
  await composer.press("Enter");
  await expect(page.getByLabel("Waiting message")).toContainText(followUp);

  await latestSession(page, "the other conversation").click();
  await expect(page.getByLabel("Your message").getByText("the other conversation", { exact: true })).toBeVisible();
  leave();
  const notice = page.getByRole("alert").filter({ hasText: "A message you sent in the session “hold for the batch” was not sent." });
  await expect(notice).toBeVisible();
  await notice.getByRole("button", { name: "Open session", exact: true }).click();
  await expect(composer).toHaveValue(followUp);
  await expect(page.getByRole("alert").filter({ hasText: reason })).toBeVisible();
  await expect(notice).toHaveCount(0);
});

test("still looks for a message lost with its connection when another is sent as the page reconnects", async ({ page }) => {
  const lost = `lost with the connection ${randomUUID()}`;
  const second = `written as the page comes back ${randomUUID()}`;
  const reconnect = await holdReconnect(page, (socket, gateway) => {
    socket.onMessage((message) => {
      const frame = JSON.parse(String(message));
      if (frame.type === "send_message" && frame.content === lost) void socket.close({ code: 4000 });
      else gateway.send(message);
    });
  });
  await send(page, "hold for the batch");
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeVisible();
  const composer = page.getByRole("textbox", { name: "Message", exact: true });
  await composer.fill(lost);
  await composer.press("Enter");
  await expect(page.getByText("Reconnecting")).toBeVisible();
  await composer.fill(second);
  await composer.press("Enter");
  const waiting = page.getByLabel("Waiting message");
  await expect(waiting.filter({ hasText: second })).toContainText("not sent yet");
  await reconnect();

  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible({ timeout: 20_000 });
  const unsent = waiting.filter({ hasText: lost });
  await expect(unsent).toContainText("not sent");
  await expect(unsent).toContainText("This message did not arrive: Swage has no record of it.");
  await expect(unsent.getByRole("button", { name: "Send again", exact: true })).toBeVisible();
  await expect(waiting.filter({ hasText: second })).toHaveCount(0);
  await expect.poll(async () => (await providerRequests()).some((request) =>
    JSON.stringify(request.prompt).includes(second))).toBe(true);
  expect((await providerRequests()).some((request) => JSON.stringify(request.prompt).includes(lost))).toBe(false);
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
  await expect(reply).toContainText("The reply is incomplete.");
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
        if (runningQueuedTurn && !disconnected && (event.type === "turn_complete" || event.type === "turn_failed")) {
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
      await expect(page.getByRole("button", { name: "Try again", exact: true })).toBeVisible();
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
  await sessionRow(page, "Which conversation stays in view?").click();
  await expect(page).toHaveURL(other);

  // The running conversation's socket stays open and delivers the ending off-screen.
  const reply = "The turn began. The off-screen turn finished.";
  await expect.poll(async () => {
    const detail = await (await page.request.get(`/api${running}`)).json();
    return detail.messages;
  }).toEqual(expect.arrayContaining([
    expect.objectContaining({ role: "assistant", content: reply, turn_state: "completed" }),
  ]));

  await sessionRow(page, "finish an off-screen turn").click();
  await expect(page).toHaveURL(running);
  const shown = page.getByLabel("Assistant message");
  await expect(shown).toHaveCount(1);
  await expect(shown).toContainText(reply);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
});

test("settles a reconnected turn while another conversation is open", async ({ page }) => {
  await send(page, "Which session stays in view during reconnect?");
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
  await sessionRow(page, "Which session stays in view during reconnect?").click();
  await expect(page).toHaveURL(other);
  await expect(page.getByLabel("Your message").getByText("Which session stays in view during reconnect?", { exact: true })).toBeVisible();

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

  await page.goBack();
  await expect(page).toHaveURL(running);
  const shown = page.getByLabel("Assistant message");
  await expect(shown).toHaveCount(1);
  await expect(shown).toContainText(reply);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
});

test("reports that a denied tool call did not run before and after reload", async ({ page }) => {
  await send(page, "approve a tool");
  const approval = page.getByRole("dialog", { name: "Your answer is needed" });
  await approval.getByRole("button", { name: "Don’t allow", exact: true }).click();
  const outcome = page.getByText("Approval denied. The call did not run.", { exact: true });
  await expandToolCalls(page);
  await expect(outcome).toBeVisible();
  await expect(page.getByText("Approval did not execute the tool.")).toBeVisible();
  await page.reload();
  await expandToolCalls(page);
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
    data: { graph: { ...graph, hooks: [...(graph.hooks ?? []), { point: "tool_call", plugin, mode: "rewrite" }] }, replaces: active },
  });
  await expect(revision).toBeOK();
  expect(await revision.json()).toMatchObject({ activation: "active" });

  await send(page, "approve a rewritten tool");
  const approval = page.getByRole("dialog", { name: "Your answer is needed" });
  await expect(approval).toContainText("printf approval-ok");
  await approval.getByRole("button", { name: "Allow", exact: true }).click();

  const card = page.locator(".tool-call");
  const argumentsUsed = card.getByText("Arguments sent for execution", { exact: true });
  const original = card.getByText("Original arguments (shell)", { exact: true });
  const checkCard = async () => {
    await expandToolCalls(page);
    await card.getByRole("button", { name: /shell.*printf approval-ok/ }).click();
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
  await approval.getByRole("button", { name: "Don’t allow", exact: true }).click();
  await expandToolCalls(page);
  await expect(card).toContainText("Approval denied. The call did not run.");
  await expect(argumentsUsed).toHaveCount(0);
});

test("clears a stopped approval and keeps the tool under its partial reply", async ({ page, context }) => {
  await send(page, "partial then approval");
  const approval = page.getByRole("dialog", { name: "Your answer is needed" });
  await expect(approval).toBeVisible();

  const other = await context.newPage();
  try {
    await other.goto(page.url());
    await other.getByRole("button", { name: "Stop", exact: true }).click();
    await expect(approval).toBeHidden();
    const reply = page.getByLabel("Assistant message").filter({ hasText: "Partial response before approval." });
    await expect(reply).toContainText("Stopped before the reply was finished.");
    await expandToolCalls(reply);
    await expect(reply.locator(".tool-call.stopped")).toContainText("Stopped");
    await expect(reply.locator(".problems, .error-icon")).toHaveCount(0);
    await reply.locator(".tool-header").click();
    await expect(reply).toContainText("tool call was cancelled when its turn was stopped");
    await expect(page.getByRole("textbox", { name: "Message" })).toBeVisible();
    await page.reload();
    await expect(reply).toContainText("Stopped before the reply was finished.");
    await expandToolCalls(reply);
    await expect(reply.locator(".tool-call.stopped")).toContainText("Stopped");
    await expect(reply.locator(".problems, .error-icon")).toHaveCount(0);
    await reply.locator(".tool-header").click();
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
  const approval = page.getByRole("dialog", { name: "Your answer is needed" });
  await expect(approval).toBeVisible();

  const other = await context.newPage();
  try {
    await other.goto(page.url());
    const stop = other.getByRole("button", { name: "Stop", exact: true });
    await expect(stop).toBeVisible();
    await openingSocket!.close({ code: 4000 });
    await stop.click();
    await expect(page.getByText("Stopped before a reply.")).toBeVisible();
    await expect(approval).toBeHidden();
  } finally {
    await other.close();
  }
});

test("offers one way to retry when the provider fails before sending a reply", async ({ page }) => {
  await send(page, "controlled provider failure");
  await expect(page.getByRole("alert")).toContainText("Controlled provider failure");
  await expect(page.getByRole("button", { name: "Try again", exact: true })).toHaveCount(1);
});

test("offers one way to retry on the recorded refusal account", async ({ page }) => {
  await send(page, "refuse this turn");
  await expect(page.getByRole("button", { name: "Send again", exact: true })).toBeEnabled();
  await expect(page.getByRole("button", { name: /^(?:Try again|Send again)$/ })).toHaveCount(1);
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

  const failures = page.getByRole("alert");
  const retry = page.getByRole("button", { name: "Try again", exact: true });
  await expect(failures).toHaveCount(1);
  await expect(retry).toHaveCount(1);
  await page.reload();
  await expect(failures).toHaveCount(1);
  await expect(retry).toHaveCount(1);
  await retry.click();
  await expect(page.getByLabel("Your message").last()).toHaveText(/failed batch first\s+failed batch second/);
  await expect(failures).toHaveCount(2);
  await expect(retry).toHaveCount(1);
  await expect(retry).toBeEnabled();
  expect((await providerRequests()).at(-1)?.prompt).toBe(inputs.join("\n\n"));
});

test("reports the waited child's incomplete reply live and after reload", async ({ page }) => {
  await send(page, "wait for an incomplete child");
  await expandToolCalls(page);
  await expect(page.getByText("The delegated agent's answer is incomplete.", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
  await page.reload();
  await expandToolCalls(page);
  await expect(page.getByText("The delegated agent's answer is incomplete.", { exact: true })).toBeVisible();
});

test("approves a pending tool call through the rendered UI", async ({ page }) => {
  await send(page, "approve a tool");
  const approval = page.getByRole("dialog", { name: "Your answer is needed" });
  await expect(approval).toContainText("shell");
  await approval.getByRole("button", { name: "Allow", exact: true }).click();
  await expect(page.getByLabel("Assistant message")).toContainText(
    "Approval completed through the gateway.",
  );
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeVisible();
});

test("clears effort after switching conversations before the following new-conversation send", async ({ page }) => {
  await page.goto("/");
  await sendNewConversation(page, effortJourneyPrompts[0], "high");
  await page.getByRole("button", { name: "New session", exact: true }).click();
  await sendNewConversation(page, effortJourneyPrompts[1], "high");

  await sessionRow(page, effortJourneyPrompts[0]).click();
  await expect(page.getByLabel("Your message").getByText(effortJourneyPrompts[0], { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "New session", exact: true }).click();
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
  const prompt = "controlled provider failure";
  await send(page, prompt);
  const error = page.getByRole("alert");
  await expect(error).toContainText("Controlled provider failure");
  await chooseTheme(page, "Dark");
  await expect(page.locator("body")).toHaveClass(/theme-dark/);
  await expect(error).toHaveCSS("border-left-color", "rgb(255, 93, 122)");

  await place(page, "Activity").click();
  // Other journeys leave failed sessions with the same prompt; this one is the latest.
  const failedBadge = page.getByRole("listitem").filter({ hasText: prompt }).getByText("Failed", { exact: true }).first();
  await expect(failedBadge).toBeVisible();
  await expect(failedBadge).toHaveCSS("background-color", "rgb(255, 93, 122)");
});

test("separates the cells of a multi-column table in a surface document module", async ({ page }, testInfo) => {
  await send(page, "plan the volunteer rota");
  await showSurfaces(page).click();
  await page.getByRole("textbox", { name: "New surface title" }).fill("Planning");
  await page.getByRole("textbox", { name: "New surface title" }).press("Enter");
  await page.getByRole("button", { name: "Add module" }).click();
  await page.getByRole("button", { name: "Edit", exact: true }).click();
  await page.getByRole("textbox", { name: "Module source, in Markdown" }).fill(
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
      // Check the visible gap between the glyphs in adjacent cells.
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
    page.getByRole("textbox", { name: /^Folder / }),
    page.getByRole("textbox", { name: /^Name / }),
    page.getByRole("checkbox", { name: "Agents may change files in it" }),
    page.getByRole("button", { name: "Attach folder", exact: true }),
  ]) {
    await expect(control).toBeInViewport({ ratio: 1 });
  }
  const rows = page.getByRole("listitem").filter({ hasText: /Folder [1-3]/ });
  await expect(rows).toHaveCount(3);
  for (const row of await rows.all()) {
    await expect(row.getByText(/Trusted\s*·\s*agents may only read/)).toBeInViewport({ ratio: 1 });
    await expect(row.getByRole("button", { name: "Stop trusting" })).toBeInViewport({ ratio: 1 });
    await expect(row.getByRole("button", { name: "Detach", exact: true })).toBeInViewport({ ratio: 1 });
  }
});

for (const width of [1280, 1600]) {
  test(`gives a long surface room, reachable controls and direct module navigation at ${width}x800`, async ({ page }, testInfo) => {
    // Create and edit seven modules through the UI before navigating each one.
    test.setTimeout(240_000);
    await page.setViewportSize({ width, height: 800 });
    await send(page, `plan Harbour at ${width}`);
    await showSurfaces(page).click();
    const pane = page.getByRole("complementary", { name: "Surfaces", exact: true });
    await pane.getByRole("textbox", { name: "New surface title" }).fill("Harbour");
    await pane.getByRole("textbox", { name: "New surface title" }).press("Enter");
    const articles = pane.locator("article.module");
    for (let index = 0; index < 7; index += 1) {
      await pane.getByRole("button", { name: "Add module", exact: true }).click();
      await expect(articles).toHaveCount(index + 1);
      const article = articles.nth(index);
      await article.getByRole("button", { name: "Edit", exact: true }).click();
      await article.getByRole("textbox", { name: "Module source, in Markdown" }).fill(
        `# Harbour ${index + 1}\n\n` + Array.from({ length: 12 }, (_, line) =>
          `Harbour planning detail ${line + 1}: keep the shared work in view.`,
        ).join("\n\n"),
      );
      await article.getByRole("button", { name: "Save", exact: true }).click();
      await expect(article.getByRole("textbox")).toHaveCount(0);
    }
    await articles.first().getByRole("button", { name: "Add note", exact: true }).click();
    await pane.getByRole("textbox", { name: "Note on this module" }).fill(
      "Check the harbour entrance before allocating the next shift. ".repeat(8),
    );
    await pane.getByRole("button", { name: "Save note", exact: true }).click();
    await expect(articles.first().getByRole("button", { name: "Remove", exact: true })).toBeVisible();

    // Saving through the form also offers the entry when the next surface is made.
    await pane.getByRole("button", { name: "Save to library", exact: true }).click();
    await pane.getByRole("textbox", { name: "Library description", exact: true }).fill("Harbour planning modules");
    await pane.getByRole("form", { name: "Save to the library" }).getByRole("button", { name: "Save", exact: true }).click();
    await pane.getByRole("button", { name: "New", exact: true }).click();
    await expect(pane.getByRole("combobox", { name: "From the library" })).toBeVisible();

    const surface = pane.getByRole("region", { name: "Surface", exact: true });
    await surface.evaluate((element) => { element.scrollTop = 0; });
    await page.screenshot({ path: testInfo.outputPath("surface-controls.png") });
    const edges = await pane.evaluate((element) => {
      const rect = element.getBoundingClientRect();
      return { left: rect.left, right: rect.right };
    });
    const controls = pane.locator('button, input:not([type="checkbox"]), select, textarea');
    const measurements = await controls.evaluateAll((elements) => elements.map((element) => {
      const rect = element.getBoundingClientRect();
      return {
        name: element.getAttribute("aria-label") ?? element.textContent?.trim() ?? element.tagName,
        left: rect.left,
        right: rect.right,
        width: rect.width,
        height: rect.height,
      };
    }));
    expect(measurements.length).toBeGreaterThan(30);
    for (const control of measurements) {
      // Large enough to hit with a pointer, and clear of the pane's edges.
      expect.soft(control.width, `${control.name}: width`).toBeGreaterThanOrEqual(24);
      expect.soft(control.height, `${control.name}: height`).toBeGreaterThanOrEqual(24);
      expect.soft(control.left - edges.left, `${control.name}: left inset`).toBeGreaterThanOrEqual(12);
      expect.soft(edges.right - control.right, `${control.name}: right inset`).toBeGreaterThanOrEqual(12);
    }
    // The surface keeps a column a paragraph reads well in, and the
    // conversation beside it keeps room to be read and written in.
    const moduleWidth = await articles.first().evaluate((element) => element.getBoundingClientRect().width);
    const composerWidth = await page.getByRole("textbox", { name: "Message", exact: true })
      .evaluate((element) => element.getBoundingClientRect().width);
    console.log(JSON.stringify({ viewport: width, moduleWidth, composerWidth }));
    expect.soft(moduleWidth, "module column").toBeGreaterThanOrEqual(480);
    expect.soft(composerWidth, "composer beside the surface").toBeGreaterThanOrEqual(320);
    const existing = pane.getByRole("navigation", { name: "This session's surfaces" }).getByRole("button", { name: "Harbour", exact: true });
    const title = pane.getByRole("textbox", { name: "New surface title" });
    const listBox = await existing.boundingBox();
    const titleBox = await title.boundingBox();
    expect.soft(listBox!.y + listBox!.height, "existing surfaces precede creation").toBeLessThanOrEqual(titleBox!.y);
    await pane.getByRole("form", { name: "New surface" }).getByRole("button", { name: "Cancel", exact: true }).click();

    await articles.first().getByRole("button", { name: "Remove", exact: true }).scrollIntoViewIfNeeded();
    await page.screenshot({ path: testInfo.outputPath("surface-module-actions.png") });
    await surface.evaluate((element) => { element.scrollTop = 0; });
    const navigation = pane.getByRole("navigation", { name: "Modules", exact: true });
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
    await surface.evaluate((element) => { element.scrollTop = 0; });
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
    await sendNewConversation(page, "Which model remains after removing the selected one?");
    const model = page.getByRole("combobox", { name: "Model", exact: true });
    await expect(model).toHaveValue("e2e-model");
    await page.getByRole("button", { name: "Settings", exact: true }).click();
    await page.getByRole("button", { name: "Provider e2e — expand" }).click();
    const configuredModels = page.locator(".model-row");
    const replacement = configuredModels.filter({ hasText: "preferred-model" });
    await replacement.getByRole("button", { name: "Make default", exact: true }).click();
    const saved = page.waitForResponse(async (response) => {
      if (response.request().method() !== "PUT" || !response.url().endsWith("/api/settings") || !response.ok()) return false;
      const settings = await response.json();
      return settings.default_model === "preferred-model" && !settings.models["e2e-model"];
    });
    await page.getByRole("button", { name: "Settings for e2e-model", exact: true }).click();
    await configuredModels.filter({ hasText: "e2e-model" }).getByRole("button", { name: "Remove", exact: true }).click();
    await saved;
    await place(page, "Sessions").click();
    // The composer requires an explicit replacement for the session’s model.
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
