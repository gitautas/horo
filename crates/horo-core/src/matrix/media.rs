//! Serving `mxc://` content to the WebView.
//!
//! Avatars and image attachments are far too numerous to shuttle through IPC as
//! base64 — a busy room would push megabytes per render. Instead the app
//! registers a `horo://` URI scheme, so the frontend can write
//! `<img src="horo://media/<url-encoded mxc>?w=64&h=64">` and let the WebView
//! handle caching and lazy loading like it would for any other image.
//!
//! Requests are served from the SDK's media cache when possible, so scrolling a
//! timeline twice doesn't hit the homeserver twice.

use std::{
    collections::{HashMap, VecDeque},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use matrix_sdk::{
    Client,
    media::{MediaFormat, MediaRequestParameters, MediaThumbnailSettings},
    ruma::{
        MxcUri, UInt, api::client::media::get_content_thumbnail::v3::Method,
        events::room::MediaSource,
    },
};

use crate::error::{Error, Result};

/// Known media sources, keyed by `mxc://` URI.
///
/// In an encrypted room an attachment's bytes are ciphertext, and the keys to
/// open them live in the *event*, not in the URI. A `horo://` request carries
/// only the URI, so rebuilding a `MediaSource::Plain` from it downloads the
/// ciphertext and hands the WebView noise — which is exactly what a video that
/// refuses to play looks like.
///
/// Timeline conversion sees the real `MediaSource`, so it records it here and
/// the protocol handler looks it up. Registration always happens before the
/// WebView can request the URL, because the URL is built from the same
/// conversion.
static SOURCES: LazyLock<Mutex<SourceRegistry>> =
    LazyLock::new(|| Mutex::new(SourceRegistry::default()));

/// Enough for any plausible scrollback; old entries fall off the back. A
/// forgotten source degrades to an unencrypted fetch, the same as before.
const MAX_REMEMBERED_SOURCES: usize = 4096;

#[derive(Default)]
struct SourceRegistry {
    by_uri: HashMap<String, MediaSource>,
    order: VecDeque<String>,
}

/// Record how to fetch (and decrypt) this media, keyed by its URI.
pub fn remember_source(source: &MediaSource) {
    let uri = match source {
        MediaSource::Plain(uri) => uri.to_string(),
        MediaSource::Encrypted(file) => file.url.to_string(),
    };

    let Ok(mut registry) = SOURCES.lock() else { return };
    if registry.by_uri.insert(uri.clone(), source.clone()).is_none() {
        registry.order.push_back(uri);
        while registry.order.len() > MAX_REMEMBERED_SOURCES {
            if let Some(oldest) = registry.order.pop_front() {
                registry.by_uri.remove(&oldest);
            }
        }
    }
}

fn remembered_source(mxc: &str) -> Option<MediaSource> {
    SOURCES.lock().ok()?.by_uri.get(mxc).cloned()
}

/// Ceiling on requested thumbnail dimensions. Anything larger is served as the
/// full file instead — a client asking for a 20000px thumbnail is either
/// confused or hostile, and homeservers charge real CPU for the resize.
const MAX_THUMBNAIL_DIMENSION: u32 = 2048;

pub struct FetchedMedia {
    pub bytes: Vec<u8>,
    pub mime: String,
}

/// Requests the server has recently refused, and when it refused them.
///
/// Remote media that the homeserver can't federate fails *slowly* — a ten
/// second timeout, then `M_UNKNOWN`. Without this, every re-render of a room
/// with a few such avatars queues another ten seconds of doomed requests, and
/// they compete with the fetches that would have worked. A short memory turns
/// the second attempt into an instant failure and lets the good media through.
///
/// Keyed by URI **and size**, not by URI. A failure is not always a property of
/// the media: a size the server won't produce says nothing about a size it
/// already has cached, and keying on the URI alone means one bad request blanks
/// an avatar that was rendering perfectly well somewhere else.
static FAILURES: LazyLock<Mutex<HashMap<String, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Long enough to stop a render loop from re-asking, short enough that a
/// server which has since fetched the file gets another chance quickly.
const FAILURE_MEMORY: Duration = Duration::from_secs(60);

/// Bound on the failure map, so a long session can't grow it without limit.
const MAX_REMEMBERED_FAILURES: usize = 1024;

fn failure_key(mxc: &str, size: Option<(u32, u32)>) -> String {
    match size {
        Some((w, h)) => format!("{mxc}|{w}x{h}"),
        None => format!("{mxc}|full"),
    }
}

fn recently_failed(key: &str) -> bool {
    let Ok(failures) = FAILURES.lock() else { return false };
    failures.get(key).is_some_and(|at| at.elapsed() < FAILURE_MEMORY)
}

fn remember_failure(key: &str) {
    let Ok(mut failures) = FAILURES.lock() else { return };
    failures.retain(|_, at| at.elapsed() < FAILURE_MEMORY);
    if failures.len() < MAX_REMEMBERED_FAILURES {
        failures.insert(key.to_owned(), Instant::now());
    }
}

fn forget_failure(key: &str) {
    if let Ok(mut failures) = FAILURES.lock() {
        failures.remove(key);
    }
}

/// Fetch media by `mxc://` URI, optionally as a thumbnail of the given size.
pub async fn fetch(
    client: &Client,
    mxc: &str,
    size: Option<(u32, u32)>,
    mime_hint: Option<&str>,
) -> Result<FetchedMedia> {
    let uri = <&MxcUri>::from(mxc);
    // Reject anything that isn't a well-formed mxc URI before it reaches the
    // network layer: this input comes from the WebView, so it is untrusted.
    if uri.parts().is_err() {
        return Err(Error::Other(format!("not a valid mxc uri: {mxc}")));
    }

    // Prefer the source the timeline recorded — it carries the decryption keys
    // for attachments in encrypted rooms.
    let source =
        remembered_source(mxc).unwrap_or_else(|| MediaSource::Plain(uri.to_owned()));
    let encrypted = matches!(source, MediaSource::Encrypted(_));

    let failure_key = failure_key(mxc, size);
    if recently_failed(&failure_key) {
        return Err(Error::Other(format!(
            "the server couldn't produce {mxc} at this size a moment ago; \
             not asking again yet"
        )));
    }

    let format = match size {
        // Server-side thumbnails are impossible for encrypted media: the server
        // only has ciphertext to resize. Always take the whole file and let the
        // WebView scale it.
        Some((w, h))
            if !encrypted && w <= MAX_THUMBNAIL_DIMENSION && h <= MAX_THUMBNAIL_DIMENSION =>
        {
            MediaFormat::Thumbnail(MediaThumbnailSettings {
                method: Method::Scale,
                width: UInt::from(w),
                height: UInt::from(h),
                animated: true,
            })
        }
        _ => MediaFormat::File,
    };

    let wanted_thumbnail = matches!(format, MediaFormat::Thumbnail(_));
    let request = MediaRequestParameters { source: source.clone(), format };

    let bytes = match client.media().get_media_content(&request, true).await {
        Ok(bytes) => bytes,

        // A thumbnail can fail where the original succeeds: the server resizes
        // on demand, and for media it hasn't federated yet that resize is what
        // times out. It often still has — or can still fetch — the whole file,
        // so ask for that before giving up. The WebView scales it for us.
        Err(thumbnail_error) if wanted_thumbnail => {
            tracing::debug!("thumbnail failed for {mxc}, trying the original: {thumbnail_error}");

            let whole = MediaRequestParameters { source, format: MediaFormat::File };
            match client.media().get_media_content(&whole, true).await {
                Ok(bytes) => bytes,
                Err(error) => {
                    remember_failure(&failure_key);
                    return Err(Error::Other(format!("couldn't load media: {error}")));
                }
            }
        }

        Err(error) => {
            remember_failure(&failure_key);
            return Err(Error::Other(format!("couldn't load media: {error}")));
        }
    };

    forget_failure(&failure_key);

    // Homeservers don't hand back a content type through this API, so sniff the
    // magic bytes and fall back to the caller's hint. Serving the wrong type
    // would either break rendering or, worse, let a file be interpreted as
    // something executable by the WebView.
    let mime = sniff_mime(&bytes)
        .map(str::to_owned)
        .or_else(|| mime_hint.map(str::to_owned))
        .unwrap_or_else(|| "application/octet-stream".to_owned());

    Ok(FetchedMedia { bytes, mime })
}

/// Identify the handful of formats a chat client actually renders inline.
/// Anything unrecognised stays `application/octet-stream`, which the WebView
/// will download rather than execute.
fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        // macOS screenshots and Preview exports, dragged in as they are.
        [b'I', b'I', 0x2A, 0x00, ..] | [b'M', b'M', 0x00, 0x2A, ..] => Some("image/tiff"),
        // "BM", then the file size and four reserved bytes that are always zero.
        [b'B', b'M', _, _, _, _, 0, 0, 0, 0, ..] => Some("image/bmp"),
        [0x00, 0x00, 0x00, _, b'f', b't', b'y', b'p', ..] => Some("video/mp4"),
        [b'O', b'g', b'g', b'S', ..] => Some("audio/ogg"),
        [b'I', b'D', b'3', ..] | [0xFF, 0xFB, ..] => Some("audio/mpeg"),
        _ => {
            // Trim optional UTF-8 BOM and leading ASCII whitespace before
            // checking for SVG markup (GPUI rasterizes SVG safely via usvg
            // with no scripting or network access).
            let trimmed = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
            let trimmed = trimmed.iter().position(|b| !b.is_ascii_whitespace()).map_or(&[][..], |i| &trimmed[i..]);
            if trimmed.starts_with(b"<svg")
                || (trimmed.starts_with(b"<?xml") && trimmed.windows(4).take(512).any(|w| w == b"<svg"))
            {
                Some("image/svg+xml")
            } else {
                None
            }
        }
    }
}

