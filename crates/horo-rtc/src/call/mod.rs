//! horo's call engine: one participant in a LiveKit room, built from horo's
//! own pieces.
//!
//! [`Call::connect`] joins with [`crate::livekit`], opens the two peer
//! connections LiveKit wants ([`crate::peer`]), publishes a microphone track
//! and subscribes to everyone else's. What it hands back is UI- and
//! device-agnostic:
//!
//! - a [`Microphone`] to push 20 ms frames into (gate → Opus → publisher),
//! - a [`Speaker`] to pull 20 ms frames from (subscriber → one jitter
//!   buffer per remote track → mixer),
//! - [`CallEvent`]s for the UI: connected, who's here, who's speaking, the
//!   microphone's level, and the end.
//!
//! [`devices::start`] wires the two to real hardware: cpal devices with
//! horo's software echo canceller, the same on every platform. Tests wire
//! them to tones instead.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use crate::livekit::{AddTrack, SignalClient, SignalEvent, Target, proto, proto::ReconnectReason};
use crate::{
    IceConnectionState, MediaKind, Mid, Peer, PeerConfig, PeerEvent, TurnServer,
    peer::PATH_TIMEOUT,
    audio::{
        FRAME,
        codec::Encoder,
        echo::EchoCanceller,
        gate::{GATE_OFF_DB, GateReading, NoiseGate},
        jitter::{JitterBuffer, JitterStats},
        mixer::mix,
    },
};
use tokio::sync::mpsc;
use uplink::Uplink;

pub mod devices;
mod uplink;
pub mod video;

pub use video::{DecoderStats, Display, EncoderLayerStats, Picture, PictureHook, Screens, Source, VideoFeed, VideoFeedStats, VideoProfile, screen_key, set_picture_hook};

/// While we'd send more than the upload estimate allows, how often to have
/// the estimator probe for it. Left alone it waits to be nearly idle, or for
/// many seconds of an unmoving estimate, and a camera made to fit is neither:
/// but it probes whenever what we'd like to send goes up, so we raise that a
/// little and lower it again.
const LOOK_FOR_ROOM: Duration = Duration::from_millis(2500);
/// How long to leave the upload alone once it has dropped: the queue that
/// built up has to drain, and probing would only add to it.
const SETTLE: Duration = Duration::from_millis(2500);
/// How long an estimate too low for even sound and the smallest picture lasts
/// before we start it over. After heavy losses it goes on sinking long after
/// they stop, and so low that probes tell it nothing. The wait doubles each
/// time, up to eight times this, as the upload may really be that narrow.
const START_OVER: Duration = Duration::from_millis(2500);

/// The client track id of our microphone, echoed back by the server.
const MIC_CID: &str = "microphone";
const SCREEN_AUDIO_CID: &str = "screen_audio";
/// And of our camera, and our shared screen.
const CAMERA_CID: &str = "camera";
const SCREEN_CID: &str = "screen";
/// The VP8 backups of an H.264 camera or screen.
const CAMERA_BACKUP_CID: &str = "camera-vp8";
const SCREEN_BACKUP_CID: &str = "screen-vp8";
/// The screen size we tell the server we publish.
const SCREEN_SIZE: (u32, u32) = (1920, 1080);
/// The camera size we tell the server we publish (what it plans layers by).
const CAMERA_SIZE: (u32, u32) = (1280, 720);
/// Our camera's simulcast layers, smallest first, as LiveKit names them:
/// a quarter, half and the whole picture.
pub const CAMERA_LAYERS: [&str; 3] = ["q", "h", "f"];
/// A remote track silent this long is left out of the mix; when it speaks
/// again its jitter buffer starts afresh rather than "catching up".
const IDLE: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum CallError {
    #[error("signalling: {0}")]
    Signal(#[from] crate::livekit::Error),
    #[error("media: {0}")]
    Peer(#[from] crate::PeerError),
    #[error("codec: {0}")]
    Codec(#[from] crate::audio::codec::CodecError),
    #[error("devices: {0}")]
    Devices(#[from] crate::devices::DeviceError),
}

pub type Result<T, E = CallError> = std::result::Result<T, E>;

/// How to reach the SFU: which candidates each peer connection gathers,
/// given the TURN servers LiveKit offered.
pub type Network = Arc<dyn Fn(&str, &[TurnServer]) -> PeerConfig + Send + Sync>;

/// Host UDP on the default route, ICE-TCP, and every TURN server LiveKit
/// offers: what a client on an unknown network wants. Asked afresh on every
/// reconnect, so a new default route (Wi-Fi to Ethernet) is picked up.
pub fn default_network() -> Network {
    Arc::new(|name, turn| PeerConfig { turn_servers: turn.to_vec(), ..PeerConfig::default_for(name) })
}

/// A fresh access token, for a rejoin after the call's own has expired
/// (MatrixRTC's last about an hour).
pub type TokenSource = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> + Send + Sync>;

/// Encoder bitrate and frame-rate parameters for a call, usually resolved from
/// Space / homeserver `im.horo.rtc_config` settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaConfig {
    /// Microphone Opus bitrate in bits/sec (12_000..=128_000).
    pub audio_bitrate_bps: u32,
    /// Screen-share audio Opus bitrate in bits/sec (12_000..=128_000).
    pub screen_audio_bitrate_bps: u32,
    /// Camera VP8 reference bitrate at 720p in kbit/s.
    pub camera_bitrate_kbps: u32,
    /// Camera max FPS (5..=60).
    pub camera_max_fps: u32,
    /// Screen-share VP8 reference bitrate at 1080p in kbit/s.
    pub screen_bitrate_kbps: u32,
    /// Screen-share max FPS (5..=60).
    pub screen_max_fps: u32,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            audio_bitrate_bps: 32_000,
            screen_audio_bitrate_bps: 32_000,
            camera_bitrate_kbps: 1200,
            camera_max_fps: 30,
            screen_bitrate_kbps: 2500,
            screen_max_fps: 30,
        }
    }
}

pub struct CallOptions {
    pub network: Network,
    /// The noise gate's threshold in dBFS; [`GATE_OFF_DB`] never cuts.
    pub gate_threshold: f32,
    /// Start muted.
    pub muted: bool,
    /// Where a rejoin gets a new token; without one it reuses the first.
    pub refresh_token: Option<TokenSource>,
    /// Audio/video bitrate & FPS settings for outgoing encoders.
    pub media: MediaConfig,
    /// Receive a shared screen only once [`Call::set_view`] asks for it,
    /// rather than as soon as it's shared.
    pub screens_on_request: bool,
}

impl Default for CallOptions {
    fn default() -> Self {
        CallOptions {
            network: default_network(),
            gate_threshold: GATE_OFF_DB,
            muted: false,
            refresh_token: None,
            media: MediaConfig::default(),
            screens_on_request: false,
        }
    }
}

/// How someone's camera or shared screen is looked at here, which is what
/// the server sends of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// Not at all: nothing is received or decoded, and once nobody watches,
    /// its sender stops encoding it.
    Paused,
    /// At about this many pixels: the server sends the simulcast layer that
    /// covers it.
    Size(u32, u32),
}

/// Someone else in the room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Participant {
    /// LiveKit's id for this session in the room.
    pub sid: String,
    /// Who they are: in a MatrixRTC call, `@user:server:DEVICE`.
    pub identity: String,
    pub name: String,
    /// They have no live microphone track (muted, or listen-only).
    pub muted: bool,
    /// Their camera is on.
    pub camera: bool,
    /// The server's id for their camera track, if they publish one.
    pub camera_sid: Option<String>,
    /// They're sharing their screen, and the server's id for that track.
    pub screen: bool,
    pub screen_sid: Option<String>,
    /// They're sharing screen audio, and the server's id for that track.
    pub screen_audio: bool,
    pub screen_audio_sid: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CallEvent {
    /// Our media connection is up: the microphone is being sent.
    Connected,
    /// Everyone else in the room, whenever that changes.
    Participants(Vec<Participant>),
    /// The identities of who is speaking now, loudest first (ourselves
    /// included, under our own identity).
    Speaking(Vec<String>),
    /// The microphone's level, about 30 times a second.
    Level(GateReading),
    /// The connection dropped and the engine is getting it back; audio stops
    /// meanwhile. `attempt` counts from 1.
    Reconnecting { attempt: u32, reason: String },
    /// Back. `resumed`: the session survived and nobody saw us go;
    /// otherwise we rejoined as a new participant.
    Reconnected { resumed: bool },
    /// The call is over; nothing follows.
    Ended(String),
}

enum Command {
    Mute(bool),
    Video(Source, bool),
    ScreenAudio(bool),
    View(String, View),
    Reconnect,
    Sever { signalling: bool },
    KillPublisher,
    Leave,
}

/// Outgoing screen-share audio track: buffers 48 kHz mono PCM into 20 ms Opus
/// frames and ships them on the `ScreenShareAudio` track while enabled.
pub struct ScreenAudioFeed {
    encoder: Encoder,
    rtp: u64,
    buf: Vec<f32>,
    packets: mpsc::UnboundedSender<(u64, Vec<u8>)>,
    on: Arc<AtomicBool>,
}

impl ScreenAudioFeed {
    fn new(packets: mpsc::UnboundedSender<(u64, Vec<u8>)>, on: Arc<AtomicBool>, bitrate_bps: u32) -> Result<Self> {
        Ok(Self {
            encoder: Encoder::with_bitrate(bitrate_bps as i32)?,
            rtp: 0,
            buf: Vec::with_capacity(FRAME * 2),
            packets,
            on,
        })
    }

    /// Push 48 kHz mono PCM samples (`-1.0..=1.0`). Drops samples while off.
    pub fn push_samples(&mut self, samples: &[f32]) {
        if !self.on.load(Ordering::Relaxed) {
            self.buf.clear();
            return;
        }
        self.buf.extend_from_slice(samples);
        while self.buf.len() >= FRAME {
            let mut frame = [0.0f32; FRAME];
            frame.copy_from_slice(&self.buf[..FRAME]);
            self.buf.drain(..FRAME);
            if let Ok(packet) = self.encoder.encode(&frame) {
                let _ = self.packets.send((self.rtp, packet));
                self.rtp = self.rtp.wrapping_add(FRAME as u64);
            }
        }
    }
}

/// The remote side of the mix: one jitter buffer per subscribed track, plus
/// per-participant local gain (0.0 = locally muted, 1.0 = normal, up to 2.0)
/// for voice and separately for screen-share audio.
#[derive(Default)]
struct Remotes {
    tracks: HashMap<Mid, Remote>,
    volumes: HashMap<String, f32>,
    screen_volumes: HashMap<String, f32>,
}

struct Remote {
    buffer: JitterBuffer,
    last_packet: Instant,
    identity: Option<String>,
    /// True when this track is screen-share audio rather than a microphone.
    screen_audio: bool,
    /// When this remote track last sounded like speech (for immediate local
    /// speaking-ring detection independent of server `SpeakersChanged`).
    loud_at: Option<Instant>,
}

