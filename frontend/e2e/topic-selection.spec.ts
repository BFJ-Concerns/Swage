import { expect, test } from "@playwright/test";
import type { TopicResponse } from "../src/lib/protocol/TopicResponse";

test("keeps the session list and both topic pickers in view with a large catalogue", async ({ page, request }) => {
  const topics: TopicResponse[] = [];
  let sessionId: string | undefined;
  const message = "Which trail should we walk this weekend?";
  await page.setViewportSize({ width: 390, height: 844 });

  try {
    for (let i = 1; i <= 60; i++) {
      const response = await request.post("/api/topics", { data: { name: `Walking Club ${i}` } });
      await expect(response).toBeOK();
      topics.push(await response.json());
    }
    const topic = topics[58];
    await page.goto("/");
    const startTopic = page.getByRole("combobox", { name: "Topic", exact: true });
    await expect(startTopic).toBeInViewport({ ratio: 1 });
    await startTopic.selectOption({ label: topic.name });
    await page.getByRole("textbox", { name: "Message" }).fill(message);
    await page.getByRole("button", { name: "Send", exact: true }).click();
    await expect(page).toHaveURL(/\/conversations\/[^/]+$/);
    sessionId = new URL(page.url()).pathname.split("/").at(-1);
    await expect(page.getByLabel("Assistant message").getByText("Streamed response reached the browser.")).toBeVisible();
    await page.getByRole("button", { name: "Session list", exact: true }).click();

    const recent = page.getByRole("region", { name: "Sessions" });
    const row = recent.getByRole("list").getByRole("button").filter({ hasText: topic.name });
    await expect(row).toBeInViewport({ ratio: 1 });
    const filter = recent.getByRole("combobox", { name: "Show sessions from" });
    await expect(filter).toBeInViewport({ ratio: 1 });
    await expect(filter).toHaveValue("");
    await filter.selectOption({ label: topic.name });
    await expect(row).toBeVisible();
    await filter.selectOption({ label: topics[57].name });
    await expect(recent.getByText("No sessions in this topic yet.", { exact: true })).toBeVisible();
    await filter.selectOption({ label: "All topics" });
    await expect(row).toBeVisible();
  } finally {
    if (sessionId) await request.delete(`/api/conversations/${sessionId}`);
    for (const topic of topics.reverse()) await request.delete(`/api/topics/${topic.id}`);
  }
});

test("new chats inherit the installation agent and respect topic choices", async ({ page, request }) => {
  const agent = "starting-companion";
  const topicResult = await request.post("/api/topics", { data: { name: "Starting agent choice" } });
  await expect(topicResult).toBeOK();
  const topic: TopicResponse = await topicResult.json();
  try {
    await expect(await request.post("/api/operator/agent-definitions", { data: {
      id: agent, display_name: "Companion", description: "Helps with planning.", instructions: "Plan the work.",
    } })).toBeOK();
    await page.goto("/settings/agents");
    const setting = page.getByRole("combobox", { name: "Default agent for new chats" });
    await setting.selectOption(agent);
    await expect(setting).toBeEnabled();
    await page.goto("/");
    const picker = page.getByRole("combobox", { name: "Agent", exact: true });
    await expect(picker.locator("option:checked")).toHaveText("Companion");
    await picker.selectOption({ label: "Assistant" });
    await page.goto("/settings/topic/general/agents");
    await expect(setting.locator("option:checked")).toHaveText("Use installation default");
    expect(await setting.evaluate((select) => select.clientWidth)).toBeGreaterThan(150);
    await setting.selectOption({ label: "Assistant" });
    await expect(setting).toBeEnabled();
    await page.goto("/");
    await expect(picker.locator("option:checked")).toHaveText("Assistant");
    await page.goto("/settings/agents");
    await expect(setting).toHaveValue(agent);
    await page.goto(`/settings/topic/${topic.slug}/agents`);
    await setting.selectOption({ label: "Assistant" });
    await expect(setting).toBeEnabled();
    const create = () => request.post(`/api/topics/${topic.id}/sessions`, { data: {} });
    const overridden = await create();
    await expect(overridden).toBeOK();
    expect((await overridden.json()).agent_display_name).toBe("Assistant");
    await setting.selectOption({ label: "Use installation default" });
    await expect(setting).toBeEnabled();
    const inherited = await create();
    await expect(inherited).toBeOK();
    expect((await inherited.json()).agent_display_name).toBe("Companion");
    await expect(await request.delete(`/api/operator/agent-definitions/${agent}`)).toBeOK();
    const fallback = await create();
    await expect(fallback).toBeOK();
    expect((await fallback.json()).agent_display_name).toBe("Assistant");
  } finally {
    const { general } = await (await request.get("/api/topics")).json();
    await request.put("/api/agent-definitions/default", { data: { topic_id: general.id, agent_id: null } });
    await request.put("/api/agent-definitions/default", { data: { agent_id: null } });
    await request.delete(`/api/operator/agent-definitions/${agent}`);
    await request.delete(`/api/topics/${topic.id}`);
  }
});

