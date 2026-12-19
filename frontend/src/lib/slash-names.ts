// Where the composer is completing a skill command. The gateway reads a
// message as Markdown and leaves a `/name` inside a code span or fenced
// block as text; the composer offers names by the same rules, reading only
// what is written before the caret, so a span or fence still being typed
// counts as open.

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
  if (openInCode(text.slice(0, start))) return null;
  const after = /^([a-z0-9-]*)(?=[.,!?:;)\]]*(?:\s|$))/.exec(text.slice(caret));
  if (!after) return null;
  return { query: match[1], start, end: caret, following: after[1] };
}

const FENCE = /^ {0,3}(`{3,}|~{3,})/;

/** Whether the end of `text` sits inside code: an unclosed fence, or a
 * backtick run in the current paragraph that no later run of the same
 * length has closed. */
export function openInCode(text: string): boolean {
  let fence: { marker: string; length: number } | null = null;
  let paragraph: string[] = [];
  const lines = text.split("\n");
  for (const [index, line] of lines.entries()) {
    if (fence) {
      const run = new RegExp(`^ {0,3}(\\${fence.marker}{${fence.length},})\\s*$`).exec(line);
      if (run) fence = null;
      continue;
    }
    const opens = FENCE.exec(line);
    if (opens && !(opens[1][0] === "`" && line.slice(opens[0].length).includes("`"))) {
      fence = { marker: opens[1][0], length: opens[1].length };
      paragraph = [];
      continue;
    }
    // The line being written ends no paragraph until it is left blank.
    if (line.trim() === "" && index < lines.length - 1) paragraph = [];
    else paragraph.push(line);
  }
  if (fence) return true;
  let open: number | null = null;
  for (const run of paragraph.join("\n").match(/`+/g) ?? []) {
    if (open === null) open = run.length;
    else if (run.length === open) open = null;
  }
  return open !== null;
}
