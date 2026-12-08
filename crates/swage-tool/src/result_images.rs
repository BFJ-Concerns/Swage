//! Images a tool returns with its result.
//!
//! Any tool — built in, a plugin's script or a plugin's process — returns
//! images through its ordinary JSON result: an object whose `images` field
//! lists them. Each entry is either
//!
//! - `{ "path": "<file>" }`, an image the tool saved, read where the call's
//!   working directory, tool output or granted paths reach; or
//! - `{ "data": "<base64>", "media_type": "image/png" }`, an image the tool
//!   holds in memory, which the host saves among the call's tool output and
//!   replaces with the path it saved it at.
//!
//! An image is PNG, JPEG, GIF or WebP, judged by its own bytes, and at most
//! [`MOST_RESULT_IMAGE_BYTES`]. Every entry stays in the result's text, naming
//! where its image is saved, so a model that is not sent the image still
//! reads that reference; an entry whose image cannot be taken says why under
//! `not_attached`, and nothing fails.

use std::io::Read;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value};
use swage_core::{ToolResultImage, sniff_image};

/// The result field that lists a tool's images.
pub const RESULT_IMAGES_FIELD: &str = "images";

/// The largest image a result may carry: the most any adapter's provider
/// takes for one image.
pub const MOST_RESULT_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

/// An image a result holds in memory, waiting to be saved.
#[derive(Debug)]
pub struct InlineResultImage {
    /// The entry's position in the result's `images`.
    pub index: usize,
    pub bytes: Vec<u8>,
    pub media_type: &'static str,
    /// The file extension its kind is saved under.
    pub extension: &'static str,
}

/// The images `result` holds in memory, decoded and checked. An entry that
/// is not a usable image is marked `not_attached` with the reason, and loses
/// its `data` so the bytes never reach the result's text.
pub fn inline_result_images(result: &mut Value) -> Vec<InlineResultImage> {
    let mut inline = Vec::new();
    for (index, entry) in result_image_entries(result).enumerate() {
        let Some(data) = entry.remove("data") else {
            continue;
        };
        let decoded = data
            .as_str()
            .ok_or("its data is not a string")
            .and_then(|data| {
                BASE64
                    .decode(data.trim())
                    .map_err(|_| "its data is not base64")
            })
            .and_then(|bytes| {
                if bytes.len() as u64 > MOST_RESULT_IMAGE_BYTES {
                    return Err("it is larger than 5 MiB");
                }
                let kind = sniff_image(&bytes).ok_or("it is not a PNG, JPEG, GIF or WebP image")?;
                Ok((bytes, kind.media_type))
            });
        match decoded {
            Ok((bytes, media_type)) => inline.push(InlineResultImage {
                index,
                bytes,
                media_type,
                extension: extension_for(media_type),
            }),
            Err(reason) => mark_not_attached(entry, reason),
        }
    }
    inline
}

/// Record where the inline image at `index` was saved, or why it was not.
pub fn settle_inline_result_image(
    result: &mut Value,
    index: usize,
    saved: Result<String, String>,
    media_type: &str,
) {
    let Some(entry) = result_image_entries(result).nth(index) else {
        return;
    };
    match saved {
        Ok(path) => {
            entry.insert("path".into(), Value::String(path));
            entry.insert("media_type".into(), Value::String(media_type.into()));
        }
        Err(reason) => mark_not_attached(entry, &format!("it could not be saved: {reason}")),
    }
}

/// Where a call's image files may be read from: its working directory, its
/// tool output and the paths it was granted.
#[derive(Debug, Clone, Default)]
pub struct ImageReach {
    pub working_directory: PathBuf,
    pub readable: Vec<PathBuf>,
}

impl ImageReach {
    fn resolve(&self, path: &str) -> Result<PathBuf, &'static str> {
        let path = Path::new(path);
        let joined = if path.is_absolute() {
            path.to_owned()
        } else {
            self.working_directory.join(path)
        };
        let resolved = joined
            .canonicalize()
            .map_err(|_| "no file is there to read")?;
        let within = std::iter::once(&self.working_directory)
            .chain(&self.readable)
            .filter_map(|root| root.canonicalize().ok())
            .any(|root| resolved.starts_with(root));
        if !within {
            return Err(
                "it lies outside the call's working directory, tool output and granted paths",
            );
        }
        Ok(resolved)
    }
}

