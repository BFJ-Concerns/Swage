/**
 * Tests for a message's parts: the passages and calls of a turn, built from
 * its frames in the order they arrive, and what a view draws for them.
 */
import { describe, expect, it } from "vitest";

import {
  appendText, callsOf, drawingOf, endCall, endingOnPassage, nestCalls, reportCall, startCall, textOf, textThenCalls, withCalls,
  type MessagePart,
} from "../message-parts";
import type { ServerEvent, ToolCallView } from "../types";

type ToolStart = Extract<ServerEvent, { type: "tool_start" }>;
type ToolEnd = Extract<ServerEvent, { type: "tool_end" }>;

const start = (call_id: string, parent_call_id?: string): ToolStart => ({
  type: "tool_start", call_id, tool: "lookup", arguments: { of: call_id },
  ...(parent_call_id ? { parent_call_id } : {}),
});

const end = (call_id: string, parent_call_id?: string): ToolEnd => ({
  type: "tool_end", call_id, tool: "lookup", result: `${call_id} found`, status: "success",
  duration_ms: 3, truncated: false,
  ...(parent_call_id ? { parent_call_id } : {}),
});

/** The parts as a reader would list them: passages, and calls by id and status. */
function listed(parts: readonly MessagePart[]): string[] {
  return parts.map((part) => "text" in part ? part.text : part.type === "skills_loaded" ? part.names.join(", ") : `${part.call.call_id}:${part.call.status ?? "running"}`);
}

const call = (call_id: string, parent_call_id: string | null = null): ToolCallView => ({
  call_id, tool: "lookup", arguments: {}, result: "found", status: "success",
  duration_ms: 1, truncated: false, total_bytes: null, parent_call_id, summary: null,
});

