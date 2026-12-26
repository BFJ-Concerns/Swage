// Load the typesetter and its fonts only for a PDF. A long conversation
// can take seconds to lay out, during which the page must stay usable.
import pdfMake, { type Content } from "pdfmake/build/pdfmake";
import fonts from "pdfmake/build/vfs_fonts";
import type { Transcript } from "./transcript";

pdfMake.addVirtualFileSystem(fonts);
pdfMake.setUrlAccessPolicy(() => false);

self.onmessage = async ({ data }: MessageEvent<Transcript>) => {
  try {
    const content: Content[] = [{ text: data.title, fontSize: 18, bold: true }];
    for (const { author, passages } of data.entries) {
      content.push({ text: author, bold: true, fontSize: 13, margin: [0, 14, 0, 3] });
      for (const { label, text } of passages) {
        if (label) content.push({ text: label, bold: true, margin: [0, 6, 0, 2] });
        content.push({ text, margin: [0, 0, 0, 4], preserveLeadingSpaces: true });
      }
    }
    const pdf = pdfMake.createPdf({
      content,
      info: { title: data.title },
      defaultStyle: { fontSize: 11, lineHeight: 1.25 },
      footer: (page, count) => ({ text: page + " / " + count, alignment: "center", fontSize: 9 }),
    });
    self.postMessage(await pdf.getBlob());
  } catch {
    self.postMessage(null);
  }
};
