//! The camera, on macOS and iOS: an `AVCaptureSession` from the chosen camera
//! into an `AVCaptureVideoDataOutput`, which hands each frame to a small
//! Objective-C delegate on its own queue. The newest frame is kept for the
//! view to pick up on its next redraw.
//!
//! Pictures come in the video range (16–235), as cameras make them and as
//! the encoders want them, so sending them is a plain copy; only the
//! preview is stretched to the full range gpui's `surface` draws, in the
//! same pass that mirrors it.
//!
//! On a phone the pictures also follow how it's held: the capture turns
//! them upright itself, told which way that is from time to time.

use std::sync::{Arc, Mutex};

use dispatch2::DispatchQueue;
use objc2::{AnyThread, DefinedClass, define_class, msg_send, rc::Retained, runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject}};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDeviceInput, AVCaptureDevicePosition,
    AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureSessionPreset1280x720, AVCaptureOutput, AVCaptureSession,
    AVCaptureVideoDataOutput, AVCaptureVideoDataOutputSampleBufferDelegate, AVMediaTypeVideo,
};
#[cfg(target_os = "macos")]
use objc2_av_foundation::{AVCaptureDeviceTypeContinuityCamera, AVCaptureDeviceTypeExternal};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::{CVPixelBuffer, kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

/// A camera the system offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraInfo {
    pub id: String,
    pub name: String,
    /// The one the system would pick.
    pub is_default: bool,
}

/// A frame, moved from the capture queue to the main thread. A pixel
/// buffer is immutable once captured, so sharing it is safe.
struct Frame(CFRetained<CVPixelBuffer>);
// SAFETY: see above; CoreVideo buffers are reference counted atomically.
unsafe impl Send for Frame {}

type Latest = Arc<Mutex<Option<Frame>>>;

/// Called with each picture, on the capture queue (a call's encoder).
pub type OnFrame = Box<dyn Fn(&CVPixelBuffer) + Send + Sync>;

/// What the delegate holds: the newest picture for the preview, and
/// whoever else wants every one.
struct SinkState {
    latest: Latest,
    on_frame: Option<OnFrame>,
    /// Pictures so far, to look at how the phone is held every few.
    #[cfg(target_os = "ios")]
    count: std::sync::atomic::AtomicU32,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "HoroCameraSink"]
    #[ivars = SinkState]
    struct Sink;

    unsafe impl NSObjectProtocol for Sink {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Sink {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(&self, _output: &AVCaptureOutput, sample: &CMSampleBuffer, _connection: &AVCaptureConnection) {
            #[cfg(target_os = "ios")]
            if self.ivars().count.fetch_add(1, std::sync::atomic::Ordering::Relaxed).is_multiple_of(held::EVERY) {
                held::follow(_connection);
            }
            // SAFETY: a plain accessor on the buffer we were handed.
            let Some(image) = (unsafe { sample.image_buffer() }) else { return };
            if let Some(on_frame) = &self.ivars().on_frame {
                on_frame(&image);
            }
            if let Ok(mut latest) = self.ivars().latest.lock() {
                *latest = Some(Frame(image));
            }
            crate::frames::poke();
        }
    }
);

impl Sink {
    fn new(latest: Latest, on_frame: Option<OnFrame>) -> Retained<Sink> {
        let this = Sink::alloc().set_ivars(SinkState {
            latest,
            on_frame,
            #[cfg(target_os = "ios")]
            count: Default::default(),
        });
        // SAFETY: NSObject's init, on a freshly allocated object.
        unsafe { msg_send![super(this), init] }
    }
}

fn ns(key: &CFString) -> &NSString {
    // SAFETY: CFString and NSString are toll-free bridged.
    unsafe { &*(key as *const CFString as *const NSString) }
}

fn discovery() -> Retained<AVCaptureDeviceDiscoverySession> {
    // SAFETY: framework constants and a class method with valid arguments.
    unsafe {
        #[cfg(target_os = "macos")]
        let types = NSArray::from_slice(&[AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDeviceTypeExternal, AVCaptureDeviceTypeContinuityCamera]);
        // The front and the back one. (The other two kinds are newer than
        // the oldest iOS horo runs on.)
        #[cfg(target_os = "ios")]
        let types = NSArray::from_slice(&[AVCaptureDeviceTypeBuiltInWideAngleCamera]);
        AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(&types, AVMediaTypeVideo, AVCaptureDevicePosition::Unspecified)
    }
}