/// Speech threshold (dBFS) for RTP voice-activity and local remote speaker detection.
const SPEAKING_DB: f32 = -50.0;
/// Hold time so speaking indicators don't flicker between words.
const SPEAKING_HOLD: Duration = Duration::from_millis(250);

/// RMS loudness of a 20 ms PCM frame in dBFS (`-127.0..=0.0`).
/// A video track's simulcast layers as (rid, width, height): the camera at
/// a quarter, half and the whole size; a screen as one picture, without a
/// rid. It has to be listed all the same: a track with no layers gets no
/// `SubscribedQualityUpdate`, so its VP8 backup is never asked for and
/// people who can't decode H.264 see nothing.
fn video_layers(source: Source) -> Vec<(String, u32, u32)> {
    match source {
        Source::Camera => CAMERA_LAYERS.iter().zip([4, 2, 1]).map(|(rid, d)| ((*rid).to_owned(), CAMERA_SIZE.0 / d, CAMERA_SIZE.1 / d)).collect(),
        Source::Screen => vec![(String::new(), SCREEN_SIZE.0, SCREEN_SIZE.1)],
    }
}

fn frame_dbfs(frame: &[f32; FRAME]) -> f32 {
    let mean_sq = frame.iter().map(|&s| s * s).sum::<f32>() / FRAME as f32;
    let rms = mean_sq.sqrt();
    if rms > 1e-6 { (20.0 * rms.log10()).clamp(-127.0, 0.0) } else { -127.0 }
}

/// Shared soundboard clip buffer: plays into both the outgoing microphone
/// track and the local loudspeaker (sidetone).
#[derive(Default)]
struct SoundboardBuf {
    tx: Vec<f32>,
    tx_pos: usize,
    rx: Vec<f32>,
    rx_pos: usize,
}

impl SoundboardBuf {
    fn play(&mut self, samples: Vec<f32>, volume: f32) {
        let vol = volume.clamp(0.0, 2.0);
        let scaled: Vec<f32> = samples.into_iter().map(|s| (s * vol).clamp(-1.0, 1.0)).collect();
        self.tx = scaled.clone();
        self.tx_pos = 0;
        self.rx = scaled;
        self.rx_pos = 0;
    }

    fn stop(&mut self) {
        self.tx.clear();
        self.tx_pos = 0;
        self.rx.clear();
        self.rx_pos = 0;
    }

    fn pull_tx(&mut self, frame: &mut [f32; FRAME]) -> bool {
        if self.tx_pos >= self.tx.len() {
            return false;
        }
        let n = (self.tx.len() - self.tx_pos).min(FRAME);
        for i in 0..n {
            frame[i] = (frame[i] + self.tx[self.tx_pos + i]).clamp(-1.0, 1.0);
        }
        self.tx_pos += n;
        if self.tx_pos >= self.tx.len() {
            self.tx.clear();
            self.tx_pos = 0;
        }
        true
    }

    fn pull_rx(&mut self, frame: &mut [f32; FRAME]) -> bool {
        if self.rx_pos >= self.rx.len() {
            return false;
        }
        frame.fill(0.0);
        let n = (self.rx.len() - self.rx_pos).min(FRAME);
        frame[..n].copy_from_slice(&self.rx[self.rx_pos..self.rx_pos + n]);
        self.rx_pos += n;
        if self.rx_pos >= self.rx.len() {
            self.rx.clear();
            self.rx_pos = 0;
        }
        true
    }
}

/// A joined call. Dropping it leaves.
pub struct Call {
    commands: mpsc::UnboundedSender<Command>,
    muted: Arc<AtomicBool>,
    deafened: Arc<AtomicBool>,
    remotes: Arc<Mutex<Remotes>>,
    /// The noise gate's threshold (dBFS, as f32 bits), read by the
    /// microphone each frame.
    gate: Arc<AtomicU32>,
    /// Audio attenuation amount (`0.0..=1.0`, as f32 bits) applied to
    /// screen-share audio when someone is speaking.
    attenuation: Arc<AtomicU32>,
    /// Active soundboard clip played into outgoing audio and local sidetone.
    soundboard: Arc<Mutex<SoundboardBuf>>,
    /// Our own identity in the room.
    pub identity: String,
    task: tokio::task::JoinHandle<()>,
}

/// Everything [`Call::connect`] hands back.
pub struct Joined {
    pub call: Call,
    pub microphone: Microphone,
    pub speaker: Speaker,
    pub events: mpsc::UnboundedReceiver<CallEvent>,
    /// Everyone's camera, newest picture each.
    pub screens: Screens,
    /// Where our own camera's pictures go, once [`Call::set_camera`]
    /// has turned it on.
    pub camera: VideoFeed,
    /// And our screen's, once [`Call::set_screen`] has.
    pub screen: VideoFeed,
    /// Outgoing screen-share audio (48 kHz mono PCM), once [`Call::set_screen_audio`] has.
    pub screen_audio: ScreenAudioFeed,
}

/// The connection to the room: signalling and both peers, with their event
/// streams. A rejoin replaces all of it; a resume replaces the signalling.
struct Link {
    signal: SignalClient,
    signal_events: mpsc::UnboundedReceiver<SignalEvent>,
    publisher: Peer,
    pub_events: mpsc::UnboundedReceiver<PeerEvent>,
    subscriber: Peer,
    sub_events: mpsc::UnboundedReceiver<PeerEvent>,
    mic_mid: Mid,
}

fn turn_servers(servers: &[proto::IceServer]) -> Vec<TurnServer> {
    servers
        .iter()
        .flat_map(|s| s.urls.iter().map(|uri| TurnServer { uri: uri.clone(), username: s.username.clone(), credential: s.credential.clone() }))
        .filter(|s| s.uri.starts_with("turn"))
        .collect()
}

/// Join from scratch: signalling, both peers, the microphone track offered.
async fn open_link(url: &str, token: &str, network: &Network, muted: bool) -> Result<(Link, proto::JoinResponse, Vec<TurnServer>)> {
    let (signal, join, signal_events) = crate::livekit::connect(url, token, true).await?;
    let identity = join.participant.as_ref().map(|p| p.identity.clone()).unwrap_or_default();
    let turn = turn_servers(&join.ice_servers);
    let (publisher, pub_events) = Peer::start(PeerConfig { estimate_upload: true, ..network(&format!("{identity}/pub"), &turn) }).await?;
    let (subscriber, sub_events) = Peer::start(PeerConfig { report_download: true, ..network(&format!("{identity}/sub"), &turn) }).await?;
    signal.add_track(AddTrack {
        cid: MIC_CID.into(),
        name: MIC_CID.into(),
        kind: proto::TrackType::Audio,
        source: proto::TrackSource::Microphone,
        muted,
        width: 0,
        height: 0,
        layers: Vec::new(),
        ..Default::default()
    })?;
    let (sdp, mic_mid) = publisher.offer_audio(&format!("{identity}-mic"), MIC_CID).await?;
    signal.offer(sdp, 0)?;
    Ok((Link { signal, signal_events, publisher, pub_events, subscriber, sub_events, mic_mid }, join, turn))
}

impl Call {
    /// Join the LiveKit room `token` grants, at `livekit_url`.
    pub async fn connect(livekit_url: &str, token: &str, options: CallOptions) -> Result<Joined> {
        let (link, join, turn) = open_link(livekit_url, token, &options.network, options.muted).await?;
        let identity = join.participant.as_ref().map(|p| p.identity.clone()).unwrap_or_default();

        let (events_tx, events) = mpsc::unbounded_channel();
        let (packets_tx, packets) = mpsc::unbounded_channel();
        let (local_speaking_tx, local_speaking_rx) = mpsc::unbounded_channel();
        let (commands, commands_rx) = mpsc::unbounded_channel();
        let muted = Arc::new(AtomicBool::new(options.muted));
        let remotes = Arc::new(Mutex::new(Remotes::default()));
        let screens = Screens::default();
        let (broken_tx, broken) = mpsc::unbounded_channel();
        let (video_tx, video_packets) = mpsc::unbounded_channel::<video::VideoPacket>();
        let (screen_audio_tx, screen_audio_packets) = mpsc::unbounded_channel::<(u64, Vec<u8>)>();
        let screen_audio_on = Arc::new(AtomicBool::new(false));
        let screen_audio = ScreenAudioFeed::new(screen_audio_tx, screen_audio_on.clone(), options.media.screen_audio_bitrate_bps)?;
        let outgoing = [Outgoing::new(Source::Camera), Outgoing::new(Source::Screen)];
        let cam_profile = VideoProfile {
            target_bitrate_kbps: options.media.camera_bitrate_kbps,
            max_bitrate_kbps: options.media.camera_bitrate_kbps.saturating_mul(2).max(1500),
            max_fps: options.media.camera_max_fps,
        };
        let screen_profile = VideoProfile {
            target_bitrate_kbps: options.media.screen_bitrate_kbps,
            max_bitrate_kbps: options.media.screen_bitrate_kbps.saturating_mul(2).max(2500),
            max_fps: options.media.screen_max_fps,
        };
        // Room for our sound, and the packets around it (50 a second each).
        let uplink = Uplink::new((options.media.audio_bitrate_bps + options.media.screen_audio_bitrate_bps) / 1000 + 40);
        let camera = VideoFeed::new(Source::Camera, cam_profile, video_tx.clone(), outgoing[0].on.clone(), outgoing[0].keyframe.clone(), outgoing[0].codec.clone(), outgoing[0].layers_on.clone(), outgoing[0].backup_layers_on.clone(), uplink.clone());
        let screen = VideoFeed::new(Source::Screen, screen_profile, video_tx, outgoing[1].on.clone(), outgoing[1].keyframe.clone(), outgoing[1].codec.clone(), outgoing[1].layers_on.clone(), outgoing[1].backup_layers_on.clone(), uplink.clone());

        let mut engine = Engine {
            url: livekit_url.to_owned(),
            token: token.to_owned(),
            network: options.network,
            refresh_token: options.refresh_token,
            muted: muted.clone(),
            link,
            turn,
            mic_sid: None,
            screen_audio_on,
            screen_audio_mid: None,
            screen_audio_sid: None,
            publishing: false,
            ever_connected: false,
            identity: identity.clone(),
            own_sid: String::new(),
            ping: (0, 0),
            participants: HashMap::new(),
            joined_at: HashMap::new(),
            speakers: HashMap::new(),
            local_speaking: Vec::new(),
            remotes: remotes.clone(),
            video: video::Receiver::new(screens.clone(), broken_tx),
            outgoing,
            uplink,
            desired_upload: 0,
            fill_upload: 0,
            started_over: Instant::now(),
            start_over_wait: START_OVER,
            look_for_room: Instant::now(),
            settling: Instant::now(),
            pending_republish: Vec::new(),
            pending_republish_screen_audio: false,
            pending_backups: Vec::new(),
            // `open_link` has just sent the microphone's offer.
            offering: true,
            owners: HashMap::new(),
            views: HashMap::new(),
            screens_on_request: options.screens_on_request,
            asked: HashMap::new(),
            events: events_tx.clone(),
            pub_ice: IceConnectionState::New,
            sub_ice: IceConnectionState::New,
            ice_down_since: None,
            recovery: None,
            route: crate::peer::default_route_address(),
            route_checked: Instant::now(),
            last_keyframe_nudge: Instant::now(),
        };
        engine.joined(&join);
        let task = tokio::spawn(engine.run(packets, screen_audio_packets, commands_rx, broken, video_packets, local_speaking_rx));

        let mut gate = NoiseGate::new(crate::audio::SAMPLE_RATE);
        gate.set_threshold(options.gate_threshold);
        let threshold = Arc::new(AtomicU32::new(options.gate_threshold.to_bits()));
        let attenuation = Arc::new(AtomicU32::new(0.5f32.to_bits()));
        let soundboard = Arc::new(Mutex::new(SoundboardBuf::default()));
        let microphone = Microphone {
            gate,
            threshold: threshold.clone(),
            applied: options.gate_threshold,
            encoder: Encoder::with_bitrate(options.media.audio_bitrate_bps as i32)?,
            rtp: 0,
            packets: packets_tx,
            muted: muted.clone(),
            events: events_tx,
            echo: None,
            soundboard: soundboard.clone(),
        };
        let deafened = Arc::new(AtomicBool::new(false));
        let speaker = Speaker {
            remotes: remotes.clone(),
            frames: Vec::new(),
            echo: None,
            deafened: deafened.clone(),
            local_speaking: local_speaking_tx,
            last_speaking: Vec::new(),
            attenuation: attenuation.clone(),
            duck_gain: 1.0,
            soundboard: soundboard.clone(),
        };
        Ok(Joined {
            call: Call { commands, muted, deafened, remotes, gate: threshold, attenuation, soundboard, identity, task },
            microphone,
            speaker,
            events,
            screens,
            camera,
            screen,
            screen_audio,
        })
    }

