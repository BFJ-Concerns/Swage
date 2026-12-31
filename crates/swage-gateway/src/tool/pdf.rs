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
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{RenderCache, RenderSettings, render_into};
use icu_normalizer::ComposingNormalizer;
use unicode_bidi::{BidiClass, BidiInfo, Level, bidi_class};

use super::picture::{LONGEST_EDGE, MOST_PIXELS, Part};

/// The largest PDF opened. It is held in memory while it is read.
pub(super) const MOST_PDF_BYTES: u64 = 256 * 1024 * 1024;

/// How far a small page is enlarged at most.
const MOST_ENLARGED: f32 = 4.0;

/// How far a part of a page is. A page is measured in points, and at this a
/// scan of 1,200 dots to the inch still gives every one of its dots.
const MOST_ENLARGED_PART: f32 = 1200.0 / 72.0;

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

/// The text of every page, in order. `None` for a file that is not opened.
pub(super) fn whole_text(bytes: &[u8]) -> Option<String> {
    let bytes = bytes.to_vec();
    apart(move || {
        let document = Document::open(bytes).ok()?;
        let pages: Vec<String> = document.texts(1).flatten().collect();
        Some(pages.join("\n\n"))
    })?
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

    /// Each page from `first`, counted from 1, drawn as a PNG, or the `part`
    /// of it.
    pub(super) fn pictures(
        &self,
        first: usize,
        part: Option<Part>,
    ) -> impl Iterator<Item = Result<Vec<u8>, String>> + '_ {
        let cache = RenderCache::new();
        self.pdf
            .pages()
            .iter()
            .skip(first.saturating_sub(1))
            .map(move |page| page_picture(page, &cache, part))
    }
}

fn page_picture<'a>(
    page: &'a Page<'a>,
    cache: &RenderCache<'a>,
    part: Option<Part>,
) -> Result<Vec<u8>, String> {
    let (width, height) = page.render_dimensions();
    let (left, top, width, height, most_enlarged) = match part {
        None => (0.0, 0.0, width, height, MOST_ENLARGED),
        Some(part) => (
            part.left * f64::from(width),
            part.top * f64::from(height),
            (part.right - part.left) as f32 * width,
            (part.bottom - part.top) as f32 * height,
            MOST_ENLARGED_PART,
        ),
    };
    let scale = (LONGEST_EDGE / width.max(height))
        .min((MOST_PIXELS / (width * height)).sqrt())
        .min(most_enlarged);
    let edge = |length: f32| ((length * scale) as u16).max(1);
    let mut drawing = RenderContext::new(edge(width), edge(height));
    render_into(
        page,
        cache,
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &mut drawing,
        Affine::scale(f64::from(scale))
            * Affine::translate((-left, -top))
            * page.initial_transform(true).to_kurbo(),
    );
    drawing.flush();
    let mut picture = Pixmap::new(drawing.width(), drawing.height());
    drawing.render_with(
        &mut picture,
        &mut Resources::default(),
        RasterizerSettings {
            target_init: TargetInit::Clear(WHITE),
            ..Default::default()
        },
    );
    picture.into_png().map_err(|error| error.to_string())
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
///
/// A page's text comes in the order it is drawn, which is nearly always the
/// order it is read in, columns included. What is drawn apart from the line
/// it belongs to, as a link or a word in another style can be, is put back
/// where it stands ([`Stretch::take_in`]).
#[derive(Default)]
struct PageText {
    stretches: Vec<Stretch>,
    /// The glyph drawn last.
    last: Option<Placed>,
    /// Whether white space was drawn since.
    spaced: bool,
    /// Where the run drawn last began, and what it said.
    last_run: Option<(Point, String)>,
}

/// The share of a font's height that sets two words apart. A justified line
/// can draw its words closer than a space is wide, and letters that are only
/// spaced out stand closer still.
const WORD_GAP: f64 = 0.13;

/// The widest a space in a line is taken to be, as a share of the same.
const WIDE_SPACE: f64 = 0.5;

/// How far back a stretch of text is looked for that another belongs in, so
/// that a page of countless scraps is still read quickly.
const STRETCHES_SEARCHED: usize = 2000;

/// Words drawn one after the other on one line.
struct Stretch {
    /// Which way the line runs, one long.
    along: Vec2,
    /// How far from the page's corner the line lies.
    across: f64,
    /// The height of its largest font.
    size: f64,
    words: Vec<Word>,
}

struct Word {
    /// Where it begins and ends along its line.
    start: f64,
    end: f64,
    text: String,
    /// Whether it is set apart from the word before it.
    apart: bool,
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

    /// Which way the line it is on runs.
    fn along(&self) -> Vec2 {
        let line = self.end - self.origin;
        if line.hypot() > 0.0 {
            line / line.hypot()
        } else {
            Vec2::new(1.0, 0.0)
        }
    }
}

impl Stretch {
    fn text(&self) -> String {
        let mut text = String::new();
        for word in &self.words {
            if word.apart && !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&word.text);
        }
        as_read(text)
    }

    /// Take `other` into this one where each part of it stands in a gap
    /// between two of its words, or right beside it. Gives it back where one
    /// does not: text farther off may be another column.
    fn take_in(&mut self, other: Stretch) -> Option<Stretch> {
        let size = self.size.max(other.size);
        if self.along.dot(other.along) < 0.999
            || (self.across - other.across).abs() > size / 5.0
            || !other.parts().all(|part| self.has_room_for(part, size))
        {
            return Some(other);
        }
        for mut word in other.words {
            let at = self.place_of(&word, size);
            word.apart = at > 0 && word.start - self.words[at - 1].end > size * WORD_GAP;
            if let Some(after) = self.words.get_mut(at) {
                after.apart = after.start - word.end > size * WORD_GAP;
            }
            self.words.insert(at, word);
        }
        self.size = size;
        None
    }

    /// The words, wherever a gap between two is as wide as the font is high
    /// taken as separate parts.
    fn parts(&self) -> impl Iterator<Item = &[Word]> {
        self.words
            .chunk_by(|word, next| next.start - word.end < self.size)
    }

    /// Which of the words one that starts where `word` does comes before.
    fn place_of(&self, word: &Word, size: f64) -> usize {
        // Letters may lean a little into what stands beside them.
        self.words
            .partition_point(|before| before.end <= word.start + size * WORD_GAP)
    }

    fn has_room_for(&self, part: &[Word], size: f64) -> bool {
        let (Some(first), Some(last)) = (part.first(), part.last()) else {
            return false;
        };
        let at = self.place_of(first, size);
        let before = at.checked_sub(1).map(|at| first.start - self.words[at].end);
        let after = self.words.get(at).map(|word| word.start - last.end);
        // Columns can stand closer than a line of either is high.
        let beside = -size * WORD_GAP..size * WIDE_SPACE;
        match (before, after) {
            (Some(_), Some(after)) => after >= beside.start,
            (Some(gap), None) | (None, Some(gap)) => beside.contains(&gap),
            (None, None) => false,
        }
    }
}

