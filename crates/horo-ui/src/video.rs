//! Video played inside the window, on macOS and iOS: AVFoundation's `AVPlayer`
//! decodes the file and plays its sound; an `AVPlayerItemVideoOutput` hands
//! over each frame as a `CVPixelBuffer`, in the one format gpui's `surface`
//! element draws (bi-planar 4:2:0, full range, Metal-compatible).
//!
//! Everything here runs on the main thread, as AppKit, UIKit and gpui's views do.
//! The view asks [`VideoPlayer::frame`] for the frame due now on every
//! redraw, and asks for another redraw while the video plays.

use std::path::Path;

use objc2::{AnyThread, MainThreadMarker, rc::Retained, runtime::AnyObject};
use objc2_av_foundation::{AVMediaTypeVideo, AVPlayer, AVPlayerActionAtItemEnd, AVPlayerItem, AVPlayerItemVideoOutput, AVVideoComposition};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_core_media::CMTime;
use objc2_core_video::{CVPixelBuffer, kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange};
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};

/// A video or a sound, playing (or paused) in the window.
pub struct VideoPlayer {
    player: Retained<AVPlayer>,
    item: Retained<AVPlayerItem>,
    /// Where frames come from; none for audio.
    output: Option<Retained<AVPlayerItemVideoOutput>>,
    /// The last frame, kept for redraws between new ones and while paused.
    frame: Option<CFRetained<CVPixelBuffer>>,
    /// Keeps the sound coming with the ring switch on silent.
    #[cfg(target_os = "ios")]
    _sound: horo_rtc::devices::Listening,
}

/// A CoreFoundation string as the Foundation one it's toll-free bridged to.
fn ns(key: &CFString) -> &NSString {
    // SAFETY: CFString and NSString are toll-free bridged: the same object.
    unsafe { &*(key as *const CFString as *const NSString) }
}

impl VideoPlayer {
    /// Open a local file, playing from the start; `video` asks for its
    /// frames too. `None` off the main thread.
    pub fn open(path: &Path, video: bool) -> Option<VideoPlayer> {
        let mtm = MainThreadMarker::new()?;
        let url = NSURL::from_file_path(path)?;
        #[cfg(target_os = "ios")]
        let sound = horo_rtc::devices::Listening::claim();
        // SAFETY: AVFoundation calls with valid, retained arguments, on the
        // main thread (`mtm`).
        unsafe {
            let item = AVPlayerItem::playerItemWithURL(&url, mtm);
            let output = video.then(|| {
                let format = NSNumber::new_u32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
                let metal = NSNumber::new_bool(true);
                let attributes: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::from_slices(
                    &[ns(kCVPixelBufferPixelFormatTypeKey), ns(kCVPixelBufferMetalCompatibilityKey)],
                    &[format.as_ref() as &AnyObject, metal.as_ref() as &AnyObject],
                );
                let output = AVPlayerItemVideoOutput::initWithPixelBufferAttributes(AVPlayerItemVideoOutput::alloc(), Some(&attributes));
                item.addOutput(&output);
                upright(&item);
                output
            });
            let player = AVPlayer::playerWithPlayerItem(Some(&item), mtm);
            // Stay on the last frame at the end rather than going blank.
            player.setActionAtItemEnd(AVPlayerActionAtItemEnd::Pause);
            player.play();
            Some(VideoPlayer {
                player,
                item,
                output,
                frame: None,
                #[cfg(target_os = "ios")]
                _sound: sound,
            })
        }
    }

    /// The frame due now, or the last one shown.
    pub fn frame(&mut self) -> Option<CFRetained<CVPixelBuffer>> {
        // SAFETY: plain queries on objects this player owns.
        unsafe {
            let output = self.output.as_ref()?;
            let now = self.item.currentTime();
            if output.hasNewPixelBufferForItemTime(now)
                && let Some(buffer) = output.copyPixelBufferForItemTime_itemTimeForDisplay(now, std::ptr::null_mut())
            {
                // The same +1 reference, moved from objc2's wrapper to
                // CoreFoundation's, which is what gpui takes.
                let raw = std::ptr::NonNull::new(Retained::into_raw(buffer));
                self.frame = raw.map(|raw| CFRetained::from_raw(raw));
            }
        }
        self.frame.clone()
    }