/// The camera used when none is chosen.
fn default_device() -> Option<Retained<AVCaptureDevice>> {
    // SAFETY: class methods with valid arguments.
    unsafe {
        // iOS prefers the back camera, and a call wants the one facing you.
        #[cfg(target_os = "ios")]
        if let Some(front) = AVCaptureDevice::defaultDeviceWithDeviceType_mediaType_position(AVCaptureDeviceTypeBuiltInWideAngleCamera, AVMediaTypeVideo, AVCaptureDevicePosition::Front) {
            return Some(front);
        }
        AVMediaTypeVideo.and_then(|v| AVCaptureDevice::defaultDeviceWithMediaType(v))
    }
}

/// The cameras plugged in now.
pub fn cameras() -> Vec<CameraInfo> {
    // SAFETY: plain queries.
    unsafe {
        let default = default_device().map(|d| d.uniqueID().to_string());
        discovery()
            .devices()
            .iter()
            .map(|d| {
                let id = d.uniqueID().to_string();
                CameraInfo { is_default: default.as_ref() == Some(&id), id, name: d.localizedName().to_string() }
            })
            .collect()
    }
}

/// Whether we may use the camera: `Some(false)` refused, `None` not
/// asked yet (opening it asks).
pub fn allowed() -> Option<bool> {
    let Some(video) = (unsafe { AVMediaTypeVideo }) else { return Some(false) };
    // SAFETY: a plain class query.
    match unsafe { AVCaptureDevice::authorizationStatusForMediaType(video) } {
        AVAuthorizationStatus::Authorized => Some(true),
        AVAuthorizationStatus::NotDetermined => None,
        _ => Some(false),
    }
}

/// Ask for the camera; `done` hears the answer (on some other thread).
pub fn ask(done: impl Fn(bool) + 'static) {
    let Some(video) = (unsafe { AVMediaTypeVideo }) else { return done(false) };
    let block = block2::RcBlock::new(move |granted: objc2::runtime::Bool| done(granted.as_bool()));
    // SAFETY: a class method with a valid block, which AVFoundation copies.
    unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(video, &block) };
}

/// Wait until the user has said whether horo may use the camera, asking if
/// nobody has. iOS opens it either way, and sends black until they answer.
#[cfg(target_os = "ios")]
fn permitted() -> Result<(), String> {
    let allowed = allowed().unwrap_or_else(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        ask(move |allowed| {
            let _ = tx.send(allowed);
        });
        rx.recv().unwrap_or(false)
    });
    if allowed { Ok(()) } else { Err("horo isn't allowed to use it. turn it on in settings › privacy & security › camera.".into()) }
}

/// Which way up the phone's pictures are.
#[cfg(target_os = "ios")]
#[allow(deprecated)] // What replaces it is from iOS 17; horo runs on 15.
mod held {
    use dispatch2::DispatchQueue;
    use objc2::{class, msg_send, rc::Retained, runtime::AnyObject, runtime::Bool};
    use objc2_av_foundation::{AVCaptureConnection, AVCaptureVideoOrientation};

    /// How many pictures between looks: about three looks a second.
    pub const EVERY: u32 = 10;

    struct Connection(Retained<AVCaptureConnection>);
    // SAFETY: a capture connection may be adjusted from any thread while its
    // session runs; it's only carried to the main one.
    unsafe impl Send for Connection {}

    /// Turn `connection`'s pictures the way the app's window is turned.
    /// UIKit only says on the main thread, so it's done there, soon.
    pub fn follow(connection: &AVCaptureConnection) {
        use objc2::Message;
        let connection = Connection(connection.retain());
        DispatchQueue::main().exec_async(move || {
            let connection = connection;
            if let Some(orientation) = window() {
                turn(&connection.0, orientation);
            }
        });
    }

    /// Upright, held the usual way.
    pub const PORTRAIT: AVCaptureVideoOrientation = AVCaptureVideoOrientation::Portrait;

