//! Saving the images a tool's result returns.
//!
//! A result returns an image as inline data or by naming a file
//! (`swage_tool::result_images`). When the call returns, the host reads each
//! named file once, through the resolver every file tool uses, with that
//! call's own file access, and saves a copy of every image among the call's
//! tool output. The result then names each image by its copy, so the bytes
//! never enter the result's text, its record or the model's context as
//! text, and every later request reads the image the tool returned.

use std::io::Read;
use std::path::PathBuf;

use serde_json::Value;
use swage_tool::context::ToolContext;
use swage_tool::result_images::{
    MOST_RESULT_IMAGE_BYTES, ResultImage, ResultImageSource, result_image_sources_except,
    settle_result_image,
};
use tokio::io::AsyncWriteExt;

use super::workspace::{
    create_pending_tool_output_artifact, resolve_context_path, tool_output_artifact_path,
};

/// Where the call whose result is saved ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallPlace {
    /// On the gateway's own machine, where the files it names are read.
    Gateway,
    /// On a paired device, whose files the gateway does not hold.
    RemoteDevice,
}

/// Which of a result's images are being saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SavedBy {
    /// Those the tool returned, as the call returns; each is saved as
    /// `image-<n>.<ext>`.
    Call,
    /// Images introduced by a call hook. Each step has its own file names so
    /// later steps can replace an image without disturbing its audit record.
    Hook(Option<uuid::Uuid>),
    /// Inline images a model-call step introduces into a tool result.
    ModelStep,
}

/// Save each image in `result` among the call's tool output, and name it
/// there by its absolute path. A named file is read where `ctx`, the call's
/// own context, lets a file tool read it. An image that cannot be read or
/// saved is marked `not_attached` with the reason; the call still stands.
pub(crate) async fn save_result_images(
    result: &mut Value,
    ctx: &dyn ToolContext,
    place: CallPlace,
    by: SavedBy,
) {
    let call_output = tool_output_artifact_path(ctx, "image")
        .absolute
        .parent()
        .map(|directory| std::path::absolute(directory).unwrap_or(directory.to_owned()));
    let settled = |entry: &serde_json::Map<String, Value>| match by {
        SavedBy::Call => false,
        SavedBy::ModelStep => !entry.contains_key("data"),
        SavedBy::Hook(_) => {
            !entry.contains_key("data")
                && (entry.contains_key("not_attached")
                    || (entry.contains_key("media_type")
                        && entry
                            .get("path")
                            .and_then(Value::as_str)
                            .zip(call_output.as_deref())
                            .is_some_and(|(path, output)| {
                                std::path::Path::new(path).strip_prefix(output).is_ok_and(
                                    |relative| {
                                        relative.components().all(|component| {
                                            matches!(component, std::path::Component::Normal(_))
                                        })
                                    },
                                )
                            })))
        }
    };
    let stem = match by {
        SavedBy::Call => "image".to_owned(),
        SavedBy::Hook(None) => "step-image".to_owned(),
        SavedBy::Hook(Some(id)) => format!("step-image-{id}"),
        SavedBy::ModelStep => "model-step-image".to_owned(),
    };
    for (index, source) in result_image_sources_except(result, settled) {
        let bytes = match source {
            ResultImageSource::Data(decoded) => decoded.map_err(str::to_owned),
            ResultImageSource::Path(_) if place == CallPlace::RemoteDevice => {
                Err("it is a file on the device the tool ran on".to_owned())
            }
            ResultImageSource::Path(path) => read_named_image(ctx, &path).await,
        };
        let saved = match bytes.and_then(|bytes| ResultImage::check(bytes).map_err(str::to_owned)) {
            Ok(image) => save_copy(ctx, &format!("{stem}-{index}"), &image)
                .await
                .map(|path| (path, image)),
            Err(reason) => Err(reason),
        };
        match saved {
            Ok((path, image)) => settle_result_image(result, index, Ok((path, &image.kind))),
            Err(reason) => settle_result_image(result, index, Err(reason)),
        }
    }
}

/// The bytes of the file `path` names, resolved as a file tool resolves it
/// for this call. Only a regular file of at most an image's largest size is
/// read, without waiting on a writer.
async fn read_named_image(ctx: &dyn ToolContext, path: &str) -> Result<Vec<u8>, String> {
    let resolved = resolve_context_path(ctx, path)?.path;
    tokio::task::spawn_blocking(move || read_regular_file(resolved))
        .await
        .map_err(|error| error.to_string())?
}

fn read_regular_file(path: PathBuf) -> Result<Vec<u8>, String> {
    let file = open_resolved_image(&path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => "no file is there to read".to_owned(),
        _ => format!("it could not be opened: {error}"),
    })?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("it is not a file".to_owned());
    }
    if metadata.len() > MOST_RESULT_IMAGE_BYTES {
        return Err("it is larger than 5 MiB".to_owned());
    }
    let mut bytes = Vec::new();
    file.take(MOST_RESULT_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("it could not be read: {error}"))?;
    Ok(bytes)
}

#[cfg(unix)]
fn open_resolved_image(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let root = std::path::Path::new("/");
    let relative = path.strip_prefix(root).map_err(std::io::Error::other)?;
    swage_tool::result_images::open_image_beneath(root, relative)
}

