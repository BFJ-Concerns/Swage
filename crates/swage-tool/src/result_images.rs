//! Images a tool returns with its result.
//!
//! Any tool — built in, a plugin's script or a plugin's process — returns
//! images through its ordinary JSON result: an object whose `images` field
//! lists them, each as the wire contract publishes it
//! ([`swage_protocol::plugin::ReturnedImage`]). Each entry is either
//!
//! - `{ "path": "<file>" }`, an image the tool saved, which the host reads
//!   once, when the call returns, with that call's own file access; or
//! - `{ "data": "<base64>", "media_type": "image/png" }`, an image the tool
//!   holds in memory.
//!
//! The host saves a copy of each among the call's tool output and the entry
//! then names that copy, with the image's media type and size. An entry a
//! step after the call adds to its result is saved the same way once the
//! step has run. Every later
//! request reads the image from its copy alone, so a model is shown what the
//! tool returned, whatever happens to the file it was read from.
//!
//! An image is PNG, JPEG, GIF or WebP, judged by its own bytes, and at most
//! [`MOST_RESULT_IMAGE_BYTES`]. Every entry stays in the result's text, naming
//! where its image is saved, so a model that is not sent the image still
//! reads that reference; an entry whose image cannot be taken says why under
//! `not_attached`, and nothing fails. The result of a call made by a model
//! that is sent no images says so ([`note_images_not_shown`]).

use std::io::Read;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value};
use swage_core::{ImageKind, ToolResultImage, sniff_image};

/// The result field that lists a tool's images.
pub const RESULT_IMAGES_FIELD: &str = "images";

/// The largest image a result may carry: the most any adapter's provider
/// takes for one image.
pub const MOST_RESULT_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

/// The result field that tells a model it was not shown the result's images.
pub const IMAGES_NOT_SHOWN_FIELD: &str = "images_not_shown";

/// What that field says. It stays with the result in the conversation, where
/// a model that is shown images may read it later.
const IMAGES_NOT_SHOWN: &str = "The model that made this call is sent no images, so it did not see the ones this \
     result lists and can say nothing of what they show from looking. What it has to work from \
     is the rest of this result's text, and the saved copy that each entry of `images` gives a \
     `path` to, which the person, a program or a model that is sent images can open.";

/// Say in `result`, whose images are settled, that the model was not shown
/// them.
pub fn note_images_not_shown(result: &mut Value) {
    if let Some(fields) = result.as_object_mut() {
        fields.insert(IMAGES_NOT_SHOWN_FIELD.into(), IMAGES_NOT_SHOWN.into());
    }
}

/// Where a result's image comes from, before the host saves its copy.
#[derive(Debug)]
pub enum ResultImageSource {
    /// Decoded inline data, or why it could not be decoded.
    Data(Result<Vec<u8>, &'static str>),
    /// A file the tool named, as it named it.
    Path(String),
}

/// An image a result returns, checked and waiting to be saved.
#[derive(Debug)]
pub struct ResultImage {
    pub bytes: Vec<u8>,
    pub kind: ImageKind,
}

impl ResultImage {
    /// `bytes` as an image a result may carry: at most
    /// [`MOST_RESULT_IMAGE_BYTES`] and a PNG, JPEG, GIF or WebP by its own
    /// bytes.
    pub fn check(bytes: Vec<u8>) -> Result<Self, &'static str> {
        if bytes.len() as u64 > MOST_RESULT_IMAGE_BYTES {
            return Err("it is larger than 5 MiB");
        }
        let kind = sniff_image(&bytes).ok_or("it is not a PNG, JPEG, GIF or WebP image")?;
        Ok(Self { bytes, kind })
    }

    /// The file extension its kind is saved under.
    pub fn extension(&self) -> &'static str {
        match self.kind.media_type {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/gif" => "gif",
            _ => "webp",
        }
    }
}

/// Where each image in `result` comes from, by its entry's position in the
/// result's `images`. Each entry loses its `data`, so the bytes never reach
/// the result's text; an entry with neither data nor a path is left as it is.
pub fn result_image_sources(result: &mut Value) -> Vec<(usize, ResultImageSource)> {
    result_image_sources_except(result, |_| false)
}

