// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";

import ApprovalCard from "../components/ApprovalCard.svelte";
import { setOperatorBaseUrl } from "../api/operator";
import type { PendingApproval } from "../stores/streaming";

let component: ReturnType<typeof mount> | undefined;

afterEach(() => {
  if (component) unmount(component);
  component = undefined;
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

describe("approval denial", () => {
  it("sends the user's denial as the rejection reason", async () => {
    const fetch = vi.fn().mockResolvedValue({ ok: true });
    vi.stubGlobal("fetch", fetch);
    setOperatorBaseUrl("");
    component = mount(ApprovalCard, {
      target: document.body,
      props: {
        approval: {
          approval_id: "approval-1",
          turn_id: "turn-1",
          agent_id: "agent",
          subject: { kind: "tool_call", tool: "shell" },
          offered: ["once", "session", "everywhere"],
          tool_name: "shell",
          tool_arguments: { command: "ls" },
          prompt: "Allow shell?",
          timeout_at: "2099-01-01T00:00:00Z",
          timeout_policy: "reject",
        },
      },
    });
    flushSync();

    const deny = Array.from(document.querySelectorAll("button")).find(
      (button) => button.textContent?.trim() === "Don’t allow",
    );
    expect(deny).toBeDefined();
    deny!.click();

    await vi.waitFor(() => expect(fetch).toHaveBeenCalledOnce());
    const [url, options] = fetch.mock.calls[0];
    expect(url).toBe("/api/approvals/approval-1");
    expect(options.method).toBe("POST");
    const decision = JSON.parse(options.body);
    expect(decision.decision).toBe("rejected");
    expect(decision.reason).toBe("denied by the user");
    expect(decision.reason).not.toContain("approval card");
  });
});

describe("offered answers", () => {
  const approval: PendingApproval = {
    approval_id: "approval-1",
    turn_id: "turn-1",
    agent_id: "agent",
    subject: { kind: "location", path: "/srv/data", access: "read" },
    offered: ["once", "session", "everywhere"],
    tool_name: "file_read",
    tool_arguments: { path: "/srv/data/notes.txt" },
    prompt: "Allow reading /srv/data?",
    timeout_at: "2099-01-01T00:00:00Z",
    timeout_policy: "reject",
  };
  const labels = () =>
    Array.from(document.querySelectorAll("button")).map((button) =>
      button.textContent?.trim(),
    );
  const reaches = () =>
    Array.from(document.querySelectorAll("option")).map((option) => option.textContent?.trim());

  it("says where a skill it asks about is kept", () => {
    component = mount(ApprovalCard, {
      target: document.body,
      props: { approval: {
        ...approval,
        subject: { kind: "skill", name: "demo", directory: "/skills/demo", digest: "1234567890abcdef" },
        tool_name: "skill_activate",
        tool_arguments: { name: "demo" },
        prompt: "Trusting demo also allows its bundled scripts to run in the sandbox.",
      } },
    });
    flushSync();
    expect(labels()).toEqual(["Allow", "Don’t allow"]);
    expect(document.body.textContent).toContain("/skills/demo");
    expect(document.body.textContent).toContain("bundled scripts");
  });

  it("shows exactly the answers the question offers, and the refusal", () => {
    component = mount(ApprovalCard, {
      target: document.body,
      props: { approval },
    });
    flushSync();
    expect(labels()).toEqual(["Allow", "Don’t allow"]);
    expect(reaches()).toEqual(["until the agent has finished this turn", "for this conversation", "for every agent, everywhere"]);
  });

  it("says what a yes for longer than this once allows, beyond the call shown", () => {
    component = mount(ApprovalCard, {
      target: document.body,
      props: { approval: { ...approval, subject: { kind: "tool_call", tool: "shell" } } },
    });
    flushSync();
    const allow = () => document.querySelector("button.primary")!.getAttribute("aria-describedby");
    expect(allow()).toBeNull();
    const reach = document.querySelector("select")!;
    reach.value = "session";
    flushSync(() => reach.dispatchEvent(new Event("change", { bubbles: true })));
    expect(document.getElementById(allow()!)?.textContent).toBe("Allows, for this conversation: Run shell, whatever it is given");
  });

  it("keeps the call the person is deciding about one step away", () => {
    component = mount(ApprovalCard, {
      target: document.body,
      props: { approval },
    });
    flushSync();
    const shown = document.querySelector('[aria-label="Call arguments"]');
    expect(shown?.textContent).toContain('"path": "/srv/data/notes.txt"');
    expect(shown?.closest("details")?.open).toBe(false);
  });

  it("says whom each yes is for, as many as the question offers", () => {
    component = mount(ApprovalCard, {
      target: document.body,
      props: {
        approval: {
          ...approval,
          offered: ["schedule", "once", "session", "topic", "task", "agent", "everywhere"],
        },
      },
    });
    flushSync();
    expect(reaches()).toEqual([
      "every time this schedule runs",
      "until the agent has finished this turn",
      "for this conversation",
      "for this topic",
      "for this task, whoever does it",
      "for this agent, everywhere",
      "for every agent, everywhere",
    ]);
  });

  it("offers to keep a change or put it back, and says when it goes back", () => {
    component = mount(ApprovalCard, {
      target: document.body,
      props: {
        approval: {
          ...approval,
          subject: { kind: "keep_change", change: "the model" },
          offered: ["once"],
          tool_name: null,
          tool_arguments: null,
        },
      },
    });
    flushSync();
    expect(labels()).toEqual(["Keep it", "Put it back"]);
    expect(document.body.textContent).toContain("Goes back at");
  });

  it("lets a refused question be allowed, with no second refusal", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: true }));
    const onAnswered = vi.fn();
    component = mount(ApprovalCard, {
      target: document.body,
      props: { approval, refused: true, onAnswered },
    });
    flushSync();
    expect(labels()).toEqual(["Allow"]);
    document.querySelector("button")!.click();
    await vi.waitFor(() => expect(onAnswered).toHaveBeenCalledOnce());
  });

  it("shows no answer for one action on a question that offers none", () => {
    component = mount(ApprovalCard, {
      target: document.body,
      props: {
        approval: {
          ...approval,
          subject: { kind: "unsandboxed" },
          offered: ["session"],
          tool_name: null,
        },
      },
    });
    flushSync();
    expect(labels()).toEqual(["Run without the sandbox", "Don’t run"]);
    expect(document.body.textContent).toContain("for this conversation");
  });

  it("sends the scope of the answer the person chose", async () => {
    const fetch = vi.fn().mockResolvedValue({ ok: true });
    vi.stubGlobal("fetch", fetch);
    setOperatorBaseUrl("");
    component = mount(ApprovalCard, {
      target: document.body,
      props: { approval: { ...approval, offered: ["once", "session", "topic"] } },
    });
    flushSync();

    const reach = document.querySelector("select")!;
    reach.value = "topic";
    reach.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    document.querySelector("button")!.click();

    await vi.waitFor(() => expect(fetch).toHaveBeenCalledOnce());
    const decision = JSON.parse(fetch.mock.calls[0][1].body);
    expect(decision.decision).toBe("approved");
    expect(decision.scope).toBe("topic");
  });
});