/// A line of a script written from right to left is drawn from the left like
/// any other, so what it says comes last letter first. This puts it in the
/// order it is read.
fn as_read(line: String) -> String {
    let (mut leftwards, mut rightwards) = (0, 0);
    for character in line.chars() {
        match bidi_class(character) {
            BidiClass::R | BidiClass::AL => leftwards += 1,
            BidiClass::L => rightwards += 1,
            _ => {}
        }
    }
    if leftwards == 0 {
        return line;
    }
    let base = if leftwards > rightwards {
        Level::rtl()
    } else {
        Level::ltr()
    };
    let info = BidiInfo::new(&line, Some(base));
    info.paragraphs
        .iter()
        .map(|paragraph| info.reorder_line(paragraph, paragraph.range.clone()))
        .collect()
}

/// What a glyph stands for. The shapes a typesetter joins or bends letters
/// into, as `ﬁ` and those of Arabic, are given as the letters, which is how
/// anyone searches for them. A glyph that joins letters written from right to
/// left gives the last of them first, as the glyphs around it come.
fn letters(said: BfString) -> String {
    let text = match said {
        BfString::Char(character) => character.to_string(),
        BfString::String(text) => text,
    };
    let shaped = |character| matches!(character, '\u{fb00}'..='\u{fdff}' | '\u{fe70}'..='\u{fefc}');
    let letters = if text.contains(shaped) {
        ComposingNormalizer::new_nfkc()
            .normalize(&text)
            .into_owned()
    } else {
        text
    };
    let leftwards = |character| matches!(bidi_class(character), BidiClass::R | BidiClass::AL);
    if letters.starts_with(leftwards) {
        letters.chars().rev().collect()
    } else {
        letters
    }
}

impl PageText {
    fn write(&mut self, glyph: Placed, said: &str) {
        let said: String = said
            .chars()
            .filter(|character| !character.is_control() || character.is_whitespace())
            .collect();
        let text = said.trim();
        if text.is_empty() {
            // Its place still counts: a line can go on after a wide space.
            self.spaced |= !said.is_empty();
            if !said.is_empty() && self.last.as_ref().is_some_and(|last| goes_on(last, &glyph)) {
                self.last = Some(glyph);
            }
            return;
        }
        let gap = self
            .last
            .as_ref()
            .filter(|last| goes_on(last, &glyph))
            .map(|last| (glyph.origin - last.end).dot(last.along()));
        let line = gap.and_then(|gap| Some((gap, self.stretches.last_mut()?)));
        let Some((gap, stretch)) = line else {
            let along = glyph.along();
            self.stretches.push(Stretch {
                along,
                across: along.cross(glyph.origin.to_vec2()),
                size: glyph.size,
                words: vec![Word {
                    start: along.dot(glyph.origin.to_vec2()),
                    end: along.dot(glyph.end.to_vec2()),
                    text: text.to_owned(),
                    apart: false,
                }],
            });
            self.spaced = false;
            self.last = Some(glyph);
            return;
        };
        let start = stretch.along.dot(glyph.origin.to_vec2());
        let end = stretch.along.dot(glyph.end.to_vec2());
        stretch.size = stretch.size.max(glyph.size);
        let apart =
            self.spaced || said.starts_with(char::is_whitespace) || gap > glyph.size * WORD_GAP;
        match stretch.words.last_mut().filter(|_| !apart) {
            Some(word) => {
                word.text.push_str(text);
                word.end = word.end.max(end);
            }
            None => stretch.words.push(Word {
                start,
                end,
                text: text.to_owned(),
                apart: true,
            }),
        }
        self.spaced = said.ends_with(char::is_whitespace);
        self.last = Some(glyph);
    }

