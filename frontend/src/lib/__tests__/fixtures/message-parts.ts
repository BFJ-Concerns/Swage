import type { MessagePart } from "../../message-parts";
import type { ToolCallView } from "../../types";

/**
 * The parts the gateway gives a message whose order was not recorded: its
 * calls, then its text as one passage.
 */
export function callsThenText(calls: readonly ToolCallView[], text = ""): MessagePart[] {
  return [
    ...calls.map((call) => ({ type: "tool_call" as const, call })),
    ...(text ? [{ type: "text" as const, text }] : []),
  ];
}