/// [`result_image_sources`] for the entries `settled` does not pick out,
/// which are left as they are.
pub fn result_image_sources_except(
    result: &mut Value,
    settled: impl Fn(&Map<String, Value>) -> bool,
) -> Vec<(usize, ResultImageSource)> {
    let mut sources = Vec::new();
    for (index, entry) in result_image_entries(result).enumerate() {
        if settled(entry) {
            continue;
        }
        if let Some(data) = entry.remove("data") {
            let decoded = data
                .as_str()
                .ok_or("its data is not a string")
                .and_then(|data| {
                    BASE64
                        .decode(data.trim())
                        .map_err(|_| "its data is not base64")
                });
            sources.push((index, ResultImageSource::Data(decoded)));
        } else if let Some(path) = entry.get("path").and_then(Value::as_str) {
            sources.push((index, ResultImageSource::Path(path.to_owned())));
        }
    }
    sources
}

/// Record that the image at `index` was saved at the absolute path `saved`,
/// or why it was not.
pub fn settle_result_image(
    result: &mut Value,
    index: usize,
    saved: Result<(String, &ImageKind), String>,
) {
    let Some(entry) = result_image_entries(result).nth(index) else {
        return;
    };
    match saved {
        Ok((path, kind)) => {
            entry.insert("path".into(), Value::String(path));
            entry.insert("media_type".into(), Value::String(kind.media_type.into()));
            entry.remove("not_attached");
            let (width, height) = kind.dimensions.unzip();
            for (key, value) in [("width", width), ("height", height)] {
                match value {
                    Some(pixels) => entry.insert(key.into(), Value::from(pixels)),
                    None => entry.remove(key),
                };
            }
        }
        Err(reason) => mark_not_attached(entry, &reason),
    }
}

/// The images a result names once the host has settled it: each entry with
/// an absolute path and a media type, not marked `not_attached`. An entry
/// still holding inline data, which nothing saved, loses it and is marked.
/// Their bytes are read when they are carried, from their saved copy alone
/// ([`load_saved_result_image`]).
pub fn settled_result_images(result: &mut Value) -> Vec<ToolResultImage> {
    for entry in result_image_entries(result) {
        if entry.remove("data").is_some() {
            mark_not_attached(entry, "it was not saved");
        }
    }
    recorded_result_images(result)
}

/// The images a stored result names, as [`settled_result_images`] reads
/// them.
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

/// Give `image` its bytes from the copy the host saved among the tool output
/// under `tool_output_root`. On Unix the session directory, tool-output
/// tree and image are opened through held directory descriptors without
/// following links at those entries. Returns whether the copy holds an
/// image that can be carried.
pub fn load_saved_result_image(image: &mut ToolResultImage, tool_output_root: &Path) -> bool {
    let Ok(file) = open_saved_copy(Path::new(&image.path), tool_output_root) else {
        return false;
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    let mut bytes = Vec::new();
    if file
        .take(MOST_RESULT_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return false;
    }
    let Ok(checked) = ResultImage::check(bytes) else {
        return false;
    };
    image.media_type = checked.kind.media_type.into();
    (image.width, image.height) = checked.kind.dimensions.unzip();
    image.data = Some(BASE64.encode(checked.bytes));
    true
}

/// Resolve the spelling of the path, then open it beneath held directory
/// descriptors. Neither the session directory nor the output tree may be
/// replaced by a link between validation and the read.
#[cfg(unix)]
fn open_saved_copy(path: &Path, root: &Path) -> std::io::Result<std::fs::File> {
    fn outside() -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "image is outside the tool output",
        )
    }

    let absolute = std::path::absolute(root)?;
    let alternate;
    let relative = match path.strip_prefix(&absolute) {
        Ok(relative) => relative,
        Err(_) => {
            alternate = path.canonicalize()?;
            alternate
                .strip_prefix(absolute.canonicalize()?)
                .map_err(|_| outside())?
        }
    };
    let production_root = Path::new(crate::context::TOOL_OUTPUT_ROOT);
    let (base_path, output_path) = if absolute.ends_with(production_root) {
        (
            absolute
                .parent()
                .and_then(Path::parent)
                .ok_or_else(outside)?,
            production_root,
        )
    } else {
        (
            absolute.parent().ok_or_else(outside)?,
            Path::new(absolute.file_name().ok_or_else(outside)?),
        )
    };
    open_image_beneath(base_path, &output_path.join(relative))
}