/// The images `result` names by path, each checked and resolved to the
/// absolute path it is read from. Each entry the images come from is
/// rewritten to that path with the image's media type and size; one whose
/// file cannot be taken is marked `not_attached` with the reason. An entry
/// still holding inline data, which nothing saved, loses it.
pub fn take_result_images(result: &mut Value, reach: &ImageReach) -> Vec<ToolResultImage> {
    let mut images = Vec::new();
    for entry in result_image_entries(result) {
        if entry.remove("data").is_some() && !entry.contains_key("path") {
            mark_not_attached(entry, "it was not saved");
            continue;
        }
        let Some(path) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        let taken = reach.resolve(path).and_then(|resolved| {
            let header = read_image(&resolved, Some(64 * 1024))?;
            let kind = sniff_image(&header).ok_or("it is not a PNG, JPEG, GIF or WebP image")?;
            Ok((resolved, kind))
        });
        match taken {
            Ok((resolved, kind)) => {
                let path = resolved.to_string_lossy().into_owned();
                entry.insert("path".into(), Value::String(path.clone()));
                entry.insert("media_type".into(), Value::String(kind.media_type.into()));
                entry.remove("not_attached");
                let (width, height) = kind.dimensions.unzip();
                for (key, value) in [("width", width), ("height", height)] {
                    match value {
                        Some(pixels) => entry.insert(key.into(), Value::from(pixels)),
                        None => entry.remove(key),
                    };
                }
                images.push(ToolResultImage {
                    path,
                    media_type: kind.media_type.into(),
                    width,
                    height,
                    data: None,
                });
            }
            Err(reason) => mark_not_attached(entry, reason),
        }
    }
    images
}

/// The images a stored result names, as [`take_result_images`] left it:
/// each entry with an absolute path and a media type, not marked
/// `not_attached`. Their bytes are read again when they are carried.
pub fn recorded_result_images(result: &Value) -> Vec<ToolResultImage> {
    let Some(entries) = result.get(RESULT_IMAGES_FIELD).and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(Value::as_object)
        .filter(|entry| !entry.contains_key("not_attached"))
        .filter_map(|entry| {
            let path = entry.get("path")?.as_str()?;
            let media_type = entry.get("media_type")?.as_str()?;
            Path::new(path).is_absolute().then(|| ToolResultImage {
                path: path.to_owned(),
                media_type: media_type.to_owned(),
                width: pixels(entry.get("width")),
                height: pixels(entry.get("height")),
                data: None,
            })
        })
        .collect()
}

/// Give `image` its bytes from its file, where the file is still an image
/// of at most [`MOST_RESULT_IMAGE_BYTES`] reached without a symbolic link.
/// Answers whether it could.
pub fn load_result_image(image: &mut ToolResultImage) -> bool {
    let Ok(bytes) = read_image(Path::new(&image.path), None) else {
        return false;
    };
    let Some(kind) = sniff_image(&bytes) else {
        return false;
    };
    image.media_type = kind.media_type.into();
    image.data = Some(BASE64.encode(bytes));
    true
}

/// The bytes of the image file at `path`, or its first `limit` bytes. The
/// file itself is opened without following a link, and is refused when it
/// is not a regular file or is larger than an image may be.
fn read_image(path: &Path, limit: Option<u64>) -> Result<Vec<u8>, &'static str> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|_| "it could not be opened")?;
    let metadata = file.metadata().map_err(|_| "it could not be read")?;
    if !metadata.is_file() {
        return Err("it is not a file");
    }
    if metadata.len() > MOST_RESULT_IMAGE_BYTES {
        return Err("it is larger than 5 MiB");
    }
    let mut bytes = Vec::new();
    file.take(limit.unwrap_or(MOST_RESULT_IMAGE_BYTES))
        .read_to_end(&mut bytes)
        .map_err(|_| "it could not be read")?;
    Ok(bytes)
}

fn result_image_entries(result: &mut Value) -> impl Iterator<Item = &mut Map<String, Value>> {
    result
        .get_mut(RESULT_IMAGES_FIELD)
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
}

fn mark_not_attached(entry: &mut Map<String, Value>, reason: &str) {
    entry.insert("not_attached".into(), Value::String(reason.into()));
}

fn pixels(value: Option<&Value>) -> Option<u32> {
    value
        .and_then(Value::as_u64)
        .and_then(|pixels| u32::try_from(pixels).ok())
}