    /// Stop sending the microphone, and tell the room.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
        let _ = self.commands.send(Command::Mute(muted));
    }

    /// Turn our camera on in the call (publishing it the first time) or
    /// off (muted: it stops being sent).
    pub fn set_camera(&self, on: bool) {
        let _ = self.commands.send(Command::Video(Source::Camera, on));
    }

    /// Share our screen in the call, or stop.
    pub fn set_screen(&self, on: bool) {
        let _ = self.commands.send(Command::Video(Source::Screen, on));
    }

    /// Share system/screen audio in the call (`TrackSource::ScreenShareAudio`), or stop.
    pub fn set_screen_audio(&self, on: bool) {
        let _ = self.commands.send(Command::ScreenAudio(on));
    }

    /// How a camera (by its identity) or a shared screen (by its
    /// [`screen_key`]) is looked at from now on, through reconnects too.
    pub fn set_view(&self, key: &str, view: View) {
        let _ = self.commands.send(Command::View(key.to_owned(), view));
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// Stop playing everyone else (the microphone is the caller's to mute
    /// Stop (or start again) hearing the call (deafening).
    pub fn set_deafened(&self, deafened: bool) {
        self.deafened.store(deafened, Ordering::Relaxed);
    }

    /// Set a remote participant's local playback volume (`0.0` = local mute,
    /// `1.0` = 100%, up to `2.0` = 200%).
    pub fn set_participant_volume(&self, identity: &str, volume: f32) {
        let clamped = volume.clamp(0.0, 2.0);
        let mut remotes = self.remotes.lock().unwrap();
        if (clamped - 1.0).abs() < 0.001 {
            remotes.volumes.remove(identity);
        } else {
            remotes.volumes.insert(identity.to_owned(), clamped);
        }
    }

    /// Set a remote participant's screen-share audio local playback volume
    /// (`0.0` = local mute, `1.0` = 100%, up to `2.0` = 200%).
    pub fn set_screen_audio_volume(&self, identity: &str, volume: f32) {
        let clamped = volume.clamp(0.0, 2.0);
        let mut remotes = self.remotes.lock().unwrap();
        if (clamped - 1.0).abs() < 0.001 {
            remotes.screen_volumes.remove(identity);
        } else {
            remotes.screen_volumes.insert(identity.to_owned(), clamped);
        }
    }

    /// Change the noise gate's threshold mid-call (dBFS; at
    /// [`GATE_OFF_DB`] or below nothing is cut).
    pub fn set_gate_threshold(&self, db: f32) {
        self.gate.store(db.to_bits(), Ordering::Relaxed);
    }

    /// Set screen-share audio attenuation (`0.0` = off, `1.0` = full ducking
    /// while someone is speaking).
    pub fn set_attenuation(&self, amount: f32) {
        let clamped = amount.clamp(0.0, 1.0);
        self.attenuation.store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// Play a 48 kHz mono PCM soundboard clip into the call and local speaker.
    pub fn play_soundboard(&self, samples: Vec<f32>, volume: f32) {
        if let Ok(mut sb) = self.soundboard.lock() {
            sb.play(samples, volume);
        }
    }

    /// Stop any currently playing soundboard clip.
    pub fn stop_soundboard(&self) {
        if let Ok(mut sb) = self.soundboard.lock() {
            sb.stop();
        }
    }

    pub fn is_deafened(&self) -> bool {
        self.deafened.load(Ordering::Relaxed)
    }

    /// The network changed (the OS said so): reconnect now, on the new one,
    /// rather than waiting for the old path to be noticed dead.
    pub fn reconnect(&self) {
        let _ = self.commands.send(Command::Reconnect);
    }

    /// Cut signalling and media without a word to the server, as a dead
    /// network would. For testing reconnects.
    #[doc(hidden)]
    pub fn sever(&self) {
        let _ = self.commands.send(Command::Sever { signalling: true });
    }

    /// Cut only the media, leaving signalling up: a network that lost UDP,
    /// or a WebSocket that hasn't noticed yet. For testing reconnects.
    /// End the publisher connection outright, which no resume can mend: the
    /// engine has to rejoin. For testing.
    #[doc(hidden)]
    pub fn kill_publisher(&self) {
        let _ = self.commands.send(Command::KillPublisher);
    }

    #[doc(hidden)]
    pub fn sever_media(&self) {
        let _ = self.commands.send(Command::Sever { signalling: false });
    }

    /// Stop dead without leaving, as a process that exits mid-call does:
    /// the sockets close, but the server is never told we're going. For
    /// testing what the others see when we come back under the same identity.
    #[doc(hidden)]
    pub fn crash(self) {
        self.task.abort();
    }

    /// Leave the room and wait for the engine to finish.
    pub async fn leave(self) {
        let _ = self.commands.send(Command::Leave);
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut { self }.task).await;
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Leave);
    }
}

fn participant(p: &proto::ParticipantInfo) -> Participant {
    // Someone can have more than one track of a kind (republished, or an
    // old one muted): the one that's on is the one to show.
    let find = |source: proto::TrackSource| {
        let of = || p.tracks.iter().filter(move |t| t.r#type == proto::TrackType::Video as i32 && t.source == source as i32);
        of().find(|t| !t.muted).or_else(|| of().next())
    };
    let screen_audio = {
        let of = || p.tracks.iter().filter(|t| t.r#type == proto::TrackType::Audio as i32 && t.source == proto::TrackSource::ScreenShareAudio as i32);
        of().find(|t| !t.muted).or_else(|| of().next())
    };
    let (camera, screen) = (find(proto::TrackSource::Camera), find(proto::TrackSource::ScreenShare));
    let muted = !p.tracks.iter().any(|t| {
        t.r#type == proto::TrackType::Audio as i32
            && t.source != proto::TrackSource::ScreenShareAudio as i32
            && !t.muted
    });
    Participant {
        sid: p.sid.clone(),
        identity: p.identity.clone(),
        name: p.name.clone(),
        muted,
        camera: camera.is_some_and(|t| !t.muted),
        camera_sid: camera.map(|t| t.sid.clone()),
        screen: screen.is_some_and(|t| !t.muted),
        screen_sid: screen.map(|t| t.sid.clone()),
        screen_audio: screen_audio.is_some_and(|t| !t.muted),
        screen_audio_sid: screen_audio.map(|t| t.sid.clone()),
    }
}

/// One of our video tracks (camera or screen): whether it's on, its send
/// line once added, and the server's id for it once published.
struct Outgoing {
    source: Source,
    on: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    codec: Arc<AtomicU8>,
    /// Which layers someone is watching (bit `i` = layer `i`, smallest
    /// first), from the server's `SubscribedQualityUpdate`: the rest aren't
    /// encoded. All on until the server says otherwise.
    layers_on: Arc<AtomicU8>,
    /// Whether anyone has watched this publication yet. Until then a
    /// "nobody's watching" is ignored: the server can't subscribe anyone
    /// to a track it has had no media on, so pausing a new one would keep
    /// it unwatchable for good.
    watched: bool,
    /// The server's last word on who watches what, if it was "nobody" and
    /// ignored: it stands once someone has subscribed.
    ignored: Option<proto::SubscribedQualityUpdate>,
    mid: Option<Mid>,
    sid: Option<String>,
    /// The layers watched in the VP8 backup (when the track goes out as
    /// H.264): by people who can't decode H.264.
    backup_layers_on: Arc<AtomicU8>,
    /// The backup's send line, once the server has asked for it.
    backup_mid: Option<Mid>,
    /// The backup is being (or waits to be) published.
    backup_pending: bool,
}

impl Outgoing {
    fn new(source: Source) -> Outgoing {
        Outgoing {
            source,
            on: Arc::new(AtomicBool::new(false)),
            keyframe: Arc::new(AtomicBool::new(true)),
            codec: Arc::new(AtomicU8::new(video::encode_codec_tag(crate::video::preferred_outgoing_codec()))),
            layers_on: Arc::new(AtomicU8::new(video::ALL_LAYERS)),
            watched: false,
            ignored: None,
            mid: None,
            sid: None,
            backup_layers_on: Arc::new(AtomicU8::new(0)),
            backup_mid: None,
            backup_pending: false,
        }
    }

    fn backup_cid(&self) -> &'static str {
        match self.source {
            Source::Camera => CAMERA_BACKUP_CID,
            Source::Screen => SCREEN_BACKUP_CID,
        }
    }

    /// Forget the backup (a new publication, or a new session).
    fn drop_backup(&mut self) {
        self.backup_layers_on.store(0, Ordering::Relaxed);
        self.backup_mid = None;
        self.backup_pending = false;
    }

    fn cid(&self) -> &'static str {
        match self.source {
            Source::Camera => CAMERA_CID,
            Source::Screen => SCREEN_CID,
        }
    }
}

/// The size we ask other people's cameras for until we're told how they're
/// shown (see [`Call::set_view`]): full 720p so large call tiles
/// stay sharp on Retina/HiDPI displays (LiveKit still steps down automatically
/// on congestion).
const VIEW_SIZE: (u32, u32) = (1280, 720);
/// Larger than any layer: the server sends the biggest there is.
const BIGGEST: (u32, u32) = (7680, 4320);

