//! The pages of a PDF, as text and as pictures.
//!
//! One reader gives both. It interprets a page's drawing instructions, so
//! its text is every glyph the page draws, the invisible ones a scanner lays
//! over a scan included, put into lines by where they stand. A page with no
//! text, or whose layout matters, is drawn.

use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::hayro_cmap::{BfString, WritingMode};
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, SoftMask, TransformExt, interpret_page,
};
use hayro::hayro_syntax::page::Page;
use hayro::hayro_syntax::{DecryptionError, LoadPdfError, Pdf};
use hayro::kurbo::{Affine, BezPath, Point, Rect, Vec2};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};

/// The largest PDF opened. It is held in memory while it is read.
pub(super) const MOST_PDF_BYTES: u64 = 256 * 1024 * 1024;

/// A page is drawn no longer than this in pixels, which is as far as
/// providers scale a picture down before a model reads it.
const LONGEST_EDGE: f32 = 1568.0;
/// The most pixels a page is drawn with. Even a page that does not compress
/// at all is then a picture small enough for a result to carry.
const MOST_PIXELS: f32 = 1_700_000.0;
/// How far a small page is enlarged at most.
const MOST_ENLARGED: f32 = 4.0;

/// The units a glyph is measured in, to the size of its font.
const EM: f64 = 1000.0;

/// Room for a page whose parts are nested as deep as the reader follows.
const STACK_BYTES: usize = 16 * 1024 * 1024;

/// Whether a file that opens with `bytes` is a PDF. A reader looks for the
/// mark in the first kilobyte, since some files have other bytes ahead of
/// it, but a text that only speaks of the mark there is not one.
pub(super) fn is_pdf(opening: &[u8]) -> bool {
    const MARK: &[u8] = b"%PDF-";
    opening.starts_with(MARK)
        || (opening.contains(&0) && opening.windows(MARK.len()).any(|bytes| bytes == MARK))
}

/// Run `work`, which reads a PDF, on a thread of its own. A file the reader
/// panics on ends that thread, and there is no answer.
pub(super) fn apart<T: Send>(work: impl FnOnce() -> T + Send) -> Option<T> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("pdf".into())
            .stack_size(STACK_BYTES)
            .spawn_scoped(scope, work)
            .ok()?
            .join()
            .ok()
    })
}

/// Why a file was not opened as a PDF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unopened {
    /// It opens with a password.
    Locked,
    /// It is damaged, or no PDF the reader knows.
    Unreadable,
}

pub(super) struct Document {
    pdf: Pdf,
}

impl Document {
    pub(super) fn open(bytes: Vec<u8>) -> Result<Self, Unopened> {
        match Pdf::new(bytes) {
            Ok(pdf) => Ok(Self { pdf }),
            Err(LoadPdfError::Decryption(DecryptionError::PasswordProtected)) => {
                Err(Unopened::Locked)
            }
            Err(_) => Err(Unopened::Unreadable),
        }
    }

    pub(super) fn page_count(&self) -> usize {
        self.pdf.pages().len()
    }

    /// The text of each page from `first`, counted from 1. A page without
    /// any gives none.
    pub(super) fn texts(&self, first: usize) -> impl Iterator<Item = Option<String>> + '_ {
        let cache = InterpreterCache::new();
        self.pdf
            .pages()
            .iter()
            .skip(first.saturating_sub(1))
            .map(move |page| page_text(page, &cache))
    }

    /// Each page from `first`, counted from 1, drawn as a PNG.
    pub(super) fn pictures(
        &self,
        first: usize,
    ) -> impl Iterator<Item = Result<Vec<u8>, String>> + '_ {
        let cache = RenderCache::new();
        self.pdf
            .pages()
            .iter()
            .skip(first.saturating_sub(1))
            .map(move |page| page_picture(page, &cache))
    }
}

fn page_picture<'a>(page: &'a Page<'a>, cache: &RenderCache<'a>) -> Result<Vec<u8>, String> {
    let (width, height) = page.render_dimensions();
    let scale = (LONGEST_EDGE / width.max(height))
        .min((MOST_PIXELS / (width * height)).sqrt())
        .min(MOST_ENLARGED);
    render(
        page,
        cache,
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        },
    )
    .into_png()
    .map_err(|error| error.to_string())
}

fn page_text<'a>(page: &Page<'a>, cache: &InterpreterCache<'a>) -> Option<String> {
    let (width, height) = page.render_dimensions();
    let mut context = Context::new(
        page.initial_transform(true).to_kurbo(),
        Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
        cache,
        page.xref(),
        InterpreterSettings::default(),
    );
    let mut text = PageText::default();
    interpret_page(page, &mut context, &mut text);
    text.finish()
}

