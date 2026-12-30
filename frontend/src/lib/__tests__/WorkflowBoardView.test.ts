import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import WorkflowBoardView from "../components/WorkflowBoardView.svelte";
import * as client from "../protocol/client";
import type { BoardMember } from "../protocol/BoardMember";
import type { BoardPostRequest } from "../protocol/BoardPostRequest";
import type { WorkflowBoard } from "../protocol/WorkflowBoard";
import type { WorkflowRunDetailResponse } from "../protocol/WorkflowRunDetailResponse";
import { forgetBoardDrafts } from "../stores/board-drafts";
import {
  deliveryStatus,
  filterParticipants,
  mentionQuery,
  readBoard,
} from "../workflow-board";

vi.mock("../protocol/client", async () => {
  const actual = await vi.importActual<typeof import("../protocol/client")>("../protocol/client");
  return {
    ...actual,
    getWorkflowBoard: vi.fn(),
    postWorkflowBoard: vi.fn(),
    followWorkflowDiscussion: vi.fn(),
  };
});

const RUN_ID = "11111111-1111-1111-1111-111111111111";
const OP_ID = "22222222-2222-2222-2222-222222222222";
const SCRIPT_ID = "33333333-3333-3333-3333-333333333333";
const DEV_ID = "44444444-4444-4444-4444-444444444444";
const WRITER_ID = "55555555-5555-5555-5555-555555555555";
const CLOSED_ID = "66666666-6666-6666-6666-666666666666";
const DISC_ID = "77777777-7777-7777-7777-777777777777";
const QUESTION_ID = "88888888-8888-8888-8888-888888888888";
const ANSWER_ID = "99999999-9999-9999-9999-999999999999";
const DM_ID = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";

function makeDetail(state = "running"): WorkflowRunDetailResponse {
  return {
    run: {
      id: RUN_ID,
      topic_id: "00000000-0000-0000-0000-000000000001",
      state,
      created_at: "2026-12-30T10:00:00Z",
      args: {},
      budget: {},
    },
    journal: [],
    holds: [],
    pending_events: [],
    workers: [],
    children: [],
  } as unknown as WorkflowRunDetailResponse;
}

function makeBoard(overrides?: Partial<WorkflowBoard>): WorkflowBoard {
  const members: BoardMember[] = [
    {
      id: OP_ID,
      address: "operator",
      responsibility: "Person using Swage",
      role: { kind: "operator" },
      available: true,
    },
    {
      id: SCRIPT_ID,
      address: "script",
      responsibility: "Workflow script",
      role: { kind: "workflow" },
      available: true,
    },
    {
      id: DEV_ID,
      address: "workflow",
      responsibility: "Implementation and schema",
      role: { kind: "worker", worker_id: "00000000-0000-0000-0000-000000000011" },
      available: true,
    },
    {
      id: WRITER_ID,
      address: "writer",
      responsibility: "Copy and design notes",
      role: { kind: "worker", worker_id: "00000000-0000-0000-0000-000000000012" },
      available: true,
    },
    {
      id: CLOSED_ID,
      address: "retired",
      responsibility: "Closed helper",
      role: { kind: "worker", worker_id: "00000000-0000-0000-0000-000000000013" },
      available: false,
    },
  ];
  return {
    directory: {
      run_id: RUN_ID,
      addressed_turns: "when_idle",
      members,
    },
    ended: false,
    posts: [
      {
        run_id: RUN_ID,
        id: DISC_ID,
        seq: 1,
        author_id: OP_ID,
        source: { surface: "operator" },
        posted_at: "2026-12-30T10:01:00Z",
        post: {
          request_id: "10000000-0000-0000-0000-000000000001",
          destination: { kind: "open", title: "Missing fields" },
          body: "Opening the design thread.",
          addressed: [],
        },
      },
      {
        run_id: RUN_ID,
        id: QUESTION_ID,
        seq: 2,
        author_id: OP_ID,
        source: { surface: "operator" },
        posted_at: "2026-12-30T10:02:00Z",
        post: {
          request_id: "10000000-0000-0000-0000-000000000002",
          destination: { kind: "discussion", discussion_id: DISC_ID },
          body: "@workflow @writer What if the last field is missing?",
          addressed: [
            { kind: "question", member_id: DEV_ID },
            { kind: "question", member_id: WRITER_ID },
          ],
          reply_to: DISC_ID,
        },
      },
      {
        run_id: RUN_ID,
        id: ANSWER_ID,
        seq: 3,
        author_id: DEV_ID,
        source: { surface: "agent" },
        posted_at: "2026-12-30T10:03:00Z",
        post: {
          request_id: "10000000-0000-0000-0000-000000000003",
          destination: { kind: "discussion", discussion_id: DISC_ID },
          body: "Default it to null.",
          addressed: [{ kind: "mention", member_id: OP_ID }],
          reply_to: QUESTION_ID,
          answers: QUESTION_ID,
        },
      },
      {
        run_id: RUN_ID,
        id: DM_ID,
        seq: 4,
        author_id: WRITER_ID,
        source: { surface: "agent" },
        posted_at: "2026-12-30T10:04:00Z",
        post: {
          request_id: "10000000-0000-0000-0000-000000000004",
          destination: { kind: "direct" },
          body: "Should we mention this in the user guide?",
          addressed: [{ kind: "question", member_id: OP_ID }],
          reply_to: DISC_ID,
        },
      },
    ],
    followers: [{ discussion_id: DISC_ID, member_id: OP_ID }],
    deliveries: [
      {
        run_id: RUN_ID,
        post_id: QUESTION_ID,
        member_id: DEV_ID,
        reason: "question",
        delivery: { kind: "sent", turn_id: "00000000-0000-0000-0000-000000000021", notice_only: false },
        answer_post_id: ANSWER_ID,
      },
      {
        run_id: RUN_ID,
        post_id: QUESTION_ID,
        member_id: WRITER_ID,
        reason: "question",
        delivery: {
          kind: "sent",
          turn_id: "00000000-0000-0000-0000-000000000022",
          notice_only: false,
          turn_failed: true,
        },
        answer_post_id: null,
      },
      {
        run_id: RUN_ID,
        post_id: ANSWER_ID,
        member_id: OP_ID,
        reason: "mention",
        delivery: { kind: "inbox", at: "2026-12-30T10:03:00Z" },
        answer_post_id: null,
      },
      {
        run_id: RUN_ID,
        post_id: DM_ID,
        member_id: OP_ID,
        reason: "question",
        delivery: { kind: "inbox", at: "2026-12-30T10:04:00Z" },
        answer_post_id: null,
      },
    ],
    ...overrides,
  };
}