    pub fn turn(connection: &AVCaptureConnection, orientation: AVCaptureVideoOrientation) {
        // SAFETY: plain accessors; the orientation is only set where it can be.
        unsafe {
            if connection.isVideoOrientationSupported() && connection.videoOrientation() != orientation {
                connection.setVideoOrientation(orientation);
            }
        }
    }

    /// How the app's window is turned, on the main thread.
    fn window() -> Option<AVCaptureVideoOrientation> {
        // SAFETY: UIKit's own accessors on the main thread; only a window
        // scene is asked for its orientation.
        let orientation: isize = unsafe {
            let app: Option<Retained<AnyObject>> = msg_send![class!(UIApplication), sharedApplication];
            let scenes: Retained<AnyObject> = msg_send![&*app?, connectedScenes];
            let scene: Option<Retained<AnyObject>> = msg_send![&*scenes, anyObject];
            let scene = scene?;
            let windowed: Bool = msg_send![&*scene, isKindOfClass: class!(UIWindowScene)];
            if !windowed.as_bool() {
                return None;
            }
            msg_send![&*scene, interfaceOrientation]
        };
        // UIInterfaceOrientation and AVCaptureVideoOrientation number the
        // four ways up alike; 0 is "unknown".
        (1..=4).contains(&orientation).then_some(AVCaptureVideoOrientation(orientation))
    }
}

/// A camera, running.
pub struct Camera {
    session: Retained<AVCaptureSession>,
    latest: Latest,
    /// Kept alive for as long as the output holds it weakly.
    _sink: Retained<Sink>,
    frame: Option<CFRetained<CVPixelBuffer>>,
    /// `frame`, flipped, for showing you yourself.
    mirrored: Option<CFRetained<CVPixelBuffer>>,
    /// Where `mirrored` buffers come from.
    pool: Option<crate::video::BufferPool>,
    /// It faces away from you (a phone's back camera): shown as it is, not
    /// as a mirror would.
    faces_away: bool,
}

// SAFETY: a capture session may be configured and stopped from any thread
// (Apple recommends doing it off the main one), and the frame slot is
// behind a mutex; the camera is opened on a background thread and then
// only used from the main one.
unsafe impl Send for Camera {}

impl Camera {
    /// Start `id` (the system's preferred camera when `None`, or when
    /// that one isn't plugged in).
    pub fn start(id: Option<&str>) -> Result<Camera, String> {
        Camera::start_with(id, None)
    }

