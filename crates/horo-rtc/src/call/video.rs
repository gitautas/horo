//! Other people's cameras: each remote video track decoded on a thread of
//! its own, the newest picture per person kept in [`Screens`] for the UI.
//!
//! Which track is whose comes from the subscriber offer: LiveKit marks
//! each media line `a=msid:<participant sid>|<track sid> …`. A track that
//! lost packets (or never had a keyframe) shows nothing new until the
//! sender, asked with a PLI, sends a full picture.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use tokio::sync::mpsc;

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use super::uplink::{Rates, Uplink};

use crate::{
    Mid,
    livekit::proto,
    video::{Frame, VideoCodec, VideoEncoder, create_decoder, create_encoder, create_software_decoder},
};

pub(super) fn encode_codec_tag(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::Vp8 => 0,
        VideoCodec::H264 => 1,
    }
}

pub(super) fn decode_codec_tag(tag: u8) -> VideoCodec {
    match tag {
        1 => VideoCodec::H264,
        _ => VideoCodec::Vp8,
    }
}

/// Encoding limits for an outgoing video feed (camera or screen share).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoProfile {
    /// Reference bitrate in kbit/s (at 720p for camera, 1080p for screen).
    pub target_bitrate_kbps: u32,
    /// Upper clamp in kbit/s.
    pub max_bitrate_kbps: u32,
    /// Maximum frames per second to encode (5..=60).
    pub max_fps: u32,
}

impl VideoProfile {
    pub fn default_for(source: Source) -> Self {
        match source {
            Source::Camera => Self { target_bitrate_kbps: 1200, max_bitrate_kbps: 4000, max_fps: 30 },
            Source::Screen => Self { target_bitrate_kbps: 2500, max_bitrate_kbps: 6000, max_fps: 30 },
        }
    }

    fn min_interval(self) -> Duration {
        let fps = self.max_fps.clamp(5, 60) as u64;
        // Slightly under 1000/fps so a steady capture cadence at `fps` isn't
        // dropped by 1 ms timer jitter.
        Duration::from_millis((1000 / fps).saturating_sub(2).max(12))
    }
}

/// Which of our video tracks: the camera, or the shared screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    Camera,
    Screen,
}