/// Fold a speakers update into who's speaking: the server sends only those
/// whose state changed (started, stopped, or got louder or quieter).
fn apply_speakers(speakers: &mut HashMap<String, f32>, updates: &[proto::SpeakerInfo]) {
    for s in updates {
        if s.active {
            speakers.insert(s.sid.clone(), s.level);
        } else {
            speakers.remove(&s.sid);
        }
    }
}

fn sorted(participants: &HashMap<String, Participant>) -> Vec<Participant> {
    let mut list: Vec<Participant> = participants.values().cloned().collect();
    list.sort_by(|a, b| a.identity.cmp(&b.identity));
    list
}

/// ICE down this long (no path left, and none came back) is a lost
/// connection, not a blip.
const ICE_GRACE: Duration = Duration::from_secs(4);
/// How long an attempt gets to bring the media back before the next.
const ATTEMPT_WAIT: Duration = Duration::from_secs(10);
/// Resume attempts before falling back to a fresh join.
const RESUME_ATTEMPTS: u32 = 2;
/// Give up when nothing has worked for this long.
const GIVE_UP: Duration = Duration::from_secs(90);

/// What went wrong, and what it calls for.
enum Trouble {
    /// The path is gone; the session may well be alive on the server.
    Lost(String, ReconnectReason),
    /// The session is gone: only a fresh join will do.
    Rejoin(String),
    /// Over.
    End(String),
}

/// A reconnect in progress.
struct Recovery {
    started: Instant,
    attempt: u32,
    /// When to try again if the media isn't back by then.
    next: Instant,
    reason: ReconnectReason,
    rejoin: bool,
}

/// The task that owns the link and drives the call.
struct Engine {
    url: String,
    token: String,
    network: Network,
    refresh_token: Option<TokenSource>,
    muted: Arc<AtomicBool>,
    link: Link,
    /// TURN servers as last handed out (with their credentials).
    turn: Vec<TurnServer>,
    /// The server's id for our microphone track, once it's published.
    mic_sid: Option<String>,
    /// Outgoing screen-share audio track state.
    screen_audio_on: Arc<AtomicBool>,
    screen_audio_mid: Option<Mid>,
    screen_audio_sid: Option<String>,
    /// The publisher's DTLS is up: packets can be written.
    publishing: bool,
    ever_connected: bool,
    identity: String,
    own_sid: String,
    /// The server's ping interval and timeout, for a resumed connection.
    ping: (i32, i32),
    participants: HashMap<String, Participant>,
    /// LiveKit `joined_at` timestamp per participant sid, so stale ghost
    /// updates from a dying session never evict a newer rejoined session.
    joined_at: HashMap<String, i64>,
    /// Who's speaking now, by sid, with their level. The server only says
    /// whose state changed, so this keeps the rest.
    speakers: HashMap<String, f32>,
    /// Remote identities heard speaking directly from decoded audio frames.
    local_speaking: Vec<String>,
    remotes: Arc<Mutex<Remotes>>,
    /// Remote cameras.
    video: video::Receiver,
    /// Our camera: whether it's on, its send line once added, and the
    /// server's id for it once published.
    outgoing: [Outgoing; 2],
    /// Our upload, shared out between `outgoing`.
    uplink: Uplink,
    /// What the publisher was last told we'd like to send, in kbit/s.
    desired_upload: u32,
    /// And up to where it was to fill the upload with padding.
    fill_upload: u32,
    /// When the upload estimate was last started over, and how long to wait
    /// before the next time: see [`START_OVER`].
    started_over: Instant,
    start_over_wait: Duration,
    /// When to raise it next, to have the estimator look for more room.
    look_for_room: Instant,
    /// Until when the upload is settling after a drop: see [`SETTLE`].
    settling: Instant,
    /// Video tracks queued for sequential SDP renegotiation after a rejoin
    /// (published one per publisher `Answer` to avoid overlapping offers).
    pending_republish: Vec<Source>,
    pending_republish_screen_audio: bool,
    /// VP8 backups the server asked for while an offer was out.
    pending_backups: Vec<Source>,
    /// A publisher offer is out and its answer hasn't come: another offer
    /// now would cross it (the server answers the first with lines the
    /// second doesn't have, and the connection fails), so new tracks queue
    /// in `pending_republish` until it does.
    offering: bool,
    /// Which participant each subscriber media line belongs to (by mid).
    owners: HashMap<String, (String, String)>,
    /// How each camera and screen is looked at, where we've been told.
    views: HashMap<String, View>,
    /// A screen we've not been told about is paused.
    screens_on_request: bool,
    /// What we've asked the server for, by track sid.
    asked: HashMap<String, View>,
    events: mpsc::UnboundedSender<CallEvent>,
    pub_ice: IceConnectionState,
    sub_ice: IceConnectionState,
    ice_down_since: Option<Instant>,
    recovery: Option<Recovery>,
    /// The address the OS would send from, as last seen: when it changes,
    /// the machine moved networks and the old path is as good as gone.
    route: Option<std::net::IpAddr>,
    route_checked: Instant,
    /// Last time we nudged LiveKit with a PLI for subscribed video tracks that
    /// are marked active (`camera`/`screen` true) but haven't decoded a frame yet.
    last_keyframe_nudge: Instant,
}

/// How often to look at the default route.
const ROUTE_CHECK: Duration = Duration::from_secs(2);
/// How often to retry PLI for an active remote video track with no decoded frame yet.
const KEYFRAME_NUDGE: Duration = Duration::from_secs(1);

fn ice_up(state: IceConnectionState) -> bool {
    matches!(state, IceConnectionState::Connected | IceConnectionState::Completed)
}

impl Engine {
    /// How the camera or (with `screen`) shared screen under `key` is
    /// looked at.
    fn view(&self, key: &str, screen: bool) -> View {
        self.views.get(key).copied().unwrap_or(match screen {
            true if self.screens_on_request => View::Paused,
            true => View::Size(BIGGEST.0, BIGGEST.1),
            false => View::Size(VIEW_SIZE.0, VIEW_SIZE.1),
        })
    }

    /// Ask the server for every video track the way it's looked at, where
    /// that isn't what we last asked.
    fn ask_for_views(&mut self) {
        let tracks: Vec<(String, View)> = self
            .participants
            .values()
            .flat_map(|p| {
                let camera = p.camera_sid.clone().map(|sid| (sid, self.view(&p.identity, false)));
                let screen = p.screen_sid.clone().map(|sid| (sid, self.view(&screen_key(&p.identity), true)));
                camera.into_iter().chain(screen)
            })
            .collect();
        for (sid, view) in tracks {
            if self.asked.get(&sid) == Some(&view) {
                continue;
            }
            let size = match view {
                View::Paused => None,
                View::Size(width, height) => Some((width, height)),
            };
            tracing::debug!("{}: asking for {sid} {view:?}", self.identity);
            if self.link.signal.track_settings(&sid, size).is_ok() {
                self.asked.insert(sid, view);
            }
        }
    }

    fn set_view(&mut self, key: String, view: View) {
        if view == View::Paused {
            // Its last picture would be an old one by the time it's back.
            self.video.gone(&key);
        }
        self.views.insert(key, view);
        self.ask_for_views();
    }

    /// Who's speaking, loudest first, by identity (merging server active-speaker
    /// updates with locally detected speech from decoded remote audio).
    fn send_speaking(&self) {
        let mut loudest: Vec<(&String, f32)> = self.speakers.iter().map(|(sid, level)| (sid, *level)).collect();
        loudest.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut speaking: Vec<String> = loudest
            .into_iter()
            .filter_map(|(sid, _)| if *sid == self.own_sid { Some(self.identity.clone()) } else { self.participants.get(sid).map(|p| p.identity.clone()) })
            .collect();
        for id in &self.local_speaking {
            if !speaking.iter().any(|s| s == id) {
                speaking.push(id.clone());
            }
        }
        let _ = self.events.send(CallEvent::Speaking(speaking));
    }

    /// Take in a join response: who we are, who's here.
    fn joined(&mut self, join: &proto::JoinResponse) {
        if let Some(server) = &join.server_info {
            // Backup codecs (a VP8 copy of H.264 video) need a server from 2023 on.
            tracing::info!("{}: joined LiveKit {} ({})", self.identity, server.version, server.region);
        }
        self.own_sid = join.participant.as_ref().map(|p| p.sid.clone()).unwrap_or_default();
        self.ping = (join.ping_interval, join.ping_timeout);
        self.participants.clear();
        self.joined_at.clear();
        for p in &join.other_participants {
            if p.sid == self.own_sid
                || p.identity == self.identity
                || p.state == proto::participant_info::State::Disconnected as i32
            {
                continue;
            }
            let now = participant(p);
            let newer_exists = self.participants.iter().any(|(sid, existing)| {
                existing.identity == now.identity
                    && self.joined_at.get(sid).copied().unwrap_or(0) > p.joined_at
            });
            if newer_exists {
                continue;
            }
            let stale: Vec<String> = self
                .participants
                .iter()
                .filter(|(_, existing)| existing.identity == now.identity)
                .map(|(sid, _)| sid.clone())
                .collect();
            for sid in stale {
                self.participants.remove(&sid);
                self.joined_at.remove(&sid);
            }
            self.joined_at.insert(p.sid.clone(), p.joined_at);
            self.participants.insert(p.sid.clone(), now);
        }
        // A new session: whoever was speaking will be said again.
        self.speakers.clear();
        let _ = self.events.send(CallEvent::Speaking(Vec::new()));
        self.ask_for_views();
        let _ = self.events.send(CallEvent::Participants(sorted(&self.participants)));
    }

