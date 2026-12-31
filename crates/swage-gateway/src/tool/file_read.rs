//! File read tool — reads file contents within the workspace.
//!
//! Validates the requested path against the workspace root before reading, and
//! truncates output that exceeds the configured limit. A picture is returned as
//! the result's image and a PDF as the text or the pictures of its pages. Any
//! other binary file is refused.

use super::call_limits;
use super::cut_edges::{AROUND, TextCut, note_cut};
use super::output_window::optional_offset_bytes;
use super::pdf::{self, Document, Unopened};
use super::picture::{self, Part};
use super::reading_definitions as wording;
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use swage_core::secret_masking::whole_characters;
use swage_core::{ToolError, sniff_image};
use swage_protocol::client::question::LocationAccess;
use swage_tool::context::ToolContext;
use swage_tool::result_images::{MOST_RESULT_IMAGE_BYTES, RESULT_IMAGES_FIELD};

use crate::tool::Tool;
use crate::tool::workspace::{
    binary_size_description, location_approval_error, read_text_sample, resolve_context_path,
};

// ---------------------------------------------------------------------------
// Implementation
// ---------------------------------------------------------------------------

pub struct FileReadTool {
    pub max_output_bytes: usize,
}

#[async_trait]
impl Tool for FileReadTool {
    fn continuation_fields(&self) -> &[&str] {
        &["follow_up"]
    }

    fn name(&self) -> &str {
        "file_read"
    }
    fn fixed_effect(&self) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn display_hints(&self) -> swage_tool::tool::ToolDisplayHints {
        swage_tool::tool::ToolDisplayHints {
            summary_param: Some("path"),
        }
    }

    fn description(&self) -> &str {
        "Read a text file, look at a picture, or read the pages of a PDF. A file is taken \
         for what its contents are, whatever its name says. A file that does not exist \
         fails saying so, a binary file of any other kind is refused, and reading changes \
         nothing.\n\n\
         Text comes back as `output`. Use `start_line` and `line_count` for a passage \
         around a search hit. A result longer than the installation's output limit comes \
         back cut at that limit and marked `truncated`, with the file's size in \
         `total_bytes` and the place to carry on from in `next_offset_bytes`; use \
         `follow_up` to continue the same selection.\n\n\
         A PNG, JPEG, GIF or WebP picture is attached to the result as an image, and \
         `output` gives its format, its size in pixels and its size in bytes. One too \
         large to send as it is comes as a smaller copy of the whole picture, and \
         `output` then says how the copy differs from the original. Where no copy can be \
         made, `output` gives the same facts and the reason, and nothing is attached.\n\n\
         A PDF comes back as the text of its pages, each under a line that gives its \
         number, with the number of pages it has in `total_pages`. A long one is continued \
         with `follow_up` like any long text, and `page` and `page_count` go straight to \
         the pages wanted. The text is the words of a page without where they stood on \
         it: a table's empty cells leave no gap, so a value can read as though it stood in \
         another column, and a formula, a filled-in form or the numbers on a chart's axes \
         come out in pieces. Where an answer rests on one of these, look at the page: \
         `as_pictures` returns pages as pictures in place of their text, at most three in \
         a result with `follow_up` for the next. A picture takes far more room than a page \
         of text, and only the most recent pictures stay in view as later results arrive, \
         so take what you need from the pages you have before reading on. A page with no \
         text that can be read, such as a scan, is listed in `pages_without_text` and can \
         be read as a picture; where none of the pages asked for has any, they come as \
         pictures unasked."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "max_output_bytes": call_limits::page_schema(),
                "path": {
                    "type": "string",
                    "description": format!(
                        "The file to read: {} Where reading the file waits for the person's yes, the call itself asks them.",
                        super::workspace::FILE_PATH_FORMS,
                    )
                },
                "start_line": {
                    "type":"integer", "minimum":1,
                    "description":"First line to read, counting from 1. Omit to start at the beginning. Use either this or offset_bytes."
                },
                "line_count": {
                    "type":"integer", "minimum":1,
                    "description":"Maximum number of lines to read from the starting point, including a partial first line. Omit to read to the end."
                },
                "offset_bytes": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Where in the file to start, counted in bytes: the `next_offset_bytes` of the result being continued. Omit to read from the beginning."
                },
                "page": {
                    "type": "integer", "minimum": 1,
                    "description": "In a PDF, the first page to read, counting the file's pages from 1, which need not be the number printed on the page. Omit to start at the first page."
                },
                "page_count": {
                    "type": "integer", "minimum": 1,
                    "description": "In a PDF, the most pages to read, starting at `page`. Omit to read text on to the last page, or for one page as a picture."
                },
                "as_pictures": {
                    "type": "boolean",
                    "description": "In a PDF, true returns the pages as pictures in place of their text: for a layout, table, formula, chart, figure, form or handwriting, which the text loses or carries out of place. Omit for text."
                },
                "part": wording::part_schema(),
                "justification": {
                    "type": "string",
                    "description": swage_agent::JUSTIFICATION_DESCRIPTION
                }
            },
            "required": ["path"], "additionalProperties": false
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        call_limits::page_size(params, self.name(), self.max_output_bytes)?;
        ReadSelection::parse(self.name(), params).map(|_| ())
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let path_str = params["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidParameters {
                name: self.name().to_owned(),
                message: "Missing required argument: path".to_owned(),
            })?
            .to_string();
        let selection = ReadSelection::for_call(self.name(), &params, ctx)?;

        let resolved = resolve_context_path(ctx, &path_str).map_err(|_| {
            location_approval_error(self.name(), ctx, &path_str, LocationAccess::Read, false)
        })?;

        let max_bytes = call_limits::page_size(&params, self.name(), self.max_output_bytes)?;
        let requested_size = params.get("max_output_bytes").cloned();
        tokio::task::spawn_blocking(move || {
            let file = super::workspace::open_for_read(&resolved.path).map_err(|error| {
                ToolError::ExecutionFailed {
                    name: "file_read".into(),
                    message: match error.kind() {
                        std::io::ErrorKind::NotFound => format!("File not found: {path_str}"),
                        std::io::ErrorKind::PermissionDenied => {
                            format!("Permission denied: {path_str}")
                        }
                        _ => format!("Failed to read {path_str}: {error}"),
                    },
                }
                .after_execution()
            })?;
            let len = file
                .metadata()
                .map_err(|error| {
                    ToolError::ExecutionFailed {
                        name: "file_read".into(),
                        message: format!("Failed to inspect {path_str}: {error}"),
                    }
                    .after_execution()
                })?
                .len();
            // Window validation follows file inspection, so a bad offset
            // discovered here was rejected after the tool ran.
            let source = Source {
                tool: "file_read",
                path: &path_str,
                name: &path_str,
            };
            let mut result = read_opened(file, len, &source, selection, max_bytes)?;
            if let Some(size) = requested_size
                && let Some(follow) = result.get_mut("follow_up")
            {
                follow["arguments"]["max_output_bytes"] = size;
            }
            Ok(result)
        })
        .await
        .map_err(|error| ToolError::ExecutionFailed {
            name: self.name().into(),
            message: error.to_string(),
        })?
    }
}

/// What part of a file a call asks for.
#[derive(Default)]
pub(super) struct ReadSelection {
    offset: usize,
    start_line: Option<usize>,
    line_count: Option<usize>,
    page: Option<usize>,
    page_count: Option<usize>,
    as_pictures: bool,
    /// The part of a picture or of one page to look at.
    part: Option<Part>,
    /// The most pages returned as pictures at once.
    most_pictures: usize,
}