describe("a turn's parts, built from its frames", () => {
  it("keeps passages and calls in the order their frames arrived", () => {
    let parts: MessagePart[] = [];
    parts = appendText(parts, "Looking ");
    parts = appendText(parts, "first.");
    parts = startCall(parts, start("a"));
    parts = endCall(parts, end("a"));
    parts = startCall(parts, start("b"));
    parts = appendText(parts, "Then ");
    parts = endCall(parts, end("b"));
    parts = appendText(parts, "done.");

    expect(listed(parts)).toEqual(["Looking first.", "a:success", "b:success", "Then done."]);
    expect(textOf(parts)).toBe("Looking first.Then done.");
    expect(callsOf(parts).map((made) => made.call_id)).toEqual(["a", "b"]);
  });

  it("keeps a running call's latest word, wherever the call is held, until it ends", () => {
    const report = (call_id: string, message: string): ServerEvent & { type: "tool_progress" } =>
      ({ type: "tool_progress", call_id, message });
    let parts = startCall(startCall([], start("a")), start("b", "a"));
    parts = reportCall(reportCall(parts, report("b", "10 of 40")), report("b", "20 of 40"));

    expect(callsOf(parts)[0].progress).toBeUndefined();
    expect(callsOf(parts)[0].sub_calls?.[0].progress).toBe("20 of 40");

    parts = reportCall(endCall(parts, end("b", "a")), report("b", "late"));
    expect(callsOf(parts)[0].sub_calls?.[0].progress).toBeUndefined();
  });

  it("begins a new passage after a call and adds nothing for empty text", () => {
    let parts = appendText([], "");
    expect(parts).toEqual([]);
    parts = startCall(appendText(parts, "Before."), start("a"));
    parts = appendText(appendText(parts, ""), "After.");

    expect(listed(parts)).toEqual(["Before.", "a:running", "After."]);
  });

  it("leaves the parts it was given as they were", () => {
    const before: MessagePart[] = [{ type: "text", text: "Kept." }];
    const snapshot = structuredClone(before);

    endCall(startCall(appendText(before, " More."), start("a")), end("a"));

    expect(before).toEqual(snapshot);
  });

  it("settles the latest running call of an id that recurs", () => {
    let parts: MessagePart[] = [];
    parts = endCall(startCall(parts, start("same")), end("same"));
    parts = appendText(parts, "Again.");
    parts = startCall(parts, start("same"));
    expect(listed(parts)).toEqual(["same:success", "Again.", "same:running"]);

    parts = endCall(parts, end("same"));
    expect(listed(parts)).toEqual(["same:success", "Again.", "same:success"]);
  });

  it("draws a call that ended with no start where it ended", () => {
    const parts = endCall(appendText([], "Asked first."), { ...end("gated"), status: "rejected" });

    expect(listed(parts)).toEqual(["Asked first.", "gated:rejected"]);
    expect(callsOf(parts)[0].arguments).toBeNull();
  });

  it("holds a call another call made under the latest call of its parent's id", () => {
    let parts: MessagePart[] = [];
    parts = endCall(startCall(parts, start("script")), end("script"));
    parts = startCall(parts, start("script"));
    parts = startCall(parts, start("inner", "script"));
    parts = endCall(parts, end("inner", "script"));

    const [first, second] = callsOf(parts);
    expect(first.sub_calls).toBeUndefined();
    expect(second.sub_calls?.map((made) => [made.call_id, made.status])).toEqual([["inner", "success"]]);
    expect(listed(parts)).toEqual(["script:success", "script:running"]);
  });

  it("draws nothing for a call whose parent is not among the parts", () => {
    expect(startCall([], start("orphan", "nowhere"))).toEqual([]);
  });

  it("holds a call made two levels down under the call that made it", () => {
    let parts: MessagePart[] = [];
    parts = startCall(parts, start("outer"));
    parts = startCall(parts, start("middle", "outer"));
    parts = startCall(parts, start("inner", "middle"));
    parts = endCall(parts, end("inner", "middle"));

    const middle = callsOf(parts)[0].sub_calls![0];
    expect(middle.status).toBeNull();
    expect(middle.sub_calls?.map((made) => [made.call_id, made.status])).toEqual([["inner", "success"]]);

    parts = endCall(parts, end("middle", "outer"));

    const [outer] = callsOf(parts);
    expect(listed(parts)).toEqual(["outer:running"]);
    expect(outer.sub_calls?.map((made) => [made.call_id, made.status])).toEqual([["middle", "success"]]);
    expect(outer.sub_calls![0].sub_calls?.map((made) => made.call_id)).toEqual(["inner"]);
  });

  it("joins a call made two levels down to the latest call of its parent's id", () => {
    let parts: MessagePart[] = [];
    for (const round of [1, 2]) {
      parts = startCall(parts, start("script"));
      parts = startCall(parts, start("step", "script"));
      if (round === 1) {
        parts = endCall(parts, end("step", "script"));
        parts = endCall(parts, end("script"));
      }
    }
    parts = startCall(parts, start("deep", "step"));

    const [first, second] = callsOf(parts);
    expect(first.sub_calls![0].sub_calls).toBeUndefined();
    expect(second.sub_calls![0].sub_calls?.map((made) => made.call_id)).toEqual(["deep"]);
  });

  it("counts a call's time from when it began, where its frame says how long ago that was", () => {
    const now = 1_000_000;

    const [asItBegan] = callsOf(startCall([], start("a"), now));
    const [sentAgain] = callsOf(startCall([], { ...start("a"), began_ms_ago: 30_000 }, now));

    expect(asItBegan.started_at_ms).toBe(now);
    expect(sentAgain.started_at_ms).toBe(now - 30_000);
  });

  it("changes each call and leaves the passages", () => {
    const parts = startCall(appendText([], "Text."), start("a"));

    const stopped = withCalls(parts, (made) => ({ ...made, status: "cancelled" }));

    expect(listed(stopped)).toEqual(["Text.", "a:cancelled"]);
  });

  it("lists a message's text before the calls it carries", () => {
    expect(listed(textThenCalls("Asked.", [call("a")]))).toEqual(["Asked.", "a:success"]);
    expect(listed(textThenCalls("", [call("a")]))).toEqual(["a:success"]);
  });
});