/// The text of a page as its glyphs are drawn.
#[derive(Default)]
struct PageText {
    text: String,
    /// The glyph drawn last.
    last: Option<Placed>,
    /// Where the run drawn last began, and what it said.
    last_run: Option<(Point, String)>,
}

/// Where a glyph stands on the page.
struct Placed {
    origin: Point,
    /// Where the glyph after it would stand.
    end: Point,
    /// The height of its font there.
    size: f64,
}

impl Placed {
    fn new(place: Affine, glyph: &Glyph<'_>, mode: WritingMode) -> Self {
        let next = match mode {
            WritingMode::Horizontal => {
                let width = match glyph {
                    Glyph::Outline(glyph) => glyph.advance_width(),
                    Glyph::Type3(glyph) => glyph.advance_width(),
                };
                Point::new(width.map_or(EM / 2.0, f64::from), 0.0)
            }
            WritingMode::Vertical => Point::new(0.0, -EM),
        };
        let origin = place * Point::ZERO;
        Self {
            origin,
            end: place * next,
            size: (place * Point::new(0.0, EM) - origin).hypot(),
        }
    }
}

impl PageText {
    fn write(&mut self, glyph: Placed, said: &str) {
        if let Some(last) = &self.last {
            let size = glyph.size.max(last.size);
            let line = last.end - last.origin;
            let line = if line.hypot() > 0.0 {
                line / line.hypot()
            } else {
                Vec2::new(1.0, 0.0)
            };
            let moved = glyph.origin - last.end;
            let gap = moved.dot(line);
            // Half the font's height off the line leaves room for a raised
            // or lowered figure. Going back by more than a letter starts
            // something else at the same height, such as another column.
            if moved.cross(line).abs() > size / 2.0 || gap < -size {
                self.end_line();
            } else if gap > size / 5.0
                && !said.starts_with(char::is_whitespace)
                && !self.text.ends_with(char::is_whitespace)
            {
                self.text.push(' ');
            }
        }
        for character in said.chars() {
            if character.is_whitespace() {
                self.text.push(' ');
            } else if !character.is_control() {
                self.text.push(character);
            }
        }
        self.last = Some(glyph);
    }

    fn end_line(&mut self) {
        self.text.truncate(self.text.trim_end().len());
        if !self.text.is_empty() {
            self.text.push('\n');
        }
    }

    /// The page's text, where it has any that can be read. One whose font
    /// does not say which letters it draws has not.
    fn finish(self) -> Option<String> {
        self.text
            .contains(char::is_alphanumeric)
            .then(|| self.text.trim().to_owned())
    }
}