impl ReadSelection {
    /// The selection `params` make, with no more pictures than the turn's
    /// model is sent.
    pub(super) fn for_call(
        tool: &str,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Self, ToolError> {
        let mut selection = Self::parse(tool, params)?;
        // A model that is sent none still has the pages where they are saved.
        if let Some(carried) = ctx.result_images_carried().filter(|&count| count > 0) {
            selection.most_pictures = carried.min(MOST_PAGES_DRAWN);
        }
        Ok(selection)
    }

    pub(super) fn parse(tool: &str, params: &Value) -> Result<Self, ToolError> {
        let invalid = |message: String| ToolError::InvalidParameters {
            name: tool.into(),
            message,
        };
        let positive = |name: &str| {
            params
                .get(name)
                .map(|value| {
                    value
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|&n| n > 0)
                        .ok_or_else(|| invalid(format!("{name} must be a positive integer")))
                })
                .transpose()
        };
        let start_line = positive("start_line")?;
        if start_line.is_some() && params.get("offset_bytes").is_some() {
            return Err(invalid("Choose either start_line or offset_bytes".into()));
        }
        let as_pictures = match params.get("as_pictures") {
            None | Some(Value::Null) => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| invalid("as_pictures must be true or false".into()))?,
        };
        let part = match params.get("part") {
            None | Some(Value::Null) => None,
            Some(value) => Part::parse(value).map_err(invalid)?,
        };
        let page_count = positive("page_count")?;
        if part.is_some() && page_count.is_some_and(|count| count > 1) {
            return Err(invalid(
                "part is of one page: leave out page_count, and give the page in `page`".into(),
            ));
        }
        Ok(Self {
            offset: optional_offset_bytes(params, tool)?,
            start_line,
            line_count: positive("line_count")?,
            page: positive("page")?,
            page_count,
            as_pictures,
            part,
            most_pictures: MOST_PAGES_DRAWN,
        })
    }

    pub(super) fn offset(&self) -> usize {
        self.offset
    }

    /// Whether only a picture or a PDF has what is asked for.
    pub(super) fn is_of_pages(&self) -> bool {
        self.as_pictures || self.part.is_some() || self.page.is_some_and(|page| page > 1)
    }

    /// Whether `text`, the beginning of what is read, already holds all that
    /// one result of `max_bytes` can take from the place selected.
    fn is_filled_by(&self, text: &str, max_bytes: usize) -> bool {
        let start = match self.start_line {
            Some(line) if line > 1 => match text.match_indices('\n').nth(line - 2) {
                Some((at, _)) => at + 1,
                None => return false,
            },
            _ => self.offset,
        };
        text.len() >= start.saturating_add(window_size(max_bytes, 0))
    }
}

/// A file a call has opened, by the names its result uses for it.
pub(super) struct Source<'a> {
    /// The tool that opened it.
    pub tool: &'a str,
    /// Where `file_read` finds it, for the call that reads on.
    pub path: &'a str,
    /// What the text calls it.
    pub name: &'a str,
}

impl Source<'_> {
    fn failed(&self, message: impl std::fmt::Display) -> ToolError {
        ToolError::ExecutionFailed {
            name: self.tool.into(),
            message: message.to_string(),
        }
        .after_execution()
    }

    /// A call whose arguments do not suit what the file turned out to be. The
    /// model is told to correct them, so a file that no arguments open is
    /// [`failed`](Self::failed).
    pub(super) fn refused(&self, message: String) -> ToolError {
        ToolError::InvalidParameters {
            name: self.tool.into(),
            message,
        }
        .after_execution()
    }

    /// The last part of its name, for a refusal that goes on to say what can
    /// still be read: a model is given only so much of an error, and a long
    /// path would take the room of its end.
    pub(super) fn short_name(&self) -> &str {
        std::path::Path::new(self.name)
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or(self.name)
    }
}

/// A file that is looked at, or read a page at a time.
pub(super) enum Pages {
    Picture(swage_core::ImageKind),
    Pdf,
}

/// What a file that opens with `opening` is, where it is one of these.
pub(super) fn pages_in(opening: &[u8]) -> Option<Pages> {
    // Text can begin with the letters a GIF or a WebP does, but not with the
    // first byte of a JPEG or a PNG.
    let could_be_text = opening.first().is_some_and(u8::is_ascii) && !opening.contains(&0);
    // Before a PDF, whose mark can stand in a picture's own comment.
    if !could_be_text && let Some(kind) = sniff_image(opening) {
        return Some(Pages::Picture(kind));
    }
    pdf::is_pdf(opening).then_some(Pages::Pdf)
}

/// Read an opened file as what its first bytes say it is.
pub(super) fn read_opened(
    mut file: std::fs::File,
    total_bytes: u64,
    source: &Source<'_>,
    selection: ReadSelection,
    max_bytes: usize,
) -> Result<Value, ToolError> {
    use std::io::{Read, Seek};

    let mut opening = Vec::new();
    file.by_ref()
        .take(OPENING_BYTES)
        .read_to_end(&mut opening)
        .map_err(|error| source.failed(error))?;
    file.rewind().map_err(|error| source.failed(error))?;
    match pages_in(&opening) {
        Some(Pages::Picture(_)) => {
            return read_picture(file, total_bytes, source, selection.part);
        }
        Some(Pages::Pdf) => return read_pdf(file, total_bytes, source, selection, max_bytes),
        None => {}
    }
    if selection.is_of_pages() {
        let sample = read_text_sample(&mut file).map_err(|error| source.failed(error))?;
        return Err(match sample {
            Some(_) => source.refused(wording::has_no_pages(source.short_name())),
            None => source.failed(binary_refusal(total_bytes)),
        });
    }
    read_window(file, total_bytes, source, selection, max_bytes)
}

/// How much of a file tells a picture or a PDF from anything else.
pub(super) const OPENING_BYTES: u64 = 1024;

fn binary_refusal(total_bytes: u64) -> String {
    format!(
        "File appears to be binary ({}). Cannot display binary content",
        binary_size_description((total_bytes > 0).then_some(total_bytes))
    )
}

/// The picture as the result's image, with what it is as the text. One too
/// large to be sent to a model is returned as a smaller copy.
fn read_picture(
    file: std::fs::File,
    total_bytes: u64,
    source: &Source<'_>,
    part: Option<Part>,
) -> Result<Value, ToolError> {
    use std::io::Read;

    // Of one too large to copy, only what says how large it is.
    let wanted = if total_bytes > picture::MOST_PICTURE_BYTES {
        MOST_RESULT_IMAGE_BYTES
    } else {
        picture::MOST_PICTURE_BYTES
    };
    let mut bytes = Vec::new();
    file.take(wanted)
        .read_to_end(&mut bytes)
        .map_err(|error| source.failed(error))?;
    let size = total_bytes.max(bytes.len() as u64);
    let Some(kind) = sniff_image(&bytes) else {
        return Err(source.failed(format!("{} changed while it was read", source.name)));
    };
    let mut told = wording::picture_read(source.name, &kind, size);
    let whole = bytes.len() as u64 == size;
    let shown = if let Some(part) = part.filter(|_| whole) {
        let cut = picture::cut_out(&bytes, &part);
        told += &match &cut {
            Some(cut) => wording::picture_part_shown(cut.whole, cut.at, cut.size, cut.shown),
            None if picture::is_damaged(&bytes) => wording::PICTURE_DAMAGED.to_owned(),
            None => wording::PICTURE_PART_NOT_SHOWN.to_owned(),
        };
        cut.map(|cut| cut.bytes)
    } else if whole && picture::can_be_sent(&bytes, &kind) && picture::is_damaged(&bytes) {
        told += wording::PICTURE_DAMAGED;
        None
    } else if whole && picture::can_be_sent(&bytes, &kind) {
        if picture::is_read_smaller(&kind) {
            told += wording::PICTURE_MAY_BE_READ_SMALLER;
        }
        Some(bytes)
    } else {
        let copy = whole.then(|| picture::smaller_copy(&bytes)).flatten();
        let copied = copy
            .as_ref()
            .and_then(|copy| Some((sniff_image(&copy.bytes)?, copy.turned)));
        told += &match copied {
            Some((copy, turned)) => wording::picture_shown_smaller(&kind, &copy, turned),
            None => wording::picture_not_shown(
                (size > picture::MOST_PICTURE_BYTES).then_some(picture::MOST_PICTURE_BYTES),
            ),
        };
        copy.map(|copy| copy.bytes)
    };
    let mut result = json!({"output": told});
    if let Some(image) = shown.as_deref().and_then(image_entry) {
        result[RESULT_IMAGES_FIELD] = json!([image]);
    }
    Ok(result)
}

