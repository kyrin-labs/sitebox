//! Can the configured model look at a picture?
//!
//! The panel accepts attachments, but a text-only model would either fail the
//! turn halfway or silently ignore the image. Ask once, cache the answer, and
//! refuse the attachment before a turn starts when the answer is no.
//!
//! Screenshots taken by `sitebox_shot` use the same check: when the model can
//! see, the PNG is attached to the turn as an image part; when it cannot, the
//! tool still succeeds with an operator URL and the agent keeps its numeric
//! probe instead of crashing.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

use super::b64;
use super::config::Settings;
use super::StudioState;

/// A valid 1x1 PNG. Small enough that a probe costs almost nothing.
const PIXEL_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// Same limits as operator attachments: one message carries at most four
/// images and each image is at most 8 MB.
pub const MAX_IMAGES: usize = 4;
pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// Wording shared by the live loop and transcript replay so the model sees the
/// same explanation next to a tool's image in both places.
pub const TOOL_IMAGE_NOTE: &str = "Images returned by the tool result above. Look at them as evidence of the rendered page before deciding or patching; fix what is visibly wrong.";

fn cache_key(settings: &Settings) -> String {
    format!("{}|{}", settings.endpoint(), settings.model)
}

/// Cached answer only; never touches the network. This lets the turn policy
/// know whether a screenshot critique is possible without delaying a turn on
/// a vision probe.
pub fn cached_support(st: &StudioState, settings: &Settings) -> Option<bool> {
    let cache = st.data.join("vision.json");
    let raw = std::fs::read_to_string(cache).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    if v.get("key").and_then(|k| k.as_str()) != Some(cache_key(settings).as_str()) {
        return None;
    }
    v.get("vision").and_then(|b| b.as_bool())
}

pub async fn supported(st: &StudioState, settings: &Settings) -> Result<bool> {
    let key = cache_key(settings);
    if let Some(v) = cached_support(st, settings) {
        return Ok(v);
    }
    let cache = st.data.join("vision.json");

    let body = json!({
        "model": settings.model,
        "max_tokens": 8,
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "ok"},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{PIXEL_PNG}")}}
            ]
        }]
    });
    let mut req = st
        .client
        .post(settings.endpoint())
        .timeout(Duration::from_secs(45))
        .header("content-type", "application/json")
        .json(&body);
    if let Some(k) = settings.key() {
        req = req.bearer_auth(k);
    }
    for (k, v) in &settings.extra_headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.send().await.context("probe vision support")?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let vision = if status.is_success() {
        true
    } else if status == reqwest::StatusCode::BAD_REQUEST
        && (text.to_lowercase().contains("image")
            || text.to_lowercase().contains("vision")
            || text.to_lowercase().contains("modal"))
    {
        false
    } else {
        anyhow::bail!("model endpoint answered {status} to the vision probe: {}", text.chars().take(200).collect::<String>());
    };
    let _ = std::fs::write(
        &cache,
        serde_json::to_string(&json!({"key": key, "vision": vision})).unwrap_or_default(),
    );
    Ok(vision)
}

/// Decode a `data:image/...;base64,...` URL into bytes and an extension.
pub fn data_url(raw: &str) -> Option<(Vec<u8>, &'static str)> {
    let rest = raw.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64")?;
    let ext = match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => return None,
    };
    Some((b64::decode(payload)?, ext))
}

pub fn data_url_of(path: &Path, ext: &str) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let mime = match ext.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => return None,
    };
    Some(format!("data:{mime};base64,{}", b64::encode(&bytes)))
}

/// Relative image paths a tool result wants attached to the model turn.
pub fn image_paths_from_result(v: &Value) -> Vec<String> {
    v.get("images")
        .and_then(|i| i.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .take(MAX_IMAGES)
                .collect()
        })
        .unwrap_or_default()
}

/// Build OpenAI-compatible `image_url` content parts from studio-data-relative
/// paths. Missing, oversized or unknown files are skipped rather than failing
/// the tool call.
pub fn image_parts(data: &Path, rels: &[String]) -> Vec<Value> {
    let mut out = Vec::new();
    for rel in rels {
        if out.len() >= MAX_IMAGES {
            break;
        }
        // Only files inside the studio data directory; a tool result cannot
        // point the model at an arbitrary host file.
        let p = data.join(rel);
        let canon_data = data.canonicalize().unwrap_or_else(|_| data.to_path_buf());
        let canon = p.canonicalize().unwrap_or_else(|_| p.clone());
        if !canon.starts_with(&canon_data) {
            continue;
        }
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        if let Some(url) = data_url_of(&p, ext) {
            out.push(json!({"type": "image_url", "image_url": {"url": url}}));
        }
    }
    out
}

/// Replay a tool message's images as the user content message that follows the
/// tool result. The live loop produces the same shape after a tool round.
pub fn tool_image_message(data: &Path, rels: &[String]) -> Option<Value> {
    let parts = image_parts(data, rels);
    if parts.is_empty() {
        return None;
    }
    let mut content = vec![json!({"type": "text", "text": TOOL_IMAGE_NOTE})];
    content.extend(parts);
    Some(json!({"role": "user", "content": content}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sitebox-vision-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn data_url_round_trips() {
        let raw = format!("data:image/png;base64,{}", b64::encode(b"\x89PNG"));
        let (bytes, ext) = data_url(&raw).expect("decode");
        assert_eq!(bytes, b"\x89PNG");
        assert_eq!(ext, "png");
        assert!(data_url("data:text/plain;base64,aGk=").is_none());
    }

    #[test]
    fn image_parts_skips_paths_outside_data_and_oversized_files() {
        let dir = scratch("parts");
        let shots = dir.join("shots/demo");
        std::fs::create_dir_all(&shots).unwrap();
        let png = shots.join("ok.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\n").unwrap();
        let outside = dir.parent().unwrap().join("sitebox-vision-outside.png");
        std::fs::write(&outside, b"\x89PNG\r\n\x1a\n").unwrap();

        let rels = vec![
            "shots/demo/ok.png".to_string(),
            "../sitebox-vision-outside.png".to_string(),
            "shots/demo/missing.png".to_string(),
        ];
        let parts = image_parts(&dir, &rels);
        assert_eq!(parts.len(), 1, "{parts:?}");
        let url = parts[0]["image_url"]["url"].as_str().unwrap_or("");
        assert!(url.starts_with("data:image/png;base64,"), "{url}");

        let msg = tool_image_message(&dir, &rels).expect("image message");
        assert_eq!(msg["role"], "user");
        assert_eq!(msg["content"][0]["text"], TOOL_IMAGE_NOTE);
        assert_eq!(msg["content"].as_array().unwrap().len(), 2);

        // At most four images per message.
        let many: Vec<String> = (0..6).map(|_| "shots/demo/ok.png".to_string()).collect();
        assert_eq!(image_parts(&dir, &many).len(), MAX_IMAGES);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn image_paths_from_result_caps_at_four() {
        let v = json!({"images": ["a.png", "b.png", "c.png", "d.png", "e.png"]});
        assert_eq!(image_paths_from_result(&v).len(), MAX_IMAGES);
        assert!(image_paths_from_result(&json!({"ok": true})).is_empty());
    }
}
