//! Saving the images a tool's result holds in memory.
//!
//! A result may carry an image as inline data (`swage_tool::result_images`).
//! The host saves each one among the call's tool output, where a model and a
//! person can find it again, and the result names it by that path instead,
//! so the bytes never enter the result's text, its record or the model's
//! context as text.

use serde_json::Value;
use swage_tool::context::ToolContext;
use swage_tool::result_images::{inline_result_images, settle_inline_result_image};
use tokio::io::AsyncWriteExt;

use super::workspace::{create_pending_tool_output_artifact, tool_output_artifact_path};

/// Save each inline image in `result` as `image-<n>.<ext>` among the call's
/// tool output, and name it by its path in the result. An image that cannot
/// be saved is marked `not_attached` with the reason; the call still stands.
pub(crate) async fn save_inline_result_images(result: &mut Value, ctx: &dyn ToolContext) {
    for image in inline_result_images(result) {
        let path =
            tool_output_artifact_path(ctx, &format!("image-{}.{}", image.index, image.extension));
        // A write that fails, or is dropped with the turn while under way,
        // tries to remove its file, logging a removal that fails. An image
        // already saved stays in the call's tool output whether or not the
        // result naming it is then recorded, and a gateway killed mid-write
        // leaves its partial file.
        let saved = async {
            let (mut file, pending) =
                create_pending_tool_output_artifact(ctx, &path.absolute).await?;
            file.write_all(&image.bytes).await?;
            file.flush().await?;
            pending.commit();
            Ok::<(), std::io::Error>(())
        }
        .await
        .map(|()| path.reported)
        .map_err(|error| error.to_string());
        settle_inline_result_image(result, image.index, saved, image.media_type);
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use serde_json::json;
    use swage_tool::context::MockToolContext;
    use swage_tool::result_images::{ImageReach, take_result_images};

    use super::*;

    /// An image held in memory is saved among the call's tool output and
    /// named by that path, from which it is then taken like any saved image.
    #[tokio::test]
    async fn an_inline_image_is_saved_and_named_by_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().to_owned();
        ctx.call_id = Some("call-1".into());
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x03".to_vec();
        png.extend([0; 8]);
        let mut result = json!({
            "answer": "drawn",
            "images": [{"data": base64::engine::general_purpose::STANDARD.encode(&png), "media_type": "image/png"}],
        });

        save_inline_result_images(&mut result, &ctx).await;
        let path = result["images"][0]["path"]
            .as_str()
            .expect("saved")
            .to_owned();
        assert!(path.ends_with("/call-1/image-0.png"), "{path}");
        assert!(result["images"][0].get("data").is_none());
        assert_eq!(std::fs::read(dir.path().join(&path)).unwrap(), png);

        let images = take_result_images(
            &mut result,
            &ImageReach {
                working_directory: dir.path().to_owned(),
                readable: Vec::new(),
                tool_output: None,
                private: Vec::new(),
            },
        );
        assert_eq!(images.len(), 1);
        assert_eq!((images[0].width, images[0].height), (Some(2), Some(3)));
    }
}
