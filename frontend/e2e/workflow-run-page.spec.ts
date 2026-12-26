import { expect, test, type APIRequestContext } from "@playwright/test";

import type { TopicResponse } from "../src/lib/protocol/TopicResponse";
import type { WorkflowRun } from "../src/lib/protocol/WorkflowRun";

async function startWorkflow(request: APIRequestContext, name: string, source: string) {
  const topicResponse = await request.post("/api/topics", { data: { name } });
  expect(topicResponse.ok()).toBe(true);
  const topic: TopicResponse = await topicResponse.json();
  const runResponse = await request.post(`/api/topics/${topic.id}/workflow-runs`, {
    data: { source, args: null },
  });
  expect(runResponse.ok()).toBe(true);
  const run: WorkflowRun = await runResponse.json();
  return run.id;
}

test("shows a newly opened decision while another worker is still running", async ({ page, request }) => {
  const runId = await startWorkflow(request, "Decision alongside a worker", `
    const worker = agentStart("Keep this workflow worker pending");
    await awaitEvent({ kinds: ["review.ready"] });
    const decision = hold({ content: "Publish the preview?", verdicts: ["publish", "keep"] });
    return await Promise.all([worker.done, decision]);
  `);

  await page.goto(`/workflow-runs/${runId}`);
  const worker = page.getByText("Still working", { exact: true });
  await expect(worker).toBeVisible();

  const event = await request.post(`/api/workflow-runs/${runId}/events`, {
    data: { kind: "review.ready", payload: null },
  });
  expect(event.ok()).toBe(true);

  const decisions = page.getByRole("region", { name: "Decisions" });
  await expect(decisions.getByText("Publish the preview?")).toBeVisible();
  await expect(decisions.getByRole("button", { name: "keep" })).toBeVisible();
  await decisions.getByLabel("Note (optional)").fill("The preview is ready.");
  await decisions.getByRole("button", { name: "publish" }).click();
  await expect(decisions.getByText(/Answered publish by a person/)).toBeVisible();
  await expect(decisions.getByText("The preview is ready.")).toBeVisible();
  await expect(worker).toBeVisible();
  await expect(page.getByText("running", { exact: true })).toBeVisible();

  await page.getByRole("button", { name: "Cancel the run", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Ending", exact: true })).toBeVisible();
  await expect(decisions.getByText("The preview is ready.")).toBeVisible();
});

test("gives the worker's attempts room under their label on wide and narrow screens", async ({ page, request }) => {
  const runId = await startWorkflow(
    request,
    "Worker attempts layout",
    'return await agent("Render a worker card");',
  );
  await page.goto(`/workflow-runs/${runId}`);
  const label = page.getByText("Attempts", { exact: true });
  const firstAttempt = page.getByText(/attempt 1 — the first dispatch/i);

  for (const width of [1280, 600]) {
    await page.setViewportSize({ width, height: 900 });
    await expect(firstAttempt).toBeVisible();
    const labelBounds = await label.boundingBox();
    const attemptBounds = await firstAttempt.boundingBox();
    expect(labelBounds).not.toBeNull();
    expect(attemptBounds).not.toBeNull();
    expect(attemptBounds!.y).toBeGreaterThanOrEqual(labelBounds!.y + labelBounds!.height);
  }
});

test("answers a decision from the conversation card and sees the later ending", async ({ page }) => {
  const reads: string[] = [];
  page.on("request", request => {
    if (request.method() === "GET" && request.url().includes("/api/workflow-runs/")) reads.push(request.url());
  });
  await page.goto("/");
  await page.getByRole("textbox", { name: "Message", exact: true }).fill("Start a preview decision");
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect(page.getByText("The preview is waiting for your decision.")).toBeVisible();
  const card = page.getByRole("link").filter({ hasText: "Waiting for a decision" });
  await expect(card).toBeVisible();
  expect(reads.length).toBeGreaterThan(0);
  expect(reads.every(url => url.endsWith("/standing"))).toBe(true);
  const conversation = page.url();
  await card.click();
  const decisions = page.getByRole("region", { name: "Decisions" });
  await decisions.getByLabel("Note (optional)").fill("Ready for publication");
  await decisions.getByRole("button", { name: "publish" }).click();
  await expect(page.getByRole("heading", { name: "Ending", exact: true })).toBeVisible();
  await expect(decisions.getByText("Ready for publication")).toBeVisible();
  await page.goto(conversation);
  await expect(page.getByRole("link").filter({ hasText: "Finished" })).toBeVisible();
  await expect(page.getByLabel("Workflow message").filter({ hasText: "finished" })).toHaveCount(1);
  await expect(page.getByRole("link", { name: "Open run", exact: true })).toBeVisible();
});

test("stopping a waiting reply leaves its run going and offers to cancel it", async ({ page, request }) => {
  const { general } = await (await request.get("/api/topics")).json();
  await page.goto("/");
  await page.getByRole("textbox", { name: "Message", exact: true }).fill("Wait for the long review");
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect.poll(async () => {
    const { runs } = await (await request.get(`/api/topics/${general.id}/workflow-runs`)).json();
    return runs.some((run: WorkflowRun) => run.script_name === "long-review" && run.state === "running");
  }).toBe(true);
  await page.getByRole("button", { name: "Stop", exact: true }).click();
  const continuing = page.getByLabel("Workflow message").filter({ hasText: "still in progress" });
  await expect(continuing.getByText("Running")).toBeVisible();
  await continuing.getByRole("button", { name: "Cancel run" }).click();
  const ending = page.getByLabel("Workflow message").filter({ hasText: "was cancelled" });
  await expect(ending.getByRole("link", { name: "Open run" })).toBeVisible();
  await expect(continuing.getByRole("button", { name: "Cancel run" })).toHaveCount(0);
  await page.reload();
  await expect(continuing.getByText("Cancelled")).toBeVisible();
});

test("the standing counts a scripted question until the script takes the answer", async ({ page, request }) => {
  const runId = await startWorkflow(request, "Release decision", `
    await postEvent("decision.needed", { nonce: "release", content: "Ship today?", options: ["ship", "hold"] });
    for (;;) {
      const { payload } = await awaitEvent({ kinds: ["decision.answer"] });
      if (payload.nonce === "release" && ["ship", "hold"].includes(payload.verdict)
          && (payload.note === undefined || typeof payload.note === "string")) break;
    }
    return await wait({ timerMs: 600000 });
  `);
  const standing = async () => (await request.get(`/api/workflow-runs/${runId}/standing`)).json();
  await expect.poll(standing).toEqual({ state: "parked", open_decisions: 1 });
  const ignored = await request.post(`/api/workflow-runs/${runId}/events`, {
    data: { kind: "decision.answer", payload: { nonce: "release", verdict: "ship", note: null } },
  });
  expect(ignored.ok()).toBe(true);
  await expect.poll(async () => {
    const { journal } = await (await request.get(`/api/workflow-runs/${runId}`)).json();
    return journal.filter((entry: { kind: string }) => entry.kind === "await_event").length;
  }).toBe(2);
  await expect.poll(standing).toEqual({ state: "parked", open_decisions: 1 });
  await page.goto(`/workflow-runs/${runId}`);
  const decisions = page.getByRole("region", { name: "Decisions" });
  await expect(decisions.getByText("Ship today?")).toBeVisible();
  await decisions.getByLabel("Note (optional)").fill("After lunch");
  await decisions.getByRole("button", { name: "ship", exact: true }).click();
  await expect(decisions.getByText(/Answered ship by a person/)).toBeVisible();
  await expect(decisions.getByText("After lunch")).toBeVisible();
  await expect.poll(standing).toEqual({ state: "parked", open_decisions: 0 });
  await request.post(`/api/workflow-runs/${runId}/cancel`);
});

test("a later failure reaches the open conversation and its card", async ({ page, request }) => {
  await page.goto("/");
  await page.getByRole("textbox", { name: "Message", exact: true }).fill("Start a failing review");
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect(page.getByText("The review is under way.")).toBeVisible();
  const card = page.getByRole("link").filter({ hasText: "Workflow run" });
  await expect(card).toContainText("Waiting");
  const href = await card.getAttribute("href");
  expect(href).toMatch(/^\/workflow-runs\//);
  const event = await request.post(`/api${href}/events`, {
    data: { kind: "review.ready", payload: null },
  });
  expect(event.ok()).toBe(true);
  await expect(card).toContainText("Failed");
  const notice = page.getByLabel("Workflow message").filter({ hasText: "failed" });
  await expect(notice.getByRole("link", { name: "Open run" })).toHaveAttribute("href", href!);
  await expect(page.getByLabel("Your message", { exact: true })).toHaveCount(1);
});

test("answers two rounds of triage and reads the actions beside the findings after reload", async ({ page, request }) => {
  const runId = await startWorkflow(request, "Triage", `
    const content = {
      examined: "Read the saved answer",
      findings: [
        { severity: "minor", finding: "Unclear heading", evidence: "Two headings match" },
        { severity: "severe", finding: "Lost note", evidence: "The note disappeared" }
      ]
    };
    for (const [stage, action, verdict] of [["triage", "fix", "fix"], ["triage1", "accept-with-note", "land"]]) {
      const nonce = stage + "-test";
      await postEvent("decision.needed", { stage, nonce, content, options: ["land", "fix", "park"] });
      const { payload } = await awaitEvent({ kinds: ["decision.answer"] });
      const choice = payload.dispositions[0];
      if (payload.nonce !== nonce || payload.verdict !== verdict || choice.finding !== 1 ||
          choice.disposition !== action || (verdict === "land" && choice.note !== "No longer reproducible"))
        throw new Error("Wrong decision");
    }
    return "Triage complete";
  `);
  await page.goto(`/workflow-runs/${runId}`);
  const decisions = page.getByRole("region", { name: "Decisions" });
  const severe = decisions.getByLabel("Action for finding 2");
  const land = decisions.getByRole("button", { name: "land", exact: true });
  const fix = decisions.getByRole("button", { name: "fix", exact: true });
  await expect(decisions.getByText("The note disappeared", { exact: true })).toBeVisible();
  await expect(land).toBeDisabled();
  await expect(fix).toBeDisabled();
  await severe.selectOption("fix");
  await fix.click();
  await expect(decisions.getByRole("heading", { name: "triage1" })).toBeVisible();
  await expect(severe).toHaveValue("");
  await severe.selectOption("accept-with-note");
  await expect(land).toBeDisabled();
  await decisions.getByLabel("Note for finding 2").fill("No longer reproducible");
  await land.click();
  await expect(page.getByText("Triage complete", { exact: true })).toBeVisible();
  await page.reload();
  await expect(decisions.getByText("No longer reproducible")).toBeVisible();
  await expect(decisions.getByText("Fix", { exact: true })).toBeVisible();
  await expect(decisions.getByText("Accept with a note", { exact: true })).toBeVisible();
});
