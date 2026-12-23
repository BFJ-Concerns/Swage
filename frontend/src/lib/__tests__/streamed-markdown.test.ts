// @vitest-environment jsdom
/**
 * Tests for rendering a Markdown text that grows at its end.
 *
 * Scenarios covered:
 *   - at every length of a text, the blocks joined are the whole text's HTML
 *   - a block before the last is rendered once and keeps its place
 *   - an addition costs the rendering of the last block, not of the text
 *   - raw HTML and link reference definitions still render as the whole does
 *   - a text that does not continue the last is rendered afresh
 */
import { describe, expect, it } from "vitest";
import DOMPurify from "dompurify";
import { marked } from "marked";

import { createStreamedMarkdown } from "../streamed-markdown";

const parsed = (source: string): string => marked.parse(source) as string;
const whole = (source: string): string => DOMPurify.sanitize(parsed(source));

const texts: Record<string, string> = {
  paragraphs: "First paragraph with *emphasis* and `code`.\nIt has a second line.\n\nSecond paragraph.\n\nThird, with a [link](https://example.test/a).\n",
  headings: "# Title\n\nIntro text\n\n## Section\nBody under the heading.\n\nSetext heading\n---\n\nAfter it.\n",
  lists: "Steps:\n\n- one\n- two\n  - nested\n  - nested again\n- three\n\nThen a loose list:\n\n1. first\n\n   more of first\n\n2. second\n\nDone.\n",
  fences: "Before the code.\n\n```rust\nfn main() {\n\n    println!(\"hi\");\n}\n```\n\nBetween.\n\n~~~\nplain fence\n~~~\nAfter.\n",
  indented: "A paragraph.\n\n    indented code\n    second line\n\nA paragraph\n    with a lazy indented line.\n",
  tabs: "- item\n\n\tcode after a tab\n\nText.\n\n\tindented by a tab\n",
  listsApart: "- a\n\n* b\n\n* c\n\n1. one\n\n2. two\n\n- [ ] task\n\n-\n\n- d\n",
  quotesApart: "> first quote\n\n> second quote\n\n>\n\n> third\n",
  quotes: "> quoted line\nlazy continuation\n>\n> second paragraph\n\nOutside the quote.\n\n> another\n",
  tables: "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\nBelow the table.\n\n***\n\nBelow the rule.\n",
  rawHtml: "Above.\n\n<details>\n<summary>More</summary>\n\nInside the *details*.\n\n</details>\n\nBelow.\n",
  definitions: "See [the guide] and [another][ref].\n\nMore text.\n\n[the guide]: https://example.test/guide\n[ref]: https://example.test/ref\n\nAfter the definitions.\n",
  carriageReturns: "First line.\r\nSame paragraph.\r\n\r\n- a\r\n- b\r\n\r\nLast\rparagraph.\r\n",
  spaced: "\n\n  Leading blank lines.  \n\n\n\nMany blank lines above.\n   \nA line of spaces above.",
};

// Every kind of block in one reply, so that each meets the others.
texts.together = Object.entries(texts)
  .filter(([name]) => name !== "rawHtml" && name !== "definitions")
  .map(([, text]) => text)
  .join("\n\n");

/**
 * How the text called `name` is rendered at each of its lengths. The kinds of
 * block together are compared as Markdown renders them: sanitising so long a
 * text afresh at every length takes jsdom seconds, and how a block's HTML is
 * sanitised is shown by that kind's own text.
 */
const renderingOf = (name: string) => name === "together" ? parsed : whole;

describe("a Markdown text rendered as it grows", () => {
  for (const [name, text] of Object.entries(texts)) {
    const render = renderingOf(name);

    it(`gives the whole text's HTML at every length: ${name}`, () => {
      const streamed = createStreamedMarkdown(render);
      for (let length = 0; length <= text.length; length += 1) {
        const prefix = text.slice(0, length);
        expect(streamed.blocks(prefix).join(""), JSON.stringify(prefix)).toBe(render(prefix));
      }
    });

    it(`gives the whole text's HTML when it arrives in pieces: ${name}`, () => {
      for (const size of [2, 3, 7, 19]) {
        const streamed = createStreamedMarkdown(render);
        for (let length = size; length < text.length + size; length += size) {
          const prefix = text.slice(0, length);
          expect(streamed.blocks(prefix).join(""), JSON.stringify(prefix)).toBe(render(prefix));
        }
      }
    });
  }

  it("gives the whole text's sanitised HTML once every kind of block has arrived", () => {
    const streamed = createStreamedMarkdown(whole);
    let html = "";
    for (let length = 19; length < texts.together.length + 19; length += 19) {
      html = streamed.blocks(texts.together.slice(0, length)).join("");
    }
    expect(html).toBe(whole(texts.together));
  });

  it("renders a block before the last once and keeps its place", () => {
    const rendered: string[] = [];
    const streamed = createStreamedMarkdown((source) => {
      rendered.push(source);
      return whole(source);
    });
    const text = "First paragraph.\n\nSecond paragraph.\n\nThird";

    let blocks: string[] = [];
    for (let length = 1; length <= text.length; length += 1) blocks = streamed.blocks(text.slice(0, length));

    expect(blocks).toEqual(["<p>First paragraph.</p>\n", "<p>Second paragraph.</p>\n", "<p>Third</p>\n"]);
    // Once the third paragraph has begun, the first is not rendered again.
    const thirdBegan = rendered.findIndex((source) => source.includes("T"));
    expect(rendered.slice(thirdBegan).filter((source) => source.includes("First"))).toEqual([]);
  });

  it("costs the last block for each addition, however long the text has grown", () => {
    let cost = 0;
    const streamed = createStreamedMarkdown((source) => {
      cost += source.length;
      return whole(source);
    });
    const paragraph = "A paragraph of a reply that goes on for a while, done \u{1F389}.\r\n\r\n";
    const costOfParagraph = (count: number): number => {
      const before = paragraph.repeat(count);
      streamed.blocks(before);
      cost = 0;
      for (let length = 1; length <= paragraph.length; length += 1) {
        streamed.blocks(before + paragraph.slice(0, length));
      }
      return cost;
    };

    const early = costOfParagraph(2);
    const late = costOfParagraph(200);

    expect(late).toBe(early);
  });

  it("renders afresh a text that does not continue the last", () => {
    const streamed = createStreamedMarkdown(whole);
    streamed.blocks("One reply.\n\nIts second paragraph.\n\nIts third.");

    expect(streamed.blocks("Another reply.\n\nShorter.")).toEqual(["<p>Another reply.</p>\n", "<p>Shorter.</p>\n"]);
  });
});