describe("being asked to do something in the agent's browser", () => {
  const approval: PendingApproval = {
    approval_id: "approval-1",
    turn_id: "turn-1",
    agent_id: "agent",
    subject: { kind: "sign_in", site: "https://example.org", session_id: "session-1" },
    offered: ["once"],
    tool_name: "browser_hand_over",
    tool_arguments: { reason: "Sign in" },
    prompt: "The agent asks you to do something yourself in its browser, on https://example.org: Sign in",
    timeout_at: null,
    timeout_policy: "reject",
  } as PendingApproval;
  const button = (label: string) => Array.from(document.querySelectorAll("button"))
    .find((entry) => entry.textContent?.trim() === label);

  it("leads to the page and leaves the question open until the person is done with it", async () => {
    const fetch = vi.fn().mockImplementation(async () => new Response(JSON.stringify({
      id: "page-1", session_id: "session-1", site: "https://example.org", opened_at: "2026-12-24T10:00:00Z",
    }), { status: 200, headers: { "content-type": "application/json" } }));
    vi.stubGlobal("fetch", fetch);
    const onNavigate = vi.fn();
    component = mount(ApprovalCard, { target: document.body, props: { approval, onNavigate } });
    flushSync();
    expect(button("Not now")).toBeDefined();
    button("Open the page")!.click();
    await vi.waitFor(() => expect(onNavigate).toHaveBeenCalledWith("/browser/page-1"));
    expect(fetch).toHaveBeenCalledOnce();
    expect(String(fetch.mock.calls[0][0])).toContain("/api/browser-pages");
  });
});