/// Open an image relative to a directory, rejecting links in the relative
/// path. Workspace callers pass the canonical path relative to the filesystem
/// root so a replacement after the permission check cannot redirect the read.
#[cfg(unix)]
pub fn open_image_beneath(base: &Path, relative: &Path) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
    use std::path::Component;

    fn open_at(
        parent: &std::fs::File,
        name: &std::ffi::OsStr,
        flags: i32,
    ) -> std::io::Result<std::fs::File> {
        let name = CString::new(name.as_bytes())?;
        // SAFETY: the name is NUL-terminated and parent is held open.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: this successful open returned an owned descriptor.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    // Traversal requires search permission. A directory need not be
    // listable for its files to be readable.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let directory = libc::O_DIRECTORY | libc::O_PATH;
    #[cfg(target_vendor = "apple")]
    let directory = libc::O_DIRECTORY | libc::O_SEARCH;
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    let directory = libc::O_DIRECTORY;

    let mut components = relative.components().peekable();
    let mut current = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(directory | libc::O_NOFOLLOW)
        .open(base)?;
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "image path must be relative to its root",
            ));
        };
        let flags = if components.peek().is_some() {
            directory
        } else {
            libc::O_NONBLOCK
        };
        current = open_at(&current, name, flags)?;
    }
    Ok(current)
}