/// What a feed hands the engine: which track (and whether its VP8 backup),
/// which codec, which simulcast layer, the RTP time and one encoded frame.
pub(super) type VideoPacket = (Source, bool, VideoCodec, Option<&'static str>, u64, Vec<u8>);

/// Where someone's shared screen is kept in [`Screens`], apart from their
/// camera (which is under their identity).
pub fn screen_key(identity: &str) -> String {
    format!("{identity}/screen")
}

/// Live telemetry for one outgoing simulcast/screen encoder layer.
#[derive(Debug, Clone)]
pub struct EncoderLayerStats {
    pub rid: Option<&'static str>,
    pub codec: VideoCodec,
    pub backend: &'static str,
    pub hardware: bool,
    pub width: u32,
    pub height: u32,
    pub target_bitrate_kbps: u32,
    pub actual_bitrate_kbps: u32,
    pub fps: f32,
    pub frames_encoded: u64,
    pub keyframes: u64,
}

/// Live telemetry for one outgoing [`VideoFeed`] (camera or screen).
#[derive(Debug, Clone)]
pub struct VideoFeedStats {
    pub source: Source,
    pub active: bool,
    pub negotiated_codec: VideoCodec,
    pub profile: VideoProfile,
    /// How much we can upload in all, in kbit/s, as last estimated.
    pub upload_kbps: Option<u32>,
    pub layers: Vec<EncoderLayerStats>,
}

/// Live telemetry for one incoming remote video decoder.
#[derive(Debug, Clone)]
pub struct DecoderStats {
    pub identity: String,
    pub codec: VideoCodec,
    pub backend: &'static str,
    pub hardware: bool,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub frames_decoded: u64,
    pub decode_errors: u64,
}

struct RateWindow {
    window_start: Instant,
    window_frames: u32,
    window_bytes: u64,
    last_fps: f32,
    last_kbps: u32,
    total_frames: u64,
    total_keyframes: u64,
}

impl RateWindow {
    fn new(now: Instant) -> Self {
        Self { window_start: now, window_frames: 0, window_bytes: 0, last_fps: 0.0, last_kbps: 0, total_frames: 0, total_keyframes: 0 }
    }

    fn record(&mut self, now: Instant, bytes: usize, keyframe: bool) {
        self.total_frames += 1;
        if keyframe {
            self.total_keyframes += 1;
        }
        self.window_frames += 1;
        self.window_bytes += bytes as u64;
        let elapsed = now.duration_since(self.window_start);
        if elapsed >= Duration::from_secs(1) {
            let secs = elapsed.as_secs_f32();
            self.last_fps = self.window_frames as f32 / secs;
            self.last_kbps = ((self.window_bytes as f64 * 8.0) / (f64::from(secs) * 1000.0)).round() as u32;
            self.window_start = now;
            self.window_frames = 0;
            self.window_bytes = 0;
        }
    }

    fn rates(&self, now: Instant) -> (f32, u32) {
        let elapsed = now.duration_since(self.window_start);
        // Any picture since would have started a new window: it has stopped.
        if elapsed >= Duration::from_secs(2) {
            return (0.0, 0);
        }
        if self.last_fps > 0.0 || self.window_frames == 0 {
            (self.last_fps, self.last_kbps)
        } else {
            let secs = elapsed.as_secs_f32().max(0.05);
            (self.window_frames as f32 / secs, ((self.window_bytes as f64 * 8.0) / (f64::from(secs) * 1000.0)).round() as u32)
        }
    }
}

/// One of our video tracks on its way out: pictures in, H.264 (hardware) or
/// VP8 frames to the engine. The camera goes three times over (a quarter,
/// half and the whole picture: simulcast, so each viewer gets the size they
/// show it at); a screen once, at a higher rate, as its text has to stay
/// readable. Lives wherever the pictures arrive (the capture's thread).
pub struct VideoFeed {
    source: Source,
    profile: VideoProfile,
    /// One encoder a layer, smallest first.
    encoders: Vec<Option<Box<dyn VideoEncoder>>>,
    /// Per-layer encoding rate counters.
    rates: Vec<RateWindow>,
    /// Active outgoing codec (updated by the engine once SDP negotiates).
    codec: Arc<AtomicU8>,
    started: Instant,
    last: Option<Instant>,
    /// Last wall-clock time a keyframe was forced, so slow encoders (< 30 fps)
    /// still emit a keyframe every few seconds rather than waiting 90 frames.
    last_keyframe: Option<Instant>,
    packets: mpsc::UnboundedSender<VideoPacket>,
    /// The track is on in the call (pictures pushed while it's off are
    /// dropped).
    pub(super) on: Arc<AtomicBool>,
    /// The next picture should be a keyframe (a new viewer, a loss).
    pub(super) keyframe: Arc<AtomicBool>,
    /// Which layers someone is watching (bit `i` = layer `i`); the others
    /// aren't encoded at all.
    layers_on: Arc<AtomicU8>,
    /// `layers_on` as of the last picture, to key a layer that comes back.
    prev_layers: u8,
    /// The layers watched in the VP8 backup of an H.264 track (by people
    /// who can't decode H.264): encoded again in VP8, on encoders of their own.
    backup_layers_on: Arc<AtomicU8>,
    backup_encoders: Vec<Option<Box<dyn VideoEncoder>>>,
    backup_rates: Vec<RateWindow>,
    prev_backup_layers: u8,
    /// Where the bitrates come from, and those the encoders are set to.
    uplink: Uplink,
    set: Rates,
}

/// Every layer on: before the server has said who watches what.
pub(super) const ALL_LAYERS: u8 = 0b111;

/// A codec by the name LiveKit gives it ("vp8", "h264", "video/H264").
pub(super) fn codec_named(name: &str) -> Option<VideoCodec> {
    let name = name.rsplit('/').next().unwrap_or(name);
    if name.eq_ignore_ascii_case("h264") {
        Some(VideoCodec::H264)
    } else if name.eq_ignore_ascii_case("vp8") {
        Some(VideoCodec::Vp8)
    } else {
        None
    }
}

/// LiveKit's name for a codec.
pub(super) fn codec_name(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::Vp8 => "vp8",
    }
}

/// The layers of a `layers`-layer track that someone is subscribed to, as
/// bits (smallest first), from LiveKit's `SubscribedQualityUpdate`. LOW,
/// MEDIUM and HIGH are layers 0, 1 and 2 as we published them; a track with
/// fewer layers serves the higher qualities from its largest.
///
/// With `codec`, only what's watched in that codec counts (a track sent in a
/// primary codec and a backup has a set of layers in each); a server that
/// names no codecs is taken to mean `primary`.
pub(super) fn subscribed_layers(update: &proto::SubscribedQualityUpdate, layers: usize, codec: Option<(VideoCodec, bool)>) -> u8 {
    let top = layers.clamp(1, 8) - 1;
    #[allow(deprecated)]
    let legacy = update.subscribed_qualities.iter();
    let qualities: Vec<&proto::SubscribedQuality> = match codec {
        _ if update.subscribed_codecs.is_empty() => match codec {
            Some((_, false)) => Vec::new(),
            _ => legacy.collect(),
        },
        None => update.subscribed_codecs.iter().flat_map(|c| &c.qualities).collect(),
        Some((codec, _)) => update.subscribed_codecs.iter().filter(|c| codec_named(&c.codec) == Some(codec)).flat_map(|c| &c.qualities).collect(),
    };
    qualities
        .into_iter()
        .filter(|q| q.enabled)
        .filter_map(|q| match q.quality() {
            proto::VideoQuality::Low => Some(0),
            proto::VideoQuality::Medium => Some(1),
            proto::VideoQuality::High => Some(2),
            proto::VideoQuality::Off => None,
        })
        .fold(0, |mask, layer: usize| mask | 1 << layer.min(top))
}

