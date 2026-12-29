// Work that goes on without the person: what its page shows somebody who
// opens it part-way through.
import { randomUUID } from "node:crypto";
import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { expect, test, type APIRequestContext, type Page } from "@playwright/test";

import type { OperatorOverviewResponse } from "../src/lib/protocol/OperatorOverviewResponse";
import type { TopicResponse } from "../src/lib/protocol/TopicResponse";
import type { WorkflowRun } from "../src/lib/protocol/WorkflowRun";

const release = (part: string, gate: string) =>
  writeFile(join(process.env.SWAGE_E2E_INVOCATION_DIR!, `${part}-${gate}`), "release");

async function overview(request: APIRequestContext): Promise<OperatorOverviewResponse> {
  const response = await request.get("/api/operator/overview");
  expect(response.ok()).toBe(true);
  return response.json();
}

/** The session at work on the instructions that name `gate`, once it is. */
async function sessionAtWorkOn(request: APIRequestContext, gate: string, except?: string): Promise<string> {
  let found: string | undefined;
  await expect.poll(async () => {
    found = (await overview(request)).sessions.find((session) =>
      session.has_running_turn && session.id !== except && session.message_preview?.includes(gate))?.id;
    return found;
  }).toBeTruthy();
  return found!;
}

async function startRun(request: APIRequestContext, source: string, args: unknown = null): Promise<string> {
  const topicResponse = await request.post("/api/topics", { data: { name: `Background ${randomUUID()}` } });
  expect(topicResponse.ok()).toBe(true);
  const topic: TopicResponse = await topicResponse.json();
  const response = await request.post(`/api/topics/${topic.id}/workflow-runs`, { data: { source, args } });
  expect(response.ok()).toBe(true);
  return ((await response.json()) as WorkflowRun).id;
}

/**
 * Follows a turn that calls a tool, thinks and then answers, on the page of
 * the session it runs in, opened once the call is over and the thinking has
 * begun and before anything is written.
 */
async function followsTheWorkFromPartWay(page: Page, sessionId: string, gate: string): Promise<void> {
  for (const part of ["more-arguments", "folded-arguments", "arguments", "preparing"]) await release(part, gate);
  // The thinking is under way before anybody looks.
  await page.waitForTimeout(1_000);
  await page.goto(`/conversations/${sessionId}`);
  const live = page.locator(".assistant.streaming");
  const soFar = async () => {
    await expect(live.getByText("Compare the entries", { exact: true })).toBeVisible();
    await expect(live.getByText("shell_read_only").first()).toBeVisible();
    await expect(live.locator(".preparation")).toHaveCount(0);
  };
  await soFar();
  await page.reload();
  await soFar();
  await release("thinking", gate);
  await expect(live.locator(".assistant-content")).toHaveText("One result");
  await release("answer", gate);
  await expect(live).toHaveCount(0);
  const reply = page.getByLabel("Assistant message");
  await expect(reply).toHaveCount(1);
  await expect(reply.locator(".assistant-content")).toHaveText("One result matches.");
  await page.reload();
  await expect(reply).toHaveCount(1);
  await expect(reply.locator(".assistant-content")).toHaveText("One result matches.");
}

test("a workflow worker's page shows its work so far and as it happens", async ({ page, request }) => {
  const gate = randomUUID();
  await startRun(request, `return await agent("stream reasoning ${gate} after a tool");`);
  await followsTheWorkFromPartWay(page, await sessionAtWorkOn(request, gate), gate);
});

test("a scheduled run's page shows its work so far and as it happens", async ({ page, request }) => {
  const gate = randomUUID();
  const created = await request.post("/api/schedules", {
    data: {
      message: `stream reasoning ${gate} after a tool`,
      spec: { kind: "one_shot", at: "2099-01-01T00:00:00Z" },
      session: { policy: "fresh", agent_id: "gateway" },
    },
  });
  expect(created.ok(), await created.text()).toBe(true);
  const { id } = await created.json();
  expect((await request.post(`/api/schedules/${id}/trigger`)).ok()).toBe(true);
  await followsTheWorkFromPartWay(page, await sessionAtWorkOn(request, gate), gate);
});