test("browse, cancel, attach and relink a topic folder", async ({ page, request }) => {
  const { mkdir, rename, rm, writeFile } = await import("node:fs/promises");
  const { join } = await import("node:path");
  const { makeScratchDir } = await import("./scratch-root.mjs");
  const root = await makeScratchDir("topic-folder-");
  const original = join(root, "original");
  const moved = join(root, "moved");
  const response = await request.post("/api/topics", { data: { name: "Picker workspace" } });
  await expect(response).toBeOK();
  const topic: TopicResponse = await response.json();
  try {
    await mkdir(original);
    await writeFile(join(root, "notes.txt"), "a file");
    await page.goto(`/settings/topic/${topic.slug}/workspaces`);
    const form = page.locator("form").filter({ has: page.getByRole("heading", { name: "Attach a folder" }) });
    const input = form.locator("#workspace-path");
    await input.fill(root);
    const browse = form.getByRole("button", { name: "Browse folders…" });
    const dialog = page.getByRole("dialog", { name: "Choose a folder" });
    await browse.click();
    await dialog.getByRole("button", { name: "original", exact: true }).click();
    await expect(dialog.getByText("No subfolders.")).toBeVisible();
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect(input).toHaveValue(root);
    await browse.click();
    await dialog.getByRole("button", { name: "original", exact: true }).click();
    await expect(dialog.getByText(original, { exact: true })).toBeVisible();
    await dialog.getByRole("button", { name: "Choose this folder" }).click();
    await expect(input).toHaveValue(original);
    await form.getByRole("button", { name: "Attach the folder" }).click();
    await expect(page.getByRole("listitem").getByText(original, { exact: true })).toBeVisible();
    await rename(original, moved);
    await page.reload();
    const row = page.getByRole("listitem").filter({ hasText: original });
    await row.getByRole("button", { name: "Browse folders…" }).click();
    await expect(dialog.getByRole("alert")).toHaveText(`Could not open ${original}. Showing ${root} instead.`);
    await dialog.getByRole("button", { name: "moved", exact: true }).click();
    await expect(dialog.getByText(moved, { exact: true })).toBeVisible();
    await dialog.getByRole("button", { name: "Choose this folder" }).click();
    await row.getByRole("button", { name: "Use this path" }).click();
    await expect(page.getByRole("listitem").getByText(moved, { exact: true })).toBeVisible();
  } finally {
    await request.delete(`/api/topics/${topic.id}`);
    await rm(root, { recursive: true, force: true });
  }
});

