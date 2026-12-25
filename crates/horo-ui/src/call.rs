//! Voice calls in the app, on horo's own engine (`horo_rtc::call`), the way
//! src/lib/call.ts runs them in the WebView build: one call at a time,
//! joining another leaves the first; MatrixRTC membership through
//! `horo_rtc::matrixrtc`, refreshed hourly, withdrawn on leaving.
//!
//! The store holds what the UI draws ([`CallView`]) and the engine's
//! handles ([`Live`]); the engine's events come back through a channel and
//! are folded into the view on gpui's executor. Audio only for now: the
//! engine has no video yet.

use std::{collections::HashMap, sync::{Arc, Mutex}, time::{Duration, Instant}};

use gpui::{AppContext as _, Context};
use horo_rtc::call::{
    Call, CallEvent, CallOptions, Joined, MediaConfig, Participant, TokenSource, View,
    devices::{self, AudioDevices, RunningAudio},
};
use horo_rtc::audio::gate::GateReading;
use horo_rtc::MEMBERSHIP_REFRESH;
use matrix_sdk::ruma::OwnedRoomId;

use crate::{backend::Backend, store::Store};


/// What our own camera's picture is kept under, among the call's images.
#[cfg(not(apple))]
pub const OWN_CAMERA: &str = "own-camera";

/// How long a shared screen may go without a new picture before its last one
/// is sent again.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
const STILL_SCREEN: Duration = Duration::from_millis(500);

/// Keep a shared screen that isn't changing on its way. The capture only has
/// a picture when something moves, but someone who starts watching (or whose
/// VP8 backup was only just asked for) needs one now. Told of every picture
/// captured; ends when the sender is dropped, with the capture.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn resend_still_screen(feed: Arc<Mutex<horo_rtc::call::VideoFeed>>, own_screen: horo_rtc::call::Screens) -> std::sync::mpsc::Sender<()> {
    use std::sync::mpsc::RecvTimeoutError;
    let (pushed, captured) = std::sync::mpsc::channel();
    let resend = move || {
        // Nothing to repeat before the first picture.
        if captured.recv().is_err() {
            return;
        }
        loop {
            match captured.recv_timeout(STILL_SCREEN) {
                Ok(()) => {}
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(last) = own_screen.get(OWN_SCREEN)
                        && let Ok(mut feed) = feed.lock()
                    {
                        feed.push(&last.frame);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    };
    if let Err(e) = std::thread::Builder::new().name("horo-still-screen".into()).spawn(resend) {
        tracing::warn!("a still screen won't be sent again: {e}");
    }
    pushed
}

/// What our own shared screen's picture is kept under, in [`Live::own_screen`].
pub const OWN_SCREEN: &str = "own-screen";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallStatus {
    Connecting,
    Connected,
    Reconnecting,
    Failed(String),
}

/// Louder than this (dBFS), with the gate open, is speech: the floor for
/// when the gate is off and always open.
const SPEAKING_DB: f32 = -50.;
/// How long our ring stays lit after the last loud reading, so it doesn't
/// flicker between words.
const SPEAKING_HOLD: Duration = Duration::from_millis(250);

/// Which tile is shown big in the call stage.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FocusMode {
    /// Follow the first shared screen automatically, or show the grid when
    /// nobody is sharing.
    #[default]
    Auto,
    /// Show this tile big until it leaves or the user clicks it again.
    Pinned(String),
    /// Show everyone alike in a grid, even while a screen is shared.
    Grid,
}

/// Right-click context menu target for a remote call participant.
#[derive(Debug, Clone)]
pub struct ParticipantMenu {
    pub identity: String,
    pub user_id: String,
    pub name: String,
    pub avatar: Option<String>,
    pub at: gpui::Point<gpui::Pixels>,
}

/// Which of the four viewport corners the floating mini call window docks into.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PipCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    #[default]
    BottomRight,
}

impl PipCorner {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TopLeft => "topLeft",
            Self::TopRight => "topRight",
            Self::BottomLeft => "bottomLeft",
            Self::BottomRight => "bottomRight",
        }
    }

    pub fn from_pref(s: &str) -> Self {
        match s {
            "topLeft" => Self::TopLeft,
            "topRight" => Self::TopRight,
            "bottomLeft" => Self::BottomLeft,
            _ => Self::BottomRight,
        }
    }
}

/// Snapshot of live call network & audio stats for the connection stats popover.
#[derive(Debug, Clone)]
pub struct CallStatsSnapshot {
    pub status: CallStatus,
    pub tracks: usize,
    pub jitter_ms: u32,
    pub packets_received: u64,
    pub packets_lost: u64,
    pub echo_cancelling: bool,
    pub echo_delay_ms: Option<i32>,
    pub video_streams: usize,
}

/// Detailed live media diagnostics for the hidden RTC debug overlay.
#[derive(Debug, Clone)]
pub struct RtcDebugSnapshot {
    pub platform_backend: &'static str,
    pub hw_h264_available: bool,
    pub vp8_forced: bool,
    pub preferred_codec: horo_rtc::video::VideoCodec,
    pub active_call: Option<ActiveCallDebug>,
}

/// Per-call live media telemetry inside [`RtcDebugSnapshot`].
#[derive(Debug, Clone)]
pub struct ActiveCallDebug {
    pub room_name: String,
    pub status: CallStatus,
    pub identity: String,
    pub participants: usize,
    pub audio_bitrate_kbps: u32,
    pub audio_tracks: usize,
    pub jitter_ms: u32,
    pub packets_received: u64,
    pub packets_lost: u64,
    pub echo_cancelling: bool,
    pub echo_delay_ms: Option<i32>,
    pub camera_feed: Option<horo_rtc::call::VideoFeedStats>,
    pub screen_feed: Option<horo_rtc::call::VideoFeedStats>,
    pub decoders: Vec<horo_rtc::call::DecoderStats>,
}

/// Which edge or corner of the floating mini call window is being dragged to resize it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipResizeEdge {
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// Default, minimum, and maximum outer `(width, height)` of the floating mini call window (design px).
pub const PIP_DEFAULT_SIZE: (f32, f32) = (360., 296.);
pub const PIP_MIN_SIZE: (f32, f32) = (260., 210.);
pub const PIP_MAX_SIZE: (f32, f32) = (960., 760.);
/// Inset from the viewport's left, right, and bottom edges when docked in a corner (design px).
pub const PIP_CORNER_INSET: f32 = 18.;
/// Inset from the top edge when docked in a top corner (clears macOS traffic lights).
#[cfg(target_os = "macos")]
pub const PIP_TOP_INSET: f32 = 44.;
#[cfg(not(target_os = "macos"))]
pub const PIP_TOP_INSET: f32 = 18.;
/// Minimum margin keeping the floating call window inside the viewport (design px).
pub const PIP_MARGIN: f32 = 12.;

/// The `(right, bottom)` inset for docking a call window of `size` into `corner`.
pub fn pip_corner_pos(corner: PipCorner, size: (f32, f32), viewport: (f32, f32)) -> (f32, f32) {
    let right = match corner {
        PipCorner::TopRight | PipCorner::BottomRight => PIP_CORNER_INSET,
        PipCorner::TopLeft | PipCorner::BottomLeft => (viewport.0 - size.0 - PIP_CORNER_INSET).max(PIP_MARGIN),
    };
    let bottom = match corner {
        PipCorner::BottomLeft | PipCorner::BottomRight => PIP_CORNER_INSET,
        PipCorner::TopLeft | PipCorner::TopRight => (viewport.1 - size.1 - PIP_TOP_INSET).max(PIP_MARGIN),
    };
    (right, bottom)
}

/// Which of the four corners is closest to the floating window's current center.
pub fn nearest_pip_corner(rb: (f32, f32), size: (f32, f32), viewport: (f32, f32)) -> PipCorner {
    let center_x = viewport.0 - rb.0 - size.0 * 0.5;
    let center_y = viewport.1 - rb.1 - size.1 * 0.5;
    match (center_x < viewport.0 * 0.5, center_y < viewport.1 * 0.5) {
        (true, true) => PipCorner::TopLeft,
        (false, true) => PipCorner::TopRight,
        (true, false) => PipCorner::BottomLeft,
        (false, false) => PipCorner::BottomRight,
    }
}

/// Clamp the floating call window's `(right, bottom)` position and outer `(width, height)`
/// so it always stays within the viewport bounds.
pub fn clamp_pip_rect(pos: (f32, f32), size: (f32, f32), viewport: (f32, f32)) -> ((f32, f32), (f32, f32)) {
    let max_w = (viewport.0 - PIP_MARGIN * 2.).min(PIP_MAX_SIZE.0).max(PIP_MIN_SIZE.0);
    let max_h = (viewport.1 - PIP_MARGIN * 2.).min(PIP_MAX_SIZE.1).max(PIP_MIN_SIZE.1);
    let w = size.0.clamp(PIP_MIN_SIZE.0, max_w);
    let h = size.1.clamp(PIP_MIN_SIZE.1, max_h);
    let right = pos.0.clamp(PIP_MARGIN, (viewport.0 - w - PIP_MARGIN).max(PIP_MARGIN));
    let bottom = pos.1.clamp(PIP_MARGIN, (viewport.1 - h - PIP_MARGIN).max(PIP_MARGIN));
    ((right, bottom), (w, h))
}