    /// The page's text, where it has any that can be read. One whose fonts
    /// do not say which letters they draw has not, and neither has one where
    /// only a page number or the like does.
    fn finish(self) -> Option<String> {
        let mut lines: Vec<Stretch> = Vec::new();
        for stretch in self.stretches {
            let mut left = Some(stretch);
            for line in lines.iter_mut().rev().take(STRETCHES_SEARCHED) {
                match left.take() {
                    Some(stretch) => left = line.take_in(stretch),
                    None => break,
                }
            }
            lines.extend(left);
        }
        let text = lines
            .iter()
            .map(Stretch::text)
            .collect::<Vec<_>>()
            .join("\n");
        let readable = text.chars().filter(|c| c.is_alphanumeric()).count();
        let unknown = text.matches(char::REPLACEMENT_CHARACTER).count();
        (readable > unknown).then_some(text)
    }
}

/// Whether `glyph` goes on with the line `last` is on. Half the font's height
/// off the line leaves room for a raised or lowered figure. Going back by
/// more than a letter starts something else at the same height, such as
/// another column.
fn goes_on(last: &Placed, glyph: &Placed) -> bool {
    let size = glyph.size.max(last.size);
    let moved = glyph.origin - last.end;
    moved.cross(last.along()).abs() <= size / 2.0 && moved.dot(last.along()) >= -size
}

impl Device<'_> for PageText {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, '_>, props: DrawProps<'_>, _: &DrawMode) {
        let glyphs: Vec<(Placed, String)> = run
            .glyphs()
            .iter()
            .map(|glyph| {
                let said = glyph
                    .as_unicode()
                    .map_or_else(|| char::REPLACEMENT_CHARACTER.to_string(), letters);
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
        // A justified line, its words closer than a space is wide.
        assert_eq!(
            text("BT /F1 10 Tf 72 720 Td [(easier) -170 (to) -170 (read)] TJ ET").as_deref(),
            Some("easier to read")
        );
    }

    /// A browser draws a link or a word in another style after everything
    /// around it. Read in that order, "must not" would read as "may".
    #[test]
    fn a_word_drawn_after_its_line_is_read_in_its_place() {
        let drawn = "BT /F1 10 Tf 1 0 0 1 72 720 Tm (A client) Tj \
                     1 0 0 1 172 720 Tm (reply. See) Tj 1 0 0 1 254.5 720 Tm (.) Tj \
                     1 0 0 1 72 700 Tm (The next line) Tj \
                     1 0 0 1 115 720 Tm (MUST NOT) Tj \
                     1 0 0 1 225 720 Tm (RFC 1) Tj ET";
        assert_eq!(
            text(drawn).as_deref(),
            Some("A client MUST NOT reply. See RFC 1.\nThe next line")
        );
    }

    #[test]
    fn columns_are_read_one_after_the_other() {
        let drawn = "BT /F1 10 Tf 12 TL 1 0 0 1 72 720 Tm (Left one) Tj T* (left two) Tj \
                     1 0 0 1 122 720 Tm (Right one) Tj T* (right two) Tj ET";
        assert_eq!(
            text(drawn).as_deref(),
            Some("Left one\nleft two\nRight one\nright two")
        );
    }

    /// The glyphs of a line in Hebrew are drawn from the left, its last
    /// letter first.
    #[test]
    fn a_line_written_from_right_to_left_is_put_in_the_order_it_is_read() {
        assert_eq!(as_read("םלוע םולש".to_owned()), "שלום עולם");
        assert_eq!(as_read("2025 תנש".to_owned()), "שנת 2025");
        assert_eq!(as_read("a word: םולש".to_owned()), "a word: שלום");
        assert_eq!(as_read("1, 2 and 3".to_owned()), "1, 2 and 3");
    }

    #[test]
    fn joined_letters_are_read_as_the_letters_they_join() {
        assert_eq!(letters(BfString::Char('\u{fb03}')), "ffi");
        // Lam and khah in one glyph, which the line's turn puts right.
        let joined = letters(BfString::Char('\u{fccb}'));
        assert_eq!(as_read(joined), "\u{644}\u{62e}");
        assert_eq!(letters(BfString::Char('²')), "²");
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

        let bytes = document.pictures(1, None).next().unwrap().unwrap();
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
