//! Ask a local Ollama vision model about a desktop frame.
//!
//! # Why this is shaped the way it is
//!
//! Measured on a CPU-only Ryzen 7 5825U (`docs/small-vision-models.md`):
//!
//! * **Image tokens dominate.** A 1080p frame at 768px wide costs ~10 s; the
//!   same frame at 512px costs 3.6-4.7 s; text-only is 286 ms. Roughly 25-40 ms
//!   per image token, so the downscale is the whole cost model.
//! * **Thinking is worse than useless here.** With `think: true`, `lfm3-vl:2b`
//!   spent 60 tokens reasoning and returned an **empty** answer because it hit
//!   `num_predict` before finishing. Thinking is therefore always disabled, and
//!   an empty answer is reported as a failure rather than passed on.
//! * **This is a describer, not a motor.** The same model asked for a click
//!   target returned the whole screen as the bounding box. Callers must not use
//!   these answers to drive the pointer; see the module docs of `input`.
//!
//! Local models are addressed over Ollama's `/api/chat`, which takes images as
//! bare base64 strings in `messages[].images`.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum DescribeError {
    #[error("could not reach {endpoint}: {source}")]
    Unreachable {
        endpoint: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("model '{model}' failed: HTTP {status}: {body}")]
    Http {
        model: String,
        status: u16,
        body: String,
    },
    #[error("model '{model}' returned no text (it may have spent its budget thinking)")]
    Empty { model: String },
    #[error("could not encode the frame as PNG: {0}")]
    Encode(#[from] image::ImageError),
    #[error("the selected model does not support images; pick one with the vision capability (for example lfm3-vl:2b): {0}")]
    NotVision(String),
}

/// What the model said, plus the cost data needed to judge whether it was worth it.
#[derive(Debug, Clone)]
pub struct Description {
    pub text: String,
    pub model: String,
    /// Tokens the image and prompt occupied.
    pub prompt_tokens: Option<u64>,
    /// Tokens generated.
    pub eval_tokens: Option<u64>,
    pub total: Duration,
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage<'a>>,
    stream: bool,
    think: bool,
    options: ChatOptions,
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
    images: Vec<String>,
}

#[derive(Serialize)]
struct ChatOptions {
    num_ctx: u32,
    num_predict: u32,
}

#[derive(Deserialize)]
struct ChatResponse {
    message: Option<ChatResponseMessage>,
    #[serde(default)]
    prompt_eval_count: Option<u64>,
    #[serde(default)]
    eval_count: Option<u64>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct ChatResponseMessage {
    #[serde(default)]
    content: String,
}

/// Resize a frame so its width is at most `max_width`, preserving aspect ratio.
///
/// Returns the original dimensions when it is already narrow enough, so callers
/// do not pay a resample for nothing.
pub fn downscale(image: &image::RgbaImage, max_width: u32) -> image::RgbaImage {
    let (w, h) = image.dimensions();
    if max_width == 0 || w <= max_width {
        return image.clone();
    }
    let new_h = (u64::from(h) * u64::from(max_width) / u64::from(w)).max(1) as u32;
    image::imageops::resize(
        image,
        max_width,
        new_h,
        image::imageops::FilterType::Triangle,
    )
}

fn encode_png(image: &image::RgbaImage) -> Result<String, DescribeError> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    image.write_to(&mut cursor, image::ImageFormat::Png)?;
    Ok(base64_encode(cursor.get_ref()))
}

/// Minimal standard base64 encoder (no padding-free variant, no external crate).
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Ask `model` about `image`, after downscaling to `max_width`.
///
/// Thinking is always disabled; see the module docs for why.
pub async fn describe(
    endpoint: &str,
    model: &str,
    image: &image::RgbaImage,
    prompt: &str,
    max_width: u32,
    timeout: Duration,
) -> Result<Description, DescribeError> {
    let scaled = downscale(image, max_width);
    let b64 = encode_png(&scaled)?;

    let request = ChatRequest {
        model,
        messages: vec![ChatMessage {
            role: "user",
            content: prompt,
            images: vec![b64],
        }],
        stream: false,
        // Mandatory: with thinking on, this model can burn its whole budget and
        // return nothing at all.
        think: false,
        options: ChatOptions {
            num_ctx: 16384,
            num_predict: 120,
        },
    };

    let url = format!("{}/api/chat", endpoint.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| DescribeError::Unreachable {
            endpoint: endpoint.to_string(),
            source: e,
        })?;

    let started = std::time::Instant::now();
    let response = client
        .post(&url)
        .json(&request)
        .send()
        .await
        .map_err(|e| DescribeError::Unreachable {
            endpoint: endpoint.to_string(),
            source: e,
        })?;

    let status = response.status();
    let body = response.text().await.map_err(|e| DescribeError::Unreachable {
        endpoint: endpoint.to_string(),
        source: e,
    })?;

    if !status.is_success() {
        // Ollama reports "does not support multimodal requests" as HTTP 400.
        if body.contains("multimodal") || body.contains("does not support") {
            return Err(DescribeError::NotVision(body));
        }
        return Err(DescribeError::Http {
            model: model.to_string(),
            status: status.as_u16(),
            body: body.chars().take(400).collect(),
        });
    }

    let parsed: ChatResponse = serde_json::from_str(&body).map_err(|e| DescribeError::Http {
        model: model.to_string(),
        status: status.as_u16(),
        body: format!("unparseable response ({e}): {}", body.chars().take(200).collect::<String>()),
    })?;

    if let Some(err) = parsed.error {
        return Err(DescribeError::Http {
            model: model.to_string(),
            status: status.as_u16(),
            body: err,
        });
    }

    let text = parsed
        .message
        .map(|m| m.content.trim().to_string())
        .unwrap_or_default();

    if text.is_empty() {
        return Err(DescribeError::Empty {
            model: model.to_string(),
        });
    }

    Ok(Description {
        text,
        model: model.to_string(),
        prompt_tokens: parsed.prompt_eval_count,
        eval_tokens: parsed.eval_count,
        total: started.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_values() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn downscale_preserves_aspect_and_shrinks() {
        let img = image::RgbaImage::from_pixel(1920, 1080, image::Rgba([1, 2, 3, 255]));
        let out = downscale(&img, 512);
        assert_eq!(out.width(), 512);
        assert_eq!(out.height(), 288, "1080/1920*512 = 288");
    }

    #[test]
    fn downscale_leaves_small_images_untouched() {
        let img = image::RgbaImage::from_pixel(100, 50, image::Rgba([0; 4]));
        let out = downscale(&img, 512);
        assert_eq!(out.dimensions(), (100, 50));
    }

    #[test]
    fn downscale_never_produces_zero_height() {
        // A 4000x1 strip at 10px wide would round to 0 without the floor.
        let img = image::RgbaImage::from_pixel(4000, 2, image::Rgba([0; 4]));
        let out = downscale(&img, 10);
        assert_eq!(out.width(), 10);
        assert!(out.height() >= 1, "height must not collapse to zero");
    }

    #[test]
    fn downscale_with_zero_width_is_a_no_op() {
        let img = image::RgbaImage::from_pixel(100, 100, image::Rgba([0; 4]));
        assert_eq!(downscale(&img, 0).dimensions(), (100, 100));
    }

    #[test]
    fn png_encoding_produces_a_data_uri_free_base64_blob() {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        let b64 = encode_png(&img).unwrap();
        // PNG magic is 89 50 4E 47 -> base64 starts with iVBOR
        assert!(b64.starts_with("iVBOR"), "got {}", &b64[..8.min(b64.len())]);
        assert!(!b64.contains("data:"));
    }
}
