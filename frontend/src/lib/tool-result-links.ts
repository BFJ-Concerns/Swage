// What a tool call left behind that has a page of its own. A result says so
// by carrying `view_url`, an address inside the app; nothing here knows which
// tool wrote it. The conversation draws each as a card beside the calls, so a
// surface or a run is never something to dig out of a folded result.

import { callsOf, type DrawnPart } from "./message-parts";
import { parseRoute } from "./router";
import type { ToolCallView } from "./types";

/** What an address inside the app leads to, as far as a card needs to say. */
export type OpenableKind = "surface" | "workflow_run" | "page";

export interface OpenableResult {
  href: string;
  kind: OpenableKind;
  /** The surface the address names, where it names one. */
  surfaceId: string | null;
  /** The workflow run the address names, where it names one. */
  workflowRunId: string | null;
  /** The headline of the call that named the address, where it has one. */
  headline: string | null;
}

// An address is a path on this origin: one leading slash, no whitespace or
// control characters, nothing that could be read as another host.
const APP_PATH = /^\/(?![\/\\])[^\u0000- \u007f\\]*$/u;

/** The address a call's result names, or null where it names none. */
export function resultAddress(call: ToolCallView): string | null {
  let result: unknown = call.result;
  if (typeof result === "string") {
    try {
      result = JSON.parse(result);
    } catch {
      return null;
    }
  }
  if (!result || typeof result !== "object" || !("view_url" in result)) return null;
  const path = result.view_url;
  return typeof path === "string" && APP_PATH.test(path) ? path : null;
}

function openable(call: ToolCallView): OpenableResult | null {
  const href = resultAddress(call);
  if (href === null) return null;
  let kind: OpenableKind = "page";
  let surfaceId: string | null = null;
  let workflowRunId: string | null = null;
  try {
    const route = parseRoute(href);
    surfaceId = route.surfaceId;
    if (surfaceId) kind = "surface";
    else if (route.workflowRunId) {
      kind = "workflow_run";
      workflowRunId = route.workflowRunId;
    }
  } catch {
    // An address the router cannot read is still a page the gateway serves.
  }
  return { href, kind, surfaceId, workflowRunId, headline: call.summary ?? null };
}

function collect(calls: ToolCallView[], into: Map<string, OpenableResult>): void {
  for (const call of calls) {
    const found = openable(call);
    if (found) {
      // A later call to the same address is the newer account of it, and
      // keeps the headline an earlier call gave where it has none of its own.
      const headline = found.headline ?? into.get(found.href)?.headline ?? null;
      into.delete(found.href);
      into.set(found.href, { ...found, headline });
    }
    if (call.sub_calls?.length) collect(call.sub_calls, into);
  }
}

/** The distinct addresses a run of calls named, in the order each was last named. */
export function openableResults(calls: ToolCallView[]): OpenableResult[] {
  const found = new Map<string, OpenableResult>();
  collect(calls, found);
  return [...found.values()];
}

/**
 * The cards a drawn reply shows, by the index of the run each follows. An
 * address named by several runs is drawn once, after the last of them, so a
 * surface written across a reply has one card where the writing ended.
 */
export function openableByRun(drawn: DrawnPart[]): Map<number, OpenableResult[]> {
  // One map across the whole reply, so the run that names an address last
  // still shows the headline an earlier run gave it.
  const found = new Map<string, OpenableResult>();
  const lastRun = new Map<string, number>();
  drawn.forEach((part, index) => {
    if (part.type !== "tool_calls") return;
    const before = new Map(found);
    collect(callsOf(part.entries), found);
    for (const [href, result] of found) {
      if (before.get(href) !== result) lastRun.set(href, index);
    }
  });
  const perRun = new Map<number, OpenableResult[]>();
  for (const [href, result] of found) {
    const index = lastRun.get(href);
    if (index === undefined) continue;
    const results = perRun.get(index);
    if (results) results.push(result);
    else perRun.set(index, [result]);
  }
  return perRun;
}