    /// Whether the system can't play the file at all.
    #[cfg(target_os = "ios")]
    pub fn failed(&self) -> bool {
        // SAFETY: a plain query.
        unsafe { self.item.status() == objc2_av_foundation::AVPlayerItemStatus::Failed }
    }

    pub fn is_playing(&self) -> bool {
        // SAFETY: a plain query.
        unsafe { self.player.rate() > 0. }
    }

    pub fn toggle(&self) {
        // SAFETY: plain calls on the player; replaying from the end starts
        // over, as a player's play button does.
        unsafe {
            if self.is_playing() {
                self.player.pause();
            } else {
                if self.at_end() {
                    self.player.seekToTime(CMTime::with_seconds(0., 600));
                }
                self.player.play();
            }
        }
    }

    /// Where it's at and how long it is, in seconds (the length is 0 until
    /// the file has been read).
    pub fn position(&self) -> (f64, f64) {
        // SAFETY: plain queries.
        unsafe {
            let at = self.item.currentTime().seconds();
            let length = self.item.duration().seconds();
            (if at.is_finite() { at.max(0.) } else { 0. }, if length.is_finite() { length.max(0.) } else { 0. })
        }
    }

    fn at_end(&self) -> bool {
        let (at, length) = self.position();
        length > 0. && at >= length - 0.05
    }

    /// Jump to `fraction` (0 to 1) of the way through.
    pub fn seek(&self, fraction: f64) {
        let (_, length) = self.position();
        if length > 0. {
            // SAFETY: a plain call on the item.
            unsafe { self.player.seekToTime(CMTime::with_seconds(length * fraction.clamp(0., 1.), 600)) };
        }
    }
}

/// Have a video filmed on its side play upright. Phones record portrait as
/// landscape plus a note to turn it, which a video output's frames ignore;
/// a composition made from the file applies it.
#[allow(deprecated)]
fn upright(item: &AVPlayerItem) {
    // SAFETY: plain queries on a local file, whose tracks are read on the
    // spot, and a composition made from that same file.
    unsafe {
        let asset = item.asset();
        let Some(kind) = AVMediaTypeVideo else { return };
        let Some(track) = asset.tracksWithMediaType(kind).firstObject() else { return };
        let turn = track.preferredTransform();
        if (turn.a, turn.b, turn.c, turn.d) != (1., 0., 0., 1.) {
            item.setVideoComposition(Some(&AVVideoComposition::videoCompositionWithPropertiesOfAsset(&asset)));
        }
    }
}

/// A pool of Metal-ready (IOSurface-backed) buffers of one size and format,
/// so a stream of pictures reuses a handful of buffers instead of
/// allocating one each.
pub struct BufferPool {
    size: (usize, usize),
    format: u32,
    pool: CFRetained<objc2_core_video::CVPixelBufferPool>,
}

impl BufferPool {
    fn new(w: usize, h: usize, format: u32) -> Option<BufferPool> {
        use objc2_core_video::{CVPixelBufferPool, kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferWidthKey};
        // SAFETY: CoreFoundation/CoreVideo calls with valid, retained
        // arguments; the dictionaries are toll-free bridged.
        unsafe {
            let (format_n, width, height, metal) = (NSNumber::new_u32(format), NSNumber::new_usize(w), NSNumber::new_usize(h), NSNumber::new_bool(true));
            let surface: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::new();
            let attributes: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::from_slices(
                &[ns(kCVPixelBufferPixelFormatTypeKey), ns(kCVPixelBufferWidthKey), ns(kCVPixelBufferHeightKey), ns(kCVPixelBufferMetalCompatibilityKey), ns(kCVPixelBufferIOSurfacePropertiesKey)],
                &[format_n.as_ref() as &AnyObject, width.as_ref(), height.as_ref(), metal.as_ref(), surface.as_ref()],
            );
            let attrs = &*(Retained::as_ptr(&attributes) as *const objc2_core_foundation::CFDictionary);
            let mut out: *mut CVPixelBufferPool = std::ptr::null_mut();
            if CVPixelBufferPool::create(None, None, Some(attrs), std::ptr::NonNull::new(&mut out)?) != 0 {
                return None;
            }
            Some(BufferPool { size: (w, h), format, pool: CFRetained::from_raw(std::ptr::NonNull::new(out)?) })
        }
    }