/// An image the call holds in memory. The gateway saves it as the call
/// returns, on whichever machine the file was read.
fn image_entry(bytes: &[u8]) -> Option<Value> {
    let kind = sniff_image(bytes)?;
    Some(json!({"data": BASE64.encode(bytes), "media_type": kind.media_type}))
}

fn read_pdf(
    file: std::fs::File,
    total_bytes: u64,
    source: &Source<'_>,
    selection: ReadSelection,
    max_bytes: usize,
) -> Result<Value, ToolError> {
    use std::io::Read;

    let mut bytes = Vec::new();
    file.take(pdf::MOST_PDF_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| source.failed(error))?;
    let size = bytes.len() as u64;
    if size > pdf::MOST_PDF_BYTES {
        return Err(source.failed(wording::pdf_too_large(
            source.short_name(),
            total_bytes.max(size),
            pdf::MOST_PDF_BYTES,
        )));
    }
    pdf::apart(|| read_pages(bytes, source, selection, max_bytes))
        .unwrap_or_else(|| Err(source.failed(wording::pdf_unreadable(source.short_name()))))
}

fn read_pages(
    bytes: Vec<u8>,
    source: &Source<'_>,
    selection: ReadSelection,
    max_bytes: usize,
) -> Result<Value, ToolError> {
    let document = Document::open(bytes).map_err(|why| {
        source.failed(match why {
            Unopened::Locked => wording::pdf_locked(source.short_name()),
            Unopened::Unreadable => wording::pdf_unreadable(source.short_name()),
        })
    })?;
    let pages = document.page_count();
    let first = selection.page.unwrap_or(1);
    if pages == 0 {
        return Err(source.failed(wording::pdf_unreadable(source.short_name())));
    }
    if first > pages {
        return Err(source.refused(wording::pdf_has_no_such_page(
            source.short_name(),
            first,
            pages,
        )));
    }
    let asked = PagesAsked {
        first,
        last: selection
            .page_count
            .map_or(pages, |count| first.saturating_add(count - 1).min(pages)),
        counted: selection.page_count.is_some(),
        most_pictures: selection.most_pictures,
        of: pages,
    };
    if let Some(part) = selection.part {
        return page_part_drawn(&document, source, &asked, part);
    }
    if selection.as_pictures {
        return pages_drawn(&document, source, &asked, false);
    }
    match pages_as_text(&document, source, &asked, selection, max_bytes)? {
        PagesRead::NoText => pages_drawn(&document, source, &asked, true),
        PagesRead::Text(result) => Ok(result),
    }
}

/// The pages of a PDF a call names, each counted from 1.
struct PagesAsked {
    first: usize,
    last: usize,
    /// Whether the call says how many.
    counted: bool,
    /// The most of them returned as pictures at once.
    most_pictures: usize,
    /// How many the PDF has.
    of: usize,
}

enum PagesRead {
    Text(Value),
    /// None of the pages asked for, or left to read, has any text.
    NoText,
}

/// The text of the pages, each under a line that names it, read in parts as
/// a text file is. A place in it is counted from the start of its page, so
/// that reading on opens no page already read.
fn pages_as_text(
    document: &Document,
    source: &Source<'_>,
    asked: &PagesAsked,
    selection: ReadSelection,
    max_bytes: usize,
) -> Result<PagesRead, ToolError> {
    let mut text = String::new();
    // Each page read: where it begins in the text, and whether it has any.
    let mut read: Vec<(usize, bool)> = Vec::new();
    let mut texts = document
        .texts(asked.first)
        .take(asked.last - asked.first + 1);
    let whole = loop {
        // Lines that only name pages without text fill no result: whether
        // there is any to give shows further on.
        if read.iter().any(|(_, has_text)| *has_text) && selection.is_filled_by(&text, max_bytes) {
            break false;
        }
        let Some(page) = texts.next() else {
            break true;
        };
        if !text.is_empty() {
            text.push('\n');
        }
        read.push((text.len(), page.is_some()));
        text.push_str(&wording::pdf_page(
            asked.first + read.len() - 1,
            page.is_some(),
        ));
        text.push('\n');
        if let Some(page) = page {
            text.push_str(&page);
            text.push('\n');
        }
    };
    if !read.iter().any(|(_, has_text)| *has_text) {
        return Ok(PagesRead::NoText);
    }
    let length = text.len();
    let mut result = read_window(
        std::io::Cursor::new(text.into_bytes()),
        // Not known until every page has been read.
        if whole { length as u64 } else { 0 },
        source,
        selection,
        max_bytes,
    )?;

    let place = |field: &Value| field.as_u64().and_then(|at| usize::try_from(at).ok());
    let from = place(&result["offset_bytes"]).unwrap_or(0);
    let next = place(&result["next_offset_bytes"]);
    let without: Vec<usize> = read
        .iter()
        .enumerate()
        .filter(|(_, (start, has_text))| {
            !has_text && (from..next.unwrap_or(length)).contains(start)
        })
        .map(|(index, _)| asked.first + index)
        .collect();
    if let Some(next) = next {
        let index = read.partition_point(|(start, _)| *start <= next).max(1) - 1;
        let page = asked.first + index;
        let arguments = &mut result["follow_up"]["arguments"];
        arguments["page"] = json!(page);
        arguments["offset_bytes"] = json!(next - read[index].0);
        if asked.counted {
            arguments["page_count"] = json!(asked.last - page + 1);
        }
    }
    // These count from the page this part began at, and `follow_up` from
    // its own.
    if let Some(fields) = result.as_object_mut() {
        for field in ["offset_bytes", "next_offset_bytes", "total_bytes"] {
            fields.remove(field);
        }
    }
    result["total_pages"] = json!(asked.of);
    if !without.is_empty() {
        result["pages_without_text"] = json!(without);
    }
    Ok(PagesRead::Text(result))
}

/// The most pages one result shows as pictures, which the tool's description
/// states. A turn whose model is sent fewer images is shown fewer.
const MOST_PAGES_DRAWN: usize = swage_core::AUTHORED_RECENT_RESULT_IMAGES as usize;

/// Part of the first page asked for, as a picture.
fn page_part_drawn(
    document: &Document,
    source: &Source<'_>,
    asked: &PagesAsked,
    part: Part,
) -> Result<Value, ToolError> {
    let drawn = document.pictures(asked.first, Some(part)).next();
    let mut image = sendable(drawn, source)?;
    image["page"] = json!(asked.first);
    Ok(json!({
        "output": wording::pdf_page_part_drawn(asked.first, asked.of),
        "total_pages": asked.of,
        (RESULT_IMAGES_FIELD): [image],
    }))
}

/// A drawn page as an image every provider takes.
fn sendable(
    drawn: Option<Result<Vec<u8>, String>>,
    source: &Source<'_>,
) -> Result<Value, ToolError> {
    let unreadable = || source.failed(wording::pdf_unreadable(source.short_name()));
    let mut picture = drawn.ok_or_else(unreadable)?.map_err(|error| {
        tracing::debug!(%error, "a page of a PDF could not be drawn");
        unreadable()
    })?;
    // A page that is one photograph hardly compresses as it is drawn.
    if sniff_image(&picture).is_none_or(|kind| !picture::can_be_sent(&picture, &kind)) {
        picture = picture::smaller_copy(&picture)
            .ok_or_else(unreadable)?
            .bytes;
    }
    image_entry(&picture).ok_or_else(unreadable)
}