impl VideoFeed {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        source: Source,
        profile: VideoProfile,
        packets: mpsc::UnboundedSender<VideoPacket>,
        on: Arc<AtomicBool>,
        keyframe: Arc<AtomicBool>,
        codec: Arc<AtomicU8>,
        layers_on: Arc<AtomicU8>,
        backup_layers_on: Arc<AtomicU8>,
        uplink: Uplink,
    ) -> VideoFeed {
        let layers = match source {
            Source::Camera => super::CAMERA_LAYERS.len(),
            Source::Screen => 1,
        };
        let now = Instant::now();
        VideoFeed {
            source,
            profile,
            encoders: (0..layers).map(|_| None).collect(),
            rates: (0..layers).map(|_| RateWindow::new(now)).collect(),
            codec,
            started: now,
            last: None,
            last_keyframe: None,
            packets,
            on,
            keyframe,
            layers_on,
            prev_layers: 0,
            backup_layers_on,
            backup_encoders: (0..layers).map(|_| None).collect(),
            backup_rates: (0..layers).map(|_| RateWindow::new(now)).collect(),
            prev_backup_layers: 0,
            uplink,
            set: Rates::default(),
        }
    }

    /// Snapshot live encoder stats for the RTC debug view.
    pub fn stats(&self) -> VideoFeedStats {
        let now = Instant::now();
        let active = self.on.load(Ordering::Relaxed);
        let negotiated_codec = decode_codec_tag(self.codec.load(Ordering::Relaxed));
        let mut layers = Vec::new();
        let sets = self.encoders.iter().zip(&self.rates).chain(self.backup_encoders.iter().zip(&self.backup_rates));
        for (n, (slot, rate)) in sets.enumerate() {
            let i = n % self.encoders.len();
            let Some(enc) = slot else { continue };
            let (width, height) = enc.size();
            let rid = match self.source {
                Source::Camera => super::CAMERA_LAYERS.get(i).copied(),
                Source::Screen => None,
            };
            let (fps, actual_bitrate_kbps) = rate.rates(now);
            layers.push(EncoderLayerStats {
                rid,
                codec: enc.codec(),
                backend: enc.backend_name(),
                hardware: enc.is_hardware(),
                width,
                height,
                target_bitrate_kbps: self.set[n / self.encoders.len()][i],
                actual_bitrate_kbps,
                fps,
                frames_encoded: rate.total_frames,
                keyframes: rate.total_keyframes,
            });
        }
        VideoFeedStats { source: self.source, active, negotiated_codec, profile: self.profile, upload_kbps: self.uplink.estimate(), layers }
    }

    /// The bitrate for a picture size, in proportion to a reference (with
    /// a floor, as tiny pictures still cost): a camera about 1.2 Mbit/s at
    /// 720p by default, a screen 2.5 at 1080p, scaled by `self.profile`.
    fn bitrate(&self, width: u32, height: u32) -> u32 {
        let reference: u64 = match self.source {
            Source::Camera => 1280 * 720,
            Source::Screen => 1920 * 1080,
        };
        let kbps = u64::from(self.profile.target_bitrate_kbps.clamp(150, 8000));
        let cap = self.profile.max_bitrate_kbps.clamp(150, 8000);
        ((u64::from(width) * u64::from(height) * kbps / reference) as u32).clamp(100, cap)
    }

    /// Whether a picture arriving now would be encoded at all: the track is
    /// on, the frame-rate cap lets it through and someone watches a layer.
    /// For capture to skip converting pictures [`VideoFeed::push`] would drop.
    pub fn wants(&self) -> bool {
        if !self.on.load(Ordering::Relaxed) || self.last.is_some_and(|at| at.elapsed() < self.profile.min_interval()) {
            return false;
        }
        let all = (1u8 << self.encoders.len()) - 1;
        let backup = if decode_codec_tag(self.codec.load(Ordering::Relaxed)) == VideoCodec::Vp8 { 0 } else { self.backup_layers_on.load(Ordering::Relaxed) };
        (self.layers_on.load(Ordering::Relaxed) | backup) & all != 0
    }

    /// Encode and send one picture (capped to `profile.max_fps`; extras are dropped).
    pub fn push(&mut self, frame: &Frame) {
        if !self.on.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        if self.last.is_some_and(|at| now.duration_since(at) < self.profile.min_interval()) {
            return;
        }
        self.last = Some(now);
        let elapsed = now.duration_since(self.started);
        let rtp = (elapsed.as_micros() * 9 / 100) as u64;
        let all = (1u8 << self.encoders.len()) - 1;
        let desired_codec = decode_codec_tag(self.codec.load(Ordering::Relaxed));
        // Only the layers someone watches and the upload has room for; with
        // none, nothing at all.
        let mask = self.layers_on.load(Ordering::Relaxed) & all;
        // A VP8 backup only exists beside another codec.
        let backup_mask = if desired_codec == VideoCodec::Vp8 { 0 } else { self.backup_layers_on.load(Ordering::Relaxed) & all };
        let wanted: Rates = [mask, backup_mask].map(|mask| {
            std::array::from_fn(|i| {
                if mask & (1 << i) == 0 {
                    return 0;
                }
                let smaller = self.encoders.len() - 1 - i;
                self.bitrate(frame.width >> smaller, frame.height >> smaller)
            })
        });
        let sent = self.rates.iter().chain(&self.backup_rates).map(|r| r.rates(now).1).sum();
        let granted = self.uplink.grant(self.source, wanted, sent, now);
        let [mask, backup_mask] = granted.map(|layers| (0..3).filter(|&i| layers[i] > 0).fold(0u8, |mask, i| mask | 1 << i));
        let resumed = mask & !self.prev_layers != 0 || backup_mask & !self.prev_backup_layers != 0;
        self.prev_layers = mask;
        self.prev_backup_layers = backup_mask;
        let wanted = mask | backup_mask;
        if wanted == 0 {
            return;
        }
        let on = |i: usize| wanted & (1 << i) != 0;
        // The pictures for each watched layer, smallest first, with their
        // index and rid. The quarter is made from the half.
        let half;
        let quarter;
        let pictures: Vec<(usize, &Frame, Option<&'static str>)> = match self.source {
            Source::Camera => {
                half = (on(0) || on(1)).then(|| frame.half());
                quarter = on(0).then(|| half.as_ref().map(Frame::half)).flatten();
                let mut pictures = Vec::with_capacity(3);
                if let Some(quarter) = &quarter {
                    pictures.push((0, quarter, Some(super::CAMERA_LAYERS[0])));
                }
                if let Some(half) = half.as_ref().filter(|_| on(1)) {
                    pictures.push((1, half, Some(super::CAMERA_LAYERS[1])));
                }
                if on(2) {
                    pictures.push((2, frame, Some(super::CAMERA_LAYERS[2])));
                }
                pictures
            }
            Source::Screen => vec![(0, frame, None)],
        };
        // All layers key together: a viewer switched between them needs one,
        // and so does one that starts watching a layer that was paused.
        let periodic_key = self.last_keyframe.is_none_or(|at| now.duration_since(at) >= MAX_KEYFRAME_INTERVAL);
        let missing = |encoders: &[Option<Box<dyn VideoEncoder>>], mask: u8| pictures.iter().any(|&(i, ..)| mask & (1 << i) != 0 && encoders[i].is_none());
        let mut keyframe = self.keyframe.swap(false, Ordering::Relaxed) || resumed || missing(&self.encoders, mask) || missing(&self.backup_encoders, backup_mask) || periodic_key;
        keyframe |= prepare_encoders(self.source, &mut self.encoders, &pictures, mask, desired_codec, &granted[0], &mut self.set[0]);
        keyframe |= prepare_encoders(self.source, &mut self.backup_encoders, &pictures, backup_mask, VideoCodec::Vp8, &granted[1], &mut self.set[1]);
        // Encode the layers side by side, each single-threaded: libvpx's own
        // row threads spin on small pictures, separate layers never wait on
        // each other. The largest layer runs here, the rest on scoped threads.
        let at_ms = elapsed.as_millis() as i64;
        let mut jobs = Vec::new();
        for (backup, encoders, mask) in [(false, &mut self.encoders, mask), (true, &mut self.backup_encoders, backup_mask)] {
            for (i, slot) in encoders.iter_mut().enumerate() {
                if mask & (1 << i) == 0 {
                    continue;
                }
                if let (Some(encoder), Some(&(_, layer, rid))) = (slot.as_mut(), pictures.iter().find(|p| p.0 == i)) {
                    jobs.push((backup, i, rid, encoder, layer));
                }
            }
        }
        let results = std::thread::scope(|scope| {
            let last = jobs.pop();
            let spawned: Vec<_> = jobs
                .into_iter()
                .map(|(backup, i, rid, encoder, layer)| scope.spawn(move || (backup, i, rid, encoder.codec(), encoder.encode(layer, at_ms, keyframe))))
                .collect();
            let mine = last.map(|(backup, i, rid, encoder, layer)| (backup, i, rid, encoder.codec(), encoder.encode(layer, at_ms, keyframe)));
            let mut out: Vec<_> = spawned.into_iter().filter_map(|h| h.join().ok()).collect();
            out.extend(mine);
            out
        });
        for (backup, i, rid, codec, result) in results {
            match result {
                Ok(packets) => {
                    let rates = if backup { &mut self.backup_rates } else { &mut self.rates };
                    for packet in packets {
                        rates[i].record(now, packet.data.len(), packet.keyframe);
                        let _ = self.packets.send((self.source, backup, codec, rid, rtp, packet.data));
                    }
                }
                Err(e) => tracing::warn!("{:?} ({rid:?}{}): {e}", self.source, if backup { ", backup" } else { "" }),
            }
        }
        if keyframe {
            self.last_keyframe = Some(now);
        }
    }
}

