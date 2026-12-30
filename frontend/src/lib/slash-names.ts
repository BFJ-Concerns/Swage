// Where the composer is completing a skill command. The gateway reads a
// message as Markdown and leaves a `/name` inside code as text; the
// composer reads the draft with the Markdown reader that renders messages,
// so it offers names where the gateway would load them and nowhere else.

import { marked, type Token } from "marked";

export interface SlashContext {
  /** The name typed so far after the slash. */
  query: string;
  /** Offset of the slash. */
  start: number;
  /** Offset of the caret. */
  end: number;
  /** Name characters directly after the caret, up to closing punctuation. */
  following: string;
}

/** A complete command anywhere in the draft needs a fresh turn, even
 *  after the person has moved the caret away or dismissed suggestions. */
export function hasSkillCommand(text: string): boolean {
  for (const match of text.matchAll(/(?:^|\s)[(\[]*(\/[a-z0-9-]+)(?=[.,!?:;)\]]*(?:\s|$))/g)) {
    const end = match.index + match[0].length;
    if (!inCode(text, end - match[1].length, end)) return true;
  }
  return false;
}

export function slashContext(text: string, caret: number): SlashContext | null {
  const before = text.slice(0, caret);
  const match = /(?:^|\s)[(\[]*\/([a-z0-9-]*)$/.exec(before);
  if (!match) return null;
  const start = caret - match[1].length - 1;
  const after = /^([a-z0-9-]*)(?=[.,!?:;)\]]*(?:\s|$))/.exec(text.slice(caret));
  if (!after) return null;
  if (inCode(text, start, caret + after[1].length)) return null;
  return { query: match[1], start, end: caret, following: after[1] };
}

// A name no skill has, standing in for the one being typed so the draft
// reads as Markdown the same way whatever has been typed of it.
const PROBE = "/slash-name-probe";

/** Whether the command written from `start` to `end` sits inside code. */
export function inCode(text: string, start: number, end: number): boolean {
  const probed = text.slice(0, start) + PROBE + text.slice(end);
  return holdsProbeAsCode(marked.lexer(probed));
}

// Every token the reader produced, at any depth: block children, list
// items, table header and row cells, and inline runs within them.
function holdsProbeAsCode(value: unknown): boolean {
  if (Array.isArray(value)) return value.some(holdsProbeAsCode);
  if (!value || typeof value !== "object") return false;
  const token = value as Partial<Token> & Record<string, unknown>;
  if ((token.type === "code" || token.type === "codespan") && String(token.text).includes(PROBE)) return true;
  return ["tokens", "items", "header", "rows"].some((key) => holdsProbeAsCode(token[key]));
}