/// The pages as pictures, one where the call does not say how many.
fn pages_drawn(
    document: &Document,
    source: &Source<'_>,
    asked: &PagesAsked,
    no_text: bool,
) -> Result<Value, ToolError> {
    let wanted = if asked.counted {
        asked.last - asked.first + 1
    } else {
        1
    };
    let mut images = Vec::new();
    let mut bytes = 0;
    for drawn in document
        .pictures(asked.first, None)
        .take(wanted.min(asked.most_pictures))
    {
        let mut image = sendable(Some(drawn), source)?;
        // In base64, which takes four bytes for three.
        bytes += image["data"].as_str().map_or(0, str::len) as u64 / 4 * 3;
        // One result has to pass between two machines in one message.
        if !images.is_empty() && bytes > MOST_RESULT_IMAGE_BYTES {
            break;
        }
        // Which page a saved copy shows, for a model that is sent some of
        // the pictures and reads the paths of the rest.
        image["page"] = json!(asked.first + images.len());
        images.push(image);
    }
    let shown = asked.first + images.len() - 1;
    let mut result = json!({
        "output": wording::pdf_pages_drawn(asked.first, shown, asked.of, no_text),
        "total_pages": asked.of,
        (RESULT_IMAGES_FIELD): images,
    });
    if shown < asked.last {
        let mut arguments = json!({"path": source.path, "page": shown + 1, "as_pictures": true});
        if asked.counted {
            arguments["page_count"] = json!(asked.last - shown);
            result["truncated"] = json!(true);
        }
        result["follow_up"] = json!({"tool": "file_read", "arguments": arguments});
    }
    Ok(result)
}

fn read_window(
    mut file: impl std::io::Read + std::io::Seek,
    total_bytes: u64,
    source: &Source<'_>,
    selection: ReadSelection,
    max_bytes: usize,
) -> Result<Value, ToolError> {
    use std::io::{Read, SeekFrom};
    let Some(sample) = read_text_sample(&mut file).map_err(|error| source.failed(error))? else {
        return Err(source.failed(binary_refusal(total_bytes)));
    };
    let known_total = if total_bytes == 0 && !sample.is_empty() {
        None
    } else {
        Some(total_bytes)
    };
    let mut offset = selection.offset;
    if let Some(line) = selection.start_line.filter(|&line| line > 1) {
        use std::io::{BufRead, BufReader};
        file.seek(SeekFrom::Start(0))
            .map_err(|error| source.failed(error))?;
        let mut reader = BufReader::new(&mut file);
        for _ in 1..line {
            let skipped = reader
                .skip_until(b'\n')
                .map_err(|error| source.failed(error))?;
            if skipped == 0 {
                break;
            }
            offset += skipped;
        }
        if reader
            .fill_buf()
            .map_err(|error| source.failed(error))?
            .is_empty()
        {
            return Err(source.refused(format!(
                "start_line {line} is beyond the end of {}",
                source.name
            )));
        }
    }
    if known_total.is_some_and(|total| offset as u64 > total) {
        return Err(source.refused("offset_bytes must be within the file".into()));
    }
    let before = offset.min(AROUND);
    file.seek(SeekFrom::Start((offset - before) as u64))
        .map_err(|error| source.failed(error))?;
    let mut around = Vec::with_capacity(before + max_bytes.min(8192));
    let wanted = window_size(max_bytes, before);
    file.take(wanted as u64)
        .read_to_end(&mut around)
        .map_err(|error| source.failed(error))?;
    Ok(page(
        Window {
            bytes: &around,
            goes_on: around.len() == wanted,
            stdout: false,
        },
        source.path,
        offset,
        max_bytes,
        selection.line_count,
        known_total,
    ))
}

/// Always read past the first character, even on a one-byte budget.
pub(super) fn window_size(limit: usize, before: usize) -> usize {
    limit
        .saturating_add(3)
        .max(5)
        .saturating_add(before + AROUND)
}

pub(super) struct Window<'a> {
    pub bytes: &'a [u8],
    /// The window filled or the read ended before reaching EOF.
    pub goes_on: bool,
    pub stdout: bool,
}

