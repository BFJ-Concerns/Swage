import { randomUUID } from "node:crypto";
import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { expect, test, type APIRequestContext, type Page } from "@playwright/test";
import type { TopicResponse } from "../src/lib/protocol/TopicResponse";
import type { WorkflowBoard } from "../src/lib/protocol/WorkflowBoard";
import type { WorkflowRun } from "../src/lib/protocol/WorkflowRun";
import type { WorkflowRunDetailResponse } from "../src/lib/protocol/WorkflowRunDetailResponse";

// Give both runs the same script and the same worker. The script opens the
// discussions and keeps the worker between turns until the person is done.
const source = `
  const editor = await session({
    label: "editor", tools: ["workflow_board_read", "workflow_board_post"]
  });
  await awaitEvent({ kinds: ["issue.start"] });
  await openBoard({ workers: [
    { worker_id: editor.workerId, address: "editor", responsibility: "Prepares the copy" }
  ] });
  await awaitEvent({ kinds: ["issue.publish"] });
  await openDiscussion({ title: "Print deadline", body: args.deadline, followers: ["editor"] });
  await openDiscussion({ title: "Cover artwork", body: args.cover, followers: ["operator"] });
  await awaitEvent({ kinds: ["issue.update"] });
  await openDiscussion({
    title: "Should we print a second edition for the weekend?",
    body: "The Saturday market closes early. Can we get the papers there before the stalls open?"
  });
  await awaitEvent({ kinds: ["issue.finish"] });
  await close(editor);
`;

for (const width of [1440, 360]) {
  test(`a ${width}px page keeps team discussions, inbox deliveries and drafts with the right run`, async ({ page, request }) => {
    await followDiscussions(page, request, width);
  });
}

