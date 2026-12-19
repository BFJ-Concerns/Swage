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

function holdsProbeAsCode(tokens: Token[]): boolean {
  return tokens.some((token) => {
    if ((token.type === "code" || token.type === "codespan") && token.text.includes(PROBE)) return true;
    const nested = [
      ...("tokens" in token && Array.isArray(token.tokens) ? token.tokens : []),
      ...("items" in token && Array.isArray(token.items) ? token.items as Token[] : []),
    ];
    return holdsProbeAsCode(nested);
  });
}
