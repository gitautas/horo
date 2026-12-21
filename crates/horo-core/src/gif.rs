//! Free GIF search & trending client powered by the KLIPY API (`api.klipy.com`).
//!
//! KLIPY provides a free API key for open-source desktop apps (`partner.klipy.com`).
//! The key can be supplied in horo Settings (`klipyApiKey`), at runtime via
//! `HORO_KLIPY_KEY`, or baked in at build time via `HORO_KLIPY_KEY`.

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

const KLIPY_BASE: &str = "https://api.klipy.com/api/v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GifResult {
    pub id: String,
    pub title: String,
    /// Full GIF URL on KLIPY's CDN, sent directly without uploading to the homeserver.
    pub url: String,
    /// Smaller preview URL (GIF/WebP/PNG) for the picker grid.
    pub preview_url: String,
    pub width: u32,
    pub height: u32,
}

/// Resolve the KLIPY API key from user settings, runtime env, or compile-time env.
pub fn resolve_api_key(configured: &str) -> Option<String> {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        return Some(trimmed.to_owned());
    }
    if let Ok(env_key) = std::env::var("HORO_KLIPY_KEY") {
        let k = env_key.trim();
        if !k.is_empty() {
            return Some(k.to_owned());
        }
    }
    if let Some(baked) = option_env!("HORO_KLIPY_KEY") {
        let k = baked.trim();
        if !k.is_empty() {
            return Some(k.to_owned());
        }
    }
    None
}

/// Fetch trending GIFs from KLIPY.
pub async fn trending(api_key: &str, limit: u32) -> Result<Vec<GifResult>> {
    let url = format!("{KLIPY_BASE}/{api_key}/gifs/trending?per_page={limit}");
    fetch(&url).await
}

/// Search GIFs on KLIPY by keyword.
pub async fn search(api_key: &str, query: &str, limit: u32) -> Result<Vec<GifResult>> {
    let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    let url = format!("{KLIPY_BASE}/{api_key}/gifs/search?q={encoded}&per_page={limit}");
    fetch(&url).await
}

/// If `body` is a standalone `https://` direct `.gif` URL (such as a KLIPY CDN
/// link), return the trimmed URL so the timeline can render it inline without
/// duplicating the raw link or uploading bytes to the Matrix homeserver.
pub fn standalone_gif_url(body: &str) -> Option<&str> {
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return None;
    }
    if !parsed.path().to_ascii_lowercase().ends_with(".gif") {
        return None;
    }
    Some(trimmed)
}

/// Whether a GIF may load without the reader asking: only from KLIPY. Any
/// other host could be the sender's own server, logging who reads the room.
pub fn is_klipy_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else { return false };
    let Some(host) = parsed.domain() else { return false };
    parsed.scheme() == "https" && (host == "klipy.com" || host.ends_with(".klipy.com"))
}

async fn fetch(url: &str) -> Result<Vec<GifResult>> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .user_agent("horo/gif-picker")
        .build()
        .map_err(|e| Error::Other(e.to_string()))?;
    let resp = client.get(url).send().await.map_err(|e| Error::Other(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(Error::Other(format!("KLIPY returned HTTP {}", resp.status())));
    }
    let body = resp.text().await.map_err(|e| Error::Other(e.to_string()))?;
    parse_response(&body)
}

/// Parse KLIPY JSON responses. Supports both `{ "data": { "data": [...] } }`
/// (KLIPY v1) and `{ "results": [...] }` (Tenor-compatible shape).
pub fn parse_response(json: &str) -> Result<Vec<GifResult>> {
    let root: serde_json::Value = serde_json::from_str(json).map_err(|e| Error::Other(e.to_string()))?;
    let items = root
        .pointer("/data/data")
        .and_then(|v| v.as_array())
        .or_else(|| root.get("results").and_then(|v| v.as_array()))
        .or_else(|| root.get("data").and_then(|v| v.as_array()));
    let Some(items) = items else {
        return Ok(Vec::new());
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let id = item
            .get("slug")
            .or_else(|| item.get("id"))
            .and_then(|v| v.as_str().map(str::to_owned).or_else(|| v.as_i64().map(|n| n.to_string())))
            .unwrap_or_default();
        let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("GIF").to_owned();

        // KLIPY v1 `file.{hd,md,sm,xs}.{gif,webp,jpg}`
        let v1_full = item
            .pointer("/file/md/gif")
            .or_else(|| item.pointer("/file/hd/gif"))
            .or_else(|| item.pointer("/file/sm/gif"));
        // Prefer small animated GIFs for previews (GPUI natively animates
        // ImageFormat::Gif, whereas WebP previews render as a single frame).
        let v1_prev = item
            .pointer("/file/sm/gif")
            .or_else(|| item.pointer("/file/xs/gif"))
            .or_else(|| item.pointer("/file/sm/webp"))
            .or(v1_full);

        // Tenor-compatible `media_formats.{gif,tinygif,nanogif}`
        let v2_full = item.pointer("/media_formats/gif").or_else(|| item.pointer("/media_formats/mediumgif"));
        let v2_prev = item
            .pointer("/media_formats/tinygif")
            .or_else(|| item.pointer("/media_formats/nanogif"))
            .or(v2_full);

        let full_obj = v1_full.or(v2_full);
        let prev_obj = v1_prev.or(v2_prev);

        let Some(url) = full_obj.and_then(|o| o.get("url")).and_then(|v| v.as_str()) else {
            continue;
        };
        let preview_url = prev_obj.and_then(|o| o.get("url")).and_then(|v| v.as_str()).unwrap_or(url);

        let (width, height) = extract_dims(full_obj).unwrap_or((320, 240));
        out.push(GifResult {
            id: if id.is_empty() { url.to_owned() } else { id },
            title,
            url: url.to_owned(),
            preview_url: preview_url.to_owned(),
            width,
            height,
        });
    }
    Ok(out)
}