    /// A free buffer, `w` by `h` in `format`, from `pool` (made anew when
    /// the size or format changes).
    pub fn take(pool: &mut Option<BufferPool>, w: usize, h: usize, format: u32) -> Option<CFRetained<CVPixelBuffer>> {
        if pool.as_ref().is_none_or(|p| p.size != (w, h) || p.format != format) {
            *pool = BufferPool::new(w, h, format);
        }
        let pool = pool.as_ref()?;
        let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
        // SAFETY: a valid pool and out-pointer; the buffer comes back +1.
        unsafe {
            if objc2_core_video::CVPixelBufferPool::create_pixel_buffer(None, &pool.pool, std::ptr::NonNull::new(&mut out)?) != 0 {
                return None;
            }
            Some(CFRetained::from_raw(std::ptr::NonNull::new(out)?))
        }
    }
}

/// A decoded call picture (I420) as the bi-planar buffer gpui's
/// `surface` draws: Y as it is, U and V interleaved. Called on the thread
/// that decoded it, each of which keeps a pool of its own.
pub fn pixel_buffer(frame: &horo_rtc::video::Frame) -> Option<CFRetained<CVPixelBuffer>> {
    use objc2_core_video::{CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress};
    thread_local! {
        static POOL: std::cell::RefCell<Option<BufferPool>> = const { std::cell::RefCell::new(None) };
    }
    let (w, h) = (frame.width as usize, frame.height as usize);
    let (cw, ch) = horo_rtc::video::Frame::chroma_size(frame.width, frame.height);
    let (cw, ch) = (cw as usize, ch as usize);
    let buffer = POOL.with_borrow_mut(|pool| BufferPool::take(pool, w, h, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange))?;
    // SAFETY: CoreVideo calls on a buffer we own; every write stays inside
    // the plane's rows as CoreVideo reports them, between lock and unlock.
    unsafe {
        CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
        let y_base = CVPixelBufferGetBaseAddressOfPlane(&buffer, 0) as *mut u8;
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, 0);
        let uv_base = CVPixelBufferGetBaseAddressOfPlane(&buffer, 1) as *mut u8;
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, 1);
        if !y_base.is_null() && !uv_base.is_null() {
            // VP8 pictures are in the video range (16–235); the surface
            // draws full range, so stretch them back out.
            static LUMA: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
            static CHROMA: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
            let luma = LUMA.get_or_init(|| std::array::from_fn(|v| ((v as i32 - 16) * 255 / 219).clamp(0, 255) as u8));
            let chroma = CHROMA.get_or_init(|| std::array::from_fn(|v| (128 + (v as i32 - 128) * 255 / 224).clamp(0, 255) as u8));
            let (y, u, v) = (frame.y(), frame.u(), frame.v());
            for row in 0..h {
                let line = std::slice::from_raw_parts_mut(y_base.add(row * y_stride), w);
                for (out, &value) in line.iter_mut().zip(&y[row * w..(row + 1) * w]) {
                    *out = luma[value as usize];
                }
            }
            for row in 0..ch {
                let line = std::slice::from_raw_parts_mut(uv_base.add(row * uv_stride), cw * 2);
                let (u, v) = (&u[row * cw..(row + 1) * cw], &v[row * cw..(row + 1) * cw]);
                for ((out, &u), &v) in line.as_chunks_mut::<2>().0.iter_mut().zip(u).zip(v) {
                    out[0] = chroma[u as usize];
                    out[1] = chroma[v as usize];
                }
            }
        }
        CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
        Some(buffer)
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        // SAFETY: a plain call; the sound stops with the view that shows it.
        unsafe { self.player.pause() };
    }
}