async function followDiscussions(page: Page, request: APIRequestContext, width: number) {
  await page.setViewportSize({ width, height: width === 360 ? 760 : 800 });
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

  // Leave enough copy between the header and the reply to scroll it out of sight.
  const deadline = ["Friday at noon", ...Array.from({ length: 40 }, (_, i) =>
    `Page ${i + 1} needs a final proof before printing.`)].join("\n");
  const first = await start(deadline, "Use the harbour photograph.");
  const second = await start("Monday at noon", "Use the bridge photograph.");
  const board = page.getByRole("region", { name: "Team discussions" });
  const link = (name: string | RegExp) => board.getByRole("link", { name, exact: true });
  const button = (name: string) => board.getByRole("button", { name, exact: true });
  const reply = board.getByRole("textbox", { name: "Reply" });
  const posts = board.getByRole("article");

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
  await expect(posts.getByText("Use the harbour photograph.", { exact: true })).toBeVisible();
  if (width === 1440) {
    await expect(link(/Cover artwork.*harbour/)).toBeInViewport();
    await expect(link(/Print deadline/)).toHaveCount(0);
  }
  await button("Leave").click();
  await expect(button("Follow")).toBeVisible();
  await link("Following").click();
  await expect(board.getByText("You’re not following any discussions.")).toBeVisible();
  await link("All").click();
  await link(/Print deadline/).click();
  await expect(posts.getByText(deadline, { exact: true })).toBeVisible();
  await expect(board.getByText(/Followers .*editor/)).toBeVisible();
  await expect(button("Follow")).toBeVisible();

  // A new discussion arrives while the person is typing.
  await button("Write a reply").press("Enter");
  await expect(reply).toBeFocused();
  await page.keyboard.type("What about the printer?");
  await signal(first, "issue.update");
  const weekend = link(/second edition/);
  if (width === 1440) {
    await expect(weekend).toBeInViewport();
    await expect(reply).toBeFocused();
    const row = await weekend.boundingBox();
    const post = await posts.first().boundingBox();
    expect(row!.x + row!.width).toBeLessThanOrEqual(post!.x);
    await weekend.press("Enter");
    await expect(posts.first()).toContainText("The Saturday market");
    await expect(reply).toHaveValue("");
    await link(/Print deadline.*Draft/).click();
    await expect(reply).toHaveValue("What about the printer?");
  } else {
    await expect(link(/Cover artwork/)).toBeHidden();
  }
  expect(await board.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);

  // Lose a request, then its retry's receipt and the next read. On
  // reopening, the last available snapshot still lacks the saved reply.
  const endpoint = `/api${first}/board`;
  const before = await (await request.get(endpoint)).json();
  const attempts: string[] = [];
  let reopening = false;
  const saved = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  await page.route(`**${endpoint}`, async route => {
    if (route.request().method() === "GET") {
      if (attempts.length < 2) return route.continue();
      if (!reopening) return route.abort();
      return route.fulfill({ json: before });
    }
    attempts.push(route.request().postDataJSON().request_id);
    if (attempts.length === 1) return route.abort();
    if (attempts.length === 3) return route.fulfill({ status: 429, body: "Try again later" });
    const response = await route.fetch();
    expect(response.ok()).toBe(true);
    if (attempts.length === 2) return route.abort();
    saved.resolve();
    await release.promise;
    await route.fulfill({ response });
  });
  const correction = "The printer needs it by eleven.";
  await reply.fill(correction);
  await button("Post reply").click();
  await button("Retry post").click();
  await expect(board.getByText(/Could not update discussions/)).toBeVisible();
  reopening = true;
  await page.reload();
  await expect(reply).toHaveValue(correction);
  await button("Retry post").click();
  await expect(board.getByText(/Try again later/)).toBeVisible();
  await button("Retry post").click();
  await saved.promise;
  const other = await page.context().newPage();
  const unfinished = "Check the closing time with the printer.";
  try {
    await other.goto(page.url());
    const otherBoard = other.getByRole("region", { name: "Team discussions" });
    await expect(otherBoard.getByRole("article").filter({ hasText: correction })).toHaveCount(1);
    await expect(otherBoard.getByRole("textbox", { name: "Reply" })).toHaveValue("");
    await otherBoard.getByRole("textbox", { name: "Reply" }).fill(unfinished);
    await expect(reply).toHaveValue(unfinished);
  } finally {
    release.resolve();
    await other.close();
  }
  await expect(button("Post reply")).toBeEnabled();
  expect(attempts).toHaveLength(4);
  expect(new Set(attempts).size).toBe(1);
  await page.unroute(`**${endpoint}`);
  await page.reload();
  await expect(board.getByRole("article").filter({ hasText: correction })).toHaveCount(1);
  await expect(reply).toHaveValue(unfinished);
  await expect(button("Follow")).toBeVisible();
  const original = await posts.filter({ hasText: correction }).getByRole("link").getAttribute("href");
  expect(original).toContain(first);
  const latest = link(/Latest post/);
  const sentPost = posts.getByText(correction, { exact: true });
  await latest.click();
  await expect(sentPost).toBeInViewport();
  // The URL already points to the latest post on the second activation.
  await latest.scrollIntoViewIfNeeded();
  await expect(sentPost).not.toBeInViewport();
  await latest.press("Enter");
  await expect(sentPost).toBeInViewport();
  await button("Follow").click();
  await expect(button("Leave")).toBeVisible();

  await signal(second, "issue.start");
  await signal(second, "issue.publish");
  await signal(second, "issue.update");
  await page.goto(original!.replace(first, second));
  await expect(board.getByText(/isn’t on this board/)).toBeVisible();
  await expect(reply).toHaveCount(0);
  await link("All").click();
  await expect(link(/Cover artwork/)).toContainText("Use the bridge photograph.");
  await link(/Print deadline/).click();
  await expect(posts.getByText("Monday at noon", { exact: true })).toBeVisible();
  await expect(board).not.toContainText(correction);
  await expect(reply).toHaveValue("");
  await expect(button("Follow")).toBeVisible();
  await link("New discussion").click();
  await board.getByLabel("Title").fill("Photo credits");
  await board.getByLabel("Opening post").fill("Confirm the photographer’s name.");
  await button("Open discussion").click();
  await expect(button("Leave")).toBeVisible();
  await expect(posts.getByText("Confirm the photographer’s name.", { exact: true })).toBeVisible();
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
  await expect(posts.getByText(correction, { exact: true })).toBeInViewport();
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
}