/// Download media to a caller-chosen path. Used by "save attachment".
pub async fn save_to(client: &Client, mxc: &str, destination: &str) -> Result<()> {
    let media = fetch(client, mxc, None, None).await?;
    tokio::fs::write(destination, &media.bytes).await?;
    Ok(())
}


/// A preview thumbnail extracted from a video file.
pub struct VideoThumbnail {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
}

/// Parse `(width, height)` from a PNG's IHDR chunk.
#[cfg(any(target_os = "macos", test))]
fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (w > 0 && h > 0).then_some((w, h))
}

/// Parse `(width, height)` from a JPEG's SOF marker.
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i + 3 < bytes.len() {
        while i < bytes.len() && bytes[i] != 0xFF {
            i += 1;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        // Standalone markers without length.
        if marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 1 >= bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) && seg_len >= 7 {
            let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return (w > 0 && h > 0).then_some((w, h));
        }
        i += seg_len;
    }
    None
}

#[cfg(not(target_os = "ios"))]
fn try_ffmpeg_thumbnail(path: &std::path::Path) -> Option<VideoThumbnail> {
    use std::process::{Command, Stdio};

    #[cfg(target_os = "macos")]
    let candidates = ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg", "ffmpeg"];
    #[cfg(not(target_os = "macos"))]
    let candidates = ["ffmpeg"];

    for bin in candidates {
        if bin.starts_with('/') && !std::path::Path::new(bin).is_file() {
            continue;
        }
        let mut found_bin = false;
        for seek in [Some("0.5"), None] {
            let mut cmd = Command::new(bin);
            // horo has no console of its own on Windows, so ffmpeg would open one.
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            cmd.arg("-v").arg("error");
            if let Some(t) = seek {
                cmd.arg("-ss").arg(t);
            }
            let Ok(out) = cmd
                .arg("-i")
                .arg(path)
                .args(["-frames:v", "1", "-vf", "scale=min(640\\,iw):-2", "-f", "image2pipe", "-vcodec", "mjpeg", "-q:v", "4", "pipe:1"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
            else {
                break;
            };
            found_bin = true;
            if out.status.success()
                && let Some((width, height)) = jpeg_dimensions(&out.stdout)
            {
                return Some(VideoThumbnail { bytes: out.stdout, mime: "image/jpeg", width, height });
            }
        }
        if found_bin {
            break;
        }
    }
    None
}

/// Whether a command does its work within `limit`; past that it's stopped.
#[cfg(target_os = "macos")]
fn ends_within(mut child: std::process::Child, limit: Duration) -> bool {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if started.elapsed() < limit => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn try_qlmanage_thumbnail(path: &std::path::Path) -> Option<VideoThumbnail> {
    use std::process::{Command, Stdio};

    let filename = path.file_name()?.to_string_lossy();
    let dir = std::env::temp_dir().join(format!("horo-vthumb-{}-{:x}", std::process::id(), rand::random::<u64>()));
    std::fs::create_dir_all(&dir).ok()?;
    let child = Command::new("/usr/bin/qlmanage")
        .args(["-t", "-s", "640", "-o"])
        .arg(&dir)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    // It takes about a second, but never ends when it can't draw the file (a
    // damaged one, or a kind it doesn't know: WebM, Matroska).
    let drawn = child.is_ok_and(|child| ends_within(child, Duration::from_secs(5)));
    let png_path = dir.join(format!("{filename}.png"));
    let bytes = if drawn { std::fs::read(&png_path).ok() } else { None };
    let _ = std::fs::remove_dir_all(&dir);
    let bytes = bytes?;
    let (width, height) = png_dimensions(&bytes)?;
    Some(VideoThumbnail { bytes, mime: "image/png", width, height })
}

/// A frame of the video, upright, as a JPEG: AVFoundation finds it and UIKit
/// encodes it, both fine off the main thread.
#[cfg(target_os = "ios")]
#[allow(deprecated)] // The asynchronous way is from iOS 16; horo runs on 15.
fn try_avfoundation_thumbnail(path: &std::path::Path) -> Option<VideoThumbnail> {
    use objc2::{class, msg_send, rc::Retained, runtime::AnyObject};
    use objc2_av_foundation::{AVAssetImageGenerator, AVURLAsset};
    use objc2_core_foundation::CGSize;
    use objc2_core_graphics::CGImage;
    use objc2_core_media::CMTime;
    use objc2_foundation::{NSData, NSURL};

    #[link(name = "UIKit", kind = "framework")]
    unsafe extern "C" {
        fn UIImageJPEGRepresentation(image: *const AnyObject, quality: f64) -> *mut NSData;
    }

    // Called on tokio's threads, which have no pool of their own.
    objc2::rc::autoreleasepool(|_| {
        let url = NSURL::from_file_path(path)?;
        // SAFETY: AVFoundation and UIKit calls with valid, retained arguments;
        // the JPEG comes back autoreleased, or nil.
        let bytes = unsafe {
            let asset = AVURLAsset::URLAssetWithURL_options(&url, None);
            let generator = AVAssetImageGenerator::assetImageGeneratorWithAsset(&asset);
            generator.setAppliesPreferredTrackTransform(true);
            generator.setMaximumSize(CGSize { width: 640., height: 640. });
            // Half a second in, as ffmpeg is asked for: the very first frame is
            // often black. It settles for the nearest keyframe.
            let frame = [0.5, 0.].into_iter().find_map(|at| generator.copyCGImageAtTime_actualTime_error(CMTime::with_seconds(at, 600), std::ptr::null_mut()).ok())?;
            let frame: &CGImage = &frame;
            let image: Retained<AnyObject> = msg_send![class!(UIImage), imageWithCGImage: frame];
            UIImageJPEGRepresentation(Retained::as_ptr(&image), 0.8).as_ref()?.to_vec()
        };
        let (width, height) = jpeg_dimensions(&bytes)?;
        Some(VideoThumbnail { bytes, mime: "image/jpeg", width, height })
    })
}

/// Extract a preview thumbnail from a local video file (runs synchronously;
/// call on a blocking thread). Uses `ffmpeg` when available, with macOS
/// QuickLook (`qlmanage`) as a built-in fallback; on iOS, AVFoundation.
pub fn extract_video_thumbnail(path: &std::path::Path) -> Option<VideoThumbnail> {
    #[cfg(target_os = "ios")]
    return try_avfoundation_thumbnail(path);
    #[cfg(not(target_os = "ios"))]
    if let Some(thumb) = try_ffmpeg_thumbnail(path) {
        return Some(thumb);
    }
    #[cfg(target_os = "macos")]
    if let Some(thumb) = try_qlmanage_thumbnail(path) {
        return Some(thumb);
    }
    #[cfg(not(target_os = "ios"))]
    None
}

/// Extract a preview thumbnail from in-memory video bytes by writing them to a
/// temporary file with `extension` (e.g. `"mp4"`), extracting a frame, and
/// cleaning up immediately.
pub fn extract_video_thumbnail_bytes(bytes: &[u8], extension: &str) -> Option<VideoThumbnail> {
    let ext = extension.trim_start_matches('.').chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>();
    let ext = if ext.is_empty() { "mp4" } else { ext.as_str() };
    let tmp = std::env::temp_dir().join(format!("horo-vid-{}-{:x}.{ext}", std::process::id(), rand::random::<u64>()));
    // These are often decrypted E2EE videos and the temp dir can be shared
    // (`/tmp` on Linux): only we may read the copy, and never through a
    // file someone else planted at the name first.
    let written = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(&tmp)?.write_all(bytes)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    let thumb = extract_video_thumbnail(&tmp);
    let _ = std::fs::remove_file(&tmp);
    thumb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_only_formats_we_render_inline() {
        assert_eq!(sniff_mime(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0]), Some("image/png"));
        assert_eq!(sniff_mime(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff_mime(&[b'I', b'I', 0x2A, 0x00, 8, 0, 0, 0]), Some("image/tiff"));
        assert_eq!(sniff_mime(&[b'M', b'M', 0x00, 0x2A, 0, 0, 0, 8]), Some("image/tiff"));
        assert_eq!(sniff_mime(&[b'B', b'M', 0x3A, 0, 0, 0, 0, 0, 0, 0, 0x36, 0]), Some("image/bmp"));
        assert_eq!(sniff_mime(b"BMW is a car maker"), None);
        // GPUI rasterizes SVG safely via usvg (no scripting or external fetches).
        assert_eq!(sniff_mime(b"<svg xmlns=\"http://www.w3.org/2000/svg\">"), Some("image/svg+xml"));
        assert_eq!(sniff_mime(b"  <?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\">"), Some("image/svg+xml"));
        assert_eq!(sniff_mime(b"whatever this is"), None);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_command_that_never_ends_is_stopped() {
        let run = |line: &str| std::process::Command::new("/bin/sh").args(["-c", line]).spawn().unwrap();
        assert!(ends_within(run("exit 0"), Duration::from_secs(30)));
        assert!(!ends_within(run("exit 1"), Duration::from_secs(30)));
        let started = Instant::now();
        assert!(!ends_within(run("exec sleep 30"), Duration::from_millis(100)));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn parses_png_and_jpeg_thumbnail_dimensions() {
        // Minimal PNG header + IHDR (320x180).
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
        png.extend_from_slice(&320u32.to_be_bytes());
        png.extend_from_slice(&180u32.to_be_bytes());
        assert_eq!(png_dimensions(&png), Some((320, 180)));

        // Minimal JPEG SOI + SOF0 (640x360).
        let jpg = [0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x08, 0x08, 0x01, 0x68, 0x02, 0x80, 0x03];
        assert_eq!(jpeg_dimensions(&jpg), Some((640, 360)));
    }
}