/// Decode the same byte window whether a file handle or a confined
/// command read it. The bytes either side are for masking at both cuts.
pub(super) fn page(
    window: Window<'_>,
    path: &str,
    mut offset: usize,
    max_bytes: usize,
    line_count: Option<usize>,
    known_total: Option<u64>,
) -> Value {
    let before = offset.min(AROUND);
    let around = window.bytes;
    let mut begins = before.min(around.len());
    // A place inside a character is read from the start of it: neither half
    // is part of any text, and so of no stored value.
    let into = (1..=begins.min(3)).find(|back| {
        let ahead = &around[begins - back..];
        let first = ahead[..ahead.len().min(4)].utf8_chunks().next();
        first
            .and_then(|chunk| chunk.valid().chars().next())
            .is_some_and(|character| character.len_utf8() > *back)
    });
    if let Some(into) = into {
        begins -= into;
        offset -= into;
    }
    let (before, bytes) = around.split_at(begins);

    // Keep page offsets in source bytes even when decoding malformed text.
    let mut output = String::new();
    let mut consumed = 0;
    let mut remaining_lines = line_count;
    'window: for chunk in bytes.utf8_chunks() {
        let invalid = (!chunk.invalid().is_empty()).then_some(('\u{fffd}', chunk.invalid().len()));
        for (ch, source_width) in chunk
            .valid()
            .chars()
            .map(|ch| (ch, ch.len_utf8()))
            .chain(invalid)
        {
            // A non-empty window always advances by at least one character.
            if !output.is_empty() && output.len() + ch.len_utf8() > max_bytes {
                break 'window;
            }
            output.push(ch);
            consumed += source_width;
            if ch == '\n'
                && let Some(lines) = &mut remaining_lines
            {
                *lines -= 1;
                if *lines == 0 {
                    break 'window;
                }
            }
        }
    }
    let next = offset + consumed;
    let has_more =
        remaining_lines != Some(0) && (bytes.len() > consumed || (window.goes_on && consumed > 0));
    let mut result = json!({"output": output});
    let left = &bytes[consumed..];
    let after = whole_characters(&left[..left.len().min(AROUND)]);
    if !before.is_empty() || !left.is_empty() || window.goes_on {
        note_cut(
            &mut result,
            TextCut::Page {
                stdout_bytes: window.stdout.then_some(output.len()),
                replacement_widths: super::cut_edges::replacement_widths(&[
                    &bytes[..consumed],
                    after,
                ]),
                before: String::from_utf8_lossy(before).into_owned(),
                after: String::from_utf8_lossy(after).into_owned(),
                goes_on: window.goes_on || after.len() < left.len(),
            },
        );
    }
    if offset > 0 || has_more {
        result["offset_bytes"] = json!(offset);
        result["total_bytes"] = json!(known_total);
    }
    if has_more {
        result["truncated"] = json!(true);
        result["next_offset_bytes"] = json!(next);
        let mut arguments = json!({"path": path, "offset_bytes": next});
        if let Some(lines) = remaining_lines {
            arguments["line_count"] = json!(lines);
        }
        result["follow_up"] = json!({"tool": "file_read", "arguments": arguments});
    }
    result
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use swage_tool::context::MockToolContext;
    use tempfile::TempDir;

    fn tool(dir: &TempDir) -> FileReadTool {
        let _ = dir;
        FileReadTool {
            max_output_bytes: 1_000_000,
        }
    }

    fn tool_with_limit(dir: &TempDir, limit: usize) -> FileReadTool {
        let _ = dir;
        FileReadTool {
            max_output_bytes: limit,
        }
    }

    fn ctx(dir: &TempDir) -> MockToolContext {
        let mut ctx = MockToolContext::new("agent-test", "sess-test");
        ctx.working_directory = dir.path().to_path_buf();
        ctx
    }

    #[tokio::test]
    async fn line_selection_validates_before_io_and_reports_missing_lines_after_reading() {
        let dir = TempDir::new().unwrap();
        let tool = tool_with_limit(&dir, 1);
        for args in [
            json!({"start_line":0}),
            json!({"line_count":0}),
            json!({"start_line":1,"offset_bytes":0}),
        ] {
            assert!(tool.validate_call(&args).is_err());
        }
        std::fs::write(dir.path().join("notes"), "").unwrap();
        let empty = tool
            .execute(
                json!({"path":"notes","start_line":1,"line_count":1}),
                &ctx(&dir),
            )
            .await
            .unwrap();
        assert_eq!(empty, json!({"output":""}));
        assert!(
            tool.execute(json!({"path":"notes","start_line":2}), &ctx(&dir))
                .await
                .is_err()
        );
        std::fs::write(dir.path().join("notes"), "😀a\n").unwrap();
        let first = tool
            .execute(json!({"path":"notes","start_line":1}), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(first["next_offset_bytes"], 4);
        let err = tool
            .execute(json!({"path":"notes","start_line":2}), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("beyond the end"));
    }

    #[tokio::test]
    async fn reads_text_file() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("hello.txt"), b"Hello, world!").unwrap();
        let val = tool(&dir)
            .execute(json!({ "path": "hello.txt" }), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(val["output"], "Hello, world!");
        assert!(
            val.get("total_bytes").is_none(),
            "small first-surface reads should keep their old shape: {val:?}"
        );
        assert!(
            val.get("follow_up").is_none(),
            "small first-surface reads should not invent follow-up metadata: {val:?}"
        );
    }

    #[tokio::test]
    async fn reads_mostly_ascii_text_with_legacy_encoding() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("note.txt"), b"Meet at the caf\xe9.\n").unwrap();
        let result = tool(&dir)
            .execute(json!({ "path": "note.txt" }), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(result["output"], "Meet at the caf\u{fffd}.\n");
    }

    #[tokio::test]
    async fn rejects_path_outside_workspace() {
        let dir = TempDir::new().unwrap();
        let err = tool(&dir)
            .execute(json!({ "path": "../../../etc/passwd" }), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                ToolError::RequiresLocationApproval { ref request } if request.access == LocationAccess::Read
            ),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn returns_error_for_missing_file() {
        let dir = TempDir::new().unwrap();
        let err = tool(&dir)
            .execute(json!({ "path": "nonexistent.txt" }), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("not found") || err.to_string().contains("No such"),
            "got: {err}"
        );
        assert_eq!(
            err.execution_uncertain().execution(),
            swage_protocol::client::conversation::ToolExecution::failed()
        );
    }

    #[tokio::test]
    async fn detects_binary_file() {
        use swage_protocol::client::conversation::ToolExecution;

        let dir = TempDir::new().unwrap();
        // Write a file with null bytes — reliably detected as binary.
        std::fs::write(dir.path().join("data.bin"), b"\x00\x01\x02\x03").unwrap();
        let err = tool(&dir)
            .execute(json!({ "path": "data.bin" }), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("binary"), "got: {err}");
        let err = err.execution_uncertain();
        // No arguments open it, so it is not rejected for those it was given.
        assert_eq!(err.execution(), ToolExecution::failed());
        let rendered = swage_agent::agent::format_tool_error_for_model(&err);
        assert!(
            rendered.contains("Cannot display binary content.")
                && !rendered.contains("Cannot display binary content.."),
            "got: {rendered}"
        );
    }

    /// A picture is the result's image, whatever the file is called, and
    /// its text says what it is.
    #[tokio::test]
    async fn a_picture_is_returned_as_the_results_image() {
        use image::ImageFormat;

        let dir = TempDir::new().unwrap();
        let picture = image::RgbImage::from_fn(64, 48, |x, y| image::Rgb([x as u8, y as u8, 90]));
        for (format, name) in [
            (ImageFormat::Png, "PNG"),
            (ImageFormat::Jpeg, "JPEG"),
            (ImageFormat::Gif, "GIF"),
            (ImageFormat::WebP, "WebP"),
        ] {
            let path = dir.path().join("screenshot");
            picture.save_with_format(&path, format).unwrap();
            let shown = tool(&dir)
                .execute(json!({"path": "screenshot", "start_line": 1}), &ctx(&dir))
                .await
                .unwrap();
            assert_eq!(
                BASE64
                    .decode(shown["images"][0]["data"].as_str().unwrap())
                    .unwrap(),
                std::fs::read(&path).unwrap()
            );
            assert_eq!(shown["images"][0]["media_type"], format.to_mime_type());
            let told = shown["output"].as_str().unwrap();
            assert!(told.contains(name) && told.contains("64"), "{told}");
        }

        // One too large to send that cannot be made smaller, since nothing
        // follows its header, is told of and not refused.
        let mut damaged = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        damaged.extend(640u32.to_be_bytes());
        damaged.extend(480u32.to_be_bytes());
        damaged.resize(usize::try_from(MOST_RESULT_IMAGE_BYTES).unwrap() + 1, 0);
        std::fs::write(dir.path().join("large.png"), &damaged).unwrap();
        let large = tool(&dir)
            .execute(json!({"path": "large.png"}), &ctx(&dir))
            .await
            .unwrap();
        assert!(large.get("images").is_none());
        assert!(large["output"].as_str().unwrap().contains("480"));
    }

    /// A comment stored ahead of a picture's pixels, however long and whatever
    /// it speaks of, leaves the file a picture.
    #[tokio::test]
    async fn a_picture_that_opens_with_a_comment_is_still_a_picture() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("photo.jpg");
        image::RgbImage::new(64, 48).save(&path).unwrap();
        let plain = std::fs::read(&path).unwrap();
        // Straight after the two bytes every JPEG starts with, or after the
        // header of 18 that usually comes next.
        for (at, comment) in [
            (2, "A long caption. ".repeat(100)),
            (20, "From %PDF-1.7".into()),
        ] {
            let mut segment = vec![0xFF, 0xFE];
            segment.extend(u16::try_from(comment.len() + 2).unwrap().to_be_bytes());
            segment.extend(comment.as_bytes());
            let mut commented = plain.clone();
            commented.splice(at..at, segment);
            assert!(image::load_from_memory(&commented).is_ok());
            std::fs::write(&path, &commented).unwrap();

            let shown = tool(&dir)
                .execute(json!({"path": "photo.jpg"}), &ctx(&dir))
                .await
                .unwrap();
            assert_eq!(shown["images"][0]["data"], BASE64.encode(&commented));
        }
    }

    /// A phone's or a camera's picture is often larger than a provider takes.
    #[tokio::test]
    async fn a_picture_too_large_to_send_is_shown_as_a_smaller_copy() {
        let dir = TempDir::new().unwrap();
        // Noise, so that the file is as large as its pixels.
        let mut noise = 1u32;
        let photo = image::RgbImage::from_fn(1800, 1000, |_, _| {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgb([(noise >> 24) as u8, (noise >> 16) as u8, (noise >> 8) as u8])
        });
        let path = dir.path().join("photo.png");
        photo.save(&path).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > MOST_RESULT_IMAGE_BYTES);

        let shown = tool(&dir)
            .execute(json!({"path": "photo.png"}), &ctx(&dir))
            .await
            .unwrap();
        let copy = BASE64
            .decode(shown["images"][0]["data"].as_str().unwrap())
            .unwrap();
        let (width, height) = sniff_image(&copy).unwrap().dimensions.unwrap();
        assert!(width < 1800 && width > height, "{width} {height}");
        // The model reads both sizes, since places in one are not places in
        // the other.
        let told = shown["output"].as_str().unwrap();
        assert!(
            told.contains("1800") && told.contains(&width.to_string()),
            "{told}"
        );
    }

    fn first_image(result: &Value) -> image::RgbImage {
        let data = result["images"][0]["data"].as_str().unwrap();
        image::load_from_memory(&BASE64.decode(data).unwrap())
            .unwrap()
            .into_rgb8()
    }

    /// What the smaller copy of a large picture loses is there in a part of it.
    #[tokio::test]
    async fn a_part_of_a_large_picture_comes_as_sharp_as_the_file_has_it() {
        let dir = TempDir::new().unwrap();
        // Lines one pixel wide, which no smaller copy can hold.
        let line = |x: u32| image::Rgb([if x.is_multiple_of(2) { 0 } else { 255 }; 3]);
        image::RgbImage::from_fn(9000, 1000, |x, _| line(x))
            .save(dir.path().join("plan.png"))
            .unwrap();
        let look = async |part: Value| {
            tool(&dir)
                .execute(json!({"path": "plan.png", "part": part}), &ctx(&dir))
                .await
        };

        let whole = first_image(&look(Value::Null).await.unwrap());
        assert!(whole.width() < 9000);
        let part = look(json!({"left": 50, "top": 20, "right": 60, "bottom": 70}))
            .await
            .unwrap();
        let shown = first_image(&part);
        assert_eq!(shown.dimensions(), (900, 500));
        assert!((0..900).all(|x| *shown.get_pixel(x, 250) == line(4500 + x)));
        // Where it is in the original, in the original's own pixels.
        let told = part["output"].as_str().unwrap();
        for number in ["9000", "4500", "200", "900", "500"] {
            assert!(told.contains(number), "{number}: {told}");
        }

        // One still too large is made smaller, and the size it has is told.
        let wide = look(json!({"left": 0, "top": 0, "right": 50, "bottom": 100}))
            .await
            .unwrap();
        let shown = first_image(&wide);
        assert!(shown.width() < 4500 && shown.width() > shown.height());
        let told = wide["output"].as_str().unwrap();
        assert!(told.contains(&shown.width().to_string()), "{told}");

        for wrong in [
            json!({"left": 60, "top": 0, "right": 50, "bottom": 100}),
            json!({"left": 0, "top": 0, "right": 101, "bottom": 100}),
            json!({"left": 0, "top": 0, "right": 50}),
        ] {
            assert!(look(wrong).await.is_err());
        }
    }

    /// Where a page's small print is too small in the whole page, the part of
    /// the page it stands in is drawn larger.
    #[tokio::test]
    async fn a_part_of_a_pdf_page_is_drawn_larger() {
        use crate::tool::pdf::tests::BLUE_SQUARE;

        let dir = TempDir::new().unwrap();
        // The square is from 100 to 500 of the page's 612 points across, and
        // from 292 to 692 of its 792 down.
        write_pdf(&dir, &["", BLUE_SQUARE]);
        let look = async |left: u32, top: u32, right: u32, bottom: u32| {
            let part = json!({"left": left, "top": top, "right": right, "bottom": bottom});
            let result = tool(&dir)
                .execute(
                    json!({"path": "report.pdf", "page": 2, "part": part}),
                    &ctx(&dir),
                )
                .await
                .unwrap();
            assert_eq!(result["images"][0]["page"], 2);
            first_image(&result)
        };
        let (white, blue) = (image::Rgb([255; 3]), image::Rgb([0, 0, 255]));
        assert!(
            look(20, 40, 80, 85)
                .await
                .pixels()
                .all(|pixel| *pixel == blue)
        );
        assert!(
            look(0, 0, 100, 36)
                .await
                .pixels()
                .all(|pixel| *pixel == white)
        );

        // A tenth of the page has as many pixels as the whole does.
        let corner = look(12, 32, 22, 42).await;
        assert!(corner.width() > 900 && corner.height() > 900);
        assert_eq!(*corner.get_pixel(0, 0), white);
        assert_eq!(
            *corner.get_pixel(corner.width() - 1, corner.height() - 1),
            blue
        );
    }

    /// A provider refuses the whole request over a picture it cannot open,
    /// and would refuse each one after it.
    #[tokio::test]
    async fn a_damaged_picture_is_told_of_and_not_attached() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("chart.png");
        image::RgbImage::from_fn(300, 200, |x, y| image::Rgb([x as u8, y as u8, 7]))
            .save(&path)
            .unwrap();
        let sound = std::fs::read(&path).unwrap();
        let mut altered = sound.clone();
        altered[sound.len() / 2] ^= 1;
        let part = json!({"left": 0, "top": 0, "right": 50, "bottom": 50});
        for damaged in [&sound[..sound.len() / 2], &altered] {
            std::fs::write(&path, damaged).unwrap();
            for part in [Value::Null, part.clone()] {
                let result = tool(&dir)
                    .execute(json!({"path": "chart.png", "part": part}), &ctx(&dir))
                    .await
                    .unwrap();
                assert!(result.get("images").is_none());
                let told = result["output"].as_str().unwrap();
                assert!(told.contains("damaged"), "{told}");
            }
        }
    }

    /// A picture is sent as it is up to a size at which a provider makes it
    /// smaller without a word, so the agent is told how to look closer.
    #[tokio::test]
    async fn an_agent_is_told_of_a_picture_that_may_reach_it_smaller() {
        let dir = TempDir::new().unwrap();
        let told = async |width: u32| {
            image::RgbImage::new(width, 900)
                .save(dir.path().join("plan.png"))
                .unwrap();
            let result = tool(&dir)
                .execute(json!({"path": "plan.png"}), &ctx(&dir))
                .await
                .unwrap();
            assert_eq!(first_image(&result).width(), width, "sent as it is");
            result["output"].as_str().unwrap().contains("`part`")
        };
        assert!(told(2400).await);
        assert!(!told(1200).await);
    }

    fn write_pdf(dir: &TempDir, pages: &[&str]) {
        let bytes = crate::tool::pdf::tests::pdf(pages);
        std::fs::write(dir.path().join("report.pdf"), bytes).unwrap();
    }

    /// Following each result's call gives every page once and in order,
    /// however small a part is.
    #[tokio::test]
    async fn the_text_of_a_pdf_is_read_on_through_its_pages() {
        use crate::tool::pdf::tests::{BLUE_SQUARE, lines};

        let dir = TempDir::new().unwrap();
        let pages = [
            lines(&["Alpha first", "Alpha second"]),
            BLUE_SQUARE.to_owned(),
            lines(&["Gamma first"]),
            lines(&["Delta first"]),
        ];
        write_pdf(&dir, &pages.each_ref().map(String::as_str));
        let tool = tool(&dir);

        let whole = tool
            .execute(json!({"path": "report.pdf"}), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(whole["total_pages"], 4);
        assert_eq!(whole["pages_without_text"], json!([2]));
        assert!(whole.get("follow_up").is_none() && whole.get("images").is_none());
        let expected = whole["output"].as_str().unwrap();
        let place = |text: &str| expected.find(text).unwrap_or_else(|| panic!("{expected}"));
        assert!(place("Alpha first\nAlpha second") < place("Gamma first"));
        assert!(place("Gamma first") < place("Delta first"));

        for size in [1, 7, 40] {
            let mut arguments = json!({"path": "report.pdf", "max_output_bytes": size});
            let mut text = String::new();
            loop {
                let part = tool.execute(arguments, &ctx(&dir)).await.unwrap();
                text.push_str(part["output"].as_str().unwrap());
                match part.get("follow_up") {
                    Some(next) => arguments = next["arguments"].clone(),
                    None => break,
                }
            }
            assert_eq!(text, expected, "in parts of {size}");
        }

        let third = tool
            .execute(
                json!({"path": "report.pdf", "page": 3, "page_count": 1}),
                &ctx(&dir),
            )
            .await
            .unwrap();
        let third_text = third["output"].as_str().unwrap();
        assert!(third_text.contains("Gamma first") && !third_text.contains("Delta"));
        assert!(third.get("follow_up").is_none());

        let error = tool
            .execute(json!({"path": "report.pdf", "page": 5}), &ctx(&dir))
            .await
            .unwrap_err();
        assert!(error.to_string().contains('4'), "{error}");
    }

    /// Pages come as pictures where they are asked for so, and where there
    /// is no text to give.
    #[tokio::test]
    async fn the_pages_of_a_pdf_can_be_looked_at() {
        use crate::tool::pdf::tests::{BLUE_SQUARE, lines};

        let dir = TempDir::new().unwrap();
        let tool = tool(&dir);
        let alpha = lines(&["Alpha"]);
        write_pdf(&dir, &[&alpha, &alpha, &alpha, &alpha, &alpha]);
        let pictures = |result: &Value| result["images"].as_array().map_or(0, Vec::len);

        let first = tool
            .execute(
                json!({"path": "report.pdf", "as_pictures": true, "page_count": 5}),
                &ctx(&dir),
            )
            .await
            .unwrap();
        let shown = pictures(&first);
        assert!((1..5).contains(&shown));
        let rest = tool
            .execute(first["follow_up"]["arguments"].clone(), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(shown + pictures(&rest), 5);
        let pages: Vec<_> = [&first, &rest]
            .into_iter()
            .flat_map(|result| result["images"].as_array().unwrap())
            .map(|image| image["page"].as_u64().unwrap())
            .collect();
        assert_eq!(pages, [1, 2, 3, 4, 5]);
        assert!(rest.get("follow_up").is_none());

        // No more are attached than the turn's model is sent.
        let mut sent_two = swage_agent::context::AgentToolContext::new("a", "s", dir.path());
        sent_two.result_images_carried = Some(2);
        let two = tool
            .execute(
                json!({"path": "report.pdf", "as_pictures": true, "page_count": 5}),
                &sent_two,
            )
            .await
            .unwrap();
        assert_eq!(pictures(&two), 2);
        assert_eq!(two["follow_up"]["arguments"]["page"], 3);
        // Nor where the call runs on a paired machine, which has the turn's
        // context as it was sent there.
        let sent = serde_json::to_string(&swage_tool::context::serialise_tool_context(&sent_two));
        let paired: swage_tool::context::SerializableToolContext =
            serde_json::from_str(&sent.unwrap()).unwrap();
        let there = tool
            .execute(
                json!({"path": "report.pdf", "as_pictures": true, "page_count": 5}),
                &paired,
            )
            .await
            .unwrap();
        assert_eq!(pictures(&there), 2);

        write_pdf(&dir, &[BLUE_SQUARE, BLUE_SQUARE]);
        let scan = tool
            .execute(json!({"path": "report.pdf"}), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(pictures(&scan), 1);
        let second = tool
            .execute(scan["follow_up"]["arguments"].clone(), &ctx(&dir))
            .await
            .unwrap();
        assert_eq!(pictures(&second), 1);
        assert!(second.get("follow_up").is_none());
    }

    /// Pages without text come as pictures however little of a text one
    /// result has room for, and wherever in the PDF they begin.
    #[tokio::test]
    async fn a_long_scan_is_shown_in_a_small_result() {
        use crate::tool::pdf::tests::{BLUE_SQUARE, lines};

        let dir = TempDir::new().unwrap();
        let tool = tool(&dir);
        let scan = [BLUE_SQUARE; 60];
        write_pdf(&dir, &scan);
        let shown = async |arguments: Value| {
            let result = tool.execute(arguments, &ctx(&dir)).await.unwrap();
            result["images"].as_array().map_or(0, Vec::len)
        };
        for size in [1, 200] {
            for arguments in [
                json!({"path": "report.pdf", "max_output_bytes": size}),
                json!({"path": "report.pdf", "max_output_bytes": size, "page": 9, "page_count": 1}),
                json!({"path": "report.pdf", "max_output_bytes": size, "start_line": 2, "line_count": 5}),
            ] {
                assert_eq!(shown(arguments.clone()).await, 1, "{arguments}");
            }
        }

        // A text with a scan behind it, read on into the scan.
        let alpha = lines(&["Alpha"]);
        let mut pages = scan.to_vec();
        pages[0] = &alpha;
        write_pdf(&dir, &pages);
        let mut arguments = json!({"path": "report.pdf", "max_output_bytes": 50});
        let mut text = String::new();
        let picture = loop {
            let part = tool.execute(arguments, &ctx(&dir)).await.unwrap();
            if part.get("images").is_some() {
                break part;
            }
            text.push_str(part["output"].as_str().unwrap());
            arguments = part["follow_up"]["arguments"].clone();
        };
        assert!(text.contains("Alpha"), "{text}");
        assert!(picture["follow_up"]["arguments"]["page"].as_u64().unwrap() < 6);

        // One page of text far into a scan is still reached.
        let mut pages = scan.to_vec();
        pages[59] = &alpha;
        write_pdf(&dir, &pages);
        let mut arguments = json!({"path": "report.pdf", "max_output_bytes": 200});
        let mut text = String::new();
        loop {
            let part = tool.execute(arguments, &ctx(&dir)).await.unwrap();
            text.push_str(part["output"].as_str().unwrap());
            match part.get("follow_up") {
                Some(next) => arguments = next["arguments"].clone(),
                None => break,
            }
        }
        assert!(text.contains("Alpha"), "{text}");
    }

    #[tokio::test]
    async fn a_damaged_pdf_and_a_page_of_a_text_file_are_refused() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("report.pdf"), "%PDF-1.7\nnothing more").unwrap();
        std::fs::write(dir.path().join("notes"), "one\n").unwrap();
        for arguments in [
            json!({"path": "report.pdf"}),
            json!({"path": "notes", "page": 2}),
            json!({"path": "notes", "part": {"left": 0, "top": 0, "right": 9, "bottom": 9}}),
        ] {
            assert!(tool(&dir).execute(arguments, &ctx(&dir)).await.is_err());
        }
        // A model that fills in every argument asks nothing by these.
        let read = tool(&dir)
            .execute(
                json!({"path": "notes", "page": 1, "as_pictures": false}),
                &ctx(&dir),
            )
            .await
            .unwrap();
        assert_eq!(read["output"], "one\n");
    }

    #[tokio::test]
    async fn truncates_large_file() {
        let dir = TempDir::new().unwrap();
        let content = "abcdefghij".repeat(10); // 100 bytes
        std::fs::write(dir.path().join("big.txt"), content.as_bytes()).unwrap();
        let val = tool_with_limit(&dir, 20)
            .execute(json!({ "path": "big.txt" }), &ctx(&dir))
            .await
            .unwrap();
        assert!(val["output"].as_str().unwrap().len() <= 20);
        assert_eq!(val["truncated"], json!(true));
        assert_eq!(val["total_bytes"], json!(100));
    }

    #[tokio::test]
    async fn truncated_file_read_returns_follow_up_offset() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("big.txt"), b"abcdefghij").unwrap();

        let val = tool_with_limit(&dir, 4)
            .execute(json!({ "path": "big.txt" }), &ctx(&dir))
            .await
            .unwrap();

        assert_eq!(val["output"], json!("abcd"));
        assert_eq!(val["truncated"], json!(true));
        assert_eq!(val["total_bytes"], json!(10));
        assert_eq!(val["offset_bytes"], json!(0));
        assert_eq!(val["next_offset_bytes"], json!(4));
        assert_eq!(val["follow_up"]["tool"], json!("file_read"));
        assert_eq!(val["follow_up"]["arguments"]["path"], json!("big.txt"));
        assert_eq!(val["follow_up"]["arguments"]["offset_bytes"], json!(4));
    }

    #[tokio::test]
    async fn offset_reads_continue_from_prior_truncation() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("big.txt"), b"abcdefghij").unwrap();

        let val = tool_with_limit(&dir, 4)
            .execute(json!({ "path": "big.txt", "offset_bytes": 4 }), &ctx(&dir))
            .await
            .unwrap();

        assert_eq!(val["output"], json!("efgh"));
        assert_eq!(val["truncated"], json!(true));
        assert_eq!(val["total_bytes"], json!(10));
        assert_eq!(val["offset_bytes"], json!(4));
        assert_eq!(val["next_offset_bytes"], json!(8));
    }

    #[tokio::test]
    async fn returns_error_for_missing_path_argument() {
        let dir = TempDir::new().unwrap();
        let err = tool(&dir).execute(json!({}), &ctx(&dir)).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidParameters { .. }));
    }
    #[tokio::test]
    async fn dispatch_records_rejection_after_reading_the_file() {
        use swage_protocol::client::conversation::{
            ToolCompletion, ToolExecutionStage, ToolOutcome,
        };
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("text.txt"), "settlement text").unwrap();
        let dispatcher = crate::tool::ToolDispatcher::allow_all(vec![
            std::sync::Arc::new(tool(&dir)) as std::sync::Arc<dyn Tool>,
        ]);
        for approved in [false, true] {
            let params = json!({"path":"text.txt", "offset_bytes":100});
            let error = if approved {
                dispatcher
                    .dispatch_approved("file_read", params, &ctx(&dir), "agent")
                    .await
            } else {
                dispatcher
                    .dispatch("file_read", params, &ctx(&dir), "agent")
                    .await
            }
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("offset_bytes must be within the file"),
                "expected a post-read offset rejection: {error}"
            );
            let execution = error.execution();
            assert_eq!(execution.outcome, ToolOutcome::Rejected);
            assert_eq!(execution.stage, ToolExecutionStage::Finished);
            assert_eq!(execution.completion, ToolCompletion::Confirmed);
            let rendered = swage_agent::agent::format_tool_error_for_model(&error);
            assert!(rendered.contains("offset_bytes must be within the file"));
            assert!(rendered.contains("Correct the arguments and retry"));
            assert!(
                rendered.contains("operation ran before its result was rejected"),
                "post-read rejection must disclose execution: {rendered}"
            );
        }
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};
    const NOTES: Source<'static> = Source {
        tool: "file_read",
        path: "notes",
        name: "notes",
    };
    struct Guarded {
        inner: std::io::Cursor<Vec<u8>>,
        consumed: usize,
        allowance: usize,
    }
    impl Read for Guarded {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            assert!(
                self.consumed < self.allowance,
                "read exceeded bounded sample and window"
            );
            let n = self.inner.read(buf)?;
            self.consumed += n;
            Ok(n)
        }
    }
    impl Seek for Guarded {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }
    #[test]
    fn regression_read_retains_only_requested_window() {
        let source = Guarded {
            inner: std::io::Cursor::new(vec![b'x'; 1_000_000]),
            consumed: 0,
            allowance: 8192 + 20 + 2 * AROUND,
        };
        let result = read_window(
            source,
            1_000_000,
            &NOTES,
            ReadSelection {
                offset: 900_000,
                ..Default::default()
            },
            16,
        )
        .unwrap();
        assert_eq!(result["output"], "x".repeat(16));
        assert_eq!(result["next_offset_bytes"], 900_016);
        assert_eq!(result["total_bytes"], 1_000_000);
    }
    /// The rest of what was read does not travel with a short selection.
    #[test]
    fn a_line_of_a_large_file_makes_a_small_result() {
        let mut file = b"first\n".to_vec();
        file.resize(1_000_000, b'x');
        let result = read_window(
            std::io::Cursor::new(file),
            1_000_000,
            &NOTES,
            ReadSelection {
                line_count: Some(1),
                ..Default::default()
            },
            500_000,
        )
        .unwrap();
        assert_eq!(result["output"], "first\n");
        assert!(result.to_string().len() < 3 * AROUND);
    }
    #[test]
    fn regression_binary_never_reads_past_sample() {
        let source = Guarded {
            inner: std::io::Cursor::new(vec![0; 20_000]),
            consumed: 0,
            allowance: 8192,
        };
        let error = read_window(source, 20_000, &NOTES, ReadSelection::default(), 16).unwrap_err();
        assert!(error.to_string().contains("20000 bytes"), "{error}");
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn regression_existing_binary_lengths_reach_both_tools() {
        use crate::tool::{file_edit::FileEditTool, workspace::writable_test_context};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("binary"), vec![0; 20_000]).unwrap();
        let ctx = writable_test_context(dir.path(), vec![]);
        let read = FileReadTool {
            max_output_bytes: 16,
        }
        .execute(json!({"path":"binary"}), &ctx)
        .await
        .unwrap_err();
        let edit = FileEditTool.execute(json!({"changes":[{"path":"binary","edits":[{"type":"replace","old_text":"x","new_text":"y"}]}]}), &ctx).await.unwrap_err();
        assert!(read.to_string().contains("20000 bytes"), "{read}");
        assert!(edit.to_string().contains("20000 bytes"), "{edit}");
    }
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn regression_virtual_binary_reports_unknown_length() {
        let ctx = crate::tool::workspace::writable_test_context(
            std::path::Path::new("/proc/self"),
            vec![],
        );
        let read = FileReadTool {
            max_output_bytes: 16,
        }
        .execute(json!({"path":"auxv"}), &ctx)
        .await
        .unwrap_err();
        let edit = crate::tool::file_edit::FileEditTool.execute(json!({"changes":[{"path":"auxv","edits":[{"type":"replace","old_text":"x","new_text":"y"}]}]}), &ctx).await.unwrap_err();
        assert!(read.to_string().contains("unknown byte length"), "{read}");
        assert!(edit.to_string().contains("unknown byte length"), "{edit}");
    }
    #[tokio::test]
    async fn regression_read_utf8_offsets_and_window_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes"), "aébcdef").unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        let tool = FileReadTool {
            max_output_bytes: 2,
        };
        let result = tool.execute(json!({"path":"notes"}), &ctx).await.unwrap();
        assert_eq!(result["output"], "a");
        assert_eq!(result["next_offset_bytes"], 1);
        let result = tool
            .execute(json!({"path":"notes", "offset_bytes":1}), &ctx)
            .await
            .unwrap();
        assert_eq!(result["output"], "é");
        let result = tool
            .execute(json!({"path":"notes", "offset_bytes":2}), &ctx)
            .await
            .unwrap();
        assert_eq!(result["output"], "é");
        assert_eq!(result["next_offset_bytes"], 3);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod virtual_text_regression {
    use super::*;
    #[tokio::test]
    async fn regression_virtual_text_read_keeps_its_continuation() {
        let root = std::path::Path::new("/proc/sys/kernel");
        let expected = std::fs::read_to_string(root.join("ostype")).unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = root.into();
        let tool = FileReadTool {
            max_output_bytes: 2,
        };
        let first = tool.execute(json!({"path":"ostype"}), &ctx).await.unwrap();
        assert_eq!(
            first["truncated"], true,
            "zero metadata length hid the continuation: {first}"
        );
        let mut text = first["output"].as_str().unwrap().to_string();
        let mut result = first;
        while let Some(arguments) = result
            .get("follow_up")
            .map(|value| value["arguments"].clone())
        {
            result = tool.execute(arguments, &ctx).await.unwrap();
            assert!(
                !result["output"].as_str().unwrap().is_empty(),
                "continuation did not advance: {result}"
            );
            text.push_str(result["output"].as_str().unwrap());
        }
        assert_eq!(text, expected);
    }
}