test("a delegated agent's page shows its work so far and as it happens", async ({ page, request }) => {
  const gate = randomUUID();
  await page.goto("/");
  await page.getByRole("button", { name: "New session", exact: true }).click();
  await page.getByRole("textbox", { name: "Message" }).fill(`hand on: stream reasoning ${gate} after a tool`);
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect(page).toHaveURL(/\/conversations\//);
  const parent = new URL(page.url()).pathname.split("/").at(-1)!;
  await followsTheWorkFromPartWay(page, await sessionAtWorkOn(request, gate, parent), gate);
});

for (const switched of ["starter", "helper"] as const) {
  test(`a helper says a change to the ${switched}'s permissions stopped it`, async ({ page, request, context }) => {
    const gate = randomUUID();
    await page.goto("/");
    await page.getByLabel("Permissions").selectOption("takes_what_it_needs");
    await page.getByRole("textbox", { name: "Message" }).fill(`hand on: stream reasoning ${gate}`);
    await page.getByRole("button", { name: "Send", exact: true }).click();
    await expect(page).toHaveURL(/\/conversations\//);
    const parent = new URL(page.url()).pathname.split("/").at(-1)!;
    const helper = await context.newPage();
    await helper.goto(`/conversations/${await sessionAtWorkOn(request, gate, parent)}`);
    await expect(helper.locator(".assistant.streaming .preparation")).toBeVisible();
    if (switched === "helper") {
      await release("preparing", gate);
      await release("thinking", gate);
      await expect(helper.locator(".assistant.streaming .assistant-content")).toHaveText("One result");
    }
    const source = switched === "starter" ? page : helper;
    if (switched === "helper") {
      await source.getByLabel("Permissions").selectOption("takes_what_it_needs");
      await expect(source.getByLabel("Permissions")).toHaveValue("takes_what_it_needs");
    }
    await source.getByLabel("Permissions").selectOption("workspace");
    const explanation = helper.getByText(switched === "starter"
      ? "Stopped because permissions changed in a conversation that started this work."
      : "Stopped because this conversation's permissions were changed.", { exact: true });
    await expect(explanation).toBeVisible();
    await helper.reload();
    await expect(explanation).toBeVisible();
  });
}

test("the wait for a reply is timed from when it began, in every window", async ({ page, request, context }) => {
  const gate = randomUUID();
  // Its first reply is held back for as long as this test wants.
  await startRun(request, `return await agent("stream reasoning ${gate}");`);
  const sessionId = await sessionAtWorkOn(request, gate);
  const waited = async (view: Page) => {
    const words = await view.locator(".assistant.streaming .preparation").textContent();
    const [, minutes, seconds] = /Preparing reply… (\d+):(\d{2})/.exec(words ?? "")!;
    return Number(minutes) * 60 + Number(seconds);
  };
  await page.waitForTimeout(5_000);
  await page.goto(`/conversations/${sessionId}`);
  await expect(page.locator(".preparation")).toHaveText(/Preparing reply… \d+:\d{2}/);
  const first = await waited(page);
  expect(first).toBeGreaterThanOrEqual(5);

  await page.waitForTimeout(2_000);
  await page.reload();
  await expect(page.locator(".preparation")).toHaveText(/Preparing reply… \d+:\d{2}/);
  const second = await context.newPage();
  await second.goto(`/conversations/${sessionId}`);
  await expect(second.locator(".preparation")).toHaveText(/Preparing reply… \d+:\d{2}/);
  const [here, there] = await Promise.all([waited(page), waited(second)]);
  expect(here).toBeGreaterThanOrEqual(first + 2);
  expect(Math.abs(here - there)).toBeLessThanOrEqual(1);

  for (const part of ["preparing", "thinking", "answer"]) await release(part, gate);
  await expect(page.getByLabel("Assistant message").locator(".assistant-content")).toHaveText("One result matches.");
});

test("two runs of one workflow and their workers are told apart, and the one meant is cancelled", async ({ page, request }) => {
  const source = `return await agent("Keep this workflow worker pending: " + args.question, { label: "Synthesise findings" });`;
  const birds = await startRun(request, source, { question: "Which birds sing at night?" });
  const tides = await startRun(request, source, { question: "What moves the tides?" });
  await expect.poll(async () => (await overview(request)).sessions.filter((session) => session.has_running_turn
    && [birds, tides].includes(session.workflow_worker?.run_id ?? "")).length).toBe(2);

  await page.goto("/activity");
  const run = (question: string) => page.getByRole("listitem")
    .filter({ hasText: question })
    .filter({ has: page.getByRole("button", { name: "Cancel run" }) });
  for (const [question, id] of [["Which birds sing at night?", birds], ["What moves the tides?", tides]]) {
    await expect(run(question)).toHaveCount(1);
    await expect(run(question).locator(`a[href="/workflow-runs/${id}"]`)).toBeVisible();
    await expect(run(question).locator("time").first()).toBeVisible();
    await expect(run(question).getByRole("link", { name: "Synthesise findings" })).toHaveCount(1);
  }
  const text = await page.locator("main").innerText();
  expect(text.indexOf("Which birds")).toBeLessThan(text.indexOf("What moves"));

  await run("Which birds sing at night?").getByRole("button", { name: "Cancel run" }).click();
  await expect(run("Which birds sing at night?")).toHaveCount(0);
  await expect(run("What moves the tides?")).toHaveCount(1);
  expect((await request.post(`/api/workflow-runs/${tides}/cancel`)).ok()).toBe(true);
});