#[cfg(not(unix))]
fn open_saved_copy(path: &Path, root: &Path) -> std::io::Result<std::fs::File> {
    let denied = || {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "image is outside the tool output",
        )
    };
    let root_metadata = root.symlink_metadata()?;
    let parent = root.parent().ok_or_else(denied)?;
    if !root_metadata.is_dir() || !parent.symlink_metadata()?.is_dir() {
        return Err(denied());
    }
    let path = path.canonicalize()?;
    if !path.starts_with(root.canonicalize()?) {
        return Err(denied());
    }
    std::fs::File::open(path)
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

    fn saved(path: &Path) -> ToolResultImage {
        ToolResultImage {
            path: path.to_string_lossy().into_owned(),
            media_type: "image/png".into(),
            width: None,
            height: None,
            data: None,
        }
    }

    /// Inline data is decoded and leaves the result; a named path is taken
    /// as the tool spelled it; an entry with neither is left alone.
    #[test]
    fn each_entry_says_where_its_image_comes_from() {
        let mut result = json!({"images": [
            {"data": BASE64.encode(png(2, 2)), "media_type": "image/png"},
            {"path": "shot.png"},
            {"data": "%%%"},
            {"caption": "nothing to read"},
            "not an entry",
        ]});
        let sources = result_image_sources(&mut result);
        assert_eq!(sources.len(), 3);
        assert!(
            matches!(&sources[0], (0, ResultImageSource::Data(Ok(bytes))) if *bytes == png(2, 2))
        );
        assert!(matches!(&sources[1], (1, ResultImageSource::Path(path)) if path == "shot.png"));
        assert!(matches!(
            sources[2],
            (2, ResultImageSource::Data(Err("its data is not base64")))
        ));
        assert!(
            result["images"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry.get("data").is_none())
        );
    }

    /// The entries the published contract defines are the ones read here,
    /// each as the source its shape names.
    #[test]
    fn the_published_entry_shapes_are_the_ones_read() {
        use swage_protocol::plugin::ReturnedImage;
        let entries = [
            ReturnedImage::Data {
                data: BASE64.encode(png(2, 2)),
                media_type: Some("image/png".into()),
            },
            ReturnedImage::Data {
                data: BASE64.encode(png(2, 2)),
                media_type: None,
            },
            ReturnedImage::Path {
                path: "shot.png".into(),
            },
        ];
        let mut result = json!({ "images": entries });

        let sources = result_image_sources(&mut result);

        assert_eq!(sources.len(), 3);
        for source in &sources[..2] {
            assert!(
                matches!(source, (_, ResultImageSource::Data(Ok(bytes))) if *bytes == png(2, 2))
            );
        }
        assert!(matches!(&sources[2], (2, ResultImageSource::Path(path)) if path == "shot.png"));
    }

    /// Bytes are an image by their own kind and size, whatever a tool says.
    #[test]
    fn only_a_small_enough_known_image_is_accepted() {
        let image = ResultImage::check(png(4, 3)).unwrap();
        assert_eq!(image.kind.media_type, "image/png");
        assert_eq!(image.kind.dimensions, Some((4, 3)));
        assert_eq!(image.extension(), "png");
        assert_eq!(
            ResultImage::check(b"plain text".to_vec()).unwrap_err(),
            "it is not a PNG, JPEG, GIF or WebP image"
        );
        let mut large = png(1, 1);
        large.resize(MOST_RESULT_IMAGE_BYTES as usize + 1, 0);
        assert_eq!(
            ResultImage::check(large).unwrap_err(),
            "it is larger than 5 MiB"
        );
    }

    /// A saved image names its copy, kind and size; one that was not saved
    /// says why; only saved ones are recorded.
    #[test]
    fn a_settled_entry_names_its_copy_or_why_there_is_none() {
        let mut result = json!({"images": [
            {"path": "shot.png", "not_attached": "stale"},
            {"path": "notes.txt"},
            {"data": BASE64.encode(png(1, 1))},
        ]});
        let image = ResultImage::check(png(640, 480)).unwrap();
        settle_result_image(&mut result, 0, Ok(("/out/image-0.png".into(), &image.kind)));
        settle_result_image(&mut result, 1, Err("it is not an image".into()));

        let images = settled_result_images(&mut result);
        assert_eq!(
            result["images"],
            json!([
                {"path": "/out/image-0.png", "media_type": "image/png", "width": 640, "height": 480},
                {"path": "notes.txt", "not_attached": "it is not an image"},
                {"not_attached": "it was not saved"},
            ])
        );
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].path, "/out/image-0.png");
        assert_eq!((images[0].width, images[0].height), (Some(640), Some(480)));
        assert_eq!(recorded_result_images(&result), images);
    }

    /// A saved copy is read from the tool output it was saved in; a path
    /// anywhere else, or one leading out of it through a link, is not.
    #[test]
    fn only_a_copy_in_the_tool_output_is_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("output");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("image-0.png"), png(8, 6)).unwrap();
        std::fs::write(dir.path().join("elsewhere.png"), png(1, 1)).unwrap();
        std::fs::write(root.join("notes.txt"), "plain text").unwrap();

        let mut image = saved(&root.join("image-0.png"));
        assert!(load_saved_result_image(&mut image, &root));
        assert_eq!((image.width, image.height), (Some(8), Some(6)));
        assert_eq!(
            image
                .data
                .as_deref()
                .map(|data| BASE64.decode(data).unwrap()),
            Some(png(8, 6))
        );

        assert!(!load_saved_result_image(
            &mut saved(&dir.path().join("elsewhere.png")),
            &root
        ));
        assert!(!load_saved_result_image(
            &mut saved(&root.join("../elsewhere.png")),
            &root
        ));
        assert!(!load_saved_result_image(
            &mut saved(&root.join("notes.txt")),
            &root
        ));
        assert!(!load_saved_result_image(
            &mut saved(&root.join("missing.png")),
            &root
        ));

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("elsewhere.png"), root.join("link.png"))
                .unwrap();
            assert!(!load_saved_result_image(
                &mut saved(&root.join("link.png")),
                &root
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn replay_refuses_a_replaced_output_root_or_session_directory() {
        let dir = tempfile::tempdir().unwrap();
        let external = dir.path().join("external");
        let session = dir.path().join("session");
        let relative = crate::context::TOOL_OUTPUT_ROOT;
        let external_output = external.join(relative);
        std::fs::create_dir_all(&external_output).unwrap();
        std::fs::write(external_output.join("image.png"), png(1, 1)).unwrap();
        std::os::unix::fs::symlink(&external, &session).unwrap();
        let output = session.join(relative);
        let mut image = saved(&output.join("image.png"));
        assert!(!load_saved_result_image(&mut image, &output));

        std::fs::remove_file(&session).unwrap();
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&external_output, &output).unwrap();
        assert!(!load_saved_result_image(&mut image, &output));

        std::fs::remove_file(&output).unwrap();
        let intermediate = output.parent().unwrap();
        std::fs::remove_dir(intermediate).unwrap();
        std::os::unix::fs::symlink(external_output.parent().unwrap(), intermediate).unwrap();
        assert!(!load_saved_result_image(&mut image, &output));
    }

    /// A named pipe in place of a copy is refused without waiting for a
    /// writer.
    #[cfg(unix)]
    #[test]
    fn a_named_pipe_is_refused_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("image-0.png");
        let name = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: the NUL-terminated name is valid for the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(!load_saved_result_image(&mut saved(&pipe), dir.path()));
    }
}