// What an agent changes, it changes through the routes these requests call,
// so a change made here reaches the page as an agent's does.
test("shows a topic, a folder and a conversation's references and branches changed by another client in the pages already open", async ({ page, request }) => {
  const { rm } = await import("node:fs/promises");
  const { makeScratchDir } = await import("./scratch-root.mjs");
  const folder = await makeScratchDir("open-views-folder-");
  const name = "Atlas open views";
  let sessionId: string | undefined;
  let topicId: string | undefined;
  try {
    await page.goto("/");
    await page.getByRole("textbox", { name: "Message" }).fill("Keep these notes to hand.");
    await page.getByRole("button", { name: "Send", exact: true }).click();
    await expect(page).toHaveURL(/\/conversations\/[^/]+$/);
    sessionId = new URL(page.url()).pathname.split("/").at(-1);
    await expect(page.getByLabel("Assistant message").getByText("Streamed response reached the browser.")).toBeVisible();

    // The person attaches a file. Another client removes it and attaches one of its own.
    await page.getByLabel("Attach images or files").setInputFiles({ name: "agenda.txt", mimeType: "text/plain", buffer: Buffer.from("Budget first.") });
    const references = page.getByRole("list", { name: "Attachments" });
    await expect(references.getByText("agenda.txt")).toBeVisible();
    const listed = await request.get(`/api/sessions/${sessionId}/materials`);
    await expect(listed).toBeOK();
    const [agenda] = (await listed.json()).materials;
    await expect(await request.post(`/api/materials/${agenda.id}/archive`)).toBeOK();
    await expect(page.getByText("agenda.txt")).toHaveCount(0);
    await expect(await request.post("/api/materials", { data: {
      scope_kind: "session", session_id: sessionId, title: "minutes.txt",
      relative_path: "elsewhere/minutes.txt", mime_type: "text/plain", content_text: "Agreed.",
    } })).toBeOK();
    await expect(references.getByText("minutes.txt")).toBeVisible();

    // Another client branches the conversation: its thread switcher appears.
    const threads = page.getByRole("combobox", { name: "Active thread" });
    await expect(threads).toHaveCount(0);
    const conversation = await request.get(`/api/conversations/${sessionId}`);
    await expect(conversation).toBeOK();
    const { root_thread_id, messages } = await conversation.json();
    await expect(await request.post(`/api/conversations/${sessionId}/branches`, {
      data: { thread_id: root_thread_id, from_message_id: messages[0].id },
    })).toBeOK();
    await expect(threads.getByRole("option")).toHaveCount(2);

    // Another client makes a topic: the Sessions list's filter offers it.
    const made = await request.post("/api/topics", { data: { name } });
    await expect(made).toBeOK();
    const topic: TopicResponse = await made.json();
    topicId = topic.id;
    const filter = page.getByRole("region", { name: "Sessions" }).getByRole("combobox", { name: "Show sessions from" });
    await expect(filter.getByRole("option", { name })).toBeAttached();

    // Settings, opened afterwards with no reload, lists it, and its Folders
    // page shows a folder attached while the page is open.
    await page.getByRole("navigation", { name: "Places" }).getByRole("button", { name: "Settings" }).click();
    const index = page.getByRole("navigation", { name: "Settings pages" });
    await index.getByRole("link", { name, exact: true }).click();
    await page.getByRole("navigation", { name: "This topic’s settings" }).getByRole("button", { name: "Folders" }).click();
    await expect(page).toHaveURL(new RegExp(`/settings/topic/${topic.slug}/workspaces$`));
    await expect(page.getByRole("heading", { name: "Attach a folder" })).toBeVisible();
    await expect(await request.post(`/api/topics/${topic.id}/workspaces`, { data: { path: folder, permissions: ["read"] } })).toBeOK();
    await expect(page.getByRole("listitem").getByText(folder, { exact: true })).toBeVisible();

    // The topic deleted elsewhere leaves the index.
    await expect(await request.delete(`/api/topics/${topic.id}`)).toBeOK();
    topicId = undefined;
    await expect(index.getByRole("link", { name, exact: true })).toHaveCount(0);
  } finally {
    if (sessionId) await request.delete(`/api/conversations/${sessionId}`);
    if (topicId) await request.delete(`/api/topics/${topicId}`);
    await rm(folder, { recursive: true, force: true });
  }
});

test("a long deletion notice keeps the confirmation and every folder within reach", async ({ page, request }) => {
  await page.setViewportSize({ width: 375, height: 667 });
  const response = await request.post("/api/topics", { data: { name: "Garden reports" } });
  await expect(response).toBeOK();
  const topic: TopicResponse = await response.json();
  const url = `/api/topics/${topic.id}`;
  try {
    await page.goto(`/settings/topic/${topic.slug}/overview`);
    await page.getByRole("button", { name: "Delete topic…" }).click();
    // Give the real deletion a long list without running ten schedule scripts.
    await page.route(url, async (route) => {
      if (route.request().method() !== "DELETE") return route.continue();
      const response = await route.fetch();
      const answer = await response.json();
      for (let i = 1; i <= 10; i++) {
        answer.folders_kept.push({
          path: `/home/sam/.swage/scratch/topics/${topic.slug}/sessions/schedule-${i}`,
          because: "it may contain files from a schedule or earlier work",
        });
      }
      await route.fulfill({ response, json: answer });
    });
    await page.getByRole("button", { name: "Delete Garden reports" }).click();
    const notice = page.getByRole("status").filter({ hasText: "The topic was deleted." });
    const dismiss = notice.getByRole("button", { name: "Dismiss notice" });
    const confirmation = notice.getByText("The topic was deleted.", { exact: true });
    await expect(confirmation).toBeInViewport({ ratio: 1 });
    await expect(dismiss).toBeInViewport({ ratio: 1 });
    await confirmation.hover();
    await page.mouse.wheel(0, 3000);
    await expect(notice.getByText(/schedule-10/)).toBeInViewport({ ratio: 1 });
    await expect(dismiss).toBeInViewport({ ratio: 1 });
    await dismiss.click();
    await expect(notice).toHaveCount(0);
  } finally {
    await request.delete(url);
  }
});