    async fn run(
        mut self,
        mut packets: mpsc::UnboundedReceiver<(u64, Vec<u8>, i8, bool)>,
        mut screen_audio_packets: mpsc::UnboundedReceiver<(u64, Vec<u8>)>,
        mut commands: mpsc::UnboundedReceiver<Command>,
        mut broken: mpsc::UnboundedReceiver<Mid>,
        mut video_packets: mpsc::UnboundedReceiver<video::VideoPacket>,
        mut local_speaking: mpsc::UnboundedReceiver<Vec<String>>,
    ) {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        let reason = loop {
            let step: Result<(), Trouble> = tokio::select! {
                event = self.link.signal_events.recv() => match event {
                    Some(event) => self.on_signal(event).await,
                    // Severed, or the pump died: the path is gone.
                    None => Err(Trouble::Lost("signalling lost".into(), ReconnectReason::RrSignalDisconnected)),
                },
                Some(mid) = broken.recv() => {
                    if self.video.broke(mid) {
                        let _ = self.link.subscriber.request_keyframe(mid);
                    }
                    Ok(())
                }
                event = self.link.pub_events.recv() => match event {
                    Some(event) => self.on_publisher(event),
                    None => Err(Trouble::Rejoin("publisher gone".into())),
                },
                event = self.link.sub_events.recv() => match event {
                    Some(event) => self.on_subscriber(event),
                    None => Err(Trouble::Rejoin("subscriber gone".into())),
                },
                Some((source, backup, codec, rid, rtp, packet)) = video_packets.recv() => {
                    if self.publishing
                        && let Some(mid) = self.outgoing.iter().find(|o| o.source == source).and_then(|o| if backup { o.backup_mid } else { o.mid })
                    {
                        let _ = self.link.publisher.write_video(mid, codec, rid, rtp, packet);
                    }
                    Ok(())
                }
                Some((rtp, packet, audio_level, vad)) = packets.recv() => {
                    if self.publishing {
                        // A failed write means the peer is closing; its event says why.
                        let _ = self.link.publisher.write_audio_with_level(self.link.mic_mid, rtp, packet, audio_level, vad);
                    }
                    Ok(())
                }
                Some((rtp, packet)) = screen_audio_packets.recv() => {
                    if self.publishing
                        && let Some(mid) = self.screen_audio_mid
                    {
                        let _ = self.link.publisher.write_audio(mid, rtp, packet);
                    }
                    Ok(())
                }
                Some(now_speaking) = local_speaking.recv() => {
                    if self.local_speaking != now_speaking {
                        self.local_speaking = now_speaking;
                        self.send_speaking();
                    }
                    Ok(())
                }
                command = commands.recv() => match command {
                    Some(Command::Mute(muted)) => {
                        if let Some(sid) = &self.mic_sid {
                            let _ = self.link.signal.mute(sid, muted);
                        }
                        Ok(())
                    }
                    Some(Command::Video(source, on)) => self.set_video(source, on).await,
                    Some(Command::ScreenAudio(on)) => self.set_screen_audio(on).await,
                    Some(Command::View(key, view)) => {
                        self.set_view(key, view);
                        Ok(())
                    }
                    Some(Command::Reconnect) => Err(Trouble::Lost("the network changed".into(), ReconnectReason::RrSwitchCandidate)),
                    Some(Command::KillPublisher) => {
                        self.link.publisher.close();
                        Ok(())
                    }
                    Some(Command::Sever { signalling }) => {
                        if signalling {
                            self.link.signal.sever();
                        }
                        self.link.publisher.sever();
                        self.link.subscriber.sever();
                        Ok(())
                    }
                    Some(Command::Leave) | None => {
                        let _ = self.link.signal.leave();
                        Err(Trouble::End("left".into()))
                    }
                },
                _ = tick.tick() => self.on_tick().await,
            };
            match step {
                Ok(()) => {}
                Err(Trouble::End(reason)) => break reason,
                Err(Trouble::Lost(why, reason)) => self.recover(why, reason, false).await,
                Err(Trouble::Rejoin(why)) => self.recover(why, ReconnectReason::RrUnknown, true).await,
            }
            if let Some(recovery) = &self.recovery
                && recovery.started.elapsed() > GIVE_UP
            {
                break format!("couldn't reconnect in {GIVE_UP:?}");
            }
        };
        self.link.publisher.close();
        self.link.subscriber.close();
        tracing::info!("{}: call ended: {reason}", self.identity);
        let _ = self.events.send(CallEvent::Ended(reason));
    }

    /// Start (or escalate) a reconnect, and make an attempt.
    async fn recover(&mut self, why: String, reason: ReconnectReason, rejoin: bool) {
        match &mut self.recovery {
            // Already at it: a further failure only matters if it says the
            // session is gone.
            Some(recovery) => {
                if rejoin && !recovery.rejoin {
                    recovery.rejoin = true;
                    recovery.next = Instant::now();
                } else {
                    return;
                }
            }
            None => {
                tracing::info!("{}: connection lost ({why}); reconnecting", self.identity);
                self.recovery = Some(Recovery { started: Instant::now(), attempt: 0, next: Instant::now(), reason, rejoin });
            }
        }
        self.attempt(&why).await;
    }

    /// One attempt: resume the session, or join afresh. Either way the media
    /// comes back through the ordinary loop; `on_tick` notices it did (or
    /// that it didn't, and tries again).
    async fn attempt(&mut self, why: &str) {
        let Some(recovery) = &mut self.recovery else { return };
        recovery.attempt += 1;
        recovery.next = Instant::now() + ATTEMPT_WAIT;
        if recovery.attempt > RESUME_ATTEMPTS {
            recovery.rejoin = true;
        }
        let (attempt, rejoin, reason) = (recovery.attempt, recovery.rejoin, recovery.reason);
        let _ = self.events.send(CallEvent::Reconnecting { attempt, reason: why.to_owned() });
        self.publishing = false;
        self.pub_ice = IceConnectionState::New;
        self.sub_ice = IceConnectionState::New;
        self.ice_down_since = None;

        let outcome = if rejoin { self.rejoin().await } else { self.resume(reason).await };
        match outcome {
            Ok(()) => {}
            // The server won't resume this session: straight to a fresh join.
            Err(CallError::Signal(crate::livekit::Error::Left(_) | crate::livekit::Error::Refused { .. })) if !rejoin => {
                tracing::info!("{}: the session can't be resumed; rejoining", self.identity);
                if let Some(recovery) = &mut self.recovery {
                    recovery.rejoin = true;
                    recovery.next = Instant::now();
                }
            }
            // Probably no network yet: wait a little and try again.
            Err(e) => {
                tracing::info!("{}: reconnect attempt {attempt} failed: {e}", self.identity);
                if let Some(recovery) = &mut self.recovery {
                    recovery.next = Instant::now() + Duration::from_secs(1 << attempt.min(3));
                }
            }
        }
    }

    /// Same session, new path: signalling reconnects as this participant,
    /// both peers gather afresh and restart ICE.
    async fn resume(&mut self, reason: ReconnectReason) -> Result<()> {
        let (signal, response, signal_events) = crate::livekit::resume(&self.url, &self.token, &self.own_sid, reason, self.ping).await?;
        if let Some(response) = response
            && !response.ice_servers.is_empty()
        {
            self.turn = turn_servers(&response.ice_servers);
        }
        // The server's subscriber offer (an ICE restart) is already on its
        // way; it waits in `signal_events` until both peers have new
        // candidates, so the answer carries them.
        let publisher = (self.network)(&format!("{}/pub", self.identity), &self.turn);
        let subscriber = (self.network)(&format!("{}/sub", self.identity), &self.turn);
        self.link.subscriber.restart(subscriber, false).await?;
        let offer = self.link.publisher.restart(publisher, true).await?;
        if let Some(sdp) = offer {
            signal.offer(sdp, 0)?;
            self.offering = true;
        }
        self.link.signal = signal;
        self.link.signal_events = signal_events;
        Ok(())
    }

    /// A new session: everything rebuilt, the microphone republished.
    async fn rejoin(&mut self) -> Result<()> {
        let _ = self.link.signal.leave();
        if let Some(refresh) = &self.refresh_token {
            match refresh().await {
                Ok(token) => self.token = token,
                Err(e) => tracing::warn!("{}: no fresh token ({e}); trying the old one", self.identity),
            }
        }
        let (link, join, turn) = open_link(&self.url, &self.token, &self.network, self.muted.load(Ordering::Relaxed)).await?;
        self.link.publisher.close();
        self.link.subscriber.close();
        self.link = link;
        self.turn = turn;
        self.offering = true;
        self.publishing = false;
        self.mic_sid = None;
        self.screen_audio_mid = None;
        self.screen_audio_sid = None;
        self.remotes.lock().unwrap().tracks.clear();
        self.video.reset();
        self.owners.clear();
        self.asked.clear();
        self.uplink.set_estimate(None);
        self.desired_upload = 0;
        self.pending_backups.clear();
        for out in &mut self.outgoing {
            out.mid = None;
            out.sid = None;
            out.drop_backup();
            out.keyframe.store(true, Ordering::Relaxed);
        }
        self.joined(&join);
        // Queue active video / screen-audio tracks to republish one by one
        // after the initial mic offer's Answer arrives, avoiding overlapping
        // publisher SDP offers in `have-local-offer` state.
        self.pending_republish.clear();
        for source in [Source::Camera, Source::Screen] {
            if self.outgoing(source).on.load(Ordering::Relaxed) {
                self.pending_republish.push(source);
            }
        }
        self.pending_republish_screen_audio = self.screen_audio_on.load(Ordering::Relaxed);
        Ok(())
    }

    /// Tell the publisher what to look for in the upload, and help its
    /// estimate back up after a drop.
    fn steer_upload(&mut self, now: Instant) {
        let mut desired = self.uplink.desired(now);
        // With a layer left out we'd send well below the estimate, which then
        // can't grow and sinks at every hiccup: pad up to what the layer needs.
        let mut fill = self.uplink.next_step(now);
        let mut start_over = None;
        if let Some(estimate) = self.uplink.estimate().filter(|&kbps| kbps < desired) {
            if now < self.settling {
                // Only ever down: a rise would have it probe.
                desired = estimate.min(self.desired_upload);
                fill = 0;
            } else if now >= self.look_for_room {
                // Only a rise has it look: back down on the next tick.
                self.look_for_room = now + LOOK_FOR_ROOM;
                desired += desired / 10;
                let since = now.duration_since(self.started_over);
                start_over = self.uplink.starved(now).filter(|_| since >= self.start_over_wait);
                if start_over.is_some() {
                    self.start_over_wait = if since > START_OVER * 16 { START_OVER * 2 } else { (self.start_over_wait * 2).min(START_OVER * 8) };
                    self.started_over = now;
                }
            }
        }
        if (fill, desired) != (self.fill_upload, self.desired_upload) {
            (self.fill_upload, self.desired_upload) = (fill, desired);
            let _ = self.link.publisher.set_desired_upload(fill, desired);
        }
        // After that, as it starts by probing for what's desired.
        if let Some(kbps) = start_over {
            tracing::info!("{}: upload estimate too low to use, starting over from {kbps} kbit/s", self.identity);
            let _ = self.link.publisher.restart_upload_estimate(kbps);
        }
    }