fn extension_for(media_type: &str) -> &'static str {
    match media_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        _ => "webp",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.extend([0; 16]);
        bytes
    }

    fn reach(root: &Path) -> ImageReach {
        ImageReach {
            working_directory: root.to_owned(),
            readable: Vec::new(),
        }
    }

    /// An image a tool saved is named by its absolute path, kind and size,
    /// and its bytes are read only when it is carried.
    #[test]
    fn a_saved_image_is_taken_by_path_and_loaded_later() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.png"), png(640, 480)).unwrap();
        let mut result = json!({"url": "https://example.test", "images": [{"path": "shot.png"}]});

        let mut images = take_result_images(&mut result, &reach(dir.path()));
        let absolute = dir
            .path()
            .canonicalize()
            .unwrap()
            .join("shot.png")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            result["images"],
            json!([{"path": absolute, "media_type": "image/png", "width": 640, "height": 480}])
        );
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].data, None);
        assert_eq!(recorded_result_images(&result), images);

        assert!(load_result_image(&mut images[0]));
        assert_eq!(
            images[0]
                .data
                .as_deref()
                .map(|data| BASE64.decode(data).unwrap()),
            Some(png(640, 480))
        );
    }

    /// A file that is not an image, or lies beyond the call's reach, is not
    /// attached, and the entry says why; the result is otherwise unchanged.
    #[test]
    fn a_file_that_cannot_be_taken_is_marked_and_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "plain text").unwrap();
        std::fs::write(elsewhere.path().join("shot.png"), png(1, 1)).unwrap();
        let outside = elsewhere.path().join("shot.png");
        let mut result = json!({"images": [
            {"path": "notes.txt"},
            {"path": outside.to_string_lossy()},
            {"path": "missing.png"},
            "not an entry",
        ]});

        let images = take_result_images(&mut result, &reach(dir.path()));
        assert!(images.is_empty());
        let reasons: Vec<&str> = result["images"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["not_attached"].as_str())
            .collect();
        assert_eq!(
            reasons,
            [
                "it is not a PNG, JPEG, GIF or WebP image",
                "it lies outside the call's working directory, tool output and granted paths",
                "no file is there to read",
            ]
        );
        assert!(recorded_result_images(&result).is_empty());

        // A granted path reaches the file outside the working directory.
        let mut granted = reach(dir.path());
        granted.readable.push(elsewhere.path().to_owned());
        let mut result = json!({"images": [{"path": outside.to_string_lossy()}]});
        assert_eq!(take_result_images(&mut result, &granted).len(), 1);
    }

    /// Inline image data is decoded and checked for saving; data that is not
    /// an image is refused with the reason and never left in the text.
    #[test]
    fn inline_images_are_decoded_for_saving_and_bad_data_is_refused() {
        let mut result = json!({"images": [
            {"data": BASE64.encode(png(2, 2)), "media_type": "image/png"},
            {"data": BASE64.encode(b"not an image")},
            {"data": "%%%"},
        ]});
        let inline = inline_result_images(&mut result);
        assert_eq!(inline.len(), 1);
        assert_eq!((inline[0].index, inline[0].media_type), (0, "image/png"));
        assert_eq!(inline[0].extension, "png");
        settle_inline_result_image(&mut result, 0, Ok("/out/image-0.png".into()), "image/png");
        assert_eq!(
            result["images"],
            json!([
                {"path": "/out/image-0.png", "media_type": "image/png"},
                {"not_attached": "it is not a PNG, JPEG, GIF or WebP image"},
                {"not_attached": "its data is not base64"},
            ])
        );

        // Data nothing saved is dropped from the text.
        let mut unsaved = json!({"images": [{"data": BASE64.encode(png(2, 2))}]});
        assert!(take_result_images(&mut unsaved, &ImageReach::default()).is_empty());
        assert_eq!(
            unsaved["images"],
            json!([{"not_attached": "it was not saved"}])
        );
    }

    /// A link in place of the image file is not followed when its bytes are
    /// read for the model.
    #[cfg(unix)]
    #[test]
    fn a_link_swapped_in_for_an_image_is_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.png"), png(1, 1)).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real.png"), dir.path().join("link.png"))
            .unwrap();
        let mut image = ToolResultImage {
            path: dir.path().join("link.png").to_string_lossy().into_owned(),
            media_type: "image/png".into(),
            width: None,
            height: None,
            data: None,
        };
        assert!(!load_result_image(&mut image));
        assert_eq!(image.data, None);
    }
}
