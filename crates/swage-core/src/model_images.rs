//! Images carried to a model: what kind of image a file holds, the share of
//! a request's context one takes, and which of a conversation's tool-result
//! images travel to the model as images.
//!
//! A tool result names where each of its images is saved, so an image that is
//! not carried is still there for the model to read about. Screenshots are
//! large and accumulate over a session, so only the most recent ones are
//! carried; the rest are read as that text alone.

use swage_protocol::provider::message::{ContentPart, ToolReplayPart, ToolResultImage};

use crate::message::ChatMessage;

/// How many of the most recent tool-result images a request carries as
/// images where nothing else says: enough for a model to compare the page it
/// drives before and after an action, without a session of screenshots
/// filling its context.
pub const AUTHORED_RECENT_RESULT_IMAGES: u32 = 3;

/// What a model that reads no images is given in place of an image attached
/// to a message.
pub const IMAGE_NOT_SENT: &str = "[An image was attached here; this model is not sent images.]";

/// What a reader of messages as text is given in place of an image attached
/// to one of them. The reader may be a model that reads images, and the
/// model the image was first sent to may have seen it, so this speaks of
/// the text alone.
pub const IMAGE_LEFT_OUT_OF_TEXT: &str =
    "[An image was attached here; it is left out of this text.]";

/// What a model is given in place of an image attached by a web address its
/// provider does not open, as an earlier turn on another provider may have
/// attached one.
pub const IMAGE_ADDRESS_NOT_SENT: &str =
    "[An image was attached here by a web address this model cannot open, so it is not sent.]";

/// The tool-result field that says the model that made the call was shown
/// none of the result's images.
pub const IMAGES_NOT_SHOWN_FIELD: &str = "images_not_shown";

/// What a tool result says of one of its images that does not go to the
/// model with it. Instruction text, read by whoever is given the result: the
/// agent that made the call, the same agent many requests later, or a reader
/// handed the conversation as text.
///
/// It says three things, each true wherever the words stand:
///
/// - that the image is not shown now, and nothing of before. The same words
///   stand where the image was never sent and where it was sent and has
///   since given way to newer ones, so they say neither;
/// - that this holds even if the result says the image is attached, since
///   the tool wrote its text before anything was known of the other images
///   there would be;
/// - the rule that decides which images are shown, from which a model works
///   out for itself which of the two happened. Told only that an older
///   picture is not shown, a model takes the notes it made from that picture
///   to be groundless and reads it again.
///
/// It names no way to look again. The path is there for a model that needs
/// the image, and a long session carries these words once for every old
/// screenshot, where an invitation would be taken up.
fn image_not_included(path: &str) -> String {
    format!(
        "\n[The image saved at {path} is not shown now, even if this result says it is \
         attached. Only the most recent images are shown: older ones drop out as newer ones \
         arrive.]"
    )
}

/// The kind and size of an image, read from its own bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageKind {
    pub media_type: &'static str,
    /// The image's size in pixels, where its header gives it.
    pub dimensions: Option<(u32, u32)>,
}

/// The image `bytes` hold, judged by their opening bytes: PNG, JPEG, GIF or
/// WebP, the formats every adapter that carries images accepts. `None` for
/// anything else, whatever a file's name or a tool's claim says.
pub fn sniff_image(bytes: &[u8]) -> Option<ImageKind> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let dimensions = (bytes.len() >= 24 && &bytes[12..16] == b"IHDR")
            .then(|| (be_u32(&bytes[16..20]), be_u32(&bytes[20..24])));
        return Some(ImageKind {
            media_type: "image/png",
            dimensions,
        });
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(ImageKind {
            media_type: "image/jpeg",
            dimensions: jpeg_dimensions(bytes),
        });
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        let dimensions = (bytes.len() >= 10).then(|| {
            (
                u32::from(u16::from_le_bytes([bytes[6], bytes[7]])),
                u32::from(u16::from_le_bytes([bytes[8], bytes[9]])),
            )
        });
        return Some(ImageKind {
            media_type: "image/gif",
            dimensions,
        });
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(ImageKind {
            media_type: "image/webp",
            dimensions: webp_dimensions(bytes),
        });
    }
    None
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// The frame size from a JPEG's first start-of-frame segment.
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2;
    while at + 4 <= bytes.len() {
        if bytes[at] != 0xFF {
            return None;
        }
        let marker = bytes[at + 1];
        if marker == 0xFF {
            at += 1;
            continue;
        }
        let length = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
        let is_frame = matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC);
        if is_frame {
            let header = bytes.get(at + 5..at + 9)?;
            let height = u32::from(u16::from_be_bytes([header[0], header[1]]));
            let width = u32::from(u16::from_be_bytes([header[2], header[3]]));
            return Some((width, height));
        }
        at += 2 + length;
    }
    None
}