describe("workflow-board helpers", () => {
  it("detects @mention queries only at word boundaries and filters by responsibility", () => {
    expect(mentionQuery("@impl", 5)).toEqual({ start: 0, end: 5, query: "impl" });
    expect(mentionQuery("Ask @wor", 8)).toEqual({ start: 4, end: 8, query: "wor" });
    expect(mentionQuery("mail@example.com", 16)).toBeNull();
    expect(mentionQuery("See @workflow later", 19)).toBeNull();

    const board = readBoard(makeBoard());
    // Excludes operator, script, and closed workers.
    expect(board.eligibleRecipients.map((m) => m.address)).toEqual(["workflow", "writer"]);
    expect(filterParticipants(board.eligibleRecipients, "schema").map((m) => m.address)).toEqual([
      "workflow",
    ]);
  });

  it("formats question and delivery states clearly including failed turns and when_idle", () => {
    expect(
      deliveryStatus(
        {
          run_id: RUN_ID,
          post_id: QUESTION_ID,
          member_id: WRITER_ID,
          reason: "question",
          delivery: { kind: "sent", turn_id: "t1", notice_only: false, turn_failed: true },
          answer_post_id: null,
        },
        "when_idle",
      ),
    ).toBe("Turn failed · still unanswered");
    expect(
      deliveryStatus(
        {
          run_id: RUN_ID,
          post_id: QUESTION_ID,
          member_id: DEV_ID,
          reason: "question",
          delivery: { kind: "waiting" },
          answer_post_id: null,
        },
        "when_idle",
      ),
    ).toBe("Waiting (starts a turn when free) · unanswered");
    expect(
      deliveryStatus(
        {
          run_id: RUN_ID,
          post_id: QUESTION_ID,
          member_id: DEV_ID,
          reason: "question",
          delivery: { kind: "sent", turn_id: "t1", notice_only: false },
          answer_post_id: ANSWER_ID,
        },
        "next_turn",
      ),
    ).toBe("Answered");
  });
});

