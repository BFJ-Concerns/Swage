import { randomUUID } from "node:crypto";
import { expect, test } from "@playwright/test";
import type { TopicResponse } from "../src/lib/protocol/TopicResponse";
import type { WorkflowRun } from "../src/lib/protocol/WorkflowRun";

// Give both runs the same script and the same worker. The script opens the
// discussions and keeps the worker between turns until the person is done.
const source = `
  const editor = await session({ label: "editor" });
  await awaitEvent({ kinds: ["issue.start"] });
  await openBoard({ workers: [
    { worker_id: editor.workerId, address: "editor", responsibility: "Prepares the copy" }
  ] });
  await awaitEvent({ kinds: ["issue.publish"] });
  await openDiscussion({ title: "Print deadline", body: args.deadline, followers: ["editor"] });
  await openDiscussion({ title: "Cover artwork", body: args.cover, followers: ["operator"] });
  await awaitEvent({ kinds: ["issue.finish"] });
  await close(editor);
`;

test("a phone keeps team discussions, inbox deliveries and drafts with the right run", async ({ page, request }) => {
  await page.setViewportSize({ width: 360, height: 760 });
  const response = await request.post("/api/topics", { data: { name: `Newsroom ${randomUUID()}` } });
  expect(response.ok()).toBe(true);
  const topic: TopicResponse = await response.json();
  async function start(deadline: string, cover: string) {
    const result = await request.post(`/api/topics/${topic.id}/workflow-runs`, {
      data: { source, args: { deadline, cover } },
    });
    expect(result.ok()).toBe(true);
    const run: WorkflowRun = await result.json();
    return `/workflow-runs/${run.id}`;
  }
  async function signal(run: string, kind: string) {
    const result = await request.post(`/api${run}/events`, { data: { kind, payload: null } });
    expect(result.ok()).toBe(true);
  }

  const first = await start("Friday at noon", "Use the harbour photograph.");
  const second = await start("Monday at noon", "Use the bridge photograph.");
  const board = page.getByRole("region", { name: "Team discussions" });
  const link = (name: string | RegExp) => board.getByRole("link", { name, exact: true });
  const button = (name: string) => board.getByRole("button", { name, exact: true });
  const reply = board.getByRole("textbox", { name: "Reply" });

  await page.goto(first);
  await expect(page.getByRole("region", { name: "Awaited work" })).toContainText("issue.start");
  await expect(board).toHaveCount(0);
  await signal(first, "issue.start");
  await expect(board.getByText("No discussions yet.")).toBeVisible();
  await signal(first, "issue.publish");
  await expect(link("Inbox (1)")).toBeVisible();
  await link("Inbox (1)").click();
  await expect(link(/Print deadline/)).toHaveCount(0);
  await link(/Cover artwork/).click();
  await expect(board.getByText("Use the harbour photograph.", { exact: true })).toBeVisible();
  await button("Leave").click();
  await expect(button("Follow")).toBeVisible();
  await link("Following").click();
  await expect(board.getByText("You’re not following any discussions.")).toBeVisible();
  await link("All").click();
  await link(/Print deadline/).click();
  await expect(board.getByText("Friday at noon", { exact: true })).toBeVisible();
  await expect(board.getByText(/Followers .*editor/)).toBeVisible();
  await expect(button("Follow")).toBeVisible();

  // Lose the first request, then lose the acknowledgement of the retry.
  // The successful request passes through to the real gateway.
  const attempts: string[] = [];
  await page.route(`**/api${first}/board`, async route => {
    if (route.request().method() !== "POST") return route.continue();
    attempts.push(route.request().postDataJSON().request_id);
    if (attempts.length === 2) {
      const result = await route.fetch();
      expect(result.ok()).toBe(true);
    }
    await route.abort();
  });
  const correction = "The printer needs it by eleven.";
  await reply.fill(correction);
  await button("Post reply").click();
  await expect(reply).toHaveValue(correction);
  await button("Retry post").click();
  await expect(board.getByRole("article").filter({ hasText: correction })).toHaveCount(1);
  await expect(reply).toHaveValue("");
  expect(attempts).toHaveLength(2);
  expect(attempts[1]).toBe(attempts[0]);
  await page.unroute(`**/api${first}/board`);
  await expect(button("Follow")).toBeVisible();
  await button("Follow").click();
  await expect(button("Leave")).toBeVisible();
  const original = await board.getByRole("article").filter({ hasText: correction }).getByRole("link").getAttribute("href");
  expect(original).toContain(first);
  const unfinished = "Check the closing time with the printer.";
  await reply.fill(unfinished);

  await signal(second, "issue.start");
  await signal(second, "issue.publish");
  await page.goto(original!.replace(first, second));
  await expect(board.getByText(/isn’t on this board/)).toBeVisible();
  await expect(reply).toHaveCount(0);
  await link("All").click();
  await expect(link(/Cover artwork/)).toContainText("Use the bridge photograph.");
  await link(/Print deadline/).click();
  await expect(board.getByText("Monday at noon", { exact: true })).toBeVisible();
  await expect(board).not.toContainText(correction);
  await expect(reply).toHaveValue("");
  await expect(button("Follow")).toBeVisible();
  await link("New discussion").click();
  await board.getByLabel("Title").fill("Photo credits");
  await board.getByLabel("Opening post").fill("Confirm the photographer’s name.");
  await button("Open discussion").click();
  await expect(button("Leave")).toBeVisible();
  await expect(board.getByText("Confirm the photographer’s name.", { exact: true })).toBeVisible();
  // The run ends after the person presses Post, before the gateway gets
  // the request. Keep what they typed while the outcome was in doubt.
  const late = "Credit the local paper.";
  await reply.fill(late);
  await page.route(`**/api${second}/board`, async route => {
    if (route.request().method() !== "POST") return route.continue();
    await signal(second, "issue.finish");
    await expect(board.getByText(/Discussions are read-only/)).toBeVisible();
    await route.continue();
  });
  const refused = page.waitForResponse(res => res.url().endsWith(`${second}/board`) && res.request().method() === "POST");
  await button("Post reply").click();
  expect((await refused).status()).toBe(409);
  await expect(board.getByText(/Your draft was not posted/)).toBeVisible();
  await expect(board.getByText(late, { exact: true })).toBeVisible();
  await expect(board.getByRole("article").filter({ hasText: late })).toHaveCount(0);

  await page.goto(original!);
  await expect(board.getByText(correction, { exact: true })).toBeInViewport();
  await expect(reply).toHaveValue(unfinished);
  await expect(button("Leave")).toBeVisible();
  await expect(link("Inbox (1)")).toBeVisible();
  await expect(board).not.toContainText("Photo credits");
  await expect(board).not.toContainText(late);
  await signal(first, "issue.finish");
  await expect(board.getByText(/Discussions are read-only/)).toBeVisible();
  await expect(board.getByText(unfinished, { exact: true })).toBeVisible();
  await expect(board.getByRole("article").filter({ hasText: correction })).toContainText("Not delivered");
  await expect(board.getByRole("button")).toHaveCount(0);
  await expect(reply).toHaveCount(0);
  await link("Inbox (1)").click();
  await expect(link(/Cover artwork/)).toContainText("Use the harbour photograph.");
  await expect(board.getByRole("link", { name: /Print deadline/ })).toHaveCount(0);
});