    /// As [`Camera::start`], with `on_frame` hearing every picture.
    pub fn start_with(id: Option<&str>, on_frame: Option<OnFrame>) -> Result<Camera, String> {
        #[cfg(target_os = "ios")]
        permitted()?;
        // SAFETY: AVFoundation calls with valid, retained arguments.
        unsafe {
            let devices = discovery().devices();
            let device = id
                .and_then(|id| devices.iter().find(|d| d.uniqueID().to_string() == id))
                .or_else(default_device)
                .or_else(|| devices.iter().next())
                .ok_or("no camera found")?;
            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&device).map_err(|e| e.localizedDescription().to_string())?;
            let session = AVCaptureSession::new();
            // The call set the audio session up as it needs it.
            #[cfg(target_os = "ios")]
            session.setAutomaticallyConfiguresApplicationAudioSession(false);
            if !session.canAddInput(&input) {
                return Err("the camera is busy".into());
            }
            session.addInput(&input);
            // 720p: plenty for a call, and what the encoder can keep up with.
            if session.canSetSessionPreset(AVCaptureSessionPreset1280x720) {
                session.setSessionPreset(AVCaptureSessionPreset1280x720);
            }

            let output = AVCaptureVideoDataOutput::new();
            let format = NSNumber::new_u32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            let metal = NSNumber::new_bool(true);
            let settings: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::from_slices(
                &[ns(kCVPixelBufferPixelFormatTypeKey), ns(kCVPixelBufferMetalCompatibilityKey)],
                &[format.as_ref() as &AnyObject, metal.as_ref() as &AnyObject],
            );
            output.setVideoSettings(Some(&settings));
            output.setAlwaysDiscardsLateVideoFrames(true);
            let latest: Latest = Arc::default();
            let sink = Sink::new(latest.clone(), on_frame);
            let queue = DispatchQueue::new("horo.camera", None);
            output.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*sink)), Some(&queue));
            if !session.canAddOutput(&output) {
                return Err("the camera can't be read".into());
            }
            session.addOutput(&output);
            // Upright from the first picture, held the usual way.
            #[cfg(target_os = "ios")]
            if let Some(connection) = AVMediaTypeVideo.and_then(|v| output.connectionWithMediaType(v)) {
                held::turn(&connection, held::PORTRAIT);
            }
            session.startRunning();
            let faces_away = device.position() == AVCaptureDevicePosition::Back;
            Ok(Camera { session, latest, _sink: sink, frame: None, mirrored: None, pool: None, faces_away })
        }
    }

    /// The newest frame, or the last one shown.
    pub fn frame(&mut self) -> Option<CFRetained<CVPixelBuffer>> {
        if let Ok(mut latest) = self.latest.lock()
            && let Some(Frame(frame)) = latest.take()
        {
            self.frame = Some(frame);
            self.mirrored = None;
        }
        self.frame.clone()
    }

    /// The newest frame as a mirror shows it: how people expect to see
    /// themselves (what's sent stays the right way round). A camera facing
    /// away shows what's there, unflipped.
    pub fn mirrored_frame(&mut self) -> Option<CFRetained<CVPixelBuffer>> {
        let frame = self.frame()?;
        if self.mirrored.is_none() {
            self.mirrored = full_range(&frame, !self.faces_away, &mut self.pool);
        }
        self.mirrored.clone().or(Some(frame))
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        // SAFETY: a plain call; the light goes off with the view.
        unsafe { self.session.stopRunning() };
    }
}

/// A camera or screen picture (bi-planar 4:2:0) as the I420 frame the
/// encoders take, in the video range (16–235) receivers expect: copied as
/// it is from a video-range picture, squeezed from a full-range one.
pub fn to_i420(buffer: &CVPixelBuffer) -> Option<horo_rtc::video::Frame> {
    use objc2_core_video::{
        CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
        CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    };
    static LUMA: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
    static CHROMA: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
    let squeeze = CVPixelBufferGetPixelFormatType(buffer) == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
    let luma = LUMA.get_or_init(|| std::array::from_fn(|v| (16 + v * 219 / 255) as u8));
    let chroma = CHROMA.get_or_init(|| std::array::from_fn(|v| (128 + (v as i32 - 128) * 224 / 255) as u8));

    let (w, h) = (CVPixelBufferGetWidth(buffer), CVPixelBufferGetHeight(buffer));
    if w == 0 || h == 0 {
        return None;
    }
    let (cw, ch) = horo_rtc::video::Frame::chroma_size(w as u32, h as u32);
    let (cw, ch) = (cw as usize, ch as usize);
    let mut data = vec![0u8; w * h + 2 * cw * ch];
    // SAFETY: reads stay inside each plane's rows as CoreVideo reports
    // them, between lock and unlock.
    unsafe {
        CVPixelBufferLockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly);
        let y_base = CVPixelBufferGetBaseAddressOfPlane(buffer, 0) as *const u8;
        let uv_base = CVPixelBufferGetBaseAddressOfPlane(buffer, 1) as *const u8;
        let (y_stride, uv_stride) = (CVPixelBufferGetBytesPerRowOfPlane(buffer, 0), CVPixelBufferGetBytesPerRowOfPlane(buffer, 1));
        let ok = !y_base.is_null() && !uv_base.is_null();
        if ok {
            let (y, rest) = data.split_at_mut(w * h);
            let (u, v) = rest.split_at_mut(cw * ch);
            for (row, out) in y.chunks_exact_mut(w).enumerate() {
                let src = std::slice::from_raw_parts(y_base.add(row * y_stride), w);
                if squeeze {
                    for (out, &value) in out.iter_mut().zip(src) {
                        *out = luma[value as usize];
                    }
                } else {
                    out.copy_from_slice(src);
                }
            }
            for row in 0..ch {
                let src = std::slice::from_raw_parts(uv_base.add(row * uv_stride), cw * 2);
                let (u, v) = (&mut u[row * cw..(row + 1) * cw], &mut v[row * cw..(row + 1) * cw]);
                for ((pair, u), v) in src.as_chunks::<2>().0.iter().zip(u).zip(v) {
                    (*u, *v) = if squeeze { (chroma[pair[0] as usize], chroma[pair[1] as usize]) } else { (pair[0], pair[1]) };
                }
            }
        }
        CVPixelBufferUnlockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly);
        if !ok {
            return Some(horo_rtc::video::Frame::black(w as u32, h as u32));
        }
    }
    Some(horo_rtc::video::Frame { width: w as u32, height: h as u32, data })
}