test("a person asks a worker in a discussion and in private, and sees what became of each question", async ({ page, request }) => {
  await page.setViewportSize({ width: 1440, height: 800 });
  const created = await request.post("/api/topics", { data: { name: `Newsroom ${randomUUID()}` } });
  const topic: TopicResponse = await created.json();
  const started = await request.post(`/api/topics/${topic.id}/workflow-runs`, {
    data: { source, args: { deadline: "Friday at noon", cover: "Use the harbour photograph." } },
  });
  const { id }: WorkflowRun = await started.json();
  const signal = async (kind: string) => {
    const result = await request.post(`/api/workflow-runs/${id}/events`, { data: { kind, payload: null } });
    expect(result.ok()).toBe(true);
  };
  const board = page.getByRole("region", { name: "Team discussions" });
  const link = (name: string | RegExp) => board.getByRole("link", { name, exact: true });
  const button = (name: string) => board.getByRole("button", { name, exact: true });

  await signal("issue.start");
  await signal("issue.publish");
  await page.goto(`/workflow-runs/${id}`);
  await link(/Cover artwork/).click();

  // The editor doesn't follow this discussion. Find them by their work,
  // with the keyboard alone.
  const reply = board.getByRole("textbox", { name: "Reply" });
  await reply.focus();
  // A name in somebody else's words is sent to nobody.
  await page.keyboard.type("> ask @editor");
  await page.keyboard.press("Enter");
  await page.keyboard.type("The note said “ask @editor first”.");
  await expect(button("Address @editor")).toBeVisible();
  await expect(button("Don’t address editor")).toHaveCount(0);
  await button("Post reply").click();
  await expect(board.getByRole("article").filter({ hasText: "The note said" })).toBeVisible();
  const { posts, deliveries }: WorkflowBoard = await (await request.get(`/api/workflow-runs/${id}/board`)).json();
  const quoted = posts.find(post => post.post.body.includes("The note said"))!;
  expect(quoted.post.body).toBe("> ask @editor\nThe note said “ask @editor first”.");
  expect(deliveries.filter(delivery => delivery.post_id === quoted.id)).toEqual([]);

  await reply.focus();
  await page.keyboard.type("@prepares");
  await expect(board.getByRole("option", { name: /@editor/ })).toBeVisible();
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Enter");
  await expect(reply).toHaveValue("@editor ");
  await expect(reply).toBeFocused();
  await page.keyboard.type("does the caption fit?");
  await board.getByRole("checkbox", { name: "Needs an answer" }).check();
  await button("Post reply").click();
  const asked = board.getByRole("article").filter({ hasText: "does the caption fit?" });
  await expect(asked).toContainText(/editor.*Asked.*Waiting/);
  await expect(board.getByText(/Followers · script, You$/)).toBeVisible();

  await link("Private message").click();
  await link(/Prepares the copy/).click();
  await board.getByRole("textbox", { name: "Message" }).fill("Is the photographer happy to be named?");
  await board.getByRole("checkbox", { name: "I need an answer" }).check();
  await button("Send message").click();
  await expect(board.getByRole("article")).toHaveCount(1);

  // Both questions are still open after coming back to the page.
  await page.goto(`/workflow-runs/${id}`);
  await link("All").click();
  await expect(board.getByText("Is the photographer happy to be named?")).toHaveCount(0);
  await link("Asked (2)").click();
  await expect(board.getByText(/No answer yet/)).toHaveCount(2);
  await link(/Private with editor/).click();
  await expect(board.getByRole("article")).toContainText("Is the photographer happy to be named?");
  expect(await board.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);

  // The worker closes without another turn. Neither question reached it.
  await signal("issue.update");
  await signal("issue.finish");
  await expect(board.getByText(/Discussions are read-only/)).toBeVisible();
  await link("Asked (2)").click();
  await expect(board.getByText(/Not delivered/)).toHaveCount(2);
});