/// The canvas size from a WebP's first chunk, in any of its three forms.
fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let chunk = bytes.get(12..16)?;
    let body = bytes.get(20..)?;
    match chunk {
        b"VP8 " => {
            let frame = body.get(6..10)?;
            Some((
                u32::from(u16::from_le_bytes([frame[0], frame[1]]) & 0x3FFF),
                u32::from(u16::from_le_bytes([frame[2], frame[3]]) & 0x3FFF),
            ))
        }
        b"VP8L" => {
            let bits = body.get(1..5)?;
            let packed = u32::from_le_bytes([bits[0], bits[1], bits[2], bits[3]]);
            Some(((packed & 0x3FFF) + 1, ((packed >> 14) & 0x3FFF) + 1))
        }
        b"VP8X" => {
            let size = body.get(4..10)?;
            Some((
                u32::from_le_bytes([size[0], size[1], size[2], 0]) + 1,
                u32::from_le_bytes([size[3], size[4], size[5], 0]) + 1,
            ))
        }
        _ => None,
    }
}

/// The longest edge, in pixels, providers scale an image down to before a
/// model reads it.
const LONGEST_EDGE: f64 = 1568.0;
/// The most pixels an image keeps once scaled.
const MOST_PIXELS: f64 = 1_150_000.0;
/// Pixels a token covers.
const PIXELS_PER_TOKEN: f64 = 750.0;
/// What an image of unknown size counts: the most a scaled image can.
const UNKNOWN_SIZE_TOKENS: usize = 1600;

/// The tokens an image of `dimensions` takes in a request, on the
/// conservative side of what providers publish: it is scaled to fit their
/// size limits, then counted at one token per 750 pixels. An image of
/// unknown size counts as the largest a scaled image can be.
pub fn image_token_estimate(dimensions: Option<(u32, u32)>) -> usize {
    let Some((width, height)) = dimensions.filter(|(width, height)| *width > 0 && *height > 0)
    else {
        return UNKNOWN_SIZE_TOKENS;
    };
    let (mut width, mut height) = (f64::from(width), f64::from(height));
    let edge_scale = (LONGEST_EDGE / width.max(height)).min(1.0);
    width *= edge_scale;
    height *= edge_scale;
    let area_scale = (MOST_PIXELS / (width * height)).sqrt().min(1.0);
    let pixels = width * area_scale * height * area_scale;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the count is positive and bounded by MOST_PIXELS / PIXELS_PER_TOKEN"
    )]
    let tokens = (pixels / PIXELS_PER_TOKEN).ceil() as usize;
    tokens.max(1)
}

impl ChatMessage {
    /// The tokens the images this message carries take in a request: each
    /// image part, and each tool-result image whose bytes travel with it.
    /// A tool-result image read only as its text reference counts nothing
    /// here; its reference is counted with the result's text.
    pub fn image_token_estimate(&self) -> usize {
        let parts = self
            .content()
            .iter()
            .filter(|part| matches!(part, ContentPart::ImageUrl { .. }))
            .count()
            * UNKNOWN_SIZE_TOKENS;
        let results: usize = self
            .result_images()
            .filter(|image| image.data.is_some())
            .map(|image| image_token_estimate(image.width.zip(image.height)))
            .sum();
        parts + results
    }

