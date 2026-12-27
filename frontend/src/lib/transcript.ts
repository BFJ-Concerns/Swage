import { authorLabel, messageOrigin } from "./message-authorship";
import { displayedTool } from "./tool-call-outcome";
import type { MessageView, ToolCallView } from "./types";

interface Includes {
  messages: boolean;
  reasoning: boolean;
  tools: boolean;
  subagents: boolean;
}

interface Passage {
  label?: string;
  json?: boolean;
  text: string;
}

export interface Transcript {
  title: string;
  entries: { author: string; passages: Passage[] }[];
}

function callPassage(call: ToolCallView, include: Includes): Passage | undefined {
  const tool = displayedTool(call);
  const delegated = tool === "delegate";
  if (!(delegated ? include.subagents : include.tools)) return;
  // The admitted invocation is what the page says ran. Never export the
  // whole record, which also holds the original request and audit fields.
  const args = call.admitted_as ? call.admitted_as.arguments : call.arguments;
  return {
    json: true,
    label: delegated ? "Subagent" : "Tool call",
    text: JSON.stringify({ tool, arguments: args, status: call.status, result: call.result }, null, 2),
  };
}

/** Work from the saved thread, with the same masked values and authors as the page. */
export function transcript(title: string, messages: MessageView[], include: Includes): Transcript {
  const entries: Transcript["entries"] = [];
  for (const message of messages) {
    const origin = messageOrigin(message);
    const showText = origin === "delegation" ? include.subagents
      : origin === "tool" ? include.tools
      : (origin === "user" || origin === "assistant") && include.messages;
    const passages: Passage[] = [];
    // On disk a call's children follow it as separate parts. Preserve the
    // order of the text around them and rejoin it where details are omitted.
    for (const part of message.parts?.length ? message.parts : [{ type: "text" as const, text: message.content }]) {
      if (part.type === "text" && showText && part.text) {
        const last = passages.at(-1);
        if (last && !last.label) last.text += part.text;
        else passages.push({ text: part.text });
      } else if (part.type === "reasoning" && include.reasoning) {
        passages.push({ label: "Reasoning", text: part.text });
      } else if (part.type === "tool_call") {
        const call = callPassage(part.call, include);
        if (call) passages.push(call);
      }
    }
    if (showText && message.attachments?.length) {
      passages.push({ text: message.attachments.length === 1 ? "[Picture]" : "[" + message.attachments.length + " pictures]" });
    }
    if (passages.length) entries.push({ author: authorLabel(message), passages });
  }
  return { title, entries };
}

export function transcriptText({ title, entries }: Transcript, markdown: boolean): string {
  const lines = [markdown ? "# " + title : title];
  for (const { author, passages } of entries) {
    lines.push(markdown ? "## " + author : author);
    for (const { label, text, json } of passages) {
      if (label) lines.push(markdown ? "### " + label : label);
      lines.push(markdown && json
        ? "```json\n" + text + "\n```" : text);
    }
  }
  return lines.join("\n\n") + "\n";
}