/// Compute the new `((right, bottom), (width, height))` while dragging `edge` from
/// `start_mouse` to `mouse`, keeping the opposite edge(s) anchored in place.
pub fn resize_pip_rect(
    edge: PipResizeEdge,
    start_mouse: (f32, f32),
    start_rb: (f32, f32),
    start_size: (f32, f32),
    mouse: (f32, f32),
    viewport: (f32, f32),
) -> ((f32, f32), (f32, f32)) {
    let dx = mouse.0 - start_mouse.0;
    let dy = mouse.1 - start_mouse.1;
    let max_w = (viewport.0 - PIP_MARGIN * 2.).min(PIP_MAX_SIZE.0).max(PIP_MIN_SIZE.0);
    let max_h = (viewport.1 - PIP_MARGIN * 2.).min(PIP_MAX_SIZE.1).max(PIP_MIN_SIZE.1);

    let (new_w, new_right) = match edge {
        PipResizeEdge::Left | PipResizeEdge::TopLeft | PipResizeEdge::BottomLeft => {
            let avail_w = (viewport.0 - start_rb.0 - PIP_MARGIN).min(max_w).max(PIP_MIN_SIZE.0);
            let w = (start_size.0 - dx).clamp(PIP_MIN_SIZE.0, avail_w);
            (w, start_rb.0)
        }
        PipResizeEdge::Right | PipResizeEdge::TopRight | PipResizeEdge::BottomRight => {
            let avail_w = (start_size.0 + start_rb.0 - PIP_MARGIN).min(max_w).max(PIP_MIN_SIZE.0);
            let w = (start_size.0 + dx).clamp(PIP_MIN_SIZE.0, avail_w);
            let dw = w - start_size.0;
            (w, (start_rb.0 - dw).max(PIP_MARGIN))
        }
        PipResizeEdge::Top | PipResizeEdge::Bottom => (start_size.0, start_rb.0),
    };

    let (new_h, new_bottom) = match edge {
        PipResizeEdge::Top | PipResizeEdge::TopLeft | PipResizeEdge::TopRight => {
            let avail_h = (viewport.1 - start_rb.1 - PIP_MARGIN).min(max_h).max(PIP_MIN_SIZE.1);
            let h = (start_size.1 - dy).clamp(PIP_MIN_SIZE.1, avail_h);
            (h, start_rb.1)
        }
        PipResizeEdge::Bottom | PipResizeEdge::BottomLeft | PipResizeEdge::BottomRight => {
            let avail_h = (start_size.1 + start_rb.1 - PIP_MARGIN).min(max_h).max(PIP_MIN_SIZE.1);
            let h = (start_size.1 + dy).clamp(PIP_MIN_SIZE.1, avail_h);
            let dh = h - start_size.1;
            (h, (start_rb.1 - dh).max(PIP_MARGIN))
        }
        PipResizeEdge::Left | PipResizeEdge::Right => (start_size.1, start_rb.1),
    };

    ((new_right, new_bottom), (new_w, new_h))
}

/// Where moving or resizing the mini call window started, in design pixels.
#[derive(Debug, Clone, Copy)]
struct PipAnchor {
    mouse: (f32, f32),
    /// Its `(right, bottom)` offset.
    rb: (f32, f32),
    size: (f32, f32),
}

/// Whether the mini call window's top edge stays put while `edge` is dragged,
/// rather than its bottom one. It's drawn shorter than its stored height when
/// its video leaves room, and that room is on the side that moves.
fn pip_hangs_from_top(edge: PipResizeEdge, docked: PipCorner) -> bool {
    match edge {
        PipResizeEdge::Bottom | PipResizeEdge::BottomLeft | PipResizeEdge::BottomRight => true,
        PipResizeEdge::Top | PipResizeEdge::TopLeft | PipResizeEdge::TopRight => false,
        PipResizeEdge::Left | PipResizeEdge::Right => matches!(docked, PipCorner::TopLeft | PipCorner::TopRight),
    }
}

/// The call, as the UI draws it.
#[derive(Debug, Clone)]
pub struct CallView {
    pub room_id: String,
    pub status: CallStatus,
    pub muted: bool,
    /// We hear nobody (and, while it lasts, send nothing).
    pub deafened: bool,
    /// Which tile is shown big (auto-focusing a screen share by default).
    pub focus: FocusMode,
    /// The call fills the window.
    pub fullscreen: bool,
    /// Our camera is on.
    pub camera: bool,
    /// We're sharing our screen.
    pub sharing: bool,
    /// Our identity in the room (`@user:server:DEVICE`), once connected.
    pub identity: Option<String>,
    /// Everyone else.
    pub participants: Vec<Participant>,
    /// Per-participant local playback volume (`0.0` = muted, `1.0` = 100%, up to `2.0`).
    pub participant_volumes: std::collections::HashMap<String, f32>,
    /// Per-participant local playback volume for screen-share audio (`0.0` = muted, `1.0` = 100%, up to `2.0`).
    pub screen_audio_volumes: std::collections::HashMap<String, f32>,
    /// Whether the per-user call volume mixer popover is open.
    pub mixer_open: bool,
    /// Whether the call soundboard popover is open.
    pub soundboard_open: bool,
    /// Whether the call connection stats popover is open.
    pub stats_open: bool,
    /// Remote participant identities whose screen share the user has opted in to watch.
    pub watching_screens: std::collections::HashSet<String>,
    /// User minimized the bottom-right mini call modal.
    pub pip_hidden: bool,
    /// The pointer is over the mini call window: its controls show.
    pub pip_hovered: bool,
    /// Call is popped out into its own OS window.
    pub popped_out: bool,
    /// Which of the four viewport corners the floating mini call window rests in.
    pub pip_corner: PipCorner,
    /// Live `(right, bottom)` offset in design pixels while dragging or resizing.
    pub pip_pos: Option<(f32, f32)>,
    /// Custom outer `(width, height)` in design pixels for the resizable mini call window.
    pub pip_size: Option<(f32, f32)>,
    /// Where moving the mini call window started, at the size it's drawn. Set
    /// on every press of its header, moved or not.
    pip_drag_anchor: Option<PipAnchor>,
    /// Where a resize of it started, at its stored size, and by which edge.
    pip_resize_anchor: Option<(PipResizeEdge, PipAnchor)>,
    /// Identities speaking now, by the server's ear (ours is ignored: it
    /// arrives late, see `self_speaking`).
    pub speaking: Vec<String>,
    /// We're talking, by our own microphone: at once, where the server's
    /// word lags by a few hundred milliseconds.
    pub self_speaking: bool,
    /// When the microphone last sounded like speech.
    loud_at: Option<Instant>,
    /// The microphone's latest level and whether the gate lets it through
    /// (for the meter in settings; read without a redraw of its own).
    pub mic: Option<horo_rtc::audio::gate::GateReading>,
}

impl CallView {
    /// A call that's just being joined.
    fn new(room_id: String, muted: bool, deafened: bool, pip_corner: PipCorner, pip_size: Option<(f32, f32)>) -> CallView {
        CallView {
            room_id,
            status: CallStatus::Connecting,
            muted,
            deafened,
            focus: FocusMode::Auto,
            fullscreen: false,
            camera: false,
            sharing: false,
            identity: None,
            participants: Vec::new(),
            participant_volumes: std::collections::HashMap::new(),
            screen_audio_volumes: std::collections::HashMap::new(),
            mixer_open: false,
            soundboard_open: false,
            stats_open: false,
            watching_screens: std::collections::HashSet::new(),
            pip_hidden: false,
            pip_hovered: false,
            popped_out: false,
            pip_corner,
            pip_pos: None,
            pip_size,
            pip_drag_anchor: None,
            pip_resize_anchor: None,
            speaking: Vec::new(),
            self_speaking: false,
            loud_at: None,
            mic: None,
        }
    }

    pub fn is_live(&self) -> bool {
        !matches!(self.status, CallStatus::Failed(_))
    }

    /// True while the user is actively dragging the floating call window to another corner.
    pub fn is_pip_dragging(&self) -> bool {
        self.pip_drag_anchor.is_some() && self.pip_pos.is_some()
    }

    /// The `(right, bottom)` offset to draw the mini call window at, when it's
    /// `drawn` in size and `stored_h` was asked for as its height.
    pub fn pip_offset(&self, drawn: (f32, f32), stored_h: f32, viewport: (f32, f32)) -> (f32, f32) {
        match (self.pip_pos, self.pip_resize_anchor) {
            (None, _) => pip_corner_pos(self.pip_corner, drawn, viewport),
            (Some((right, bottom)), Some((edge, _))) if pip_hangs_from_top(edge, self.pip_corner) => (right, bottom + stored_h - drawn.1),
            (Some(pos), Some(_)) => pos,
            (Some(pos), None) => clamp_pip_rect(pos, drawn, viewport).0,
        }
    }

    fn begin_pip_drag(&mut self, mouse: (f32, f32), rb: (f32, f32), size: (f32, f32)) {
        self.pip_resize_anchor = None;
        self.pip_drag_anchor = Some(PipAnchor { mouse, rb, size });
    }

    fn begin_pip_resize(&mut self, edge: PipResizeEdge, mouse: (f32, f32), rb: (f32, f32), drawn: (f32, f32), viewport: (f32, f32)) {
        let (_, size) = clamp_pip_rect(rb, self.pip_size.unwrap_or(PIP_DEFAULT_SIZE), viewport);
        let bottom = if pip_hangs_from_top(edge, self.pip_corner) { rb.1 + drawn.1 - size.1 } else { rb.1 };
        // A press of the header that moved nothing leaves its anchor behind,
        // which would make this a move as well.
        self.pip_drag_anchor = None;
        self.pip_resize_anchor = Some((edge, PipAnchor { mouse, rb: (rb.0, bottom), size }));
    }

    fn move_pip_resize(&mut self, mouse: (f32, f32), viewport: (f32, f32)) {
        let Some((edge, start)) = self.pip_resize_anchor else { return };
        let (rb, size) = resize_pip_rect(edge, start.mouse, start.rb, start.size, mouse, viewport);
        self.pip_size = Some(size);
        self.pip_pos = Some(rb);
    }

    /// Whether `user_id` is talking (any of their devices).
    pub fn is_speaking(&self, user_id: &str) -> bool {
        if self.identity.as_deref().map(user_of) == Some(user_id) {
            return self.self_speaking;
        }
        self.speaking.iter().any(|identity| user_of(identity) == user_id)
    }

    /// Take in a microphone reading; whether our speaking changed.
    fn heard(&mut self, reading: GateReading, ptt: bool, now: Instant) -> bool {
        if ptt {
            let speaking = !self.muted && !self.deafened;
            return std::mem::replace(&mut self.self_speaking, speaking) != speaking;
        }
        if reading.open && reading.level > SPEAKING_DB && !self.muted && !self.deafened {
            self.loud_at = Some(now);
        }
        let speaking = self.loud_at.is_some_and(|at| now.duration_since(at) < SPEAKING_HOLD);
        std::mem::replace(&mut self.self_speaking, speaking) != speaking
    }
}