describe("what a view draws for the parts", () => {
  const text = (value: string): MessagePart => ({ type: "text", text: value });
  const made = (call_id: string, parent: string | null = null): MessagePart =>
    ({ type: "tool_call", call: call(call_id, parent) });

  /** The drawing as a reader would list it: passages, and runs of call ids. */
  function shown(parts: MessagePart[]): (string | string[])[] {
    return drawingOf(parts).map((part) =>
      part.type !== "tool_calls" ? part.text : callsOf(part.entries).map((drawn) => drawn.call_id));
  }

  it("draws each passage and each run of consecutive calls, top to bottom", () => {
    expect(shown([text("One."), made("a"), made("b"), text("Two."), made("c")]))
      .toEqual(["One.", ["a", "b"], "Two.", ["c"]]);
  });

  it("draws nothing for a passage of white space, and its neighbours as one run", () => {
    expect(shown([made("a"), text("\n\n"), made("b"), text(" "), text("End.")]))
      .toEqual([["a", "b"], "End."]);
  });

  it("holds reasoning in place among calls while nesting their children", () => {
    const thought = { type: "reasoning" as const, text: "Check one more thing." };
    const run = drawingOf([thought, made("outer"), made("inner", "outer"), thought, made("after"), text("Answer.")]);
    expect(run).toEqual([
      { type: "tool_calls", entries: [
        thought, { type: "tool_call", call: { ...call("outer"), sub_calls: [call("inner", "outer")] } },
        thought, made("after"),
      ] },
      text("Answer."),
    ]);
  });

  it("nests a recorded call under the call that made it", () => {
    const [run] = drawingOf([made("outer"), made("inner", "outer"), made("after")]);

    expect(run.type === "tool_calls" && callsOf(run.entries).map((drawn) =>
      [drawn.call_id, drawn.sub_calls?.map((sub) => sub.call_id)])).toEqual([
      ["outer", ["inner"]],
      ["after", undefined],
    ]);
  });

  it("joins a nested call to the latest call of its parent's id before it, else the first after", () => {
    const nested = nestCalls([
      call("early", "reused"), call("reused"), call("reused"), call("late", "reused"),
    ]);

    expect(nested.map((drawn) => drawn.sub_calls?.map((sub) => sub.call_id))).toEqual([["early"], ["late"]]);
  });

  it("nests a recorded call made two levels down under its own parent", () => {
    const [outer, after] = nestCalls([
      call("outer"), call("middle", "outer"), call("inner", "middle"), call("after"),
    ]);

    expect(outer.sub_calls?.map((sub) => sub.call_id)).toEqual(["middle"]);
    expect(outer.sub_calls![0].sub_calls?.map((sub) => sub.call_id)).toEqual(["inner"]);
    expect(after.sub_calls).toBeUndefined();
  });

  it("draws every call under a call that others were made under, at each depth", () => {
    const [run] = drawingOf([
      made("outer"), made("first", "outer"), made("deep", "first"), made("second", "outer"),
    ]);

    const [outer] = run.type === "tool_calls" ? callsOf(run.entries) : [];
    expect(outer.sub_calls?.map((sub) => [sub.call_id, sub.sub_calls?.map((deep) => deep.call_id)])).toEqual([
      ["first", ["deep"]],
      ["second", undefined],
    ]);
  });

  it("leaves out a call whose parent is not listed, and calls that only name each other", () => {
    const nested = nestCalls([call("top"), call("lost", "nowhere"), call("a", "b"), call("b", "a")]);

    expect(nested.map((drawn) => [drawn.call_id, drawn.sub_calls])).toEqual([["top", undefined]]);
  });

  it("keeps the calls a running call already holds", () => {
    const holding: ToolCallView = { ...call("outer"), sub_calls: [call("held", "outer")] };

    const [drawn] = nestCalls([holding, call("listed", "outer")]);

    expect(drawn.sub_calls?.map((sub) => sub.call_id)).toEqual(["held", "listed"]);
  });

  it("hands back the same drawn parts for what a token left as it was", () => {
    // A view redraws only what changed, so a token costs a long reply no
    // more than a short one.
    let parts: MessagePart[] = appendText([], "Before. ");
    for (const id of ["a", "b"]) parts = endCall(startCall(parts, start(id)), end(id));
    parts = appendText(parts, "Between. ");
    parts = endCall(startCall(parts, start("c")), end("c"));
    parts = appendText(parts, "After");
    const before = drawingOf(parts);

    const after = drawingOf(appendText(parts, " and more"));

    expect(after.map((part, index) => part === before[index])).toEqual([true, true, true, true, false]);
    expect(after.at(-1)).toEqual({ type: "text", text: "After and more" });
  });

  it("draws a run anew once one of its calls has changed", () => {
    let parts: MessagePart[] = startCall(startCall([], start("a")), start("b"));
    const running = drawingOf(parts);
    parts = endCall(parts, end("b"));

    const ended = drawingOf(parts);

    expect(ended[0]).not.toBe(running[0]);
    expect(ended).toEqual([{ type: "tool_calls", entries: parts }]);
  });

  it("ends a drawing on a passage, adding an empty one only where it ends on calls or holds nothing", () => {
    const onText = drawingOf([made("a"), text("End.")]);
    expect(endingOnPassage(onText)).toBe(onText);
    expect(endingOnPassage(drawingOf([text("Start."), made("a")])).at(-1)).toEqual({ type: "text", text: "" });
    expect(endingOnPassage([])).toEqual([{ type: "text", text: "" }]);
  });
});