    async fn on_tick(&mut self) -> Result<(), Trouble> {
        let now = Instant::now();
        self.steer_upload(now);
        match &self.recovery {
            Some(recovery) => {
                if ice_up(self.pub_ice) && ice_up(self.sub_ice) && self.publishing {
                    let resumed = !recovery.rejoin;
                    tracing::info!("{}: reconnected after {:?} ({})", self.identity, recovery.started.elapsed(), if resumed { "resumed" } else { "rejoined" });
                    self.recovery = None;
                    // What we asked while signalling was going down may never
                    // have arrived.
                    self.asked.clear();
                    self.ask_for_views();
                    let _ = self.events.send(CallEvent::Reconnected { resumed });
                } else if now >= recovery.next {
                    self.attempt("still not connected").await;
                }
            }
            None => {
                if now.duration_since(self.route_checked) >= ROUTE_CHECK {
                    self.route_checked = now;
                    let route = crate::peer::default_route_address();
                    if route != self.route {
                        let why = format!("the network changed ({:?} → {:?})", self.route, route);
                        self.route = route;
                        // No route at all: nothing to reconnect over yet. The
                        // path check notices; the next route change retries.
                        if route.is_some() {
                            return Err(Trouble::Lost(why, ReconnectReason::RrSwitchCandidate));
                        }
                    }
                }
                if let Some(since) = self.ice_down_since
                    && since.elapsed() > ICE_GRACE
                {
                    let reason = if ice_up(self.pub_ice) { ReconnectReason::RrSubscriberFailed } else { ReconnectReason::RrPublisherFailed };
                    return Err(Trouble::Lost(format!("no media path for {ICE_GRACE:?}"), reason));
                }
                if ice_up(self.sub_ice) && now.duration_since(self.last_keyframe_nudge) >= KEYFRAME_NUDGE {
                    self.last_keyframe_nudge = now;
                    self.nudge_missing_video();
                }
            }
        }
        Ok(())
    }

    /// Ask LiveKit for a keyframe on any active remote camera/screen track that
    /// hasn't produced a decoded picture yet (e.g. after a peer rejoins or
    /// unmutes and the initial PLI fired before SSRC binding).
    fn nudge_missing_video(&self) {
        for p in self.participants.values() {
            let checks = [
                (p.camera, p.camera_sid.as_deref(), p.identity.clone(), false),
                (p.screen, p.screen_sid.as_deref(), screen_key(&p.identity), true),
            ];
            for (active, track_sid, key, screen) in checks {
                let Some(track_sid) = track_sid.filter(|_| active) else { continue };
                if self.view(&key, screen) == View::Paused || self.video.screens.get(&key).is_some() {
                    continue;
                }
                for (mid, (owner_sid, owner_track)) in &self.owners {
                    if owner_sid == &p.sid && owner_track == track_sid {
                        let _ = self.link.subscriber.request_keyframe(Mid::from(mid.as_str()));
                    }
                }
            }
        }
    }

    fn on_ice(&mut self) {
        let up = ice_up(self.pub_ice) && (ice_up(self.sub_ice) || !self.ever_connected);
        if up {
            self.ice_down_since = None;
        } else if self.ever_connected && self.ice_down_since.is_none() {
            self.ice_down_since = Some(Instant::now());
        }
    }

    fn outgoing(&mut self, source: Source) -> &mut Outgoing {
        match source {
            Source::Camera => &mut self.outgoing[0],
            Source::Screen => &mut self.outgoing[1],
        }
    }

