// Renders a Markdown text that grows at its end, as a streamed reply does,
// without rendering again the part that more text can no longer change.
//
// The text is cut into its top-level blocks. Text added at the end changes
// the last of them (a paragraph gains a line, an open code fence its next
// line), and may show that block to belong to the one before it (a line
// reading `2` becomes `2.`, the next item of the list above). No block
// earlier than those two can change, so each keeps the HTML it was first
// given, and an addition costs the rendering of the last block alone,
// however long the text has grown.
//
// Two constructs reach across blocks, and the text from the first of either
// onwards is rendered as one block: raw HTML, whose elements may stay open
// over the blocks that follow it, and a link reference definition, which
// changes how a `[label]` anywhere in the text reads.

import { marked, type Token } from "marked";

export interface StreamedMarkdown {
  /**
   * The HTML of `text`, one string for each block of it. Joined, the strings
   * are what `render` gives for the whole text. While each text given
   * continues the one before, a block keeps its place and its HTML.
   */
  blocks(text: string): string[];
}

interface RenderedSource {
  source: string;
  html: string;
}

/** `render` gives the HTML of a Markdown source, ready to be shown. */
export function createStreamedMarkdown(render: (source: string) => string): StreamedMarkdown {
  // The start of the text that no addition can change, and its blocks' HTML.
  let settledSource = "";
  let settledHtml: string[] = [];
  // What the last call rendered beyond that, kept in case it is unchanged.
  let open: RenderedSource[] = [];

  function htmlOf(source: string): string {
    return open.find((rendered) => rendered.source === source)?.html ?? render(source);
  }

  return {
    blocks(text: string): string[] {
      if (!text.startsWith(settledSource)) {
        settledSource = "";
        settledHtml = [];
      }
      const tail = text.slice(settledSource.length);
      const tokens = marked.lexer(tail);

      if (tokens.some((token) => token.type === "def")) {
        // Nothing can stay settled once a definition may change how it reads.
        settledSource = "";
        settledHtml = [];
        open = [{ source: text, html: htmlOf(text) }];
        return open.map((rendered) => rendered.html).filter(Boolean);
      }

      // A block the text does not bear out exactly, a first raw HTML, and
      // all that follows either, are rendered together from the text itself.
      const ends = tokenEnds(tail, tokens);
      const exact = ends.length === tokens.length && ends.at(-1) !== tail.length ? ends.length - 1 : ends.length;
      const html = tokens.findIndex((token) => token.type === "html");
      const together = Math.max(0, Math.min(exact, html === -1 ? tokens.length : html));

      // Every block before the last two is settled.
      const blocks = tokens.flatMap((token, index) => token.type === "space" ? [] : [index]);
      const unsettled = Math.min(blocks.at(-2) ?? 0, together);
      for (const token of tokens.slice(0, unsettled)) {
        if (token.type === "space") continue;
        const blockHtml = htmlOf(token.raw);
        if (blockHtml) settledHtml.push(blockHtml);
      }
      if (unsettled > 0) settledSource = text.slice(0, settledSource.length + ends[unsettled - 1]);

      const sources = [
        ...tokens.slice(unsettled, together).filter((token) => token.type !== "space").map((token) => token.raw),
        tail.slice(together > 0 ? ends[together - 1] : 0),
      ].filter((source) => source.trim());
      open = sources.map((source) => ({ source, html: htmlOf(source) }));
      return [...settledHtml, ...open.map((rendered) => rendered.html)].filter(Boolean);
    },
  };
}

/**
 * Where in `source` each of the leading `tokens` ends, for as many of them as
 * account for its start exactly. The lexer reads every line ending as a line
 * feed, so a token is as long as its source only once that is done.
 */
function tokenEnds(source: string, tokens: Token[]): number[] {
  const ends: number[] = [];
  let end = 0;
  for (const token of tokens) {
    for (let read = 0; read < token.raw.length; read += 1) {
      const ending = source[end] === "\r";
      if ((ending ? "\n" : source[end]) !== token.raw[read]) return ends;
      end += ending && source[end + 1] === "\n" ? 2 : 1;
    }
    ends.push(end);
  }
  return ends;
}
