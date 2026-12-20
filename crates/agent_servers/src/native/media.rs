use agent_client_protocol::v2::schema as acp;
use base64::Engine as _;
use image::AnimationDecoder as _;
use serde_json::Value;
use std::{fmt, io::Cursor};

#[derive(Default)]
pub(super) struct Blocks(pub Vec<acp::ContentBlock>);

impl fmt::Debug for Blocks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Blocks")
            .field("count", &self.0.len())
            .finish()
    }
}

// The transport bounds a single frame. Thousands of separate history
// items could still expand to gigabytes of textures on the UI thread.
#[derive(Default)]
pub(super) struct Budget {
    bytes: usize,
    pixels: u64,
}

impl Budget {
    fn raster(&mut self, encoded: &str, declared: Option<&str>) -> Option<acp::ContentBlock> {
        if encoded.is_empty() || encoded.len() > 16 * 1024 * 1024 {
            return None;
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()?;
        let size = self.bytes.checked_add(bytes.len())?;
        if size > 48 * 1024 * 1024 {
            return None;
        }
        let format = image::guess_format(&bytes).ok()?;
        let mime = match format {
            image::ImageFormat::Png => "image/png",
            image::ImageFormat::Jpeg => "image/jpeg",
            image::ImageFormat::Gif => "image/gif",
            image::ImageFormat::WebP => "image/webp",
            _ => return None,
        };
        if declared.is_some_and(|name| !name.eq_ignore_ascii_case(mime)) {
            return None;
        }
        let (width, height) = image::ImageReader::with_format(Cursor::new(&bytes), format)
            .into_dimensions()
            .ok()?;
        let pixels = u64::from(width) * u64::from(height);
        if width > 16384
            || height > 16384
            || pixels == 0
            || pixels > 32_000_000
            || self.pixels + pixels > 80_000_000
        {
            return None;
        }
        // GPUI caches every animation frame. Count the decoded canvas for
        // each frame on the worker before giving the original bytes to GPUI.
        let frames = match format {
            image::ImageFormat::Gif => Some(
                image::codecs::gif::GifDecoder::new(Cursor::new(&bytes))
                    .ok()?
                    .into_frames(),
            ),
            image::ImageFormat::WebP => {
                let decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(&bytes)).ok()?;
                decoder.has_animation().then(|| decoder.into_frames())
            }
            _ => None,
        };
        let mut decoded_pixels = pixels;
        if let Some(frames) = frames {
            decoded_pixels = 0;
            for (index, frame) in frames.enumerate() {
                decoded_pixels += pixels;
                if index >= 256
                    || decoded_pixels > 32_000_000
                    || self.pixels + decoded_pixels > 80_000_000
                {
                    return None;
                }
                frame.ok()?;
            }
            if decoded_pixels == 0 {
                return None;
            }
        }
        self.bytes = size;
        self.pixels += decoded_pixels;
        Some(acp::ContentBlock::Image(acp::ImageContent::new(
            encoded, mime,
        )))
    }

    fn image(&mut self, block: &Value) -> acp::ContentBlock {
        // A URL or a local path in a saved transcript is not authorization
        // to fetch the current resource or read the local filesystem.
        let inline = block["url"].as_str().or_else(|| block["imageUrl"].as_str());
        let encoded = block["data"].as_str().or_else(|| block["result"].as_str());
        let (data, mime) =
            if let Some(url) = inline.or(encoded.filter(|value| value.starts_with("data:"))) {
                let Some((media, body)) = url
                    .strip_prefix("data:")
                    .and_then(|value| value.split_once(";base64,"))
                else {
                    return ui::t("The runtime did not include this image.").into();
                };
                (body, Some(media))
            } else if let Some(data) = encoded {
                (data, block["mimeType"].as_str())
            } else {
                return ui::t("The runtime did not include this image.").into();
            };
        self.raster(data, mime)
            .unwrap_or_else(|| ui::t("This image is invalid or exceeds the preview limit.").into())
    }

    pub fn blocks(&mut self, values: &[Value]) -> Blocks {
        Blocks(
            values
                .iter()
                .map(|block| match block["type"].as_str() {
                    Some(
                        "image" | "inputImage" | "imageGeneration" | "unavailableImage"
                        | "localImage",
                    ) => self.image(block),
                    Some("text" | "inputText") => block["text"].as_str().unwrap_or_default().into(),
                    Some("skill" | "mention") => block["name"].as_str().unwrap_or_default().into(),
                    _ => ui::t("The runtime did not include this attachment.").into(),
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    #[test]
    fn animated_images_charge_all_frames_to_the_history_budget() {
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
            for _ in 0..3 {
                encoder
                    .encode_frame(image::Frame::new(image::RgbaImage::new(2, 2)))
                    .expect("test frame");
            }
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let mut budget = Budget::default();
        assert!(budget.raster(&encoded, Some("image/gif")).is_some());
        assert_eq!(budget.pixels, 12);
        budget.pixels = 79_999_990;
        assert!(budget.raster(&encoded, Some("image/gif")).is_none());
    }

    #[test]
    fn only_bounded_inline_images_are_renderable() {
        let mut budget = Budget::default();
        let inline = format!("data:image/png;base64,{PNG}");
        let blocks = budget.blocks(&[
            json!({"type":"image","url":inline}),
            json!({"type":"inputImage","imageUrl":inline}),
            json!({"type":"imageGeneration","result":PNG}),
            json!({"type":"image","data":PNG,"mimeType":"image/jpeg"}),
            json!({"type":"image","url":"https://example.invalid/private"}),
            json!({"type":"localImage","path":"/private"}),
            json!({"type":"image","url":"data:image/svg+xml;base64,AAAA"}),
            json!({"type":"image","fileId":"private"}),
            json!({"type":"image","url":"data:image/png;base64,AAAA"}),
        ]);
        assert_eq!(blocks.0.len(), 9);
        assert!(
            blocks
                .0
                .iter()
                .take(3)
                .all(|value| matches!(value, acp::ContentBlock::Image(_)))
        );
        assert!(blocks.0.iter().skip(3).all(
            |value| matches!(value,acp::ContentBlock::Text(text) if !text.text.contains("private"))
        ));
        assert!(!format!("{blocks:?}").contains(PNG));
        budget.pixels = 80_000_000;
        assert!(budget.raster(PNG, None).is_none());
    }
}