#[cfg(not(unix))]
fn open_resolved_image(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

/// Save `image` among the call's tool output, answering the absolute path
/// it is saved at.
async fn save_copy(
    ctx: &dyn ToolContext,
    name: &str,
    image: &ResultImage,
) -> Result<String, String> {
    let path = tool_output_artifact_path(ctx, &format!("{name}.{}", image.extension()));
    // A write that fails, or is dropped with the turn while under way,
    // tries to remove its file, logging a removal that fails. An image
    // already saved stays in the call's tool output whether or not the
    // result naming it is then recorded, and a gateway killed mid-write
    // leaves its partial file.
    async {
        let (mut file, pending) = create_pending_tool_output_artifact(ctx, &path.absolute).await?;
        file.write_all(&image.bytes).await?;
        file.flush().await?;
        pending.commit();
        Ok::<(), std::io::Error>(())
    }
    .await
    // A copy is named absolutely whatever root the call's tool output lies
    // under: a later request reads only an absolute path.
    .map(|()| {
        std::path::absolute(&path.absolute)
            .unwrap_or(path.absolute)
            .to_string_lossy()
            .into_owned()
    })
    .map_err(|error| format!("it could not be saved: {error}"))
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use serde_json::json;
    use swage_tool::context::MockToolContext;
    use swage_tool::result_images::settled_result_images;

    use super::*;

    fn png() -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x03".to_vec();
        png.extend([0; 8]);
        png
    }

    fn context(dir: &std::path::Path) -> MockToolContext {
        let mut ctx = MockToolContext::new("agent", "session");
        ctx.working_directory = dir.to_owned();
        ctx.call_id = Some("call-1".into());
        ctx
    }

    /// An image held in memory and one the tool names in its working
    /// directory are each saved among the call's tool output and named by
    /// the copy's absolute path; a named file that is not an image is not
    /// copied, and its entry says why.
    #[tokio::test]
    async fn each_image_is_saved_and_named_by_its_copy() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        std::fs::write(dir.path().join("shot.png"), png()).unwrap();
        std::fs::write(dir.path().join("notes.txt"), "plain text").unwrap();
        let mut result = json!({
            "answer": "drawn",
            "images": [
                {"data": base64::engine::general_purpose::STANDARD.encode(png()), "media_type": "image/png"},
                {"path": "shot.png"},
                {"path": "notes.txt"},
            ],
        });

        save_result_images(&mut result, &ctx, CallPlace::Gateway, SavedBy::Call).await;

        let output = dir.path().join(".swage/tool-output/adhoc/call-1");
        for (index, entry) in result["images"].as_array().unwrap()[..2].iter().enumerate() {
            let copy = output.join(format!("image-{index}.png"));
            assert_eq!(entry["path"], copy.to_string_lossy().as_ref());
            assert!(entry.get("data").is_none());
            assert_eq!(std::fs::read(&copy).unwrap(), png());
        }
        assert_eq!(
            result["images"][2]["not_attached"],
            "it is not a PNG, JPEG, GIF or WebP image"
        );
        let images = settled_result_images(&mut result);
        assert_eq!(images.len(), 2);
        assert_eq!((images[1].width, images[1].height), (Some(2), Some(3)));
    }

    /// A file named by a tool that ran on a paired device is not looked for
    /// on the gateway's disk, where a file of the same name may be another;
    /// an image it returns as data is still saved.
    #[tokio::test]
    async fn a_device_call_names_no_file_the_gateway_reads() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        std::fs::write(dir.path().join("shot.png"), png()).unwrap();
        let mut result = json!({"images": [
            {"path": "shot.png"},
            {"data": base64::engine::general_purpose::STANDARD.encode(png())},
        ]});

        save_result_images(&mut result, &ctx, CallPlace::RemoteDevice, SavedBy::Call).await;

        assert_eq!(
            result["images"][0]["not_attached"],
            "it is a file on the device the tool ran on"
        );
        assert!(
            result["images"][1]["path"]
                .as_str()
                .is_some_and(|path| path.ends_with("image-1.png"))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_checked_image_cannot_be_redirected_by_a_replaced_directory() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let screenshots = workspace.join("screenshots");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&screenshots).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(screenshots.join("shot.png"), png()).unwrap();
        std::fs::write(outside.join("shot.png"), png()).unwrap();
        let ctx = context(&workspace);
        let resolved = resolve_context_path(&ctx, "screenshots/shot.png").unwrap();

        std::fs::rename(&screenshots, workspace.join("previous")).unwrap();
        std::os::unix::fs::symlink(outside, screenshots).unwrap();

        assert!(read_regular_file(resolved.path).is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_traversable_directory_need_not_be_listable_to_read_an_image() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let screenshots = dir.path().join("screenshots");
        std::fs::create_dir(&screenshots).unwrap();
        std::fs::write(screenshots.join("shot.png"), png()).unwrap();
        std::fs::set_permissions(&screenshots, std::fs::Permissions::from_mode(0o100)).unwrap();

        let result = read_named_image(&context(dir.path()), "screenshots/shot.png").await;
        // Restore directory listing so the test directory can be cleaned up.
        std::fs::set_permissions(&screenshots, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(result.unwrap(), png());
    }

    /// A named pipe in place of a named image is refused without waiting
    /// for a writer.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_named_pipe_is_refused_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let pipe = dir.path().join("shot.png");
        let name = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: the NUL-terminated name is valid for the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let mut result = json!({"images": [{"path": "shot.png"}]});

        save_result_images(&mut result, &ctx, CallPlace::Gateway, SavedBy::Call).await;

        assert_eq!(result["images"][0]["not_attached"], "it is not a file");
    }
}