/// Make sure each layer in `mask` has an encoder for `codec` at its
/// picture's size (falling back to VP8 if `codec` can't be had) and its
/// bitrate; `set` is what each is at. Returns whether any encoder is new, so
/// the frame has to be a keyframe.
fn prepare_encoders(source: Source, encoders: &mut [Option<Box<dyn VideoEncoder>>], pictures: &[(usize, &Frame, Option<&'static str>)], mask: u8, codec: VideoCodec, bitrates: &[u32; 3], set: &mut [u32; 3]) -> bool {
    let mut fresh = false;
    for &(i, layer, rid) in pictures {
        if mask & (1 << i) == 0 {
            continue;
        }
        let bitrate = bitrates[i];
        if let Some(encoder) = encoders[i].as_mut().filter(|e| e.size() == (layer.width, layer.height) && e.codec() == codec) {
            // The estimate moves all the time: follow it in steps of 5%.
            if bitrate.abs_diff(set[i]) * 20 > set[i] {
                match encoder.set_bitrate(bitrate) {
                    Ok(()) => tracing::debug!("{source:?} ({rid:?}): {} → {bitrate} kbps", set[i]),
                    Err(e) => tracing::warn!("{source:?} ({rid:?}): {e}"),
                }
                set[i] = bitrate;
            }
            continue;
        }
        let created = create_encoder(codec, layer.width, layer.height, bitrate).or_else(|e| {
            if codec != VideoCodec::Vp8 {
                tracing::warn!("{source:?} ({rid:?}): {e}; falling back to VP8");
                create_encoder(VideoCodec::Vp8, layer.width, layer.height, bitrate)
            } else {
                Err(e)
            }
        });
        match created {
            Ok(encoder) => {
                tracing::info!(
                    "{source:?} ({rid:?}): {} {}x{} @ {bitrate} kbps via {} (hardware={})",
                    encoder.codec(),
                    layer.width,
                    layer.height,
                    encoder.backend_name(),
                    encoder.is_hardware()
                );
                encoders[i] = Some(encoder);
                set[i] = bitrate;
                fresh = true;
            }
            Err(e) => {
                tracing::warn!("{source:?} ({rid:?}): {e}");
                encoders[i] = None;
            }
        }
    }
    fresh
}

/// The least time between two keyframe requests on one track: a sender
/// asked again before it could answer just wastes bandwidth.
const KEYFRAME_EVERY: Duration = Duration::from_millis(500);

/// Wall-clock ceiling between outgoing keyframes so slow encoders (< 30 fps)
/// still let new viewers lock on quickly instead of waiting for `kf_max_dist`.
const MAX_KEYFRAME_INTERVAL: Duration = Duration::from_secs(3);

/// Hardware decode failures in a row after which a track moves to a
/// software decoder (where its codec has one).
const HARDWARE_GIVE_UP: u32 = 8;

/// A decoded picture, numbered so a view can tell a new one from the one
/// it already drew.
#[derive(Clone)]
pub struct Picture {
    pub frame: Arc<Frame>,
    pub seq: u64,
    /// The picture as the UI draws it, made by the [`PictureHook`] on the
    /// thread that decoded it (so the window's thread doesn't have to).
    pub display: Option<Display>,
}

/// Whatever form the UI wants a picture in (a GPU-ready buffer, an image).
pub type Display = Arc<dyn std::any::Any + Send + Sync>;

/// What the UI hears of every new picture, on the thread that made it.
#[derive(Clone, Copy)]
pub struct PictureHook {
    /// Before it's stored: the picture made ready for drawing, if the UI
    /// wants that.
    pub prepare: fn(identity: &str, frame: &Frame) -> Option<Display>,
    /// Once it's stored: there's something new to draw.
    pub stored: fn(),
}

static PICTURE_HOOK: std::sync::OnceLock<PictureHook> = std::sync::OnceLock::new();

/// Set, once, what's called with every new picture (see [`PictureHook`]).
pub fn set_picture_hook(hook: PictureHook) {
    let _ = PICTURE_HOOK.set(hook);
}

/// The newest picture from each person's camera, by identity, plus live
/// decoder telemetry for the RTC debug view. Cheap to clone; read from any thread.
#[derive(Clone, Default)]
pub struct Screens {
    pictures: Arc<Mutex<HashMap<String, Picture>>>,
    decoders: Arc<Mutex<HashMap<String, DecoderStats>>>,
}

impl Screens {
    pub fn get(&self, identity: &str) -> Option<Picture> {
        self.pictures.lock().ok()?.get(identity).cloned()
    }

    pub fn set(&self, identity: &str, frame: Frame) {
        static NEXT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        // Outside the lock: the hook may convert the whole picture.
        let hook = PICTURE_HOOK.get();
        let display = hook.and_then(|hook| (hook.prepare)(identity, &frame));
        if let Ok(mut map) = self.pictures.lock() {
            let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
            map.insert(identity.to_owned(), Picture { frame: Arc::new(frame), seq, display });
        }
        if let Some(hook) = hook {
            (hook.stored)();
        }
    }

    pub(super) fn set_decoder_stats(&self, identity: &str, stats: DecoderStats) {
        if let Ok(mut map) = self.decoders.lock() {
            map.insert(identity.to_owned(), stats);
        }
    }

    /// Snapshot live decoder telemetry for all active remote video tracks.
    pub fn decoder_stats(&self) -> Vec<DecoderStats> {
        let mut out: Vec<DecoderStats> = self.decoders.lock().map(|m| m.values().cloned().collect()).unwrap_or_default();
        out.sort_by(|a, b| a.identity.cmp(&b.identity));
        out
    }

    pub fn remove(&self, identity: &str) {
        if let Ok(mut map) = self.pictures.lock() {
            map.remove(identity);
        }
        if let Ok(mut map) = self.decoders.lock() {
            map.remove(identity);
        }
    }

    pub(super) fn clear(&self) {
        if let Ok(mut map) = self.pictures.lock() {
            map.clear();
        }
        if let Ok(mut map) = self.decoders.lock() {
            map.clear();
        }
    }
}

/// Which participant and track each media line carries, from an SDP offer.
pub fn owners(sdp: &str) -> HashMap<String, (String, String)> {
    let mut out = HashMap::new();
    let mut mid = None;
    for line in sdp.lines() {
        let line = line.trim();
        if line.starts_with("m=") {
            mid = None;
        } else if let Some(m) = line.strip_prefix("a=mid:") {
            mid = Some(m.to_owned());
        } else if let Some(msid) = line.strip_prefix("a=msid:")
            && let Some(mid) = &mid
            && let Some(stream) = msid.split_whitespace().next()
        {
            let (participant, track) = stream.split_once('|').unwrap_or((stream, ""));
            out.insert(mid.clone(), (participant.to_owned(), track.to_owned()));
        }
    }
    out
}

struct Track {
    /// Whose it is.
    identity: String,
    codec: VideoCodec,
    frames: Backlog,
    /// Waiting for a keyframe: nothing decodes until one comes.
    awaiting_key: bool,
    last_request: Option<Instant>,
}

/// Every remote video track on the subscriber connection.
pub(super) struct Receiver {
    tracks: HashMap<Mid, Track>,
    pub screens: Screens,
    /// Decode threads ask for a keyframe here (a frame that wouldn't
    /// decode); the engine passes it on.
    pub broken: mpsc::UnboundedSender<Mid>,
}

impl Receiver {
    pub fn new(screens: Screens, broken: mpsc::UnboundedSender<Mid>) -> Receiver {
        Receiver { tracks: HashMap::new(), screens, broken }
    }

    /// One frame from `mid`, sent by `identity`. Returns whether a
    /// keyframe should be asked for now.
    pub fn frame(&mut self, mid: Mid, codec: VideoCodec, identity: &str, data: Arc<[u8]>, keyframe: bool, contiguous: bool) -> bool {
        let now = Instant::now();
        let broken = self.broken.clone();
        let screens = self.screens.clone();
        if self.tracks.get(&mid).is_some_and(|t| t.identity != identity || t.codec != codec) {
            self.tracks.remove(&mid);
        }
        let track = self.tracks.entry(mid).or_insert_with(|| Track {
            identity: identity.to_owned(),
            codec,
            frames: spawn_decoder(mid, codec, identity.to_owned(), screens, broken),
            awaiting_key: true,
            last_request: None,
        });
        if keyframe {
            track.awaiting_key = false;
        } else if !contiguous {
            track.awaiting_key = true;
        }
        if !track.awaiting_key && !track.frames.push(data, keyframe, now) {
            tracing::info!("{identity}: decoding is over {TOO_LATE:?} behind; skipping to a new keyframe");
            track.awaiting_key = true;
        }
        // A decoder that hasn't taken anything since it was given up on is
        // still busy: a keyframe now would only go stale too.
        track.awaiting_key && !track.frames.stuck() && Self::due(track, now)
    }

    /// Drop any existing decoder on `mid_str` (called when a subscriber SDP
    /// offer reuses a `mid` for a new participant/track, e.g. after rejoin).
    pub fn reset_mid(&mut self, mid_str: &str) {
        self.tracks.retain(|m, _| m.to_string() != mid_str);
    }

    /// A decode failed: wait for, and ask for, a keyframe.
    pub fn broke(&mut self, mid: Mid) -> bool {
        match self.tracks.get_mut(&mid) {
            Some(track) => {
                track.awaiting_key = true;
                Self::due(track, Instant::now())
            }
            None => false,
        }
    }

    fn due(track: &mut Track, now: Instant) -> bool {
        if track.last_request.is_some_and(|at| now.duration_since(at) < KEYFRAME_EVERY) {
            return false;
        }
        track.last_request = Some(now);
        true
    }

    /// `identity` has no camera on any more (or left): forget its picture.
    pub fn gone(&mut self, identity: &str) {
        self.tracks.retain(|_, t| t.identity != identity);
        self.screens.remove(identity);
    }

    /// A new subscriber connection: every track starts over.
    pub fn reset(&mut self) {
        self.tracks.clear();
        self.screens.clear();
    }
}

/// Decoding this far behind skips ahead when a keyframe comes along.
const LATE: Duration = Duration::from_millis(200);

/// Decoding this far behind won't catch up by itself: drop what's waiting and
/// ask for a keyframe. A short stall is better decoded through, which is
/// quicker than a round trip.
const TOO_LATE: Duration = Duration::from_secs(1);

/// While decoding is behind, show a picture this often, not every one.
const SHOW_EVERY: Duration = Duration::from_millis(100);

/// One track's frames on their way to its decoder thread. Dropping it ends
/// the thread.
struct Backlog(Arc<(Mutex<Waiting>, Condvar)>);

#[derive(Default)]
struct Waiting {
    /// With when each came.
    frames: VecDeque<(Arc<[u8]>, Instant)>,
    /// Emptied for being too late, and the decoder hasn't been back since.
    stuck: bool,
    closed: bool,
}

impl Waiting {
    /// Queue a frame. False if decoding is so far behind that everything
    /// waiting was dropped, this frame too: only a keyframe can follow.
    fn push(&mut self, data: Arc<[u8]>, keyframe: bool, now: Instant) -> bool {
        let behind = self.frames.front().map_or(Duration::ZERO, |&(_, at)| now.duration_since(at));
        if keyframe && behind >= LATE {
            self.frames.clear();
        } else if behind >= TOO_LATE {
            self.frames.clear();
            self.stuck = true;
            return false;
        }
        self.frames.push_back((data, now));
        true
    }

    /// The next frame, and whether more wait behind it.
    fn pop(&mut self) -> Option<(Arc<[u8]>, bool)> {
        self.stuck = false;
        let (data, _) = self.frames.pop_front()?;
        Some((data, !self.frames.is_empty()))
    }
}

impl Backlog {
    fn push(&self, data: Arc<[u8]>, keyframe: bool, now: Instant) -> bool {
        let kept = self.0.0.lock().unwrap().push(data, keyframe, now);
        self.0.1.notify_one();
        kept
    }

    fn stuck(&self) -> bool {
        self.0.0.lock().unwrap().stuck
    }
}

impl Drop for Backlog {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().closed = true;
        self.0.1.notify_one();
    }
}

/// The decoder thread's end of a [`Backlog`]: wait for the next frame; `None`
/// once the track is gone.
fn next_frame((waiting, arrived): &(Mutex<Waiting>, Condvar)) -> Option<(Arc<[u8]>, bool)> {
    let mut waiting = waiting.lock().unwrap();
    loop {
        if waiting.closed {
            return None;
        }
        if let Some(next) = waiting.pop() {
            return Some(next);
        }
        waiting = arrived.wait(waiting).unwrap();
    }
}

/// A thread decoding one track's frames in order, ending when the track
/// is dropped.
fn spawn_decoder(mid: Mid, codec: VideoCodec, identity: String, screens: Screens, broken: mpsc::UnboundedSender<Mid>) -> Backlog {
    let backlog = Backlog(Arc::default());
    let waiting = backlog.0.clone();
    std::thread::Builder::new()
        .name(format!("{codec} {identity}"))
        .spawn(move || {
            let mut decoder = match create_decoder(codec) {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!("{identity}: no {codec} decoder: {e}");
                    return;
                }
            };
            let mut size = (0, 0);
            let mut rate = RateWindow::new(Instant::now());
            let mut decode_errors = 0u64;
            // Hardware failures in a row with nothing decoded in between.
            let mut failing = 0u32;
            let mut shown: Option<Instant> = None;
            while let Some((data, more)) = next_frame(&waiting) {
                let result = decoder.decode(&data);
                if result.is_ok() {
                    failing = 0;
                }
                match result {
                    Ok(Some(frame)) => {
                        let now = Instant::now();
                        rate.record(now, data.len(), false);
                        // Which layer the server sends shows as a size change.
                        if size != (frame.width, frame.height) {
                            size = (frame.width, frame.height);
                            tracing::info!("{identity}: receiving {}x{} ({codec} via {}, hardware={})", size.0, size.1, decoder.backend_name(), decoder.is_hardware());
                        }
                        let (fps, _) = rate.rates(now);
                        screens.set_decoder_stats(
                            &identity,
                            DecoderStats {
                                identity: identity.clone(),
                                codec,
                                backend: decoder.backend_name(),
                                hardware: decoder.is_hardware(),
                                width: frame.width,
                                height: frame.height,
                                fps,
                                frames_decoded: rate.total_frames,
                                decode_errors,
                            },
                        );
                        // With a newer one already waiting, getting this one
                        // ready to draw only puts us further behind.
                        if !more || shown.is_none_or(|at| now.duration_since(at) >= SHOW_EVERY) {
                            shown = Some(now);
                            screens.set(&identity, frame);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        decode_errors += 1;
                        tracing::debug!("{identity}: {e}");
                        failing += 1;
                        // A GPU that keeps failing a stream (a driver bug, a
                        // feature it lacks) hands it to software for good.
                        if decoder.is_hardware()
                            && failing >= HARDWARE_GIVE_UP
                            && let Some(software) = create_software_decoder(codec)
                        {
                            tracing::warn!("{identity}: {} {codec} failed {failing} times in a row ({e}); decoding with {} instead", decoder.backend_name(), software.backend_name());
                            decoder = software;
                            failing = 0;
                        }
                        let _ = broken.send(mid);
                    }
                }
            }
        })
        .expect("spawning a decoder thread");
    backlog
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quality_update(codecs: &[(&str, &[(proto::VideoQuality, bool)])]) -> proto::SubscribedQualityUpdate {
        proto::SubscribedQualityUpdate {
            track_sid: "TR_x".into(),
            subscribed_codecs: codecs
                .iter()
                .map(|(codec, qualities)| proto::SubscribedCodec {
                    codec: (*codec).into(),
                    qualities: qualities.iter().map(|&(q, enabled)| proto::SubscribedQuality { quality: q as i32, enabled }).collect(),
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn watched_qualities_become_layer_bits() {
        use proto::VideoQuality::{High, Low, Medium};
        let nobody = quality_update(&[("vp8", &[(Low, false), (Medium, false), (High, false)])]);
        assert_eq!(subscribed_layers(&nobody, 3, None), 0);
        let small = quality_update(&[("vp8", &[(Low, true), (Medium, false), (High, false)])]);
        assert_eq!(subscribed_layers(&small, 3, None), 0b001);
        let big_and_small = quality_update(&[("vp8", &[(Low, true), (Medium, false), (High, true)])]);
        assert_eq!(subscribed_layers(&big_and_small, 3, None), 0b101);
        // Codecs are merged: we send one, whichever the server names.
        let split = quality_update(&[("h264", &[(Medium, true)]), ("vp8", &[(High, true)])]);
        assert_eq!(subscribed_layers(&split, 3, None), 0b110);
        // A single-layer track (a screen) serves every quality from layer 0.
        assert_eq!(subscribed_layers(&small, 1, None), 0b1);
        assert_eq!(subscribed_layers(&nobody, 1, None), 0);
        // Per codec: H.264 is ours, VP8 the backup.
        assert_eq!(subscribed_layers(&split, 3, Some((VideoCodec::H264, true))), 0b010);
        assert_eq!(subscribed_layers(&split, 3, Some((VideoCodec::Vp8, false))), 0b100);
        let mime = quality_update(&[("video/H264", &[(Low, true)])]);
        assert_eq!(subscribed_layers(&mime, 3, Some((VideoCodec::H264, true))), 0b001);
        assert_eq!(subscribed_layers(&mime, 3, Some((VideoCodec::Vp8, false))), 0);
    }

    #[test]
    #[allow(deprecated)]
    fn older_servers_send_bare_qualities() {
        let update = proto::SubscribedQualityUpdate {
            subscribed_qualities: vec![proto::SubscribedQuality { quality: proto::VideoQuality::Medium as i32, enabled: true }],
            ..Default::default()
        };
        assert_eq!(subscribed_layers(&update, 3, None), 0b010);
        // Bare qualities are the primary codec's; a backup gets none.
        assert_eq!(subscribed_layers(&update, 3, Some((VideoCodec::H264, true))), 0b010);
        assert_eq!(subscribed_layers(&update, 3, Some((VideoCodec::Vp8, false))), 0);
    }

    #[test]
    fn a_decoder_thats_behind_skips_ahead() {
        let start = Instant::now();
        let ms = |ms| start + Duration::from_millis(ms);
        let frame = |n: u8| -> Arc<[u8]> { vec![n].into() };
        let mut waiting = Waiting::default();
        // A short stall: everything is kept, in order, even past a keyframe.
        assert!(waiting.push(frame(0), true, ms(0)));
        assert!(waiting.push(frame(1), false, ms(33)));
        assert!(waiting.push(frame(2), true, ms(66)));
        assert_eq!(waiting.pop(), Some((frame(0), true)));
        assert_eq!(waiting.pop(), Some((frame(1), true)));
        assert_eq!(waiting.pop(), Some((frame(2), false)));
        assert_eq!(waiting.pop(), None);
        // Behind: a keyframe replaces what waits before it.
        assert!(waiting.push(frame(3), false, ms(1000)));
        assert!(waiting.push(frame(4), false, ms(1300)));
        assert!(waiting.push(frame(5), true, ms(1400)));
        assert_eq!(waiting.pop(), Some((frame(5), false)));
        // Far behind with none in sight: nothing is kept, until the decoder
        // is back for more.
        assert!(waiting.push(frame(6), false, ms(2000)));
        assert!(waiting.push(frame(7), false, ms(2900)));
        assert!(!waiting.push(frame(8), false, ms(3000)));
        assert!(waiting.stuck && waiting.frames.is_empty());
        assert_eq!(waiting.pop(), None);
        assert!(!waiting.stuck);
    }

    #[test]
    fn dropping_a_track_ends_its_decoder() {
        let backlog = Backlog(Arc::default());
        let waiting = backlog.0.clone();
        let thread = std::thread::spawn(move || next_frame(&waiting));
        drop(backlog);
        assert_eq!(thread.join().unwrap(), None);
    }

    #[test]
    fn media_lines_are_matched_to_participants() {
        let sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\na=msid:PA_one|TR_a TR_a\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:1\r\na=msid:PA_two|TR_b TR_b\r\nm=application 9 x\r\na=mid:2\r\n";
        let owners = owners(sdp);
        assert_eq!(owners.get("0"), Some(&("PA_one".to_owned(), "TR_a".to_owned())));
        assert_eq!(owners.get("1"), Some(&("PA_two".to_owned(), "TR_b".to_owned())));
        assert!(!owners.contains_key("2"));
    }
}