    /// The images this message's tool results carry, oldest first.
    pub fn result_images(&self) -> impl Iterator<Item = &ToolResultImage> {
        self.tool_replay()
            .into_iter()
            .flatten()
            .filter_map(|part| match part {
                ToolReplayPart::ToolResult { images, .. } => Some(images),
                _ => None,
            })
            .flatten()
    }

    /// This message with its tool-result images read as their text
    /// reference alone: each keeps its path, and loses its bytes.
    #[must_use]
    pub(crate) fn without_result_image_data(mut self) -> Self {
        for (content, images) in self.tool_results_mut() {
            carry_result_images(content, images, 0, &mut |_| false);
        }
        self
    }

    /// Whether this message carries an image in its content, or a
    /// tool-result image with its bytes.
    pub fn carries_images(&self) -> bool {
        self.content()
            .iter()
            .any(|part| matches!(part, ContentPart::ImageUrl { .. }))
            || self.result_images().any(|image| image.data.is_some())
    }

    /// This message as a model that reads no images takes it: each image in
    /// its content is replaced by a note that one was attached, and its
    /// tool-result images are read as their text reference alone.
    #[must_use]
    pub fn without_images(self) -> Self {
        self.with_images_replaced(IMAGE_NOT_SENT)
    }

    /// This message with `note` in place of each image in its content, and
    /// its tool-result images read as their text reference alone.
    pub(crate) fn with_images_replaced(self, note: &str) -> Self {
        let mut message = self.without_result_image_data();
        for part in message.content_mut().iter_mut() {
            if matches!(part, ContentPart::ImageUrl { .. }) {
                *part = ContentPart::Text {
                    text: note.to_owned(),
                };
            }
        }
        message
    }

    /// This message with `images` added to the first result of tool call
    /// `call_id`. A message carrying no such result is returned unchanged.
    /// Where a round's calls can share an id, [`Self::with_images_at_result`]
    /// names the result by its place instead.
    #[must_use]
    pub fn with_result_images(mut self, call_id: &str, mut images: Vec<ToolResultImage>) -> Self {
        if let Some(result_images) = self.result_images_of_mut(call_id) {
            result_images.append(&mut images);
        }
        self
    }

    /// This message with `images` added to its `position`th tool result,
    /// counted from 0 in the order the results were built: the result of
    /// that call alone, whatever id it shares with another call of its
    /// round. A message with no result there is returned unchanged.
    #[must_use]
    pub fn with_images_at_result(
        mut self,
        position: usize,
        mut images: Vec<ToolResultImage>,
    ) -> Self {
        if let Some(result_images) = self.result_images_at_mut(position) {
            result_images.append(&mut images);
        }
        self
    }
}

/// Carry the most recent `keep` tool-result images in `messages` as images,
/// and the rest as their text reference alone. A kept image whose bytes are
/// not yet held is given them by `load`, which answers whether it could; one
/// it cannot load counts for nothing, so the next most recent takes its place.
/// Each result's text says which of its images are not carried. Returns how
/// many images are.
pub fn carry_recent_result_images(
    messages: &mut [ChatMessage],
    keep: usize,
    load: &mut dyn FnMut(&mut ToolResultImage) -> bool,
) -> usize {
    let mut carried = 0;
    for message in messages.iter_mut().rev() {
        for (content, images) in message.tool_results_mut().rev() {
            carried += carry_result_images(content, images, keep - carried, load);
        }
    }
    carried
}