/// A camera picture (bi-planar 4:2:0), flipped left to right if `flip`, in the full
/// range gpui's `surface` draws (stretched out from the video range in the
/// same pass, if it's in that).
fn full_range(source: &CVPixelBuffer, flip: bool, pool: &mut Option<crate::video::BufferPool>) -> Option<CFRetained<CVPixelBuffer>> {
    use objc2_core_video::{
        CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType,
        CVPixelBufferGetWidth, CVPixelBufferGetWidthOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    };
    static LUMA: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
    static CHROMA: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
    static SAME: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
    let same = SAME.get_or_init(|| std::array::from_fn(|v| v as u8));
    let (luma, chroma) = if CVPixelBufferGetPixelFormatType(source) == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange {
        (
            LUMA.get_or_init(|| std::array::from_fn(|v| ((v as i32 - 16) * 255 / 219).clamp(0, 255) as u8)),
            CHROMA.get_or_init(|| std::array::from_fn(|v| (128 + (v as i32 - 128) * 255 / 224).clamp(0, 255) as u8)),
        )
    } else {
        (same, same)
    };
    let (w, h) = (CVPixelBufferGetWidth(source), CVPixelBufferGetHeight(source));
    let target = crate::video::BufferPool::take(pool, w, h, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange)?;
    // SAFETY: CoreVideo calls on a buffer we were handed and one we own;
    // every read and write stays inside the planes' rows as CoreVideo
    // reports them, between lock and unlock.
    unsafe {
        CVPixelBufferLockBaseAddress(source, CVPixelBufferLockFlags::ReadOnly);
        CVPixelBufferLockBaseAddress(&target, CVPixelBufferLockFlags(0));
        // Plane 0 is one byte a pixel (Y); plane 1 two (U and V together).
        for plane in [0, 1] {
            let (from, to) = (CVPixelBufferGetBaseAddressOfPlane(source, plane) as *const u8, CVPixelBufferGetBaseAddressOfPlane(&target, plane) as *mut u8);
            if from.is_null() || to.is_null() {
                continue;
            }
            let (pw, ph) = (CVPixelBufferGetWidthOfPlane(source, plane), CVPixelBufferGetHeightOfPlane(source, plane));
            let (from_stride, to_stride) = (CVPixelBufferGetBytesPerRowOfPlane(source, plane), CVPixelBufferGetBytesPerRowOfPlane(&target, plane));
            for row in 0..ph {
                if plane == 0 {
                    let src = std::slice::from_raw_parts(from.add(row * from_stride), pw);
                    let dst = std::slice::from_raw_parts_mut(to.add(row * to_stride), pw);
                    for (i, out) in dst.iter_mut().enumerate() {
                        *out = luma[src[if flip { pw - 1 - i } else { i }] as usize];
                    }
                } else {
                    let src = std::slice::from_raw_parts(from.add(row * from_stride), pw * 2);
                    let dst = std::slice::from_raw_parts_mut(to.add(row * to_stride), pw * 2);
                    let src = src.as_chunks::<2>().0;
                    for (i, out) in dst.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                        let pair = src[if flip { pw - 1 - i } else { i }];
                        out[0] = chroma[pair[0] as usize];
                        out[1] = chroma[pair[1] as usize];
                    }
                }
            }
        }
        CVPixelBufferUnlockBaseAddress(&target, CVPixelBufferLockFlags(0));
        CVPixelBufferUnlockBaseAddress(source, CVPixelBufferLockFlags::ReadOnly);
    }
    Some(target)
}