impl Device<'_> for PageText {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, '_>, props: DrawProps<'_>, _: &DrawMode) {
        let glyphs: Vec<(Placed, String)> = run
            .glyphs()
            .iter()
            .map(|glyph| {
                let said = match glyph.as_unicode() {
                    Some(BfString::Char(character)) => character.to_string(),
                    Some(BfString::String(text)) => text,
                    None => char::REPLACEMENT_CHARACTER.to_string(),
                };
                let place = props.transform * glyph.transform();
                (Placed::new(place, glyph, run.writing_mode()), said)
            })
            .collect();
        let Some((first, _)) = glyphs.first() else {
            return;
        };
        // Outlined text is drawn twice, and so is a bold made by drawing it
        // again a little to the side.
        let said: String = glyphs.iter().map(|(_, said)| said.as_str()).collect();
        let again = self.last_run.as_ref().is_some_and(|(origin, before)| {
            *before == said && (first.origin - *origin).hypot() < first.size * 0.15
        });
        if again {
            return;
        }
        self.last_run = Some((first.origin, said));
        for (glyph, said) in glyphs {
            self.write(glyph, &said);
        }
    }

    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'_>, _: &DrawMode) {}
    fn draw_image(&mut self, _: Image<'_, '_>, _: ImageDrawProps<'_>) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn pop_clip(&mut self) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'_>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn pop_transparency_group(&mut self) {}
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A PDF with a page for each of `pages`, the instructions that draw it.
    /// `F1` is the reader's own Helvetica.
    pub(in crate::tool) fn pdf(pages: &[&str]) -> Vec<u8> {
        let page_id = |index: usize| 4 + 2 * index;
        let kids: Vec<String> = (0..pages.len())
            .map(|index| format!("{} 0 R", page_id(index)))
            .collect();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            format!(
                "<< /Type /Pages /Kids [{}] /Count {} >>",
                kids.join(" "),
                pages.len()
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
                .to_owned(),
        ];
        for (index, drawn) in pages.iter().enumerate() {
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
                 /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
                page_id(index) + 1
            ));
            objects.push(format!(
                "<< /Length {} >>\nstream\n{drawn}\nendstream",
                drawn.len()
            ));
        }
        let mut file = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
        let mut places = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            places.push(file.len());
            file.extend(format!("{} 0 obj\n{object}\nendobj\n", index + 1).into_bytes());
        }
        let table = file.len();
        file.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).into_bytes());
        for place in places {
            file.extend(format!("{place:010} 00000 n \n").into_bytes());
        }
        file.extend(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{table}\n%%EOF\n",
                objects.len() + 1
            )
            .into_bytes(),
        );
        file
    }

    /// The instructions that draw `lines` one beneath the other.
    pub(in crate::tool) fn lines(lines: &[&str]) -> String {
        let mut drawn = String::from("BT /F1 12 Tf 72 720 Td 14 TL");
        for line in lines {
            drawn.push_str(&format!(" ({line}) Tj T*"));
        }
        drawn + " ET"
    }

    /// A page that draws a blue square and says nothing.
    pub(in crate::tool) const BLUE_SQUARE: &str = "0 0 1 rg 100 100 400 400 re f";

    fn text(drawn: &str) -> Option<String> {
        let document = Document::open(pdf(&[drawn])).unwrap();
        assert_eq!(document.page_count(), 1);
        document.texts(1).next().unwrap()
    }

    #[test]
    fn text_is_put_into_the_lines_and_words_it_is_drawn_in() {
        assert_eq!(
            text(&lines(&["Quarterly report", "Sales rose"])).as_deref(),
            Some("Quarterly report\nSales rose")
        );
        // Words set apart by moving on, with no space drawn between them,
        // and letters moved closer together.
        assert_eq!(
            text("BT /F1 12 Tf 72 720 Td [(Hel) 40 (lo) -400 (world)] TJ ET").as_deref(),
            Some("Hello world")
        );
        assert_eq!(
            text("BT /F1 12 Tf 72 720 Td (Name) Tj 200 0 Td (Total) Tj ET").as_deref(),
            Some("Name Total")
        );
    }

    #[test]
    fn text_drawn_twice_in_one_place_is_read_once() {
        assert_eq!(
            text("BT /F1 12 Tf 2 Tr 72 720 Td (Bold) Tj ET").as_deref(),
            Some("Bold")
        );
        assert_eq!(
            text("BT /F1 12 Tf 72 720 Td (Bold) Tj 0.3 0 Td (Bold) Tj ET").as_deref(),
            Some("Bold")
        );
    }

    #[test]
    fn a_page_that_only_draws_has_no_text_and_a_picture() {
        let document = Document::open(pdf(&[BLUE_SQUARE])).unwrap();
        assert_eq!(document.texts(1).next(), Some(None));

        let bytes = document.pictures(1).next().unwrap().unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut pixels).unwrap();
        assert!(frame.width < frame.height && frame.height <= 1568);
        let at = |x: usize, y: usize| {
            let start = y * frame.line_size + x * frame.color_type.samples();
            [pixels[start], pixels[start + 1], pixels[start + 2]]
        };
        let (width, height) = (frame.width as usize, frame.height as usize);
        // The square stands on the lower left of the page.
        let [red, green, blue] = at(width / 2, height * 3 / 5);
        assert!(blue > 200 && red < 60 && green < 60, "{red} {green} {blue}");
        assert_eq!(at(width / 2, height / 10), [255, 255, 255]);
    }

    #[test]
    fn a_file_that_is_no_pdf_inside_is_not_opened() {
        assert_eq!(
            Document::open(b"%PDF-1.7\nnothing more".to_vec()).err(),
            Some(Unopened::Unreadable)
        );
        assert_eq!(
            apart::<()>(|| panic!("a page the reader cannot cope with")),
            None
        );
    }

    #[test]
    fn a_text_that_speaks_of_a_pdf_is_not_one() {
        assert!(is_pdf(&pdf(&[])));
        assert!(is_pdf(b"\0\0junk\n%PDF-1.4\n"));
        assert!(!is_pdf(b"A file that starts with %PDF- is a PDF."));
    }
}
