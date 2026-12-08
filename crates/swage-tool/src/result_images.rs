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
/// tool output and the paths it was granted, short of the private places
/// none of those roots opens.
#[derive(Debug, Clone, Default)]
pub struct ImageReach {
    pub working_directory: PathBuf,
    pub readable: Vec<PathBuf>,
    /// The directory holding the call's tool output, read only within its
    /// [`TOOL_OUTPUT_ROOT`](crate::context::TOOL_OUTPUT_ROOT) subtree, and
    /// only where that subtree is not a link to somewhere else.
    pub tool_output: Option<PathBuf>,
    /// Places read only through a root at or beneath them, never through a
    /// broader one that contains them: the gateway's data root and the
    /// operator's stores of keys and credentials.
    pub private: Vec<PathBuf>,
}

impl ImageReach {
    /// Each root as an absolute configured spelling, beside the place it
    /// names with every link in it resolved. A root that goes up with `..`
    /// is spelled only as the place it resolves to, since below a link `..`
    /// leads somewhere other than its spelling. A root that cannot be
    /// resolved, being missing or unsearchable, keeps its configured
    /// spelling for both where that spelling has no `..` in it, and is
    /// dropped otherwise, as is a root with no absolute spelling, such as
    /// an empty one. The tool-output root is resolved through its base
    /// directory alone, so a link put in its place reaches nothing.
    fn roots(&self) -> Vec<(PathBuf, PathBuf)> {
        let resolved = |root: &Path| match root.canonicalize() {
            Ok(canonical) if goes_up(root) => Some((canonical.clone(), canonical)),
            Ok(canonical) => Some((
                absolute_normal(root).unwrap_or_else(|| canonical.clone()),
                canonical,
            )),
            Err(_) if goes_up(root) => None,
            Err(_) => absolute_normal(root).map(|spelled| (spelled.clone(), spelled)),
        };
        let tool_output =
            self.tool_output
                .as_deref()
                .and_then(resolved)
                .map(|(spelled, canonical)| {
                    (
                        spelled.join(crate::context::TOOL_OUTPUT_ROOT),
                        canonical.join(crate::context::TOOL_OUTPUT_ROOT),
                    )
                });
        std::iter::once(&self.working_directory)
            .chain(&self.readable)
            .filter_map(|root| resolved(root))
            .chain(tool_output)
            .collect()
    }

    /// The path `path` names beneath the resolved root that holds it, with
    /// nothing below that root resolved: the file is then opened without
    /// following a link, so a link anywhere below the root is refused
    /// rather than followed. A path that goes up with `..` is refused,
    /// since below a link `..` leads somewhere other than its spelling.
    fn resolve(&self, path: &str) -> Result<PathBuf, &'static str> {
        let path = Path::new(path);
        if goes_up(path) {
            return Err("its path goes up a directory with `..`");
        }
        let joined = if path.is_absolute() {
            path.to_owned()
        } else {
            self.working_directory
                .canonicalize()
                .unwrap_or_else(|_| self.working_directory.clone())
                .join(path)
        };
        let named = absolute_normal(&joined).ok_or("no file is there to read")?;
        let private: Vec<PathBuf> = self
            .private
            .iter()
            .flat_map(|place| {
                [
                    absolute_normal(place).unwrap_or_else(|| place.clone()),
                    place.canonicalize().unwrap_or_else(|_| place.clone()),
                ]
            })
            .collect();
        let mut within = false;
        for (root, canonical) in self.roots() {
            let below = named
                .strip_prefix(&root)
                .or_else(|_| named.strip_prefix(&canonical));
            let Ok(below) = below else {
                continue;
            };
            within = true;
            let resolved = canonical.join(below);
            let spelled = root.join(below);
            if !private.iter().any(|place| {
                (resolved.starts_with(place) && !canonical.starts_with(place))
                    || (spelled.starts_with(place) && !root.starts_with(place))
            }) {
                return Ok(resolved);
            }
        }
        Err(if within {
            "it lies in a private place the call was not granted"
        } else {
            "it lies outside the call's working directory, tool output and granted paths"
        })
    }

    /// Give `image` its bytes from its file, where the file still lies in
    /// this reach, is reached without a symbolic link and is still an image
    /// of at most [`MOST_RESULT_IMAGE_BYTES`]. Answers whether it could.
    pub fn load(&self, image: &mut ToolResultImage) -> bool {
        let Ok(resolved) = self.resolve(&image.path) else {
            return false;
        };
        let Ok(bytes) = read_image(&resolved, None) else {
            return false;
        };
        let Some(kind) = sniff_image(&bytes) else {
            return false;
        };
        image.media_type = kind.media_type.into();
        (image.width, image.height) = kind.dimensions.unzip();
        image.data = Some(BASE64.encode(bytes));
        true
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
/// `not_attached`. Their bytes are read again, through the reach of the
/// turn that carries them ([`ImageReach::load`]).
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

/// The bytes of the image file at `path`, or its first `limit` bytes. Every
/// component of the path is opened without following a link, the file
/// without waiting on a writer, and it is refused when it is not a regular
/// file or is larger than an image may be.
fn read_image(path: &Path, limit: Option<u64>) -> Result<Vec<u8>, &'static str> {
    let file = open_without_links(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => "no file is there to read",
        _ => "it could not be opened",
    })?;
    let metadata = file.metadata().map_err(|_| "it could not be read")?;
    if !metadata.is_file() {
        return Err("it is not a file");
    }
    if metadata.len() > MOST_RESULT_IMAGE_BYTES {
        return Err("it is larger than 5 MiB");
    }
    let mut bytes = Vec::new();
    file.take(limit.unwrap_or(MOST_RESULT_IMAGE_BYTES + 1))
        .read_to_end(&mut bytes)
        .map_err(|_| "it could not be read")?;
    if bytes.len() as u64 > MOST_RESULT_IMAGE_BYTES {
        return Err("it is larger than 5 MiB");
    }
    Ok(bytes)
}