/// The engine's handles for the call in progress.
pub struct Live {
    room_id: OwnedRoomId,
    call: Call,
    audio: RunningAudio,
    refresher: Option<tokio::task::AbortHandle>,
    /// Everyone's camera, newest picture each.
    pub screens: horo_rtc::call::Screens,
    /// How big each of them is drawn (see [`Store::ask_for_shown_sizes`]).
    pub shown: crate::shown::Shown,
    /// The newest picture of the screen we share, for our own tile.
    pub own_screen: horo_rtc::call::Screens,
    /// Where our camera's and screen's pictures go.
    feed: Arc<Mutex<horo_rtc::call::VideoFeed>>,
    #[cfg_attr(not(screen_share), allow(dead_code))]
    screen_feed: Arc<Mutex<horo_rtc::call::VideoFeed>>,
    /// Outgoing screen-share audio feed (48 kHz mono PCM).
    #[cfg_attr(not(screen_share), allow(dead_code))]
    screen_audio_feed: Arc<Mutex<horo_rtc::call::ScreenAudioFeed>>,
    /// Resolved RTC config (`.well-known` → Space → room `im.horo.rtc_config`).
    rtc_config: horo_core::matrix::spaces::RtcConfigDto,
    /// We rang the room; play ringback until someone joins or we hang up.
    ringing: bool,
    ringback: Option<crate::sounds::Ringback>,
    /// The screen, while it's shared.
    #[cfg(screen_share)]
    pub screen: Option<crate::screen::ScreenShare>,
    /// Our camera, while it's on (and its picture, for our own tile).
    #[cfg(camera)]
    pub camera: Option<crate::camera::Camera>,
    /// The camera switched to for this call only (a phone's other one),
    /// instead of the one chosen in settings: the next call starts with
    /// that again, not with the back camera.
    #[cfg(all(camera, not(desktop)))]
    flipped: Option<String>,
    /// Global Push-to-Talk watcher (e.g. X11 on Linux) while PTT is enabled.
    global_ptt: Option<crate::ptt::GlobalPtt>,
}

/// Map a resolved `im.horo.rtc_config` onto `horo-rtc`'s encoder parameters.
fn media_config_from_rtc(cfg: &horo_core::matrix::spaces::RtcConfigDto) -> MediaConfig {
    let mut m = MediaConfig::default();
    if let Some(kbps) = cfg.audio_bitrate_kbps {
        m.audio_bitrate_bps = kbps.saturating_mul(1000).clamp(12_000, 128_000);
    }
    if let Some(kbps) = cfg.screen_audio_bitrate_kbps {
        m.screen_audio_bitrate_bps = kbps.saturating_mul(1000).clamp(12_000, 128_000);
    }
    if let Some(kbps) = cfg.camera_bitrate_kbps {
        m.camera_bitrate_kbps = kbps.clamp(150, 6000);
    }
    if let Some(fps) = cfg.camera_max_fps {
        m.camera_max_fps = fps.clamp(5, 60);
    }
    if let Some(kbps) = cfg.screen_bitrate_kbps {
        m.screen_bitrate_kbps = kbps.clamp(250, 8000);
    }
    if let Some(fps) = cfg.screen_max_fps {
        m.screen_max_fps = fps.clamp(5, 60);
    }
    m
}

/// Clamp the user's preferred screen-share quality to the Space/homeserver caps.
#[cfg(screen_share)]
fn effective_screen_quality(
    pref: crate::prefs::ScreenQuality,
    cfg: &horo_core::matrix::spaces::RtcConfigDto,
) -> crate::prefs::ScreenQuality {
    use crate::prefs::ScreenQuality;
    let mut q = pref;
    if cfg.screen_max_resolution.as_deref() == Some("720p") {
        q = ScreenQuality::Hd720p30;
    }
    if cfg.screen_max_fps.is_some_and(|fps| fps < 60) && q == ScreenQuality::Fhd1080p60 {
        q = ScreenQuality::Fhd1080p30;
    }
    q
}

/// The Matrix user in a MatrixRTC identity: `@user:server:DEVICE` minus
/// the device. User ids have a colon of their own, so it's the last one.
pub fn user_of(identity: &str) -> &str {
    match identity.rsplit_once(':') {
        Some((user, device)) if user.contains(':') && !device.is_empty() => user,
        _ => identity,
    }
}

impl Store {
    /// Join the call in `room_id`, leaving any other first. Already in it,
    /// this does nothing.
    pub fn join_call(&mut self, room_id: String, cx: &mut Context<Self>) {
        let muted = self.prefs.push_to_talk;
        self.join_call_as(room_id, muted, false, cx);
    }