    /// Add a video track and its send line (the first time it's turned on
    /// in a session): the camera in three sizes, the screen in one.
    async fn publish(&mut self, source: Source) -> Result<()> {
        let cid = self.outgoing(source).cid();
        let (kind, size, layers): (proto::TrackSource, (u32, u32), &[&str]) = match source {
            Source::Camera => (proto::TrackSource::Camera, CAMERA_SIZE, &CAMERA_LAYERS),
            Source::Screen => (proto::TrackSource::ScreenShare, SCREEN_SIZE, &[]),
        };
        // H.264 goes out with a VP8 backup: the server asks for it (and we
        // encode it) only while someone watching can't decode H.264.
        let primary = video::decode_codec_tag(self.outgoing(source).codec.load(Ordering::Relaxed));
        let codecs = match primary {
            crate::video::VideoCodec::H264 => vec![(video::codec_name(primary).to_owned(), cid.to_owned()), ("vp8".to_owned(), String::new())],
            crate::video::VideoCodec::Vp8 => Vec::new(),
        };
        self.link.signal.add_track(AddTrack {
            cid: cid.into(),
            name: cid.into(),
            kind: proto::TrackType::Video,
            source: kind,
            muted: false,
            width: size.0,
            height: size.1,
            layers: video_layers(source),
            codecs,
            backup_policy: proto::BackupCodecPolicy::Simulcast,
            ..Default::default()
        })?;
        let (sdp, mid) = self.link.publisher.offer_video(&format!("{}-{cid}", self.identity), cid, layers).await?;
        self.link.signal.offer(sdp, 1)?;
        self.offering = true;
        let out = self.outgoing(source);
        out.mid = Some(mid);
        out.keyframe.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Add the VP8 backup of an H.264 track the server has asked for: the
    /// published track gains a codec, on a send line of its own.
    async fn publish_backup(&mut self, source: Source) -> Result<()> {
        let out = self.outgoing(source);
        let (cid, backup_cid, sid) = (out.cid(), out.backup_cid(), out.sid.clone().unwrap_or_default());
        let (kind, size, layers): (proto::TrackSource, (u32, u32), &[&str]) = match source {
            Source::Camera => (proto::TrackSource::Camera, CAMERA_SIZE, &CAMERA_LAYERS),
            Source::Screen => (proto::TrackSource::ScreenShare, SCREEN_SIZE, &[]),
        };
        self.link.signal.add_track(AddTrack {
            cid: backup_cid.into(),
            name: cid.into(),
            kind: proto::TrackType::Video,
            source: kind,
            muted: false,
            width: size.0,
            height: size.1,
            layers: video_layers(source),
            codecs: vec![("vp8".to_owned(), backup_cid.to_owned())],
            sid,
            ..Default::default()
        })?;
        let (sdp, mid) = self.link.publisher.offer_video(&format!("{}-{cid}", self.identity), backup_cid, layers).await?;
        self.link.signal.offer(sdp, 1)?;
        self.offering = true;
        let out = self.outgoing(source);
        out.backup_mid = Some(mid);
        out.keyframe.store(true, Ordering::Relaxed);
        tracing::info!("{}: {source:?}: publishing a VP8 backup for viewers without H.264", self.identity);
        Ok(())
    }

    async fn publish_screen_audio(&mut self) -> Result<()> {
        self.link.signal.add_track(AddTrack {
            cid: SCREEN_AUDIO_CID.into(),
            name: SCREEN_AUDIO_CID.into(),
            kind: proto::TrackType::Audio,
            source: proto::TrackSource::ScreenShareAudio,
            muted: false,
            width: 0,
            height: 0,
            layers: Vec::new(),
            ..Default::default()
        })?;
        let (sdp, mid) = self.link.publisher.offer_audio(&format!("{}-screen-audio", self.identity), SCREEN_AUDIO_CID).await?;
        self.link.signal.offer(sdp, 1)?;
        self.offering = true;
        self.screen_audio_mid = Some(mid);
        Ok(())
    }

    async fn set_screen_audio(&mut self, on: bool) -> Result<(), Trouble> {
        self.screen_audio_on.store(on, Ordering::Relaxed);
        if on && self.screen_audio_mid.is_none() {
            if self.offering {
                self.pending_republish_screen_audio = true;
            } else if let Err(e) = self.publish_screen_audio().await {
                tracing::warn!("{}: publishing screen audio: {e}", self.identity);
            }
        } else if let Some(sid) = self.screen_audio_sid.clone() {
            let _ = self.link.signal.mute(&sid, !on);
        }
        Ok(())
    }

    async fn set_video(&mut self, source: Source, on: bool) -> Result<(), Trouble> {
        let mid_is_none = self.outgoing(source).mid.is_none();
        let sid = self.outgoing(source).sid.clone();
        if on && mid_is_none {
            self.outgoing(source).on.store(true, Ordering::Relaxed);
            if self.offering {
                if !self.pending_republish.contains(&source) {
                    self.pending_republish.push(source);
                }
            } else if let Err(e) = self.publish(source).await {
                tracing::warn!("{}: publishing {source:?}: {e}", self.identity);
            }
        } else if let Some(sid) = sid {
            if on {
                // Tell LiveKit to unmute before enabling capture + keyframe so
                // the first keyframe isn't dropped while the SFU still thinks
                // the track is muted.
                let _ = self.link.signal.mute(&sid, false);
                let out = self.outgoing(source);
                out.keyframe.store(true, Ordering::Relaxed);
                out.on.store(true, Ordering::Relaxed);
            } else {
                self.outgoing(source).on.store(false, Ordering::Relaxed);
                let _ = self.link.signal.mute(&sid, true);
            }
        } else {
            self.outgoing(source).on.store(on, Ordering::Relaxed);
        }
        Ok(())
    }

    fn on_publisher(&mut self, event: PeerEvent) -> Result<(), Trouble> {
        match event {
            PeerEvent::KeyframeRequest { mid } => {
                if let Some(out) = self.outgoing.iter().find(|o| o.mid == Some(mid) || o.backup_mid == Some(mid)) {
                    out.keyframe.store(true, Ordering::Relaxed);
                }
            }
            PeerEvent::Upload(kbps) => {
                if let (Some(before), Some(after)) = (self.uplink.estimate(), kbps) {
                    let now = Instant::now();
                    if after < before * 9 / 10 {
                        self.settling = now + SETTLE;
                        self.look_for_room = self.settling;
                    }
                }
                self.uplink.set_estimate(kbps);
            }
            PeerEvent::VideoCodec { mid, codec } => {
                if let Some(out) = self.outgoing.iter().find(|o| o.mid == Some(mid)) {
                    let tag = video::encode_codec_tag(codec);
                    if out.codec.swap(tag, Ordering::Relaxed) != tag {
                        tracing::info!("{}: {:?} negotiated {codec}", self.identity, out.source);
                        out.keyframe.store(true, Ordering::Relaxed);
                    }
                }
            }
            PeerEvent::Connected => {
                self.publishing = true;
                for out in &self.outgoing {
                    if out.on.load(Ordering::Relaxed) {
                        out.keyframe.store(true, Ordering::Relaxed);
                    }
                }
                if !self.ever_connected {
                    self.ever_connected = true;
                    let _ = self.events.send(CallEvent::Connected);
                }
            }
            PeerEvent::IceState(state) => {
                self.pub_ice = state;
                // ICE back after a restart: DTLS never went, so writing resumes.
                if ice_up(state) && self.ever_connected {
                    if !self.publishing {
                        for out in &self.outgoing {
                            if out.on.load(Ordering::Relaxed) {
                                out.keyframe.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                    self.publishing = true;
                }
                self.on_ice();
            }
            PeerEvent::Path { alive: false } if self.ever_connected && self.recovery.is_none() => {
                return Err(Trouble::Lost(format!("nothing from the server for {PATH_TIMEOUT:?}"), ReconnectReason::RrPublisherFailed));
            }
            PeerEvent::Closed(reason) => return Err(Trouble::Rejoin(format!("publisher: {reason}"))),
            _ => {}
        }
        Ok(())
    }

    async fn on_signal(&mut self, event: SignalEvent) -> Result<(), Trouble> {
        let lost = |what: &str, e: &dyn std::fmt::Display| Trouble::Lost(format!("{what}: {e}"), ReconnectReason::RrSignalDisconnected);
        match event {
            SignalEvent::Answer(answer) => {
                if let Err(e) = self.link.publisher.accept_answer(&answer.sdp).await {
                    return Err(Trouble::Rejoin(format!("publisher answer: {e}")));
                }
                self.offering = false;
                // Any initial keyframe encoded before this Answer arrived was
                // dropped while the track had no negotiated VP8 payload type;
                // force a fresh keyframe now so LiveKit's DownTrack starts
                // forwarding immediately instead of waiting for `kf_max_dist`.
                for out in &self.outgoing {
                    if out.on.load(Ordering::Relaxed) && out.mid.is_some() {
                        out.keyframe.store(true, Ordering::Relaxed);
                    }
                }
                // Publish one queued track (after a rejoin, or turned on while
                // an offer was out) per completed offer/answer round-trip, so
                // two offers never overlap.
                // A queued track since turned off is skipped, or nothing would
                // be offered and no answer would come to move the rest on.
                while !self.offering {
                    if !self.pending_republish.is_empty() {
                        let source = self.pending_republish.remove(0);
                        if self.outgoing(source).on.load(Ordering::Relaxed)
                            && self.outgoing(source).mid.is_none()
                            && let Err(e) = self.publish(source).await
                        {
                            tracing::warn!("{}: publishing queued {source:?}: {e}", self.identity);
                        }
                    } else if !self.pending_backups.is_empty() {
                        let source = self.pending_backups.remove(0);
                        if self.outgoing(source).backup_mid.is_none()
                            && self.outgoing(source).sid.is_some()
                            && let Err(e) = self.publish_backup(source).await
                        {
                            tracing::warn!("{}: publishing the queued {source:?} VP8 backup: {e}", self.identity);
                        }
                    } else if std::mem::take(&mut self.pending_republish_screen_audio) {
                        if self.screen_audio_on.load(Ordering::Relaxed)
                            && self.screen_audio_mid.is_none()
                            && let Err(e) = self.publish_screen_audio().await
                        {
                            tracing::warn!("{}: publishing queued screen audio: {e}", self.identity);
                        }
                    } else {
                        break;
                    }
                }
            }
            SignalEvent::Offer(offer) => {
                let incoming = video::owners(&offer.sdp);
                let mut reset_mids = Vec::new();
                for (mid, owner) in &incoming {
                    if self.owners.get(mid).is_some_and(|prev| prev != owner) {
                        // LiveKit reused a `mid` for a new track (e.g. after a
                        // participant rejoined); reset its VP8 decoder and audio jitter buffer cleanly.
                        self.video.reset_mid(mid);
                        self.remotes.lock().unwrap().tracks.remove(&Mid::from(mid.as_str()));
                        reset_mids.push(mid.clone());
                    }
                }
                tracing::debug!("{}: subscriber offer {}: owners {incoming:?}, reset {reset_mids:?}", self.identity, offer.id);
                self.owners.extend(incoming);
                let reset_mid_ids: Vec<Mid> = reset_mids.iter().map(|m| Mid::from(m.as_str())).collect();
                let answer = match self.link.subscriber.accept_offer(&offer.sdp, reset_mid_ids).await {
                    Ok(answer) => answer,
                    Err(e) => return Err(Trouble::Rejoin(format!("subscriber offer: {e}"))),
                };
                self.link.signal.answer(answer, offer.id).map_err(|e| lost("answering", &e))?;
                // Proactively ask LiveKit for a keyframe on reused mids so
                // DownTrack doesn't sit silently waiting for the next keyframe.
                for mid_str in reset_mids {
                    let _ = self.link.subscriber.request_keyframe(Mid::from(mid_str.as_str()));
                }
            }
            SignalEvent::Candidate { target: Target::Publisher, candidate } => {
                if let Err(e) = self.link.publisher.add_remote_candidate(&candidate) {
                    tracing::debug!("publisher candidate {candidate:?}: {e}");
                }
            }
            SignalEvent::Candidate { target: Target::Subscriber, candidate } => {
                if let Err(e) = self.link.subscriber.add_remote_candidate(&candidate) {
                    tracing::debug!("subscriber candidate {candidate:?}: {e}");
                }
            }
            SignalEvent::TrackPublished { cid, track } if cid == CAMERA_CID || cid == SCREEN_CID => {
                let source = if cid == CAMERA_CID { Source::Camera } else { Source::Screen };
                let out = self.outgoing(source);
                out.sid = track.map(|t| t.sid);
                // A new publication: send everything until the server narrows it.
                out.layers_on.store(video::ALL_LAYERS, Ordering::Relaxed);
                out.drop_backup();
                out.watched = false;
                out.ignored = None;
                if out.on.load(Ordering::Relaxed) {
                    out.keyframe.store(true, Ordering::Relaxed);
                }
            }
            SignalEvent::TrackPublished { cid, track } if cid == SCREEN_AUDIO_CID => {
                self.screen_audio_sid = track.map(|t| t.sid);
                if let Some(sid) = &self.screen_audio_sid
                    && !self.screen_audio_on.load(Ordering::Relaxed)
                {
                    let _ = self.link.signal.mute(sid, true);
                }
            }
            SignalEvent::TrackPublished { cid, track } if cid == MIC_CID => {
                self.mic_sid = track.map(|t| t.sid);
                // Muted while the track was being republished after a rejoin.
                if let Some(sid) = &self.mic_sid
                    && self.muted.load(Ordering::Relaxed)
                {
                    let _ = self.link.signal.mute(sid, true);
                }
            }
            SignalEvent::Participants(updates) => {
                let mut changed = false;
                for p in updates {
                    if p.sid == self.own_sid || p.identity == self.identity {
                        continue;
                    }
                    changed = true;
                    let now = participant(&p);
                    let left = p.state == proto::participant_info::State::Disconnected as i32;
                    if left {
                        let removed = self.participants.remove(&p.sid);
                        self.joined_at.remove(&p.sid);
                        if self.speakers.remove(&p.sid).is_some() {
                            self.send_speaking();
                        }
                        // Only clear video if no newer session for the same identity has
                        // already replaced this stale sid (e.g. rapid rejoin / app update).
                        let still_here = self.participants.values().any(|other| other.identity == now.identity);
                        if removed.is_some() && !still_here {
                            self.video.gone(&now.identity);
                            self.video.gone(&screen_key(&now.identity));
                        }
                    } else {
                        // Ignore stale updates from an older dying session when a newer
                        // rejoined session for the same identity is already active.
                        let newer_exists = self.participants.iter().any(|(sid, other)| {
                            sid != &p.sid
                                && other.identity == now.identity
                                && self.joined_at.get(sid).copied().unwrap_or(0) > p.joined_at
                        });
                        if newer_exists {
                            continue;
                        }
                        // Evict any older ghost session for the same identity so a peer
                        // restarting/updating never appears twice in the call.
                        let stale_sids: Vec<String> = self
                            .participants
                            .iter()
                            .filter(|(sid, other)| *sid != &p.sid && other.identity == now.identity)
                            .map(|(sid, _)| sid.clone())
                            .collect();
                        for sid in stale_sids {
                            self.participants.remove(&sid);
                            self.joined_at.remove(&sid);
                            self.speakers.remove(&sid);
                        }
                        if !now.camera {
                            self.video.gone(&now.identity);
                        }
                        if !now.screen {
                            self.video.gone(&screen_key(&now.identity));
                        }
                        self.joined_at.insert(p.sid.clone(), p.joined_at);
                        self.participants.insert(p.sid.clone(), now);
                    }
                }
                if changed {
                    for p in self.participants.values() {
                        tracing::info!("{}: {} camera {:?} (on: {}), screen {:?} (on: {})", self.identity, p.identity, p.camera_sid, p.camera, p.screen_sid, p.screen);
                    }
                    self.ask_for_views();
                    let _ = self.events.send(CallEvent::Participants(sorted(&self.participants)));
                }
            }
            SignalEvent::Speakers(speakers) => {
                apply_speakers(&mut self.speakers, &speakers);
                self.send_speaking();
            }
            SignalEvent::Leave(leave) => {
                use proto::leave_request::Action;
                let why = format!("the server asked us to leave ({:?})", leave.reason());
                return Err(match leave.action() {
                    Action::Resume => Trouble::Lost(why, ReconnectReason::RrUnknown),
                    Action::Reconnect => Trouble::Rejoin(why),
                    Action::Disconnect if leave.can_reconnect => Trouble::Rejoin(why),
                    Action::Disconnect => Trouble::End(why),
                });
            }
            SignalEvent::Closed(reason) => return Err(Trouble::Lost(format!("signalling closed: {reason}"), ReconnectReason::RrSignalDisconnected)),
            SignalEvent::Other(message) => match *message {
                proto::signal_response::Message::SubscribedQualityUpdate(update) => self.on_watched(update).await,
                // The first subscriber: from here on "nobody's watching"
                // (they have it paused, say) means just that.
                proto::signal_response::Message::TrackSubscribed(track) => {
                    if let Some(out) = self.outgoing.iter_mut().find(|o| o.sid.as_deref() == Some(track.track_sid.as_str())) {
                        out.watched = true;
                        if let Some(update) = out.ignored.take() {
                            self.on_watched(update).await;
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
        Ok(())
    }

    /// The server's word on which layers of one of our tracks are watched:
    /// only those are encoded.
    async fn on_watched(&mut self, update: proto::SubscribedQualityUpdate) {
        let Some(out) = self.outgoing.iter_mut().find(|o| o.sid.as_deref() == Some(update.track_sid.as_str())) else { return };
        let layers = match out.source {
            Source::Camera => CAMERA_LAYERS.len(),
            Source::Screen => 1,
        };
        let primary = video::decode_codec_tag(out.codec.load(Ordering::Relaxed));
        let mask = video::subscribed_layers(&update, layers, Some((primary, true)));
        let backup = if primary == crate::video::VideoCodec::Vp8 {
            0
        } else {
            video::subscribed_layers(&update, layers, Some((crate::video::VideoCodec::Vp8, false)))
        };
        out.watched |= mask | backup != 0;
        if !out.watched {
            // The server's first word on a new track, before it has
            // any media to subscribe anyone to: keep sending.
            out.ignored = Some(update);
            return;
        }
        // Whatever was ignored before is out of date now.
        out.ignored = None;
        if out.layers_on.swap(mask, Ordering::Relaxed) != mask {
            tracing::info!("{}: {:?} layers watched: {mask:03b}", self.identity, out.source);
        }
        if out.backup_layers_on.swap(backup, Ordering::Relaxed) != backup {
            tracing::info!("{}: {:?} VP8 backup layers watched: {backup:03b}", self.identity, out.source);
        }
        if backup != 0 && out.backup_mid.is_none() && !out.backup_pending {
            out.backup_pending = true;
            let source = out.source;
            if self.offering {
                self.pending_backups.push(source);
            } else if let Err(e) = self.publish_backup(source).await {
                tracing::warn!("{}: publishing the {source:?} VP8 backup: {e}", self.identity);
            }
        }
    }

    fn on_subscriber(&mut self, event: PeerEvent) -> Result<(), Trouble> {
        match event {
            PeerEvent::Audio { mid, rtp_time, data } => {
                let now = Instant::now();
                let (owner, is_screen_audio) = self
                    .owners
                    .get(&mid.to_string())
                    .and_then(|(sid, track_sid)| {
                        let p = self.participants.get(sid)?;
                        let screen_audio = p.screen_audio_sid.as_deref() == Some(track_sid.as_str());
                        Some((Some(p.identity.clone()), screen_audio))
                    })
                    .unwrap_or((None, false));
                let mut remotes = self.remotes.lock().unwrap();
                let fresh = || {
                    JitterBuffer::new().map(|buffer| Remote {
                        buffer,
                        last_packet: now,
                        identity: owner.clone(),
                        screen_audio: is_screen_audio,
                        loud_at: None,
                    })
                };
                let remote = match remotes.tracks.entry(mid) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => match fresh() {
                        Ok(remote) => entry.insert(remote),
                        Err(e) => return Err(Trouble::End(format!("decoder: {e}"))),
                    },
                };
                if now.duration_since(remote.last_packet) > IDLE {
                    match fresh() {
                        Ok(fresh) => *remote = fresh,
                        Err(e) => return Err(Trouble::End(format!("decoder: {e}"))),
                    }
                }
                if remote.identity.is_none() {
                    remote.identity = owner;
                }
                if is_screen_audio {
                    remote.screen_audio = true;
                }
                remote.last_packet = now;
                remote.buffer.push(rtp_time, data.to_vec(), now);
            }
            PeerEvent::Video { mid, codec, data, keyframe, contiguous, .. } => {
                // A person's screen is kept apart from their camera.
                let key = self.owners.get(&mid.to_string()).and_then(|(sid, track)| {
                    let p = self.participants.get(sid)?;
                    let screen = p.screen_sid.as_deref() == Some(track.as_str());
                    Some((if screen { screen_key(&p.identity) } else { p.identity.clone() }, screen))
                });
                // One that's paused can still have a few frames on the way.
                if let Some((key, screen)) = key
                    && self.view(&key, screen) != View::Paused
                    && self.video.frame(mid, codec, &key, data, keyframe, contiguous)
                {
                    let _ = self.link.subscriber.request_keyframe(mid);
                }
            }
            PeerEvent::IceState(state) => {
                self.sub_ice = state;
                self.on_ice();
            }
            PeerEvent::MediaAdded { mid, kind: MediaKind::Audio } => tracing::debug!("{}: remote audio on {mid}", self.identity),
            PeerEvent::MediaAdded { mid, kind: MediaKind::Video } => {
                tracing::debug!("{}: remote video on {mid}; requesting keyframe", self.identity);
                let _ = self.link.subscriber.request_keyframe(mid);
            }
            PeerEvent::Path { alive: false } if self.ever_connected && self.recovery.is_none() => {
                return Err(Trouble::Lost(format!("nothing from the server for {PATH_TIMEOUT:?}"), ReconnectReason::RrSubscriberFailed));
            }
            PeerEvent::Closed(reason) => return Err(Trouble::Rejoin(format!("subscriber: {reason}"))),
            _ => {}
        }
        Ok(())
    }
}

/// Where the microphone's frames go. Lives on the audio thread.
pub struct Microphone {
    gate: NoiseGate,
    /// The threshold the call wants (f32 bits), and the one the gate has.
    threshold: Arc<AtomicU32>,
    applied: f32,
    encoder: Encoder,
    rtp: u64,
    packets: mpsc::UnboundedSender<(u64, Vec<u8>, i8, bool)>,
    muted: Arc<AtomicBool>,
    events: mpsc::UnboundedSender<CallEvent>,
    echo: Option<EchoCanceller>,
    soundboard: Arc<Mutex<SoundboardBuf>>,
}

impl Microphone {
    /// Clean every frame with `echo` first. Give the [`Speaker`] the same
    /// canceller, so it knows what was played.
    pub fn set_echo_canceller(&mut self, echo: Option<EchoCanceller>) {
        self.echo = echo;
    }

    pub fn set_gate_threshold(&mut self, db: f32) {
        self.threshold.store(db.to_bits(), Ordering::Relaxed);
    }

    /// One 20 ms frame of microphone: echo-cancelled, gated, encoded and
    /// sent (unless muted).
    pub fn push(&mut self, frame: &[f32; FRAME]) {
        let mut frame = *frame;
        let wanted = f32::from_bits(self.threshold.load(Ordering::Relaxed));
        if wanted != self.applied {
            self.applied = wanted;
            self.gate.set_threshold(wanted);
        }
        // Even while muted: the canceller keeps adapting, so unmuting
        // doesn't let a burst of echo through.
        if let Some(echo) = &self.echo {
            echo.capture(&mut frame);
        }
        if let Some(reading) = self.gate.process(&mut frame) {
            let _ = self.events.send(CallEvent::Level(reading));
        }
        // Muted time still passes in RTP: the far end sees a gap, not a
        // stretch of audio squeezed together.
        let rtp = self.rtp;
        self.rtp += FRAME as u64;
        let is_muted = self.muted.load(Ordering::Relaxed);
        if is_muted {
            frame.fill(0.0);
        }
        let has_soundboard = self.soundboard.lock().ok().is_some_and(|mut sb| sb.pull_tx(&mut frame));
        if is_muted && !has_soundboard {
            return;
        }
        let db = frame_dbfs(&frame);
        let audio_level = db.round().clamp(-127.0, 0.0) as i8;
        let vad = db > SPEAKING_DB;
        match self.encoder.encode(&frame) {
            Ok(packet) => {
                let _ = self.packets.send((rtp, packet, audio_level, vad));
            }
            Err(e) => tracing::warn!("encoding the microphone: {e}"),
        }
    }
}

/// Where the loudspeaker's frames come from. Lives on the audio thread.
pub struct Speaker {
    remotes: Arc<Mutex<Remotes>>,
    frames: Vec<[f32; FRAME]>,
    echo: Option<EchoCanceller>,
    /// Deafened: everyone else is still received (and their buffers kept
    /// moving) but not played.
    deafened: Arc<AtomicBool>,
    /// Reports locally detected remote speakers to the engine.
    local_speaking: mpsc::UnboundedSender<Vec<String>>,
    last_speaking: Vec<String>,
    attenuation: Arc<AtomicU32>,
    duck_gain: f32,
    soundboard: Arc<Mutex<SoundboardBuf>>,
}

impl Speaker {
    /// Tell `echo` about every frame played; see
    /// [`Microphone::set_echo_canceller`].
    pub fn set_echo_canceller(&mut self, echo: Option<EchoCanceller>) {
        self.echo = echo;
    }

    /// Each live remote track's jitter buffer: target delay and counters.
    pub fn stats(&self) -> Vec<(Duration, JitterStats)> {
        let now = Instant::now();
        let remotes = self.remotes.lock().unwrap();
        remotes
            .tracks
            .values()
            .filter(|r| now.duration_since(r.last_packet) <= IDLE)
            .map(|r| (r.buffer.target_delay(), r.buffer.stats()))
            .collect()
    }

    /// The next 20 ms of everyone else, mixed.
    pub fn pull(&mut self, out: &mut [f32; FRAME]) {
        let now = Instant::now();
        let mut remotes = self.remotes.lock().unwrap();
        // Borrowed field by field: this runs on the audio thread every 20 ms,
        // where copying the volume tables would allocate.
        let Remotes { tracks, volumes, screen_volumes } = &mut *remotes;
        let live = tracks.values_mut().filter(|r| now.duration_since(r.last_packet) <= IDLE);
        let mut used = 0;
        let mut screen_indices: Vec<usize> = Vec::new();
        let mut speaking_now = Vec::new();
        for remote in live {
            if used == self.frames.len() {
                self.frames.push([0.0; FRAME]);
            }
            if remote.buffer.pop(&mut self.frames[used]).is_ok() {
                if !remote.screen_audio {
                    if frame_dbfs(&self.frames[used]) > SPEAKING_DB {
                        remote.loud_at = Some(now);
                    }
                    if remote.loud_at.is_some_and(|at| now.duration_since(at) < SPEAKING_HOLD)
                        && let Some(id) = &remote.identity
                        && !speaking_now.contains(id)
                    {
                        speaking_now.push(id.clone());
                    }
                }
                let table = if remote.screen_audio { &*screen_volumes } else { &*volumes };
                let gain = remote.identity.as_deref().and_then(|id| table.get(id).copied()).unwrap_or(1.0);
                if gain <= 0.001 {
                    continue;
                }
                if (gain - 1.0).abs() > 0.001 {
                    for s in &mut self.frames[used] {
                        *s *= gain;
                    }
                }
                if remote.screen_audio {
                    screen_indices.push(used);
                }
                used += 1;
            }
        }
        drop(remotes);
        // Smoothly attenuate (duck) screen-share audio while anyone is speaking.
        let atten = f32::from_bits(self.attenuation.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        let target_duck = if !speaking_now.is_empty() && atten > 0.001 { 1.0 - atten } else { 1.0 };
        let alpha = if target_duck < self.duck_gain { 0.35 } else { 0.08 };
        self.duck_gain += (target_duck - self.duck_gain) * alpha;
        if (self.duck_gain - 1.0).abs() > 0.001 {
            for idx in screen_indices {
                for s in &mut self.frames[idx] {
                    *s *= self.duck_gain;
                }
            }
        }
        // Mix local soundboard sidetone into the speaker unless deafened.
        if !self.deafened.load(Ordering::Relaxed) {
            if used == self.frames.len() {
                self.frames.push([0.0; FRAME]);
            }
            if self.soundboard.lock().ok().is_some_and(|mut sb| sb.pull_rx(&mut self.frames[used])) {
                used += 1;
            }
        }
        speaking_now.sort();
        if speaking_now != self.last_speaking {
            self.last_speaking = speaking_now.clone();
            let _ = self.local_speaking.send(speaking_now);
        }
        if self.deafened.load(Ordering::Relaxed) {
            used = 0;
        }
        mix(self.frames[..used].iter(), out);
        if let Some(echo) = &self.echo {
            echo.render(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(sid: &str, level: f32, active: bool) -> proto::SpeakerInfo {
        proto::SpeakerInfo { sid: sid.into(), level, active }
    }

    #[test]
    fn speakers_updates_are_changes_not_the_whole_list() {
        let mut speakers = HashMap::new();
        apply_speakers(&mut speakers, &[info("a", 0.5, true)]);
        // b starting doesn't stop a.
        apply_speakers(&mut speakers, &[info("b", 0.8, true)]);
        assert_eq!(speakers.len(), 2);
        // a stopping leaves b, with a's level forgotten.
        apply_speakers(&mut speakers, &[info("a", 0.0, false)]);
        assert_eq!(speakers.keys().collect::<Vec<_>>(), [&"b".to_owned()]);
        // A louder b is still b.
        apply_speakers(&mut speakers, &[info("b", 0.9, true)]);
        assert_eq!(speakers.get("b"), Some(&0.9));
    }
}
