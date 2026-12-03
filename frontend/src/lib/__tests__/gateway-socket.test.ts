/**
 * Tests for the address the page opens a gateway WebSocket at.
 *
 * The gateway is a global fetch mock answering the page-token route, so the
 * tests run without one. They hold the address to the page's own origin
 * with the token in its query, and the token to a fresh read each time.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { gatewayConversationSocket, gatewaySocketUrl } from "../api/gateway-socket";
import { operatorProof } from "../api/operator-proof";
import { ApiError } from "../api/error";
import type { PageTokenResponse } from "../protocol/PageTokenResponse";

vi.mock("../api/operator-proof", async (importOriginal) => ({
  ...await importOriginal<typeof import("../api/operator-proof")>(),
  operatorProof: vi.fn(),
}));

/** The gateway's answer on the page-token route for one run. */
function issues(pageToken: string): Response {
  const body: PageTokenResponse = { page_token: pageToken };
  return { ok: true, status: 200, json: async () => body } as unknown as Response;
}

beforeEach(() => {
  vi.stubGlobal("fetch", vi.fn());
  vi.mocked(operatorProof).mockResolvedValue(null);
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("gatewaySocketUrl", () => {
  it("addresses the page's own origin and carries the token it read", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(issues("first-run"));

    const url = await gatewaySocketUrl("/api/work-surface/ws");

    expect(url).toBe("ws://localhost/api/work-surface/ws?page_token=first-run");
    expect(fetch).toHaveBeenCalledWith("/api/page-token", { method: "GET" });
  });

  it("reads the token again for each address, so a restarted gateway's is used", async () => {
    vi.mocked(fetch)
      .mockResolvedValueOnce(issues("first-run"))
      .mockResolvedValueOnce(issues("second-run"));

    await gatewaySocketUrl("/api/work-surface/ws");
    const url = await gatewaySocketUrl("/api/work-surface/ws");

    expect(new URL(url).searchParams.get("page_token")).toBe("second-run");
  });

  it("puts the address on a given base in place of the page's origin", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(issues("first-run"));

    const url = await gatewaySocketUrl("/api/work-surface/ws", "wss://swage.example");

    expect(url).toBe("wss://swage.example/api/work-surface/ws?page_token=first-run");
  });

  it("rejects when the gateway does not answer with a token", async () => {
    vi.mocked(fetch).mockResolvedValueOnce({
      ok: false,
      status: 401,
      statusText: "Unauthorized",
      json: async () => ({ code: "unauthorised", message: "pair first" }),
      text: async () => "",
    } as unknown as Response);

    await expect(gatewaySocketUrl("/api/work-surface/ws")).rejects.toBeInstanceOf(ApiError);
  });
});


it("offers the operator ticket through a subprotocol on the paired origin", async () => {
  vi.mocked(operatorProof).mockResolvedValue("a".repeat(64));
  vi.mocked(fetch)
    .mockResolvedValueOnce(issues("page"))
    .mockResolvedValueOnce({
      ok: true, status: 200, json: async () => ({ protocol: "swage.operator.ticket" }),
    } as Response);

  const socket = await gatewayConversationSocket("conversation");

  expect(socket.url).toBe("ws://localhost/api/conversations/conversation/ws?page_token=page");
  expect(socket.protocols).toEqual(["swage", "swage.operator.ticket"]);
  expect(fetch).toHaveBeenLastCalledWith("/api/conversations/conversation/operator-socket-ticket",
    expect.objectContaining({ method: "POST" }));
});