    /// [`Self::join_call`], starting muted or deafened: coming back into a
    /// call after a restart the way it was left.
    pub fn join_call_as(&mut self, room_id: String, muted: bool, deafened: bool, cx: &mut Context<Self>) {
        if self.call.as_ref().is_some_and(|c| c.room_id == room_id && c.is_live()) {
            return;
        }
        // Trying again: what went wrong last time needn't cover the call.
        if cfg!(not(desktop)) && self.call.as_ref().is_some_and(|c| !c.is_live()) {
            self.dismiss_banner(cx);
        }
        self.leave_call(cx);
        self.stop_ringing(cx);
        let Ok(room) = OwnedRoomId::try_from(room_id.as_str()) else { return };
        let start_muted = muted || deafened || self.prefs.push_to_talk;
        let saved_corner = PipCorner::from_pref(&self.prefs.pip_corner);
        let saved_size = self.prefs.pip_size;
        self.call = Some(CallView::new(room_id.clone(), start_muted, deafened, saved_corner, saved_size));
        cx.notify();

        let gate_threshold = self.effective_gate_threshold();
        let devices = AudioDevices { input: self.prefs.audio_input.clone(), output: self.prefs.audio_output.clone(), cancel_echo: true };
        let parent_space = self
            .space_for_room(&room_id)
            .and_then(|s| OwnedRoomId::try_from(s.as_str()).ok());
        let backend = Backend::global(cx);
        let task = backend.run({
            let (state, room) = (backend.state.clone(), room.clone());
            async move {
                let core = state.core().await.map_err(|e| e.to_string())?;
                let rtc_config = horo_core::matrix::spaces::resolve_rtc_config(&core, &room, parent_space.as_deref()).await;
                let focus_override = rtc_config.livekit_service_url.clone();
                let credentials = horo_rtc::join_with_focus(&core, &room, false, focus_override.clone())
                    .await
                    .map_err(|e| e.to_string())?;
                let ringing = credentials.ringing;
                // A rejoin after the token expires gets a fresh one the way
                // the first came; our membership is still there, so this
                // rings nobody.
                let refresh: TokenSource = {
                    let (core, room, focus_override) = (core.clone(), room.clone(), focus_override.clone());
                    Arc::new(move || {
                        let (core, room, focus_override) = (core.clone(), room.clone(), focus_override.clone());
                        Box::pin(async move {
                            horo_rtc::join_with_focus(&core, &room, false, focus_override)
                                .await
                                .map(|c| c.jwt)
                                .map_err(|e| e.to_string())
                        })
                    })
                };
                let media = media_config_from_rtc(&rtc_config);
                let options = CallOptions { refresh_token: Some(refresh), gate_threshold, muted: start_muted, media, screens_on_request: true, ..Default::default() };
                let joined = match Call::connect(&credentials.livekit_url, &credentials.jwt, options).await {
                    Ok(joined) => joined,
                    Err(e) => {
                        let _ = horo_rtc::leave(&core, &room).await;
                        return Err(format!("couldn't connect to the call: {e}"));
                    }
                };
                let Joined { call, microphone, speaker, events, screens, camera, screen, screen_audio } = joined;
                let audio = match devices::start(microphone, speaker, devices) {
                    Ok(audio) => audio,
                    Err(e) => {
                        call.leave().await;
                        let _ = horo_rtc::leave(&core, &room).await;
                        return Err(format!("couldn't start your microphone or speaker: {e}"));
                    }
                };
                Ok((call, audio, events, screens, camera, screen, screen_audio, ringing, rtc_config))
            }
        });

        cx.spawn(async move |this, cx| {
            let outcome = task.await.map_err(|e| e.to_string()).and_then(|r| r);
            let Ok(Some(mut events)) = this.update(cx, |store, cx| {
                let still_wanted = store.call.as_ref().is_some_and(|c| c.room_id == room_id);
                match outcome {
                    Ok((call, audio, events, screens, feed, screen_feed, screen_audio_feed, ringing, rtc_config)) if still_wanted => {
                        let backend = Backend::global(cx);
                        let refresher = backend.spawn({
                            let (state, room) = (backend.state.clone(), room.clone());
                            async move {
                                let mut every = tokio::time::interval(MEMBERSHIP_REFRESH);
                                every.tick().await;
                                loop {
                                    every.tick().await;
                                    let Ok(core) = state.core().await else { break };
                                    if let Err(e) = horo_rtc::refresh(&core, &room).await {
                                        tracing::warn!("refreshing the call membership: {e}");
                                    }
                                }
                            }
                        });
                        if let Some(view) = &mut store.call {
                            view.identity = Some(call.identity.clone());
                        }
                        call.set_attenuation(store.prefs.audio_attenuation);
                        for gone in audio.fallen_back() {
                            tracing::info!("the chosen {} wouldn't open ({}); using the system default", gone.which, gone.reason);
                            store.show_banner(
                                crate::store::Tone::Info,
                                format!("your chosen {} isn't available, so the call is using the system default.", gone.which),
                                cx,
                            );
                        }
                        store.call_live = Some(Live {
                            room_id: room,
                            call,
                            audio,
                            refresher: Some(refresher),
                            screens,
                            shown: Default::default(),
                            own_screen: Default::default(),
                            feed: Arc::new(Mutex::new(feed)),
                            screen_feed: Arc::new(Mutex::new(screen_feed)),
                            screen_audio_feed: Arc::new(Mutex::new(screen_audio_feed)),
                            rtc_config,
                            ringing,
                            ringback: None,
                            #[cfg(camera)]
                            camera: None,
                            #[cfg(all(camera, not(desktop)))]
                            flipped: None,
                            #[cfg(screen_share)]
                            screen: None,
                            global_ptt: None,
                        });
                        // Muting or deafening while it connected only reached the view.
                        if let (Some(live), Some(view)) = (&store.call_live, &store.call) {
                            live.call.set_muted(view.muted);
                            if view.deafened {
                                live.call.set_deafened(true);
                            }
                        }
                        store.sync_global_ptt(cx);
                        store.ask_for_shown_sizes(cx);
                        cx.notify();
                        Some(events)
                    }
                    // Left (or moved on) while it was connecting.
                    Ok((call, audio, _, screens, feed, screen_feed, screen_audio_feed, _, rtc_config)) => {
                        store.hang_up(
                            Live {
                                room_id: room,
                                call,
                                audio,
                                refresher: None,
                                screens,
                                shown: Default::default(),
                                own_screen: Default::default(),
                                feed: Arc::new(Mutex::new(feed)),
                                screen_feed: Arc::new(Mutex::new(screen_feed)),
                                screen_audio_feed: Arc::new(Mutex::new(screen_audio_feed)),
                                rtc_config,
                                ringing: false,
                                ringback: None,
                                #[cfg(camera)]
                                camera: None,
                                #[cfg(all(camera, not(desktop)))]
                                flipped: None,
                                #[cfg(screen_share)]
                                screen: None,
                                global_ptt: None,
                            },
                            cx,
                        );
                        None
                    }
                    Err(error) => {
                        tracing::warn!("{error}");
                        if store.call.as_ref().is_some_and(|c| c.room_id == room_id) {
                            store.call_failed(error, cx);
                        }
                        cx.notify();
                        None
                    }
                }
            }) else {
                return;
            };
            while let Some(event) = events.recv().await {
                if this.update(cx, |store, cx| store.on_call_event(&room_id, event, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Keep the call asking for each camera at the size it's shown here, for
    /// as long as the call lasts.
    fn ask_for_shown_sizes(&self, cx: &mut Context<Self>) {
        const EVERY: Duration = Duration::from_millis(250);
        let Some(room_id) = self.call_live.as_ref().map(|l| l.room_id.clone()) else { return };
        let mut asked: HashMap<String, View> = HashMap::new();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(EVERY).await;
                let going = this.update(cx, |store, _| {
                    let Some(live) = store.call_live.as_ref().filter(|l| l.room_id == room_id) else { return false };
                    let cameras = store.call.iter().flat_map(|c| &c.participants).filter(|p| p.camera);
                    for p in cameras {
                        let view = live.shown.view(&p.identity, Instant::now());
                        if asked.get(&p.identity) != Some(&view) {
                            live.call.set_view(&p.identity, view);
                            asked.insert(p.identity.clone(), view);
                        }
                    }
                    true
                });
                if !going.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_call_event(&mut self, room_id: &str, event: CallEvent, cx: &mut Context<Self>) {
        let Some(view) = self.call.as_mut().filter(|c| c.room_id == room_id) else { return };
        match event {
            CallEvent::Connected => {
                let first_connect = view.status != CallStatus::Connected;
                view.status = CallStatus::Connected;
                if first_connect {
                    crate::sounds::play_call_cue(crate::sounds::CallCue::Join, self.prefs.notification_volume, self.prefs.audio_output.clone());
                }
                // We rang them; play ringback until they pick up.
                if view.participants.is_empty()
                    && let Some(live) = &mut self.call_live
                    && live.ringing
                    && live.ringback.is_none()
                {
                    live.ringback = Some(crate::sounds::start_ringback(self.prefs.notification_volume, self.prefs.audio_output.clone()));
                }
            }
            CallEvent::Reconnected { .. } => view.status = CallStatus::Connected,
            CallEvent::Reconnecting { .. } => view.status = CallStatus::Reconnecting,
            CallEvent::Participants(participants) => {
                if !participants.is_empty()
                    && let Some(live) = &mut self.call_live
                {
                    // Someone picked up (or was already there): stop ringing.
                    live.ringing = false;
                    live.ringback = None;
                }
                if view.status == CallStatus::Connected {
                    let joined = participants.iter().any(|p| !view.participants.iter().any(|old| old.identity == p.identity));
                    let left = view.participants.iter().any(|old| !participants.iter().any(|p| p.identity == old.identity));
                    if joined {
                        crate::sounds::play_call_cue(crate::sounds::CallCue::PeerJoin, self.prefs.notification_volume, self.prefs.audio_output.clone());
                    } else if left {
                        crate::sounds::play_call_cue(crate::sounds::CallCue::PeerLeave, self.prefs.notification_volume, self.prefs.audio_output.clone());
                    }
                }
                // Once every screen share stops, return to Auto so the next one
                // takes focus automatically.
                if view.focus == FocusMode::Grid && !participants.iter().any(|p| p.screen) {
                    view.focus = FocusMode::Auto;
                }
                // Apply remembered per-user voice and screen-share audio volumes for newly seen participants.
                for p in &participants {
                    let uid = user_of(&p.identity);
                    if !view.participant_volumes.contains_key(&p.identity)
                        && let Some(&vol) = self.prefs.user_volumes.get(uid)
                    {
                        view.participant_volumes.insert(p.identity.clone(), vol);
                        if let Some(live) = &self.call_live {
                            live.call.set_participant_volume(&p.identity, vol);
                        }
                    }
                    if !view.screen_audio_volumes.contains_key(&p.identity)
                        && let Some(&vol) = self.prefs.user_screen_volumes.get(uid)
                    {
                        view.screen_audio_volumes.insert(p.identity.clone(), vol);
                        if let Some(live) = &self.call_live {
                            live.call.set_screen_audio_volume(&p.identity, vol);
                        }
                    }
                }
                view.participants = participants;
            }
            CallEvent::Speaking(speaking) => {
                if view.speaking == speaking {
                    return;
                }
                view.speaking = speaking;
            }
            // Settings draws it every frame while it's open.
            // Settings draws it every frame while it's open; a redraw only
            // when our ring lights or goes out.
            CallEvent::Level(reading) => {
                view.mic = Some(reading);
                if !view.heard(reading, self.prefs.push_to_talk, Instant::now()) {
                    return;
                }
            }
            CallEvent::Ended(reason) => {
                tracing::info!("call ended: {reason}");
                self.call_failed(reason, cx);
                if let Some(live) = self.call_live.take() {
                    self.hang_up(live, cx);
                }
            }
        }
        cx.notify();
    }

    /// The call couldn't start, or ended by itself: the panel under the rooms
    /// says why. A phone doesn't show that next to a chat, so it's told there
    /// too.
    fn call_failed(&mut self, why: String, cx: &mut Context<Self>) {
        if cfg!(not(desktop)) {
            self.show_banner(crate::store::Tone::Error, why.clone(), cx);
        }
        if let Some(view) = &mut self.call {
            view.status = CallStatus::Failed(why);
        }
    }

    /// Leave the call, if there is one.
    pub fn leave_call(&mut self, cx: &mut Context<Self>) {
        let was_live = self.call.as_ref().is_some_and(|c| c.is_live());
        self.call = None;
        self.call_volume_sliders.clear();
        self.call_participant_menu = None;
        if let Some(live) = self.call_live.take() {
            self.hang_up(live, cx);
        }
        if was_live {
            crate::sounds::play_call_cue(crate::sounds::CallCue::Leave, self.prefs.notification_volume, self.prefs.audio_output.clone());
        }
        cx.notify();
    }

    /// Stop the engine and the devices, and withdraw our membership so
    /// other clients stop showing us in the call.
    fn hang_up(&mut self, live: Live, cx: &mut Context<Self>) {
        // The call's pictures go with it.
        #[cfg(not(apple))]
        crate::picture::forget_all(cx);
        let task = Self::hang_up_task(live, cx);
        cx.background_spawn(task).detach();
    }

    /// Hanging up as a future, for quitting, which waits for it.
    pub(crate) fn hang_up_task(live: Live, cx: &mut Context<Self>) -> impl std::future::Future<Output = ()> + use<> {
        let Live { room_id, call, audio, refresher, .. } = live;
        if let Some(refresher) = refresher {
            refresher.abort();
        }
        let backend = Backend::global(cx);
        let task = backend.run({
            let state = backend.state.clone();
            async move {
                call.leave().await;
                drop(audio);
                if let Ok(core) = state.core().await
                    && let Err(e) = horo_rtc::leave(&core, &room_id).await
                {
                    tracing::warn!("withdrawing the call membership: {e}");
                }
            }
        });
        async move {
            let _ = task.await;
        }
    }

    /// Restart into an update that's been installed. Mid-call this leaves
    /// the call first, the way quitting does: `relaunch` exits on the spot,
    /// and a session left behind in the room meets the new one under the
    /// same identity, which is how the others came to lose us after an
    /// update. Hanging up gets a few seconds; a slow network doesn't hold up
    /// the restart past that.
    pub fn restart_into_update(&mut self, cx: &mut Context<Self>) {
        fn restart_once() {
            static RESTART: std::sync::Once = std::sync::Once::new();
            RESTART.call_once(|| crate::updater::relaunch());
        }
        let snapshot = self.snapshot(cx);
        if let Err(e) = crate::resume::save(&Backend::global(cx).data_dir, &snapshot) {
            tracing::warn!("saving where we were for the restart: {e}");
        }
        self.call = None;
        let Some(live) = self.call_live.take() else {
            crate::updater::relaunch();
        };
        let hang_up = Self::hang_up_task(live, cx);
        cx.background_spawn(async move {
            hang_up.await;
            restart_once();
        })
        .detach();
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            restart_once();
        })
        .detach();
        cx.notify();
    }

    pub fn set_call_muted(&mut self, muted: bool, cx: &mut Context<Self>) {
        self.set_call_muted_cued(muted, true, cx);
    }

    /// [`Self::set_call_muted`], with the mute/unmute cue only if `cue`:
    /// Push-to-Talk flips this on every press and release, and a sound each
    /// time would be noise in your own ears.
    fn set_call_muted_cued(&mut self, muted: bool, cue: bool, cx: &mut Context<Self>) {
        let changed = self.call.as_ref().is_some_and(|v| v.muted != muted);
        if let Some(live) = &self.call_live {
            live.call.set_muted(muted);
        }
        if let Some(view) = &mut self.call {
            view.muted = muted;
            view.self_speaking = if self.prefs.push_to_talk {
                !muted && !view.deafened
            } else {
                view.self_speaking && !muted
            };
            view.loud_at = None;
        }
        if changed && cue {
            let cue = if muted { crate::sounds::CallCue::Mute } else { crate::sounds::CallCue::Unmute };
            crate::sounds::play_call_cue(cue, self.prefs.notification_volume, self.prefs.audio_output.clone());
        }
        cx.notify();
    }

    /// Stop (or start again) hearing the call. Deafening mutes us too, as
    /// someone who can't hear shouldn't be heard; undeafening leaves the
    /// microphone as it is.
    pub fn set_call_deafened(&mut self, deafened: bool, cx: &mut Context<Self>) {
        let changed = self.call.as_ref().is_some_and(|v| v.deafened != deafened);
        if let Some(live) = &self.call_live {
            live.call.set_deafened(deafened);
        }
        if let Some(view) = &mut self.call {
            view.deafened = deafened;
            view.self_speaking &= !deafened;
            view.loud_at = None;
        }
        if deafened {
            if let Some(live) = &self.call_live {
                live.call.set_muted(true);
            }
            if let Some(view) = &mut self.call {
                view.muted = true;
            }
        }
        if changed {
            let cue = if deafened { crate::sounds::CallCue::Deafen } else { crate::sounds::CallCue::Undeafen };
            crate::sounds::play_call_cue(cue, self.prefs.notification_volume, self.prefs.audio_output.clone());
        }
        cx.notify();
    }

    /// Adjust a remote participant's local volume (`0.0`..=`2.0`) in the active call,
    /// and remember it by Matrix user ID for future calls.
    pub fn set_participant_volume(&mut self, identity: String, volume: f32, cx: &mut Context<Self>) {
        self.adjust_volume(false, identity, volume, true, false, cx);
    }

    /// Adjust a remote participant's screen-share audio local volume (`0.0`..=`2.0`) in the active call,
    /// and remember it by Matrix user ID for future calls.
    pub fn set_screen_audio_volume(&mut self, identity: String, volume: f32, cx: &mut Context<Self>) {
        self.adjust_volume(true, identity, volume, true, false, cx);
    }

    /// The one place a participant's voice (or, `screen`, screen-share audio)
    /// volume changes: in the call now, in the view, and (`save`) in prefs.
    /// A change that didn't come from its slider (a mute or reset button)
    /// drops the slider, so the next draw makes it again at the new value.
    fn adjust_volume(&mut self, screen: bool, identity: String, volume: f32, save: bool, from_slider: bool, cx: &mut Context<Self>) {
        let clamped = volume.clamp(0.0, 2.0);
        let normal = (clamped - 1.0).abs() < 0.001;
        if let Some(live) = &self.call_live {
            if screen {
                live.call.set_screen_audio_volume(&identity, clamped);
            } else {
                live.call.set_participant_volume(&identity, clamped);
            }
        }
        if !from_slider {
            let key = if screen { horo_rtc::call::screen_key(&identity) } else { identity.clone() };
            self.call_volume_sliders.remove(&key);
        }
        let uid = user_of(&identity).to_owned();
        if let Some(view) = &mut self.call {
            let table = if screen { &mut view.screen_audio_volumes } else { &mut view.participant_volumes };
            if normal {
                table.remove(&identity);
            } else {
                table.insert(identity, clamped);
            }
        }
        if !save {
            cx.notify();
            return;
        }
        // Writes settings.json: once per change, not per pixel of a drag.
        self.update_prefs(
            |p| {
                let table = if screen { &mut p.user_screen_volumes } else { &mut p.user_volumes };
                if normal {
                    table.remove(&uid);
                } else {
                    table.insert(uid, clamped);
                }
            },
            cx,
        );
    }

    /// Move the call to a microphone or speaker just chosen (`before` is
    /// what prefs said until now). One that won't open leaves the call on
    /// the old one, and says so.
    pub(crate) fn follow_audio_devices(&mut self, before: (Option<String>, Option<String>), cx: &mut Context<Self>) {
        let Some(live) = &mut self.call_live else { return };
        let (input, output) = (self.prefs.audio_input.clone(), self.prefs.audio_output.clone());
        let mut failed = Vec::new();
        if input != before.0
            && let Err(e) = live.audio.set_input(input)
        {
            failed.push(format!("couldn't switch microphones: {e}"));
        }
        if output != before.1
            && let Err(e) = live.audio.set_output(output)
        {
            failed.push(format!("couldn't switch speakers: {e}"));
        }
        for why in failed {
            tracing::warn!("{why}");
            self.show_banner(crate::store::Tone::Error, why, cx);
        }
    }

    /// Effective noise-gate threshold for the current input mode:
    /// Push-to-Talk disables the noise gate so all audio goes out while held.
    pub fn effective_gate_threshold(&self) -> f32 {
        if self.prefs.push_to_talk {
            horo_rtc::audio::gate::GATE_OFF_DB
        } else {
            self.prefs.input_sensitivity
        }
    }

    /// Start, update, or stop the global Push-to-Talk watcher for the active call.
    fn sync_global_ptt(&mut self, cx: &mut Context<Self>) {
        let Some(live) = &mut self.call_live else { return };
        if !self.prefs.push_to_talk {
            live.global_ptt = None;
            return;
        }
        let key = self.prefs.ptt_key.clone();
        if let Some(ptt) = &live.global_ptt {
            ptt.set_key(key);
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        if let Some(ptt) = crate::ptt::GlobalPtt::start(key, move |active| {
            let _ = tx.send(active);
        }) {
            live.global_ptt = Some(ptt);
            cx.spawn(async move |this, cx| {
                while let Some(active) = rx.recv().await {
                    if this.update(cx, |store, cx| store.set_ptt_active(active, cx)).is_err() {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    /// React to switching between Voice Activity and Push-to-Talk (or changing
    /// the PTT keybind) mid-call.
    pub(crate) fn follow_input_mode(&mut self, before: (bool, String), cx: &mut Context<Self>) {
        let mode_changed = self.prefs.push_to_talk != before.0;
        let key_changed = self.prefs.ptt_key != before.1;
        if !mode_changed && !key_changed {
            return;
        }
        if mode_changed {
            self.ptt_release_epoch = self.ptt_release_epoch.wrapping_add(1);
            if let Some(live) = &self.call_live {
                live.call.set_gate_threshold(self.effective_gate_threshold());
            }
            if self.prefs.push_to_talk
                && self.call.as_ref().is_some_and(|c| c.is_live() && !c.muted)
            {
                self.set_call_muted(true, cx);
            }
        }
        self.sync_global_ptt(cx);
    }

    /// Set screen-share audio attenuation (`0.0..=1.0`): live in the call now,
    /// and (`save`) persisted for future calls.
    pub fn set_audio_attenuation(&mut self, amount: f32, save: bool, cx: &mut Context<Self>) {
        let clamped = amount.clamp(0.0, 1.0);
        if let Some(live) = &self.call_live {
            live.call.set_attenuation(clamped);
        }
        self.prefs.audio_attenuation = clamped;
        if save {
            self.prefs.save(&Backend::global(cx).data_dir);
        }
        cx.notify();
    }

    /// Toggle the call soundboard popover.
    pub fn toggle_call_soundboard(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = &mut self.call {
            view.soundboard_open = !view.soundboard_open;
            if view.soundboard_open {
                view.mixer_open = false;
                view.stats_open = false;
            }
            cx.notify();
        }
    }

    pub fn close_call_soundboard(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = &mut self.call
            && view.soundboard_open
        {
            view.soundboard_open = false;
            cx.notify();
        }
    }

    /// Play a built-in soundboard preset into the active call.
    pub fn play_soundboard_preset(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.prefs.soundboard_muted {
            return;
        }
        let Some(live) = &self.call_live else { return };
        let samples = crate::sounds::synthesize_soundboard(id);
        live.call.play_soundboard(samples, self.prefs.soundboard_volume);
        cx.notify();
    }

    /// Opt in to watching a remote participant's screen share ("Watch Stream").
    pub fn watch_screen(&mut self, identity: String, cx: &mut Context<Self>) {
        if let Some(view) = &mut self.call {
            view.watching_screens.insert(identity.clone());
            let key = horo_rtc::call::screen_key(&identity);
            // Whole, whatever size it's shown at: its text has to be readable.
            if let Some(live) = &self.call_live {
                live.call.set_view(&key, View::Size(1920, 1080));
            }
            view.focus = FocusMode::Pinned(key);
            cx.notify();
        }
    }

    /// Stop watching a remote participant's screen share.
    pub fn stop_watching_screen(&mut self, identity: &str, cx: &mut Context<Self>) {
        if let Some(view) = &mut self.call {
            view.watching_screens.remove(identity);
            let key = horo_rtc::call::screen_key(identity);
            if let Some(live) = &self.call_live {
                live.call.set_view(&key, View::Paused);
            }
            if matches!(&view.focus, FocusMode::Pinned(k) if k == &key) {
                view.focus = FocusMode::Grid;
            }
            cx.notify();
        }
    }

    /// Move the noise gate's threshold: in the call now, and (`save`) for
    /// calls to come.
    pub fn set_input_sensitivity(&mut self, db: f32, save: bool, cx: &mut Context<Self>) {
        if let Some(live) = &self.call_live
            && !self.prefs.push_to_talk
        {
            live.call.set_gate_threshold(db);
        }
        if save {
            self.update_prefs(|p| p.input_sensitivity = db, cx);
        } else {
            self.preview_prefs(|p| p.input_sensitivity = db, cx);
        }
    }

    /// Show a tile big, or go back to everyone alike.
    pub fn set_call_focus(&mut self, focus: FocusMode, cx: &mut Context<Self>) {
        if let Some(view) = &mut self.call {
            view.focus = focus;
            cx.notify();
        }
    }

    pub fn set_call_fullscreen(&mut self, on: bool, cx: &mut Context<Self>) {
        if let Some(view) = &mut self.call {
            view.fullscreen = on;
            if on {
                view.popped_out = false;
            }
            cx.notify();
        }
    }

    pub fn set_call_popped_out(&mut self, on: bool, cx: &mut Context<Self>) {
        if let Some(view) = &mut self.call {
            view.popped_out = on;
            if on {
                view.fullscreen = false;
                view.pip_hidden = false;
            }
            cx.notify();
        }
    }

    /// Get or create the draggable volume slider state (`0.0..=2.0`) for a remote participant.
    pub fn call_volume_slider(&mut self, identity: &str, cx: &mut Context<Self>) -> gpui::Entity<gpui_component::slider::SliderState> {
        if let Some(existing) = self.call_volume_sliders.get(identity) {
            return existing.clone();
        }
        let vol = self
            .call
            .as_ref()
            .and_then(|c| c.participant_volumes.get(identity).copied())
            .unwrap_or(1.0);
        let slider = cx.new(|_| gpui_component::slider::SliderState::new().min(0.0).max(2.0).step(0.01).default_value(vol));
        let id = identity.to_owned();
        cx.subscribe(&slider, move |store, _, event: &gpui_component::slider::SliderEvent, cx| {
            let (val, save) = match event {
                gpui_component::slider::SliderEvent::Change(v) => (v.start(), false),
                gpui_component::slider::SliderEvent::Release(v) => (v.start(), true),
            };
            store.adjust_volume(false, id.clone(), val, save, true, cx);
        })
        .detach();
        self.call_volume_sliders.insert(identity.to_owned(), slider.clone());
        slider
    }

    /// Get or create the draggable screen-share audio volume slider state (`0.0..=2.0`) for a remote participant.
    pub fn call_screen_volume_slider(&mut self, identity: &str, cx: &mut Context<Self>) -> gpui::Entity<gpui_component::slider::SliderState> {
        let key = horo_rtc::call::screen_key(identity);
        if let Some(existing) = self.call_volume_sliders.get(&key) {
            return existing.clone();
        }
        let vol = self
            .call
            .as_ref()
            .and_then(|c| c.screen_audio_volumes.get(identity).copied())
            .unwrap_or(1.0);
        let slider = cx.new(|_| gpui_component::slider::SliderState::new().min(0.0).max(2.0).step(0.01).default_value(vol));
        let id = identity.to_owned();
        cx.subscribe(&slider, move |store, _, event: &gpui_component::slider::SliderEvent, cx| {
            let (val, save) = match event {
                gpui_component::slider::SliderEvent::Change(v) => (v.start(), false),
                gpui_component::slider::SliderEvent::Release(v) => (v.start(), true),
            };
            store.adjust_volume(true, id.clone(), val, save, true, cx);
        })
        .detach();
        self.call_volume_sliders.insert(key, slider.clone());
        slider
    }

    pub fn open_participant_menu(&mut self, menu: ParticipantMenu, cx: &mut Context<Self>) {
        let _ = self.call_volume_slider(&menu.identity, cx);
        let _ = self.call_screen_volume_slider(&menu.identity, cx);
        self.call_participant_menu = Some(menu);
        cx.notify();
    }

    pub fn close_participant_menu(&mut self, cx: &mut Context<Self>) {
        if self.call_participant_menu.take().is_some() {
            cx.notify();
        }
    }

    pub fn open_call_mixer(&mut self, cx: &mut Context<Self>) {
        self.call_participant_menu = None;
        if let Some(view) = &mut self.call {
            view.mixer_open = true;
            cx.notify();
        }
    }

    pub fn toggle_call_mixer(&mut self, cx: &mut Context<Self>) {
        self.call_participant_menu = None;
        if let Some(view) = &mut self.call {
            view.mixer_open = !view.mixer_open;
            cx.notify();
        }
    }

    pub fn set_call_pip_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        if let Some(view) = &mut self.call {
            view.pip_hidden = hidden;
            cx.notify();
        }
    }

    pub fn set_call_pip_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if let Some(view) = &mut self.call
            && view.pip_hovered != hovered
        {
            view.pip_hovered = hovered;
            cx.notify();
        }
    }

    /// The mini call window's header was pressed, with the window drawn at `rb`
    /// in `size`.
    pub fn begin_call_pip_drag(&mut self, mouse: (f32, f32), rb: (f32, f32), size: (f32, f32)) {
        if let Some(view) = &mut self.call {
            view.begin_pip_drag(mouse, rb, size);
        }
    }

    pub fn move_call_pip_drag(&mut self, mouse: (f32, f32), viewport: (f32, f32), cx: &mut Context<Self>) {
        if let Some(view) = &mut self.call
            && let Some(start) = view.pip_drag_anchor
        {
            let dx = mouse.0 - start.mouse.0;
            let dy = mouse.1 - start.mouse.1;
            let (rb, _) = clamp_pip_rect((start.rb.0 - dx, start.rb.1 - dy), start.size, viewport);
            view.pip_pos = Some(rb);
            cx.notify();
        }
    }

    /// Snap the floating call window into whichever of the four corners is closest.
    pub fn end_call_pip_drag(&mut self, viewport: (f32, f32), cx: &mut Context<Self>) {
        let mut new_corner = None;
        if let Some(view) = &mut self.call {
            if let Some(pos) = view.pip_pos.take() {
                let size = view.pip_drag_anchor.map_or(view.pip_size.unwrap_or(PIP_DEFAULT_SIZE), |start| start.size);
                view.pip_corner = nearest_pip_corner(pos, size, viewport);
                new_corner = Some(view.pip_corner);
            }
            view.pip_drag_anchor = None;
            cx.notify();
        }
        if let Some(corner) = new_corner {
            self.update_prefs(|p| p.pip_corner = corner.as_str().to_owned(), cx);
        }
    }

    /// An edge of the mini call window was pressed, with the window drawn at
    /// `rb` in `drawn`. Its stored height can be more than that.
    pub fn begin_call_pip_resize(&mut self, edge: PipResizeEdge, mouse: (f32, f32), rb: (f32, f32), drawn: (f32, f32), viewport: (f32, f32)) {
        if let Some(view) = &mut self.call {
            view.begin_pip_resize(edge, mouse, rb, drawn, viewport);
        }
    }

    pub fn move_call_pip_resize(&mut self, mouse: (f32, f32), viewport: (f32, f32), cx: &mut Context<Self>) {
        if let Some(view) = &mut self.call {
            view.move_pip_resize(mouse, viewport);
            cx.notify();
        }
    }

    pub fn end_call_pip_resize(&mut self, cx: &mut Context<Self>) {
        let mut new_size = None;
        if let Some(view) = &mut self.call {
            view.pip_pos = None;
            view.pip_resize_anchor = None;
            new_size = view.pip_size;
            cx.notify();
        }
        if let Some(size) = new_size {
            self.update_prefs(|p| p.pip_size = Some(size), cx);
        }
    }

    pub fn toggle_call_stats(&mut self, cx: &mut Context<Self>) {
        self.call_participant_menu = None;
        if let Some(view) = &mut self.call {
            view.stats_open = !view.stats_open;
            if view.stats_open {
                view.mixer_open = false;
            }
            cx.notify();
        }
    }

    pub fn close_call_stats(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = &mut self.call
            && view.stats_open
        {
            view.stats_open = false;
            cx.notify();
        }
    }

    /// Snapshot live audio/jitter/echo/video stats for the active call.
    pub fn call_stats_snapshot(&self) -> Option<CallStatsSnapshot> {
        let view = self.call.as_ref().filter(|c| c.is_live())?;
        let (tracks, jitter_ms, packets_received, packets_lost, echo_cancelling, echo_delay_ms) = match &self.call_live {
            Some(live) => {
                let stats = live.audio.speaker_stats();
                let tracks = stats.len();
                let jitter_ms = stats.iter().map(|(d, _)| d.as_millis() as u32).max().unwrap_or(0);
                let packets_received: u64 = stats.iter().map(|(_, s)| s.received).sum();
                let packets_lost: u64 = stats.iter().map(|(_, s)| s.concealed + s.late).sum();
                let echo = live.audio.echo_stats();
                (tracks, jitter_ms, packets_received, packets_lost, live.audio.cancels_echo(), echo.and_then(|e| e.delay).map(|d| d.as_millis() as i32))
            }
            None => (0, 0, 0, 0, true, None),
        };
        let video_streams = view.participants.iter().filter(|p| p.camera).count()
            + view.participants.iter().filter(|p| p.screen).count()
            + usize::from(view.camera)
            + usize::from(view.sharing);
        Some(CallStatsSnapshot {
            status: view.status.clone(),
            tracks,
            jitter_ms,
            packets_received,
            packets_lost,
            echo_cancelling,
            echo_delay_ms,
            video_streams,
        })
    }

    /// Snapshot detailed hardware codec, encoder, decoder, and audio/network
    /// diagnostics for the hidden RTC debug overlay.
    pub fn rtc_debug_snapshot(&self) -> RtcDebugSnapshot {
        let active_call = self.call.as_ref().filter(|c| c.is_live()).map(|view| {
            let (audio_tracks, jitter_ms, packets_received, packets_lost, echo_cancelling, echo_delay_ms, identity, audio_bitrate_kbps, camera_feed, screen_feed, decoders) =
                match &self.call_live {
                    Some(live) => {
                        let stats = live.audio.speaker_stats();
                        let tracks = stats.len();
                        let jitter_ms = stats.iter().map(|(d, _)| d.as_millis() as u32).max().unwrap_or(0);
                        let packets_received: u64 = stats.iter().map(|(_, s)| s.received).sum();
                        let packets_lost: u64 = stats.iter().map(|(_, s)| s.concealed + s.late).sum();
                        let echo = live.audio.echo_stats();
                        let media_cfg = media_config_from_rtc(&live.rtc_config);
                        let cam = live.feed.lock().ok().map(|f| f.stats());
                        let scr = live.screen_feed.lock().ok().map(|f| f.stats());
                        let decs = live.screens.decoder_stats();
                        (
                            tracks,
                            jitter_ms,
                            packets_received,
                            packets_lost,
                            live.audio.cancels_echo(),
                            echo.and_then(|e| e.delay).map(|d| d.as_millis() as i32),
                            live.call.identity.clone(),
                            media_cfg.audio_bitrate_bps / 1000,
                            cam,
                            scr,
                            decs,
                        )
                    }
                    None => (0, 0, 0, 0, true, None, String::new(), 32, None, None, Vec::new()),
                };
            ActiveCallDebug {
                room_name: view.room_id.to_string(),
                status: view.status.clone(),
                identity,
                participants: view.participants.len(),
                audio_bitrate_kbps,
                audio_tracks,
                jitter_ms,
                packets_received,
                packets_lost,
                echo_cancelling,
                echo_delay_ms,
                camera_feed,
                screen_feed,
                decoders,
            }
        });

        RtcDebugSnapshot {
            platform_backend: horo_rtc::video::platform_hardware_backend(),
            hw_h264_available: horo_rtc::video::hardware_h264_available(),
            vp8_forced: horo_rtc::video::vp8_forced_by_env(),
            preferred_codec: horo_rtc::video::preferred_outgoing_codec(),
            active_call,
        }
    }

    /// Push-to-Talk key press / release handler (only active when `prefs.push_to_talk` is on).
    pub fn set_ptt_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if !self.prefs.push_to_talk || self.call.as_ref().is_none_or(|c| !c.is_live() || c.deafened) {
            return;
        }
        self.ptt_release_epoch = self.ptt_release_epoch.wrapping_add(1);
        if active {
            if let Some(live) = &self.call_live {
                live.call.set_gate_threshold(horo_rtc::audio::gate::GATE_OFF_DB);
            }
            if self.call.as_ref().is_some_and(|c| c.muted) {
                self.set_call_muted_cued(false, false, cx);
            }
        } else {
            let epoch = self.ptt_release_epoch;
            let delay = Duration::from_millis(self.prefs.ptt_release_ms as u64);
            cx.spawn(async move |this, cx| {
                if !delay.is_zero() {
                    cx.background_executor().timer(delay).await;
                }
                let _ = this.update(cx, |store, cx| {
                    if store.ptt_release_epoch == epoch
                        && store.prefs.push_to_talk
                        && store.call.as_ref().is_some_and(|c| c.is_live() && !c.muted)
                    {
                        store.set_call_muted_cued(true, false, cx);
                    }
                });
            })
            .detach();
        }
    }

    pub fn close_call_mixer(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = &mut self.call
            && view.mixer_open
        {
            view.mixer_open = false;
            cx.notify();
        }
    }

    pub fn reset_participant_volumes(&mut self, cx: &mut Context<Self>) {
        let (ids, screen_ids): (Vec<String>, Vec<String>) = self
            .call
            .as_ref()
            .map(|v| {
                (
                    v.participant_volumes.keys().cloned().collect(),
                    v.screen_audio_volumes.keys().cloned().collect(),
                )
            })
            .unwrap_or_default();
        if let Some(live) = &self.call_live {
            for id in &ids {
                live.call.set_participant_volume(id, 1.0);
            }
            for id in &screen_ids {
                live.call.set_screen_audio_volume(id, 1.0);
            }
        }
        if let Some(view) = &mut self.call {
            view.participant_volumes.clear();
            view.screen_audio_volumes.clear();
        }
        // The sliders show the old values until they're made again, and the
        // remembered volumes would come straight back next call.
        self.call_volume_sliders.clear();
        if ids.is_empty() && screen_ids.is_empty() {
            cx.notify();
            return;
        }
        self.update_prefs(
            |p| {
                for id in &ids {
                    p.user_volumes.remove(user_of(id));
                }
                for id in &screen_ids {
                    p.user_screen_volumes.remove(user_of(id));
                }
            },
            cx,
        );
    }

    /// Move an active call's camera to a newly chosen device (`before` is
    /// what prefs said until now). Drops the old camera first so hardware /
    /// PipeWire releases it before the new one opens.
    pub(crate) fn follow_video_device(&mut self, before: Option<String>, cx: &mut Context<Self>) {
        if self.prefs.video_input == before {
            return;
        }
        #[cfg(all(camera, not(desktop)))]
        if let Some(live) = &mut self.call_live {
            live.flipped = None;
        }
        #[cfg(camera)]
        if self.call_live.is_some() && self.call.as_ref().is_some_and(|c| c.camera) {
            if let Some(live) = &mut self.call_live {
                live.camera = None;
            }
            self.set_call_camera(true, cx);
        }
        #[cfg(not(camera))]
        let _ = cx;
    }

    /// The camera the call uses: the one switched to in it, else the one
    /// chosen in settings (`None`: the system's).
    #[cfg(camera)]
    fn call_camera(&self) -> Option<String> {
        #[cfg(not(desktop))]
        if let Some(flipped) = self.call_live.as_ref().and_then(|live| live.flipped.clone()) {
            return Some(flipped);
        }
        self.prefs.video_input.clone()
    }

    /// Switch the call to the phone's other camera.
    #[cfg(all(camera, not(desktop)))]
    pub fn flip_call_camera(&mut self, cx: &mut Context<Self>) {
        let cameras = crate::camera::cameras();
        let now = self.call_camera();
        let at = cameras.iter().position(|c| Some(&c.id) == now.as_ref()).or_else(|| cameras.iter().position(|c| c.is_default)).unwrap_or(0);
        if cameras.len() < 2 || !self.call.as_ref().is_some_and(|c| c.camera) {
            return;
        }
        let Some(live) = &mut self.call_live else { return };
        live.flipped = Some(cameras[(at + 1) % cameras.len()].id.clone());
        // Only one camera runs at a time: the old one goes first.
        live.camera = None;
        self.set_call_camera(true, cx);
    }

    /// Advertise our current camera & screen-share state on our MatrixRTC
    /// membership state event so users outside the call see stream icons.
    #[cfg(camera)]
    fn publish_call_media_state(&self, cx: &Context<Self>) {
        let Some(live) = &self.call_live else { return };
        let (camera, screen) = self.call.as_ref().map_or((false, false), |v| (v.camera, v.sharing));
        let room_id = live.room_id.clone();
        let backend = cx.global::<Backend>();
        backend.spawn({
            let state = backend.state.clone();
            async move {
                if let Ok(core) = state.core().await
                    && let Err(e) = horo_rtc::update_media(&core, &room_id, camera, screen).await
                {
                    tracing::debug!("updating call media state: {e}");
                }
            }
        });
    }

    /// Turn our camera on or off in the call. It opens off the UI thread
    /// (that takes a moment); each picture goes to the encoder from the
    /// camera's own queue.
    #[cfg(apple)]
    pub fn set_call_camera(&mut self, on: bool, cx: &mut Context<Self>) {
        tracing::info!("camera {} (call live: {})", if on { "on" } else { "off" }, self.call_live.is_some());
        let Some(live) = &mut self.call_live else { return };
        if let Some(view) = &mut self.call {
            view.camera = on;
        }
        live.call.set_camera(on);
        if !on {
            live.camera = None;
            self.publish_call_media_state(cx);
            cx.notify();
            return;
        }
        let feed = live.feed.clone();
        let device = self.call_camera();
        let wanted_device = device.clone();
        let task = cx.background_spawn(async move {
            let first = std::sync::atomic::AtomicBool::new(true);
            let on_frame: crate::camera::OnFrame = Box::new(move |buffer| {
                if first.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    tracing::info!("camera: first picture");
                }
                // Converted only when it will be sent: not while nobody
                // watches, nor past the frame-rate cap.
                if let Ok(mut feed) = feed.lock()
                    && feed.wants()
                    && let Some(frame) = crate::camera::to_i420(buffer)
                {
                    feed.push(&frame);
                }
            });
            crate::camera::Camera::start_with(device.as_deref(), Some(on_frame))
        });
        cx.spawn(async move |this, cx| {
            let opened = task.await;
            let _ = this.update(cx, |store, cx| {
                let wanted = store.call.as_ref().is_some_and(|c| c.camera) && store.call_camera() == wanted_device;
                match &opened {
                    Ok(_) => tracing::info!("camera opened (still wanted: {wanted})"),
                    Err(e) => tracing::warn!("camera didn't open: {e}"),
                }
                match opened {
                    Ok(camera) if wanted => {
                        if let Some(live) = &mut store.call_live {
                            live.camera = Some(camera);
                        }
                        store.publish_call_media_state(cx);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        if let Some(live) = &store.call_live {
                            live.call.set_camera(false);
                        }
                        if let Some(view) = &mut store.call {
                            view.camera = false;
                        }
                        store.show_banner(crate::store::Tone::Error, format!("couldn't open the camera: {e}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Share the main screen in the call, or stop. Starting asks macOS,
    /// which can take a moment (and fails until screen recording is
    /// allowed): off the UI thread.
    #[cfg(target_os = "macos")]
    pub fn set_call_screen(&mut self, on: bool, cx: &mut Context<Self>) {
        tracing::info!("screen share {}", if on { "on" } else { "off" });
        let Some(live) = &mut self.call_live else { return };
        if let Some(view) = &mut self.call {
            view.sharing = on;
        }
        let share_audio = self.prefs.share_screen_audio;
        live.call.set_screen(on);
        live.call.set_screen_audio(on && share_audio);
        if !on {
            live.screen = None;
            live.own_screen.remove(OWN_SCREEN);
            crate::screen::done_picking();
            self.publish_call_media_state(cx);
            cx.notify();
            return;
        }
        let feed = live.screen_feed.clone();
        let audio_feed = live.screen_audio_feed.clone();
        let own_screen = live.own_screen.clone();
        let pushed = resend_still_screen(feed.clone(), own_screen.clone());
        let quality = effective_screen_quality(self.prefs.screen_quality, &live.rtc_config);
        // The system's picker first: a window, an app or a display.
        let picked = crate::screen::pick();
        cx.spawn(async move |this, cx| {
            let picked = match picked.await {
                Ok(Ok(Some(picked))) => picked,
                // Cancelled: nothing's shared.
                Ok(Ok(None)) | Err(_) => {
                    crate::screen::done_picking();
                    let _ = this.update(cx, |store, cx| store.set_call_screen(false, cx));
                    return;
                }
                Ok(Err(e)) => {
                    crate::screen::done_picking();
                    let _ = this.update(cx, |store, cx| {
                        store.set_call_screen(false, cx);
                        store.show_banner(crate::store::Tone::Error, format!("couldn't share: {e}"), cx);
                    });
                    return;
                }
            };
            let task = cx.background_spawn(async move {
                let on_frame: crate::screen::OnFrame = Box::new(move |buffer| {
                    if let Some(frame) = crate::camera::to_i420(buffer) {
                        if let Ok(mut feed) = feed.lock() {
                            feed.push(&frame);
                        }
                        own_screen.set(OWN_SCREEN, frame);
                        let _ = pushed.send(());
                    }
                });
                let on_audio: Option<crate::screen::OnAudio> = share_audio.then(|| {
                    Box::new(move |samples: &[f32]| {
                        if let Ok(mut feed) = audio_feed.lock() {
                            feed.push_samples(samples);
                        }
                    }) as crate::screen::OnAudio
                });
                crate::screen::ScreenShare::start(picked, quality, on_frame, on_audio)
            });
            let started = task.await;
            let _ = this.update(cx, |store, cx| {
                let wanted = store.call.as_ref().is_some_and(|c| c.sharing);
                match started {
                    Ok(share) if wanted => {
                        if let Some(live) = &mut store.call_live {
                            live.screen = Some(share);
                        }
                        store.publish_call_media_state(cx);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!("{e}");
                        if let Some(live) = &store.call_live {
                            live.call.set_screen(false);
                        }
                        if let Some(view) = &mut store.call {
                            view.sharing = false;
                        }
                        store.show_banner(crate::store::Tone::Error, e, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Turn our camera on or off in the call, on Linux, Windows and Android:
    /// opened off the UI thread; each picture goes to the encoder from the
    /// capture's own thread.
    #[cfg(all(camera, not(apple)))]
    pub fn set_call_camera(&mut self, on: bool, cx: &mut Context<Self>) {
        tracing::info!("camera {} (call live: {})", if on { "on" } else { "off" }, self.call_live.is_some());
        let Some(live) = &mut self.call_live else { return };
        if let Some(view) = &mut self.call {
            view.camera = on;
        }
        live.call.set_camera(on);
        if !on {
            live.camera = None;
            crate::picture::forget(OWN_CAMERA, cx);
            self.publish_call_media_state(cx);
            cx.notify();
            return;
        }
        let feed = live.feed.clone();
        let device = self.call_camera();
        let wanted_device = device.clone();
        let task = cx.background_spawn(async move {
            let first = std::sync::atomic::AtomicBool::new(true);
            let on_frame: crate::camera::OnFrame = Box::new(move |frame| {
                if first.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    tracing::info!("camera: first picture ({}x{})", frame.width, frame.height);
                }
                if let Ok(mut feed) = feed.lock() {
                    feed.push(frame);
                }
            });
            crate::camera::Camera::start_with(device.as_deref(), Some(on_frame))
        });
        cx.spawn(async move |this, cx| {
            let opened = task.await;
            let _ = this.update(cx, |store, cx| {
                let wanted = store.call.as_ref().is_some_and(|c| c.camera) && store.call_camera() == wanted_device;
                match opened {
                    Ok(camera) if wanted => {
                        if let Some(live) = &mut store.call_live {
                            live.camera = Some(camera);
                        }
                        store.publish_call_media_state(cx);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!("camera didn't open: {e}");
                        if let Some(live) = &store.call_live {
                            live.call.set_camera(false);
                        }
                        if let Some(view) = &mut store.call {
                            view.camera = false;
                        }
                        store.show_banner(crate::store::Tone::Error, format!("couldn't open the camera: {e}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Share a screen or window in the call, or stop, on Linux and Windows:
    /// the OS picker asks which (waiting on the user), off the UI thread.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub fn set_call_screen(&mut self, on: bool, cx: &mut Context<Self>) {
        tracing::info!("screen share {}", if on { "on" } else { "off" });
        let Some(live) = &mut self.call_live else { return };
        if let Some(view) = &mut self.call {
            view.sharing = on;
        }
        live.call.set_screen(on);
        if !on {
            live.screen = None;
            live.own_screen.remove(OWN_SCREEN);
            self.publish_call_media_state(cx);
            cx.notify();
            return;
        }
        let feed = live.screen_feed.clone();
        let own_screen = live.own_screen.clone();
        let pushed = resend_still_screen(feed.clone(), own_screen.clone());
        let quality = effective_screen_quality(self.prefs.screen_quality, &live.rtc_config);
        let task = cx.background_spawn(async move {
            let on_frame: crate::screen::OnFrame = Box::new(move |frame| {
                if let Ok(mut feed) = feed.lock() {
                    feed.push(&frame);
                }
                own_screen.set(OWN_SCREEN, frame);
                let _ = pushed.send(());
            });
            crate::screen::ScreenShare::start(quality, on_frame).await
        });
        cx.spawn(async move |this, cx| {
            let started = task.await;
            let _ = this.update(cx, |store, cx| {
                let wanted = store.call.as_ref().is_some_and(|c| c.sharing);
                match started {
                    Ok(Some(share)) if wanted => {
                        if let Some(live) = &mut store.call_live {
                            live.screen = Some(share);
                        }
                        store.publish_call_media_state(cx);
                    }
                    // Stopped meanwhile: dropping it ends the share.
                    Ok(Some(_)) => {}
                    // Cancelled in the picker: nothing's shared.
                    Ok(None) => store.set_call_screen(false, cx),
                    Err(e) => {
                        tracing::warn!("{e}");
                        store.set_call_screen(false, cx);
                        store.show_banner(crate::store::Tone::Error, e, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Dismiss a failed call's notice.
    pub fn clear_failed_call(&mut self, cx: &mut Context<Self>) {
        if self.call.as_ref().is_some_and(|c| !c.is_live()) {
            self.call = None;
            cx.notify();
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identities_lose_their_device_not_their_server() {
        assert_eq!(user_of("@alice:example.org:ABCDEF"), "@alice:example.org");
        assert_eq!(user_of("@alice:example.org"), "@alice:example.org");
        assert_eq!(user_of("@bob:matrix.org:XYZ"), "@bob:matrix.org");
    }

    #[test]
    fn pip_resize_keeps_opposite_edges_anchored() {
        let vp = (1200., 800.);
        let start_rb = (100., 100.);
        let start_size = (360., 296.);
        let start_mouse = (500., 500.);

        // Dragging Left edge 40px left widens by 40px without moving right edge or height.
        let (rb, sz) = resize_pip_rect(PipResizeEdge::Left, start_mouse, start_rb, start_size, (460., 450.), vp);
        assert_eq!(rb, (100., 100.));
        assert_eq!(sz, (400., 296.));

        // Dragging Right edge 40px right widens by 40px and shifts right inset by -40px so left edge stays fixed.
        let (rb, sz) = resize_pip_rect(PipResizeEdge::Right, start_mouse, start_rb, start_size, (540., 450.), vp);
        assert_eq!(rb, (60., 100.));
        assert_eq!(sz, (400., 296.));

        // Dragging Top edge 50px up grows height by 50px without moving bottom edge or width.
        let (rb, sz) = resize_pip_rect(PipResizeEdge::Top, start_mouse, start_rb, start_size, (550., 450.), vp);
        assert_eq!(rb, (100., 100.));
        assert_eq!(sz, (360., 346.));

        // Dragging Bottom edge 50px down grows height by 50px and shifts bottom inset by -50px so top edge stays fixed.
        let (rb, sz) = resize_pip_rect(PipResizeEdge::Bottom, start_mouse, start_rb, start_size, (550., 550.), vp);
        assert_eq!(rb, (100., 50.));
        assert_eq!(sz, (360., 346.));

        // Dragging BottomRight past the viewport right/bottom margin clamps without sliding the opposite edges.
        let (rb, sz) = resize_pip_rect(PipResizeEdge::BottomRight, start_mouse, start_rb, start_size, (900., 900.), vp);
        assert_eq!(rb, (PIP_MARGIN, PIP_MARGIN));
        assert_eq!(sz, (start_size.0 + start_rb.0 - PIP_MARGIN, start_size.1 + start_rb.1 - PIP_MARGIN));

        // Shrinking below minimum clamps cleanly at PIP_MIN_SIZE.
        let (rb, sz) = resize_pip_rect(PipResizeEdge::TopLeft, start_mouse, start_rb, start_size, (900., 900.), vp);
        assert_eq!(rb, start_rb);
        assert_eq!(sz, PIP_MIN_SIZE);
    }

    /// The video leaves room in the window, so it's drawn shorter than stored.
    #[test]
    fn resizing_the_pip_doesnt_move_it() {
        use PipCorner::*;
        use PipResizeEdge as Edge;
        let vp = (1200., 800.);
        let (stored, drawn) = ((360., 600.), (360., 260.));
        let corners = [TopLeft, TopRight, BottomLeft, BottomRight];
        let edges = [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right, Edge::TopLeft, Edge::TopRight, Edge::BottomLeft, Edge::BottomRight];
        for (corner, edge) in corners.into_iter().flat_map(|c| edges.map(|e| (c, e))) {
            let mut view = CallView::new("!r:x".into(), false, false, corner, Some(stored));
            let rest = view.pip_offset(drawn, stored.1, vp);
            // The header was only pressed: nothing was dragged.
            view.begin_pip_drag((500., 100.), rest, drawn);
            view.begin_pip_resize(edge, (500., 500.), rest, drawn, vp);
            view.move_pip_resize((500., 500.), vp);
            assert!(!view.is_pip_dragging(), "{corner:?} by {edge:?} became a move");
            let height = view.pip_size.unwrap().1;
            assert_eq!(view.pip_offset(drawn, height, vp), rest, "{corner:?} jumped when taken by {edge:?}");
        }

        // Pulled out by its free corner, it grows away from the one it's in.
        let mut view = CallView::new("!r:x".into(), false, false, TopRight, Some(stored));
        let rest = view.pip_offset(drawn, stored.1, vp);
        view.begin_pip_resize(Edge::BottomLeft, (500., 300.), rest, drawn, vp);
        view.move_pip_resize((400., 340.), vp);
        let (width, height) = view.pip_size.unwrap();
        assert_eq!((width, height), (460., 640.));
        let grown = (width, 316.);
        let (right, bottom) = view.pip_offset(grown, height, vp);
        assert_eq!((right, bottom + grown.1), (rest.0, rest.1 + drawn.1));
    }

    #[test]
    fn pip_snaps_to_nearest_of_four_corners() {
        let vp = (1200., 800.);
        let sz = PIP_DEFAULT_SIZE;

        for corner in [PipCorner::TopLeft, PipCorner::TopRight, PipCorner::BottomLeft, PipCorner::BottomRight] {
            let pos = pip_corner_pos(corner, sz, vp);
            assert_eq!(nearest_pip_corner(pos, sz, vp), corner);
        }

        // Dragging past the horizontal midpoint from BottomRight switches to BottomLeft.
        assert_eq!(nearest_pip_corner((500., 18.), sz, vp), PipCorner::BottomLeft);
        // Dragging into the upper-right quadrant switches to TopRight.
        assert_eq!(nearest_pip_corner((40., 450.), sz, vp), PipCorner::TopRight);
    }
}
