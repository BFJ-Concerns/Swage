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
      (button) => button.textContent?.trim() === "Deny",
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

  it("distinguishes allowing a call from trusting the skill version", () => {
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
    expect(labels()).toEqual(["Allow once", "Trust demo for this session", "Trust demo everywhere", "Deny"]);
    expect(document.body.textContent).toContain("/skills/demo · Version 1234567890ab");
    expect(document.body.textContent).toContain("bundled scripts");
  });

  it("shows exactly the answers the question offers, and the refusal", () => {
    component = mount(ApprovalCard, {
      target: document.body,
      props: { approval },
    });
    flushSync();
    expect(labels()).toEqual([
      "Allow once",
      "Allow reading here for this session",
      "Allow reading here everywhere",
      "Deny",
    ]);
  });

  it("shows the arguments of the call the person is deciding about", () => {
    component = mount(ApprovalCard, {
      target: document.body,
      props: { approval },
    });
    flushSync();
    const shown = document.querySelector('[aria-label="Call arguments"]');
    expect(shown?.textContent).toContain('"path": "/srv/data/notes.txt"');
  });

  it("names the tool an answer to a tool's call would allow", () => {
    component = mount(ApprovalCard, {
      target: document.body,
      props: {
        approval: {
          ...approval,
          subject: { kind: "tool_call", tool: "shell" },
          offered: ["once", "session", "topic", "everywhere"],
          tool_name: "shell",
        },
      },
    });
    flushSync();
    expect(labels()).toEqual([
      "Allow once",
      "Allow shell for this session",
      "Allow shell in this topic",
      "Allow shell everywhere",
      "Deny",
    ]);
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
    expect(labels()).toEqual(["Run without the sandbox for this session", "Deny"]);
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

    const forTopic = Array.from(document.querySelectorAll("button")).find(
      (button) => button.textContent?.trim() === "Allow reading here in this topic",
    );
    forTopic!.click();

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