/// Whether `path` goes up a directory with `..`.
fn goes_up(path: &Path) -> bool {
    path.components()
        .any(|component| component == std::path::Component::ParentDir)
}

/// `path` made absolute against the process's directory, with each `.`
/// dropped and each `..` taking back the name before it, judged on the
/// names alone; `None` where a `..` climbs above the root.
fn absolute_normal(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut normal = PathBuf::new();
    for component in std::path::absolute(path).ok()?.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normal.pop() || normal.as_os_str().is_empty() {
                    return None;
                }
            }
            other => normal.push(other),
        }
    }
    Some(normal)
}

/// The file at the absolute `path`, opened from the root one component at a
/// time, none of them followed where it is a link.
#[cfg(unix)]
fn open_without_links(path: &Path) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    fn open_at(
        dir: &std::fs::File,
        name: &std::ffi::OsStr,
        flags: i32,
    ) -> std::io::Result<std::fs::File> {
        let name = CString::new(name.as_bytes()).map_err(std::io::Error::other)?;
        // SAFETY: the directory descriptor and NUL-terminated name remain valid
        // throughout the call. A successful open returns a newly owned descriptor.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: fd is a successful openat result, owned exclusively here.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err(std::io::Error::other("the path is not absolute"));
    }
    let names = components
        .map(|component| match component {
            Component::Normal(name) => Ok(name),
            _ => Err(std::io::Error::other("the path is not plain")),
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    let Some((file, directories)) = names.split_last() else {
        return Err(std::io::Error::other("the path names no file"));
    };
    let mut dir = std::fs::File::open("/")?;
    for name in directories {
        dir = open_at(&dir, name, libc::O_DIRECTORY)?;
    }
    open_at(&dir, file, libc::O_NONBLOCK)
}

#[cfg(not(unix))]
fn open_without_links(path: &Path) -> std::io::Result<std::fs::File> {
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
            tool_output: None,
            private: Vec::new(),
        }
    }

    /// An image a tool saved is named by its absolute path, kind and size,
    /// and its bytes are read only when it is carried.
    #[test]
    fn a_saved_image_is_taken_by_path_and_loaded_later() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.png"), png(640, 480)).unwrap();
        let mut result = json!({"url": "https://example.test", "images": [{"path": "shot.png"}]});

        let reach = reach(dir.path());
        let mut images = take_result_images(&mut result, &reach);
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

        assert!(reach.load(&mut images[0]));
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

    /// A link in place of the image file, or in place of a directory on its
    /// path, is not followed when its bytes are read for the model, even
    /// where the image was taken before the link was swapped in.
    #[cfg(unix)]
    #[test]
    fn a_link_swapped_in_on_an_image_path_is_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let reach = reach(dir.path());
        std::fs::create_dir(dir.path().join("shots")).unwrap();
        std::fs::write(dir.path().join("shots/shot.png"), png(1, 1)).unwrap();
        std::fs::write(elsewhere.path().join("shot.png"), png(2, 2)).unwrap();
        let mut result = json!({"images": [{"path": "shots/shot.png"}]});
        let mut images = take_result_images(&mut result, &reach);
        assert_eq!(images.len(), 1);

        std::fs::rename(dir.path().join("shots"), dir.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), dir.path().join("shots")).unwrap();
        assert!(!reach.load(&mut images[0]));
        assert_eq!(images[0].data, None);

        std::fs::remove_file(dir.path().join("shots")).unwrap();
        std::fs::create_dir(dir.path().join("shots")).unwrap();
        std::os::unix::fs::symlink(
            elsewhere.path().join("shot.png"),
            dir.path().join("shots/shot.png"),
        )
        .unwrap();
        assert!(!reach.load(&mut images[0]));
        assert_eq!(images[0].data, None);

        // Nor is a link to another image inside the working directory.
        std::fs::remove_file(dir.path().join("shots/shot.png")).unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("moved/shot.png"),
            dir.path().join("shots/shot.png"),
        )
        .unwrap();
        assert!(!reach.load(&mut images[0]));
        std::fs::remove_file(dir.path().join("shots/shot.png")).unwrap();
        std::fs::remove_dir(dir.path().join("shots")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("moved"), dir.path().join("shots")).unwrap();
        assert!(!reach.load(&mut images[0]));
        assert_eq!(images[0].data, None);
    }

    /// A path that goes up with `..` is refused, and one through a link
    /// inside the working directory is not followed.
    #[cfg(unix)]
    #[test]
    fn a_relative_path_is_judged_by_where_it_leads() {
        let parent = tempfile::tempdir().unwrap();
        let workspace = parent.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(parent.path().join("shot.png"), png(1, 1)).unwrap();
        std::os::unix::fs::symlink(parent.path(), workspace.join("up")).unwrap();
        std::fs::create_dir(workspace.join("shots")).unwrap();
        std::fs::write(workspace.join("shot.png"), png(1, 1)).unwrap();
        std::os::unix::fs::symlink(workspace.join("shots"), parent.path().join("linked")).unwrap();
        std::os::unix::fs::symlink(parent.path().join("linked"), workspace.join("linked")).unwrap();
        let mut result = json!({"images": [
            {"path": "../shot.png"},
            {"path": "up/shot.png"},
            {"path": "linked/../shot.png"},
        ]});

        assert!(take_result_images(&mut result, &reach(&workspace)).is_empty());
        assert_eq!(
            result["images"][0]["not_attached"],
            "its path goes up a directory with `..`"
        );
        assert_eq!(
            result["images"][1]["not_attached"],
            "it could not be opened"
        );
        assert_eq!(
            result["images"][2]["not_attached"],
            "its path goes up a directory with `..`"
        );
    }

    /// A working directory configured relative to the process is read
    /// through, whatever its spelling climbs through on the way.
    #[test]
    fn a_relative_working_directory_reaches_its_images() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.png"), png(1, 1)).unwrap();
        let here = std::path::absolute(".").unwrap();
        let mut relative = PathBuf::new();
        for _ in here.components().skip(1) {
            relative.push("..");
        }
        relative.push(dir.path().strip_prefix("/").unwrap());
        let mut result = json!({"images": [{"path": "shot.png"}]});

        assert_eq!(
            take_result_images(&mut result, &reach(&relative)).len(),
            1,
            "{result}"
        );
    }

    /// A file under a granted location that is no longer there is reported
    /// as missing, not as lying outside the call's grants.
    #[test]
    fn a_missing_granted_location_reports_the_missing_file() {
        let workspace = tempfile::tempdir().unwrap();
        let granted = tempfile::tempdir().unwrap();
        let gone = granted.path().join("gone");
        let mut reach = reach(workspace.path());
        reach.readable.push(gone.clone());
        let mut result = json!({"images": [{"path": gone.join("shot.png").to_string_lossy()}]});

        assert!(take_result_images(&mut result, &reach).is_empty());
        assert_eq!(
            result["images"][0]["not_attached"],
            "no file is there to read"
        );
    }

    /// A screenshot saved in tool output beneath a broad workspace is read
    /// through the tool-output root, even when the private data root that
    /// holds it is a link to somewhere else.
    #[cfg(unix)]
    #[test]
    fn tool_output_in_a_linked_private_place_is_read_through_its_own_root() {
        let home = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let data = home.path().join("swage-data");
        std::os::unix::fs::symlink(store.path(), &data).unwrap();
        let output = store.path().join(crate::context::TOOL_OUTPUT_ROOT);
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(output.join("shot.png"), png(1, 1)).unwrap();
        let mut reach = reach(home.path());
        reach.private.push(data.clone());
        reach.tool_output = Some(data.clone());
        let named = data.join(crate::context::TOOL_OUTPUT_ROOT).join("shot.png");
        let mut result = json!({"images": [{"path": named.to_string_lossy()}]});

        let mut images = take_result_images(&mut result, &reach);
        assert_eq!(images.len(), 1, "{result}");
        assert!(reach.load(&mut images[0]), "{}", images[0].path);
    }

    /// A root with no absolute spelling, or one that goes up with `..` and
    /// cannot be resolved, reaches nothing: neither stands in for the place
    /// its names would lead to.
    #[test]
    fn a_root_that_cannot_be_placed_reaches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let images = dir.path().join("images");
        std::fs::create_dir(&images).unwrap();
        std::fs::write(images.join("shot.png"), png(1, 1)).unwrap();
        let named = images.join("shot.png").to_string_lossy().into_owned();
        let empty = reach(Path::new(""));
        let mut through_missing = reach(&dir.path().join("elsewhere"));
        through_missing
            .readable
            .push(dir.path().join("missing/../images"));

        for reach in [empty, through_missing] {
            let mut result = json!({"images": [{"path": named}]});
            assert!(
                take_result_images(&mut result, &reach).is_empty(),
                "{reach:?}"
            );
            assert_eq!(
                result["images"][0]["not_attached"],
                "it lies outside the call's working directory, tool output and granted paths"
            );
        }
    }

    /// A root spelled through a link and `..` is the place it resolves to:
    /// an absolute path naming the place its spelling flattens to is not
    /// read through it.
    #[cfg(unix)]
    #[test]
    fn a_root_spelled_up_through_a_link_is_the_place_it_resolves_to() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let other = dir.path().join("other");
        std::fs::create_dir_all(base.join("work")).unwrap();
        std::fs::create_dir_all(other.join("sub")).unwrap();
        std::fs::create_dir_all(other.join("work")).unwrap();
        std::os::unix::fs::symlink(other.join("sub"), base.join("link")).unwrap();
        std::fs::write(other.join("work/shot.png"), png(1, 1)).unwrap();
        let reach = reach(&base.join("link/../work"));
        let flattened = base.join("work/shot.png").to_string_lossy().into_owned();
        let mut result = json!({"images": [{"path": flattened}, {"path": "shot.png"}]});

        let images = take_result_images(&mut result, &reach);
        assert_eq!(images.len(), 1, "{result}");
        assert!(result["images"][0]["not_attached"].is_string(), "{result}");
        assert_eq!(
            Path::new(&images[0].path),
            other.join("work/shot.png").canonicalize().unwrap()
        );
    }

    /// A granted root beneath a private place opens only what lies beneath
    /// where it now resolves: replaced by a link to somewhere above the
    /// private place, it opens nothing else in that place.
    #[cfg(unix)]
    #[test]
    fn a_grant_relinked_above_a_private_place_opens_nothing_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::write(private.join("secret.png"), png(1, 1)).unwrap();
        std::os::unix::fs::symlink(dir.path(), private.join("attached")).unwrap();
        let mut reach = reach(&dir.path().join("elsewhere"));
        reach.readable.push(private.join("attached"));
        reach.private.push(private.clone());
        let named = private.join("secret.png").to_string_lossy().into_owned();
        let mut result = json!({"images": [{"path": named}]});

        assert!(
            take_result_images(&mut result, &reach).is_empty(),
            "{result}"
        );
        assert_eq!(
            result["images"][0]["not_attached"],
            "it lies in a private place the call was not granted"
        );
    }

    /// The opener refuses a link at the file and at any directory on its
    /// path, whatever the link points at.
    #[cfg(unix)]
    #[test]
    fn the_opener_follows_no_link_on_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("shots")).unwrap();
        std::fs::write(root.join("shots/shot.png"), png(1, 1)).unwrap();
        std::os::unix::fs::symlink(root.join("shots/shot.png"), root.join("shots/link.png"))
            .unwrap();
        std::os::unix::fs::symlink(root.join("shots"), root.join("linked")).unwrap();

        assert!(open_without_links(&root.join("shots/shot.png")).is_ok());
        assert!(open_without_links(&root.join("shots/link.png")).is_err());
        assert!(open_without_links(&root.join("linked/shot.png")).is_err());
    }

    /// A tool-output directory replaced by a link opens nothing: the subtree
    /// is reached through its base directory, never through the link.
    #[cfg(unix)]
    #[test]
    fn a_linked_tool_output_directory_reaches_nothing() {
        let workspace = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("shot.png"), png(1, 1)).unwrap();
        let output = base.path().join(crate::context::TOOL_OUTPUT_ROOT);
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &output).unwrap();
        let mut reach = reach(workspace.path());
        reach.tool_output = Some(base.path().to_owned());
        let named = output.join("shot.png");
        let mut result = json!({"images": [{"path": named.to_string_lossy()}]});

        assert!(take_result_images(&mut result, &reach).is_empty());

        std::fs::remove_file(&output).unwrap();
        std::fs::create_dir(&output).unwrap();
        std::fs::write(output.join("shot.png"), png(1, 1)).unwrap();
        let mut result = json!({"images": [{"path": named.to_string_lossy()}]});
        assert_eq!(take_result_images(&mut result, &reach).len(), 1);
    }

    /// An image whose file was replaced since it was taken is carried with
    /// the size of the file it now reads.
    #[test]
    fn a_reloaded_image_takes_the_size_of_its_current_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.png"), png(4, 4)).unwrap();
        let reach = reach(dir.path());
        let mut result = json!({"images": [{"path": "shot.png"}]});
        let mut images = take_result_images(&mut result, &reach);

        std::fs::write(dir.path().join("shot.png"), png(800, 600)).unwrap();
        assert!(reach.load(&mut images[0]));
        assert_eq!((images[0].width, images[0].height), (Some(800), Some(600)));
    }

    /// An image in a private place is read only through a root at or
    /// beneath that place, never through a workspace that contains it, at
    /// the call and when the image is carried again.
    #[test]
    fn an_image_in_a_private_place_needs_its_own_grant() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("data");
        std::fs::create_dir(&private).unwrap();
        std::fs::write(private.join("shot.png"), png(1, 1)).unwrap();
        let mut reach = reach(dir.path());
        reach.private.push(private.clone());
        let mut result = json!({"images": [{"path": "data/shot.png"}]});

        assert!(take_result_images(&mut result, &reach).is_empty());
        assert_eq!(
            result["images"][0]["not_attached"],
            "it lies in a private place the call was not granted"
        );

        let mut granted = reach.clone();
        granted.readable.push(private.clone());
        let mut result = json!({"images": [{"path": "data/shot.png"}]});
        let mut images = take_result_images(&mut result, &granted);
        assert_eq!(images.len(), 1);
        assert!(!reach.load(&mut images[0]));
        assert!(granted.load(&mut images[0]));
    }

    /// A named pipe in place of an image is refused without waiting for a
    /// writer.
    #[cfg(unix)]
    #[test]
    fn a_named_pipe_is_refused_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("shot.png");
        let name = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: the NUL-terminated name is valid for the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let mut result = json!({"images": [{"path": "shot.png"}]});

        assert!(take_result_images(&mut result, &reach(dir.path())).is_empty());
        assert_eq!(result["images"][0]["not_attached"], "it is not a file");
    }
}