fn extract_dims(obj: Option<&serde_json::Value>) -> Option<(u32, u32)> {
    let o = obj?;
    if let (Some(w), Some(h)) = (o.get("width").and_then(|v| v.as_u64()), o.get("height").and_then(|v| v.as_u64())) {
        return Some((w as u32, h as u32));
    }
    if let Some(arr) = o.get("dims").and_then(|v| v.as_array())
        && arr.len() >= 2
    {
        return Some((arr[0].as_u64()? as u32, arr[1].as_u64()? as u32));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{is_klipy_url, parse_response, standalone_gif_url};

    #[test]
    fn only_klipy_hosts_load_by_themselves() {
        assert!(is_klipy_url("https://static.klipy.com/cat/md.gif"));
        assert!(is_klipy_url("https://KLIPY.com/md.gif"));
        for url in [
            "http://static.klipy.com/md.gif",
            "https://evilklipy.com/md.gif",
            "https://static.klipy.com.evil.example/md.gif",
            "https://static.klipy.com@evil.example/md.gif",
            "https://evil.example/static.klipy.com/md.gif",
            "https://203.0.113.7/md.gif",
        ] {
            assert!(!is_klipy_url(url), "{url}");
        }
    }

    #[test]
    fn detects_standalone_gif_urls() {
        assert_eq!(
            standalone_gif_url("https://static.klipy.com/cat/md.gif"),
            Some("https://static.klipy.com/cat/md.gif")
        );
        assert_eq!(
            standalone_gif_url("  https://media.klipy.com/wave.GIF?v=1  "),
            Some("https://media.klipy.com/wave.GIF?v=1")
        );
        assert_eq!(standalone_gif_url("http://static.klipy.com/md.gif"), None);
        assert_eq!(standalone_gif_url("check this out https://static.klipy.com/md.gif"), None);
        assert_eq!(standalone_gif_url("https://static.klipy.com/photo.png"), None);
    }

    #[test]
    fn parses_klipy_v1_and_tenor_compat_shapes() {
        let v1 = r#"{
            "result": true,
            "data": {
                "data": [{
                    "id": 42,
                    "slug": "cat-dance",
                    "title": "Cat Dance",
                    "file": {
                        "md": { "gif": { "url": "https://static.klipy.com/md.gif", "width": 480, "height": 360 } },
                        "sm": { "gif": { "url": "https://static.klipy.com/sm.gif", "width": 240, "height": 180 }, "webp": { "url": "https://static.klipy.com/sm.webp", "width": 240, "height": 180 } }
                    }
                }]
            }
        }"#;
        let res = parse_response(v1).unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].id, "cat-dance");
        assert_eq!(res[0].url, "https://static.klipy.com/md.gif");
        assert_eq!(res[0].preview_url, "https://static.klipy.com/sm.gif");
        assert_eq!((res[0].width, res[0].height), (480, 360));

        let v2 = r#"{
            "results": [{
                "id": "abc",
                "title": "Wave",
                "media_formats": {
                    "gif": { "url": "https://media.klipy.com/wave.gif", "dims": [400, 300] },
                    "tinygif": { "url": "https://media.klipy.com/wave_tiny.gif", "dims": [200, 150] }
                }
            }]
        }"#;
        let res2 = parse_response(v2).unwrap();
        assert_eq!(res2.len(), 1);
        assert_eq!(res2[0].preview_url, "https://media.klipy.com/wave_tiny.gif");
        assert_eq!((res2[0].width, res2[0].height), (400, 300));
    }
}