describe("WorkflowBoardView", () => {
  let host: HTMLDivElement;

  beforeEach(() => {
    host = document.createElement("div");
    document.body.appendChild(host);
    forgetBoardDrafts();
    vi.clearAllMocks();
    window.location.hash = "";
    Element.prototype.scrollIntoView = vi.fn();
  });

  afterEach(() => {
    host.remove();
    forgetBoardDrafts();
  });

  async function settle() {
    await new Promise((resolve) => setTimeout(resolve, 0));
    flushSync();
  }

  it("offers autocomplete by responsibility, ignores quoted @text, and sends explicit question targets", async () => {
    const board = makeBoard();
    vi.mocked(client.getWorkflowBoard).mockResolvedValue(board);
    let sentBody: BoardPostRequest | undefined;
    vi.mocked(client.postWorkflowBoard).mockImplementation(async (_id, body) => {
      sentBody = body;
      return {
        post: {
          run_id: RUN_ID,
          id: "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
          seq: 5,
          author_id: OP_ID,
          source: { surface: "operator" },
          posted_at: "2026-12-30T10:05:00Z",
          post: body,
        },
        already_sent: false,
        goes_to: ["workflow"],
        following: true,
        addressed_turns: "when_idle",
        deliveries: [],
      };
    });

    window.location.hash = `#board/${DISC_ID}`;
    const app = mount(WorkflowBoardView, { target: host, props: { detail: makeDetail() } });
    await settle();

    // First verify quoted @text without selecting sends addressed: [].
    const textarea = host.querySelector("textarea") as HTMLTextAreaElement;
    textarea.value = "Quoting @workflow in plain text.";
    textarea.setSelectionRange(textarea.value.length, textarea.value.length);
    textarea.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    expect(host.querySelector('[role="listbox"]')).toBeNull();
    const form = host.querySelector("form") as HTMLFormElement;
    form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await settle();
    expect(sentBody?.addressed).toEqual([]);

    // Now type @schema to match @workflow by responsibility and pick it.
    textarea.value = "@schema";
    textarea.setSelectionRange(7, 7);
    textarea.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    const options = [...host.querySelectorAll('[role="option"]')];
    expect(options.length).toBe(1);
    expect(options[0].textContent).toContain("@workflow");
    expect(options[0].textContent).toContain("Implementation and schema");
    expect(host.textContent).not.toContain("@retired");

    (options[0] as HTMLButtonElement).click();
    flushSync();
    expect(textarea.value).toBe("@workflow ");

    // Toggle Mention -> Needs answer on the selected chip and submit.
    const toggleBtn = [...host.querySelectorAll(".chip-btn")].find((el) =>
      el.textContent?.includes("Mention"),
    ) as HTMLButtonElement;
    toggleBtn.click();
    flushSync();
    expect(toggleBtn.textContent).toContain("Needs answer");

    textarea.value = "@workflow Please confirm?";
    textarea.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await settle();
    expect(sentBody?.addressed).toEqual([{ kind: "question", member_id: DEV_ID }]);

    unmount(app);
  });

  it("shows asker status with answer links and lets the person answer a direct question in inbox", async () => {
    const board = makeBoard();
    vi.mocked(client.getWorkflowBoard).mockResolvedValue(board);
    let sentBody: BoardPostRequest | undefined;
    vi.mocked(client.postWorkflowBoard).mockImplementation(async (_id, body) => {
      sentBody = body;
      return {
        post: {
          run_id: RUN_ID,
          id: "cccccccc-cccc-cccc-cccc-cccccccccccc",
          seq: 5,
          author_id: OP_ID,
          source: { surface: "operator" },
          posted_at: "2026-12-30T10:05:00Z",
          post: body,
        },
        already_sent: false,
        goes_to: ["writer"],
        following: false,
        addressed_turns: "when_idle",
        deliveries: [],
      };
    });

    // Check Asked tab shows answered + turn-failed states and link to answer.
    window.location.hash = "#board/asked";
    const app = mount(WorkflowBoardView, { target: host, props: { detail: makeDetail() } });
    await settle();
    expect(host.textContent).toContain("Answered");
    expect(host.textContent).toContain("View answer");
    expect(host.textContent).toContain("Turn failed · still unanswered");

    // Switch to Inbox: unanswered direct question from @writer is shown with Answer button.
    window.location.hash = "#board/inbox";
    window.dispatchEvent(new HashChangeEvent("hashchange"));
    flushSync();
    expect(host.textContent).toContain("Waiting for your answer");
    expect(host.textContent).toContain("Should we mention this in the user guide?");

    const answerBtn = [...host.querySelectorAll("button")].find(
      (el) => el.textContent?.trim() === "Answer",
    ) as HTMLButtonElement;
    answerBtn.click();
    window.dispatchEvent(new HashChangeEvent("hashchange"));
    flushSync();

    // Direct thread composer is pre-linked to answer the direct question.
    expect(host.textContent).toContain("Answering question #4 from writer");
    expect(host.textContent).toContain("Linked board post · #1");
    const textarea = host.querySelector("textarea") as HTMLTextAreaElement;
    textarea.value = "Yes, add a short note.";
    textarea.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();
    const form = host.querySelector("form") as HTMLFormElement;
    form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await settle();

    expect(sentBody?.destination).toEqual({ kind: "direct" });
    expect(sentBody?.addressed).toEqual([{ kind: "mention", member_id: WRITER_ID }]);
    expect(sentBody?.answers).toBe(DM_ID);
    expect(sentBody?.reply_to).toBe(DM_ID);

    unmount(app);
  });
});