/// [`carry_recent_result_images`] for the one result whose text is `content`.
pub fn carry_result_images(
    content: &mut String,
    images: &mut [ToolResultImage],
    keep: usize,
    load: &mut dyn FnMut(&mut ToolResultImage) -> bool,
) -> usize {
    let mut carried = 0;
    for image in images.iter_mut().rev() {
        if carried < keep && (image.data.is_some() || load(image)) {
            carried += 1;
        } else {
            image.data = None;
        }
    }
    // Which images go changes from one request to the next.
    for image in images.iter() {
        let note = image_not_included(&image.path);
        if content.contains(&note) {
            *content = content.replace(&note, "");
        }
    }
    // A result that says that none was shown says it of each.
    if carried > 0 || !content.contains(IMAGES_NOT_SHOWN_FIELD) {
        for image in images.iter().filter(|image| image.data.is_none()) {
            content.push_str(&image_not_included(&image.path));
        }
    }
    carried
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Role;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes
    }

    #[test]
    fn images_are_recognised_by_their_bytes_with_their_size() {
        assert_eq!(
            sniff_image(&png(1280, 720)),
            Some(ImageKind {
                media_type: "image/png",
                dimensions: Some((1280, 720))
            })
        );
        let jpeg = [
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x02,
            0xD0, 0x05, 0x00,
        ];
        assert_eq!(
            sniff_image(&jpeg).and_then(|kind| kind.dimensions),
            Some((1280, 720))
        );
        assert_eq!(
            sniff_image(b"GIF89a\x10\x00\x20\x00").map(|kind| (kind.media_type, kind.dimensions)),
            Some(("image/gif", Some((16, 32))))
        );
        let mut webp = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0\0\0\0\0".to_vec();
        webp.extend([0x3F, 0x00, 0x00, 0x1F, 0x00, 0x00]);
        assert_eq!(
            sniff_image(&webp).map(|kind| (kind.media_type, kind.dimensions)),
            Some(("image/webp", Some((64, 32))))
        );
        assert_eq!(sniff_image(b"#!/bin/sh\necho not an image"), None);
    }

    #[test]
    fn an_image_counts_by_its_scaled_size_and_an_unknown_one_at_the_most() {
        assert_eq!(image_token_estimate(Some((750, 1))), 1);
        assert_eq!(image_token_estimate(Some((1000, 750))), 1000);
        // A large screenshot is scaled to the providers' limits first.
        let large = image_token_estimate(Some((3840, 2160)));
        assert!((1500..=UNKNOWN_SIZE_TOKENS).contains(&large), "{large}");
        assert_eq!(image_token_estimate(None), UNKNOWN_SIZE_TOKENS);
        assert_eq!(image_token_estimate(Some((0, 10))), UNKNOWN_SIZE_TOKENS);
    }

    fn result_with_image(call_id: &str, data: Option<&str>) -> ChatMessage {
        ChatMessage::with_tool_replay(
            Role::User,
            vec![ToolReplayPart::ToolResult {
                call_id: call_id.into(),
                content: format!("{{\"images\":[{{\"path\":\"/shots/{call_id}.png\"}}]}}"),
                is_error: false,
                images: vec![ToolResultImage {
                    path: format!("/shots/{call_id}.png"),
                    media_type: "image/png".into(),
                    width: Some(1000),
                    height: Some(750),
                    data: data.map(str::to_owned),
                }],
            }],
        )
    }

    /// The text of each tool result in `messages`.
    fn result_texts(messages: &[ChatMessage]) -> Vec<String> {
        messages
            .iter()
            .filter_map(ChatMessage::tool_replay)
            .flatten()
            .filter_map(|part| match part {
                ToolReplayPart::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    }

    /// Whether each result's text has more than the tool `returned`, all of
    /// which it still has.
    fn added_to(messages: &[ChatMessage], returned: &[String]) -> Vec<bool> {
        result_texts(messages)
            .iter()
            .zip(returned)
            .map(|(text, returned)| !text.strip_prefix(returned.as_str()).unwrap().is_empty())
            .collect()
    }

    /// What is added to a result tells which of its images is missing.
    #[test]
    fn a_result_tells_its_missing_images_apart() {
        let returned = "Two pages.";
        let without = |missing: &str| {
            let mut images = ["/shots/0.png", "/shots/1.png"].map(|path| ToolResultImage {
                path: path.into(),
                media_type: "image/png".into(),
                width: None,
                height: None,
                data: None,
            });
            let mut text = returned.to_owned();
            let carried = carry_result_images(&mut text, &mut images, 2, &mut |image| {
                image.data = (image.path != missing).then(|| "bG9hZGVk".into());
                image.data.is_some()
            });
            (carried, text)
        };
        let (first, second) = (without("/shots/0.png"), without("/shots/1.png"));
        assert_eq!((first.0, second.0), (1, 1));
        assert_ne!(first.1, second.1);
        assert_eq!(without("neither"), (2, returned.to_owned()));
    }

    /// The most recent images are carried, loaded where they are not yet
    /// held; older ones lose their bytes and an image that cannot be loaded
    /// gives its place to the next.
    #[test]
    fn only_the_most_recent_images_are_carried() {
        let mut messages = vec![
            result_with_image("oldest", Some("b2xk")),
            result_with_image("older", None),
            result_with_image("unloadable", None),
            result_with_image("newest", None),
        ];
        let returned = result_texts(&messages);
        let mut asked = Vec::new();
        let carried = carry_recent_result_images(&mut messages, 2, &mut |image| {
            asked.push(image.path.clone());
            if image.path.contains("unloadable") {
                return false;
            }
            image.data = Some("bG9hZGVk".into());
            true
        });
        assert_eq!(carried, 2);
        assert_eq!(
            asked,
            [
                "/shots/newest.png",
                "/shots/unloadable.png",
                "/shots/older.png"
            ]
        );
        let carrying: Vec<bool> = messages
            .iter()
            .map(|message| message.result_images().all(|image| image.data.is_some()))
            .collect();
        assert_eq!(carrying, [false, true, false, true]);
        // The text is the tool's own where the image goes with it, and has
        // something added where it does not.
        assert_eq!(added_to(&messages, &returned), [true, false, true, false]);
        assert_eq!(messages[3].image_token_estimate(), 1000);
        assert_eq!(messages[0].image_token_estimate(), 0);

        // Keeping none carries none and loads nothing.
        let carried = carry_recent_result_images(&mut messages, 0, &mut |_| {
            panic!("nothing is loaded when no image is kept")
        });
        assert_eq!(carried, 0);
        assert_eq!(added_to(&messages, &returned), [true; 4]);
        let without = result_texts(&messages);
        // Asked again it adds nothing more, and an image that is there again
        // leaves the text as the tool returned it.
        carry_recent_result_images(&mut messages, 0, &mut |_| false);
        assert_eq!(result_texts(&messages), without);
        carry_recent_result_images(&mut messages, 1, &mut |image| {
            image.data = Some("bG9hZGVk".into());
            true
        });
        assert_eq!(added_to(&messages, &returned), [true, true, true, false]);
        carry_recent_result_images(&mut messages, 0, &mut |_| false);
        assert!(
            messages
                .iter()
                .all(|message| message.image_token_estimate() == 0)
        );
    }

    #[test]
    fn images_join_the_result_of_the_call_they_came_from() {
        let message = result_with_image("call-1", None).with_result_images(
            "call-1",
            vec![ToolResultImage {
                path: "/shots/second.png".into(),
                media_type: "image/png".into(),
                width: None,
                height: None,
                data: None,
            }],
        );
        assert_eq!(message.result_images().count(), 2);
        let unchanged = result_with_image("call-1", None).with_result_images("call-2", Vec::new());
        assert_eq!(unchanged.result_images().count(), 1);
    }

    /// Two results of one round that share a call id each take their own
    /// images.
    #[test]
    fn images_join_the_result_at_their_place_where_ids_are_shared() {
        let call = || crate::ToolCall {
            call_id: "same".into(),
            name: "browser_act".into(),
            arguments: serde_json::json!({}),
        };
        let result = || crate::ToolResult {
            call_id: "same".into(),
            content: "shot".into(),
            is_error: false,
        };
        let shot = |path: &str| ToolResultImage {
            path: path.into(),
            media_type: "image/png".into(),
            width: None,
            height: None,
            data: None,
        };
        let message =
            crate::build_tool_round_messages(&[call(), call()], &[result(), result()], "")
                .pop()
                .unwrap()
                .with_images_at_result(1, vec![shot("/second.png")])
                .with_images_at_result(0, vec![shot("/first.png")]);
        let paths: Vec<_> = message
            .result_images()
            .map(|image| image.path.clone())
            .collect();
        assert_eq!(paths, vec!["/first.png", "/second.png"]);
    }
}