test("a person asks a specialist for work and reads what it found, now and after the run", async ({ page, request }) => {
  test.slow();
  await page.setViewportSize({ width: 1440, height: 800 });
  const created = await request.post("/api/topics", { data: { name: `Newsroom ${randomUUID()}` } });
  const topic: TopicResponse = await created.json();
  const held = randomUUID();
  // The run works with one agent at a time, and the model holds its reply to
  // each until the journey lets it go.
  const started = await request.post(`/api/topics/${topic.id}/workflow-runs`, {
    data: {
      source: `
        await openBoard({ workers: [], specialists: [{
          address: "research",
          responsibility: "Looks into how others do it",
          run: async ({ task }) => {
            const call = agentStart("Look into: " + task + ". stream reasoning " + args.held, {
              label: task.includes("printer") ? "ask the printer" : "ask the papers",
            });
            const said = await call.result;
            const session = call.session;
            return task.includes("printer")
              ? { session, summary: "By the page. " + said, findings: "## Printers that were asked\\n\\n- *Quayside Press* wants tenpence." }
              : { session, summary: "On Thursdays. " + said, findings: "## Papers that were asked\\n\\n- The *Harbour Echo* prints on Thursdays." };
          },
        }] });
        await openDiscussion({ title: "Print day", body: "Which day suits the market?" });
        await awaitEvent({ kinds: ["issue.check"] });
        await specialistsFinished();
        await awaitEvent({ kinds: ["issue.finish"] });
      `,
      args: { held }, budget: { max_concurrent_agent_calls: 1 },
    },
  });
  const { id }: WorkflowRun = await started.json();
  const agentCalls = async () => {
    const { journal } = await (await request.get(`/api/workflow-runs/${id}`)).json();
    return journal.filter((entry: { kind: string }) => entry.kind === "agent_call").length;
  };
  const board = page.getByRole("region", { name: "Team discussions" });
  const link = (name: string | RegExp) => board.getByRole("link", { name, exact: true });
  const button = (name: string) => board.getByRole("button", { name, exact: true });
  const reply = board.getByRole("textbox", { name: "Reply" });
  const post = (text: string) => board.getByRole("article").filter({ hasText: text });

  await page.goto(`/workflow-runs/${id}`);
  await link(/Print day/).click();

  // Somebody else's request, quoted, starts nothing, and the page says so.
  await reply.fill("> @research look into this\nWho wrote that?");
  await expect(board.getByText(/Posting this won’t start work for @research/)).toBeVisible();
  await button("Post reply").click();
  await expect(post("Who wrote that?")).toBeVisible();
  await expect(post("Who wrote that?")).not.toContainText("New work");

  // Chosen from the names, it says what will happen before it does.
  await reply.focus();
  await page.keyboard.type("@res");
  await expect(board.getByRole("option", { name: /@research/ })).toContainText("Starts new work");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Enter");
  await page.keyboard.type("what do the others do?");
  await board.getByRole("textbox", { name: "What should @research do?" }).fill("Ask three papers for their print day");
  await expect(board.getByText(/asks @research to start new work/)).toBeVisible();
  await button("Post reply").click();
  await expect(post("what do the others do?")).toContainText(
    /research.*New work: Ask three papers for their print day.*Working since/);

  // The one place is taken, so a second request has yet to start.
  await button("Address someone").click();
  await board.getByRole("option", { name: /@research/ }).click();
  await reply.fill("And what does the printer charge?");
  await button("Post reply").click();
  await expect(post("what does the printer charge?")).toContainText("Not started yet");
  await link("Asked (2)").click();
  await expect(board.getByText(/Working since/)).toHaveCount(1);
  await expect(board.getByText(/Not started yet/)).toHaveCount(1);
  expect(await agentCalls()).toBe(1);

  // The journal records both requests as they stood when the script checked.
  const check = await request.post(`/api/workflow-runs/${id}/events`, { data: { kind: "issue.check", payload: null } });
  expect(check.ok()).toBe(true);
  const journal = board.locator("details").filter({ hasText: "Specialist requests in the run journal" });
  await journal.locator("summary").click();
  await expect(journal.getByRole("link", { name: /@research on #/ })).toHaveCount(2);

  const root = process.env.SWAGE_E2E_INVOCATION_DIR;
  if (!root) throw new Error("The E2E invocation directory is missing");
  for (const step of ["preparing", "thinking", "answer"]) await writeFile(join(root, `${step}-${held}`), "");
  await expect(board.getByText(/· Answered/)).toHaveCount(2);
  expect(await agentCalls()).toBe(2);
  await expect(journal).toContainText("No outstanding requests");
  // Each request leads to its own answer, and that answer to its own findings.
  const conversations = new Set<string | null>();
  for (const [wanted, summary, heading, detail, worker] of [
    ["what does the printer charge?", "By the page.", "Printers that were asked", "Quayside Press", "ask the printer"],
    ["what do the others do?", "On Thursdays.", "Papers that were asked", "Harbour Echo", "ask the papers"],
  ]) {
    await link("Asked (2)").click();
    await board.getByRole("link").filter({ hasText: wanted }).click();
    const toAnswer = post(wanted).getByRole("link", { name: /^Answer #/ });
    const number = (await toAnswer.innerText()).replace("Answer ", "");
    await toAnswer.click();
    const answer = board.getByRole("article").filter({ has: page.getByRole("link", { name: new RegExp(`^${number} ·`) }) });
    await expect(answer).toBeInViewport();
    await expect(answer).toContainText(summary);
    await expect(answer).not.toContainText(detail);
    // And to the conversation of the agent that did that piece of work.
    const work = answer.getByRole("link", { name: worker, exact: true });
    const listed = page.getByRole("region", { name: "Workers so far" }).getByRole("link", { name: worker, exact: true });
    expect(await work.getAttribute("href")).toBe(await listed.getAttribute("href"));
    conversations.add(await work.getAttribute("href"));
    await answer.getByRole("link", { name: "Read the findings" }).click();
    await expect(answer.getByRole("heading", { name: heading })).toBeVisible();
  }
  expect(conversations.size).toBe(2);
  expect(await board.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);

  // The agent has gone and the run is over. The same link still opens them.
  const finished = await request.post(`/api/workflow-runs/${id}/events`, { data: { kind: "issue.finish", payload: null } });
  expect(finished.ok()).toBe(true);
  await expect(board.getByText(/Discussions are read-only/)).toBeVisible();
  await page.reload();
  await expect(board.getByRole("heading", { name: "Papers that were asked" })).toBeVisible();
});

test("a specialist request names who will start, reports failure and keeps an unsent task", async ({ page, request }) => {
  await page.setViewportSize({ width: 1440, height: 800 });
  const created = await request.post("/api/topics", { data: { name: `Printing ${randomUUID()}` } });
  const topic: TopicResponse = await created.json();
  const started = await request.post(`/api/topics/${topic.id}/workflow-runs`, {
    data: {
      source: `
        await openBoard({ workers: [], specialists: [
          {address: "rates", responsibility: "Check costs", run: () => { throw new Error("Price list unavailable"); }},
          {address: "dates", responsibility: "Check dates", run: () => ({summary: "Friday"})}
        ] });
        await openDiscussion({ title: "Printing", body: "Which printer?" });
        await awaitEvent({ kinds: ["issue.finish"] });
      `,
      args: {},
    },
  });
  expect(started.ok()).toBe(true);
  const { id }: WorkflowRun = await started.json();
  await page.goto(`/workflow-runs/${id}`);
  const board = page.getByRole("region", { name: "Team discussions" });
  const reply = board.getByRole("textbox", { name: "Reply" });
  const task = board.getByRole("textbox", { name: "What should @rates do?" });
  await board.getByRole("link", { name: /Printing/ }).click();
  await reply.fill("We already heard from @dates. What will it cost?");
  await board.getByRole("button", { name: "Address someone" }).click();
  await board.getByRole("option", { name: /@rates/ }).click();
  await task.fill("Check the cost of ten copies");
  await expect(board.getByText(/won’t start work for @dates/)).toBeVisible();
  await expect(board.getByText(/asks @rates to start new work/)).toBeVisible();
  await board.getByRole("button", { name: "Post reply" }).click();
  await board.getByRole("link", { name: /^Inbox/ }).click();
  const failure = board.getByRole("link", { name: /Your request failed/ });
  await expect(failure).toContainText("Price list unavailable");
  await failure.click();
  await reply.fill("Please check again.");
  await board.getByRole("button", { name: "Address someone" }).click();
  await board.getByRole("option", { name: /@rates/ }).click();
  await task.fill("Get a written quote including delivery to the harbour");
  const finished = await request.post(`/api/workflow-runs/${id}/events`, { data: { kind: "issue.finish", payload: null } });
  expect(finished.ok()).toBe(true);
  const draft = board.getByRole("status").filter({ hasText: "Your draft was not posted" });
  await expect(draft).toContainText("Please check again.");
  await expect(draft).toContainText("@rates");
  await expect(draft).toContainText("Get a written quote including delivery to the harbour");
});

// Each worker is told its calls and its reply, so the script alone decides
// who writes to whom. The writer repeats each private message it sends.
const correspondence = `
  const open = (label, ...tools) => session({ label, tools: ["workflow_board_post", ...tools] });
  const writer = await open("writer", "run_event_post");
  const checker = await open("checker", "workflow_run_status");
  const printer = await open("printer");
  await openBoard({ workers: [
    { worker_id: writer.workerId, address: "writer", responsibility: "Prepares the copy" },
    { worker_id: checker.workerId, address: "checker", responsibility: "Checks the proofs" },
    { worker_id: printer.workerId, address: "printer", responsibility: "Runs the press" }
  ] });
  const { run_id } = await openDiscussion({ title: "Running order", body: "Page one first." });
  const work = (worker, steps, say) =>
    send(worker, "[[work " + JSON.stringify({ steps, say }) + "]]", { maxAttempts: 1 });
  const tell = (to, body) => ({ name: "workflow_control", input: { action: "message_member", to, body, send_id: to } });
  await awaitEvent({ kinds: ["issue.start"] });
  await work(printer, [], "The editor wants blue ink.");
  await work(writer, [tell("checker", "The price is four pounds.")], "I said the price is four pounds.");
  await work(writer, [tell("printer", "The print run is nine hundred."), {
    name: "workflow_control",
    input: { action: "post_event", run_id, kind: "issue.note", payload: "The print run is nine hundred." }
  }], "I said the print run is nine hundred.");
  await awaitEvent({ kinds: ["issue.note"] });
  const { payload: replies } = await awaitEvent({ kinds: ["issue.read"] });
  await work(checker, replies.map(worker_id => ({ name: "workflow_inspect", input: { run_id, worker_id } })), "I read the run.");
  throw new Error("The press broke");
`;

test("several private exchanges reach only whom the person and the agents were told they would", async ({ page, request }) => {
  test.slow();
  await page.setViewportSize({ width: 1440, height: 900 });
  const directive = (steps: unknown[], say: string) => `[[work ${JSON.stringify({ steps, say })}]]`;
  const composer = page.getByRole("textbox", { name: "Message", exact: true });
  const ask = async (text: string, answer: string) => {
    await composer.fill(text);
    await page.getByRole("button", { name: "Send", exact: true }).click();
    await expect(page.getByLabel("Assistant message").filter({ hasText: answer })).toBeVisible();
  };
  await page.goto("/");
  await ask(directive([{ name: "workflow_run", input: { source: correspondence } }], "The issue is under way."), "The issue is under way.");
  const conversation = page.url();
  const href = await page.getByRole("link").filter({ hasText: "Workflow run" }).getAttribute("href");

  // The person is told who an event reaches before there is anywhere to
  // write a private message, and again beside the box.
  await page.goto(href!);
  const board = page.getByRole("region", { name: "Team discussions" });
  await board.getByRole("link", { name: "Private message", exact: true }).click();
  const warning = board.getByText(/\bevent\b[^.]*\b(every|any)(one|body)\b[^.]*\brun\b/);
  await expect(warning).toBeInViewport();
  await expect(board.getByRole("textbox", { name: "Message" })).toHaveCount(0);
  await board.getByRole("link", { name: /Runs the press/ }).click();
  await expect(warning).toBeInViewport();
  await board.getByRole("textbox", { name: "Message" }).fill("Use blue ink.");
  await board.getByRole("button", { name: "Send message" }).click();
  await expect(board.getByRole("article").filter({ hasText: "Use blue ink." })).toBeVisible();
  const signal = async (kind: string, payload: unknown) => {
    const result = await request.post(`/api${href}/events`, { data: { kind, payload } });
    expect(result.ok()).toBe(true);
  };
  await signal("issue.start", null);

  // The checker looks up both of the writer's replies.
  await expect(page.getByRole("region", { name: "Awaited work" })).toContainText("issue.read");
  const going: WorkflowRunDetailResponse = await (await request.get(`/api${href}`)).json();
  const written = going.journal.filter(entry => entry.kind === "agent_call" && entry.label === "writer");
  expect(written).toHaveLength(2);
  // The person opens what was said without them, while the run goes on and
  // again from what it left behind. The printer's reply came of their own
  // message alone, so it stands open.
  const readable = (said: string) => page.getByText(said, { exact: true }).filter({ visible: true });
  const openReplies = async (places: number) => {
    await expect(readable("The editor wants blue ink.")).toHaveCount(places);
    await expect(page.getByText(/private messages you weren’t part of/).first()).toBeVisible();
    const replies = ["I said the price is four pounds.", "I said the print run is nine hundred."];
    for (const said of replies) await expect(readable(said)).toHaveCount(0);
    for (const control of await page.getByText("Show the reply", { exact: true }).all()) await control.click();
    for (const said of replies) await expect(readable(said)).toHaveCount(places);
  };
  await openReplies(1);
  await signal("issue.read", written.map(entry => entry.id));

  // Each reply is listed with its worker and among the partial results.
  await expect(page.getByText("The press broke").first()).toBeVisible();
  await page.reload();
  await openReplies(2);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth)).toBe(true);

  // As the page warned, the event is whole for whoever reads the run.
  const note = going.journal.find(entry => entry.kind === "await_event" && JSON.stringify(entry.request).includes("issue.note"));
  expect(JSON.stringify(note!.result)).toContain("The print run is nine hundred.");

  // Once the writer has written to the printer as well, the checker loses its
  // later replies and keeps the earlier one. The agent that started the run
  // took part in nothing private, and is told of each reply it cannot read.
  await page.goto(conversation);
  const run_id = href!.split("/").at(-1);
  await ask(directive([{ name: "workflow_inspect", input: { view: "ending", run_id } }], "I have read the ending."), "I have read the ending.");
  const requests = (await readFile(join(process.env.SWAGE_E2E_INVOCATION_DIR!, "provider-requests.jsonl"), "utf8"))
    .trim().split("\n").map(line => JSON.parse(line).messages.at(-1).content);
  const reads = requests.flatMap(content => Array.isArray(content) ? content : [])
    .filter(block => block.type === "tool_result" && written.some(entry => block.content.includes(entry.id)))
    .map(block => JSON.parse(block.content));
  expect(reads).toHaveLength(3);
  const [[first], [second]] = reads.slice(0, 2).map(read => read.runs[0].workers);
  expect(first.result.output).toBe("I said the price is four pounds.");
  expect(second).toMatchObject({ status: "completed", private_exchange: "reply_withheld", result: { output: null } });
  const recoveredReplies = reads[2].partial_results.results;
  expect(recoveredReplies).toHaveLength(4);
  for (const reply of recoveredReplies) expect(reply).toMatchObject({ private_exchange: "reply_withheld", output: null });
});
