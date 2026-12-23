//! Voice messages: recording one from the microphone, and playing one back,
//! with the same audio pipeline calls use, so it works wherever horo-rtc's
//! devices do (desktop now, phones later).
//!
//! - [`Recorder`] captures 20 ms frames, encodes each as Opus, and keeps a
//!   level per frame; [`Recorder::finish`] makes the Ogg/Opus file with its
//!   length and the waveform a voice message carries (MSC3245/MSC3246).
//! - [`decode`] turns an Ogg/Opus file back into 48 kHz mono samples, and
//!   [`VoicePlayer`] plays them, with pause, position and seek.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    audio::{
        FRAME, SAMPLE_RATE,
        codec::{CodecError, Encoder},
        gate::{FLOOR_DB, GATE_OFF_DB, GateReading, NoiseGate},
        ogg::{self, DEFAULT_PRE_SKIP, OggError},
    },
    devices::{Capture, DeviceError, Playback},
};

#[derive(Debug, thiserror::Error)]
pub enum VoiceError {
    #[error(transparent)]
    Device(#[from] DeviceError),
    #[error(transparent)]
    Codec(#[from] CodecError),
    #[error("Opus: {0}")]
    Opus(#[from] opus::Error),
    #[error(transparent)]
    Ogg(#[from] OggError),
    #[error("couldn't encode the recording: {0}")]
    Encoding(String),
}

pub type Result<T, E = VoiceError> = std::result::Result<T, E>;

/// How many points a waveform has at most (Element sends about this many).
pub const WAVEFORM_POINTS: usize = 100;

/// A finished recording, ready to send.
#[derive(Debug, Clone)]
pub struct VoiceNote {
    /// An Ogg/Opus file.
    pub bytes: Vec<u8>,
    pub duration: Duration,
    /// Loudness over time, each 0 to 1.
    pub waveform: Vec<f32>,
}

#[derive(Default)]
struct Taken {
    packets: Vec<Vec<u8>>,
    /// Each frame's RMS level.
    levels: Vec<f32>,
    error: Option<String>,
}

/// The microphone, being recorded.
pub struct Recorder {
    capture: Option<Capture>,
    taken: Arc<Mutex<Taken>>,
}

impl Recorder {
    /// Start recording from `device` (the system default when `None`).
    pub fn start(device: Option<&str>) -> Result<Recorder> {
        let taken = Arc::new(Mutex::new(Taken::default()));
        let mut encoder = Encoder::new()?;
        let sink = taken.clone();
        let capture = Capture::start(device, move |frame: &[f32; FRAME]| {
            let level = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME as f32).sqrt();
            let packet = encoder.encode(frame);
            let Ok(mut taken) = sink.lock() else { return };
            match packet {
                Ok(packet) => {
                    taken.packets.push(packet);
                    taken.levels.push(level);
                }
                Err(e) => taken.error = Some(e.to_string()),
            }
        })?;
        Ok(Recorder { capture: Some(capture), taken })
    }

    /// How long it's been recording.
    pub fn elapsed(&self) -> Duration {
        let frames = self.taken.lock().map(|t| t.packets.len()).unwrap_or(0);
        crate::audio::FRAME_DURATION * frames as u32
    }

    /// The last `bars` levels, 0 to 1 and oldest first, for a live meter:
    /// one per [`METER_FRAMES`], however often it's asked. Fewer at the start.
    pub fn meter(&self, bars: usize) -> Vec<f32> {
        self.taken.lock().map(|taken| meter(&taken.levels, bars)).unwrap_or_default()
    }

    /// Stop and make the file. `None` when nothing was recorded.
    pub fn finish(mut self) -> Result<Option<VoiceNote>> {
        // Dropping the capture stops the microphone before we read.
        drop(self.capture.take());
        let taken = match self.taken.lock() {
            Ok(mut taken) => std::mem::take(&mut *taken),
            Err(_) => return Err(VoiceError::Encoding("the recording was interrupted".into())),
        };
        if let Some(error) = taken.error {
            return Err(VoiceError::Encoding(error));
        }
        if taken.packets.is_empty() {
            return Ok(None);
        }
        let duration = crate::audio::FRAME_DURATION * taken.packets.len() as u32;
        Ok(Some(VoiceNote {
            bytes: ogg::write(&taken.packets, FRAME as u64, DEFAULT_PRE_SKIP),
            duration,
            waveform: waveform(&taken.levels, WAVEFORM_POINTS),
        }))
    }
}

/// A microphone's level, for a meter: nothing is kept but how loud the
/// last fraction of a second was, and what a noise gate at the chosen
/// threshold would make of it (the same gate calls use, so the settings
/// meter shows what a call would send).
pub struct Meter {
    _capture: Capture,
    /// The loudest recent frame's RMS, as f32 bits.
    peak: Arc<AtomicU32>,
    /// The gate's threshold (f32 bits) and its latest reading.
    threshold: Arc<AtomicU32>,
    reading: Arc<Mutex<GateReading>>,
}

impl Meter {
    /// Listen to `device` (the system default when `None`), gating at
    /// `threshold` dBFS.
    pub fn start(device: Option<&str>, threshold: f32) -> Result<Meter> {
        let peak = Arc::new(AtomicU32::new(0));
        let wanted = Arc::new(AtomicU32::new(threshold.to_bits()));
        let reading = Arc::new(Mutex::new(GateReading { level: FLOOR_DB, open: threshold <= GATE_OFF_DB }));
        let (sink, wants, readings) = (peak.clone(), wanted.clone(), reading.clone());
        let mut gate = NoiseGate::new(SAMPLE_RATE);
        gate.set_threshold(threshold);
        let mut applied = threshold;
        let capture = Capture::start(device, move |frame: &[f32; FRAME]| {
            let rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME as f32).sqrt();
            // Falls by a fifth each 20 ms frame, so a word lingers a moment.
            let held = f32::from_bits(sink.load(Ordering::Relaxed)) * 0.8;
            sink.store(rms.max(held).to_bits(), Ordering::Relaxed);
            let threshold = f32::from_bits(wants.load(Ordering::Relaxed));
            if threshold != applied {
                applied = threshold;
                gate.set_threshold(threshold);
            }
            let mut copy = *frame;
            if let Some(reading) = gate.process(&mut copy)
                && let Ok(mut latest) = readings.lock()
            {
                *latest = reading;
            }
        })?;
        Ok(Meter { _capture: capture, peak, threshold: wanted, reading })
    }

    /// How loud, 0 to 1.
    pub fn level(&self) -> f32 {
        loudness(f32::from_bits(self.peak.load(Ordering::Relaxed)))
    }

    /// Move the gate's threshold.
    pub fn set_threshold(&self, db: f32) {
        self.threshold.store(db.to_bits(), Ordering::Relaxed);
    }

    /// The level in dBFS and whether the gate would let it through.
    pub fn reading(&self) -> GateReading {
        self.reading.lock().map(|r| *r).unwrap_or(GateReading { level: FLOOR_DB, open: false })
    }
}

/// Live microphone-to-speaker loopback ("Let's Check" mic test) gated through
/// the same [`NoiseGate`] calls use. Dropping it stops both devices.
pub struct Loopback {
    _capture: Capture,
    _playback: Playback,
    threshold: Arc<AtomicU32>,
}

impl Loopback {
    /// Start looping `input` to `output` (system defaults when `None`), gated
    /// at `threshold` dBFS.
    pub fn start(input: Option<&str>, output: Option<&str>, threshold: f32) -> Result<Loopback> {
        let queue: Arc<Mutex<std::collections::VecDeque<[f32; FRAME]>>> = Arc::new(Mutex::new(std::collections::VecDeque::with_capacity(8)));
        let wanted = Arc::new(AtomicU32::new(threshold.to_bits()));
        let q_in = queue.clone();
        let wants = wanted.clone();
        let mut gate = NoiseGate::new(SAMPLE_RATE);
        gate.set_threshold(threshold);
        let mut applied = threshold;
        let capture = Capture::start(input, move |frame: &[f32; FRAME]| {
            let t = f32::from_bits(wants.load(Ordering::Relaxed));
            if t != applied {
                applied = t;
                gate.set_threshold(t);
            }
            let mut copy = *frame;
            gate.process(&mut copy);
            if let Ok(mut q) = q_in.lock() {
                if q.len() >= 6 {
                    q.pop_front();
                }
                q.push_back(copy);
            }
        })?;
        let q_out = queue;
        let playback = Playback::start(output, move |frame: &mut [f32; FRAME]| {
            if let Ok(mut q) = q_out.lock()
                && let Some(next) = q.pop_front()
            {
                *frame = next;
            } else {
                frame.fill(0.0);
            }
        })?;
        Ok(Loopback { _capture: capture, _playback: playback, threshold: wanted })
    }

    /// Move the gate's threshold while testing.
    pub fn set_threshold(&self, db: f32) {
        self.threshold.store(db.to_bits(), Ordering::Relaxed);
    }
}

/// How many frames one bar of a live meter covers: 80 ms.
const METER_FRAMES: usize = 4;

/// The last `bars` whole bars of `levels`, each the loudest of its frames.
fn meter(levels: &[f32], bars: usize) -> Vec<f32> {
    let whole = levels.as_chunks::<METER_FRAMES>().0;
    whole[whole.len().saturating_sub(bars)..].iter().map(|bar| loudness(bar.iter().copied().fold(0., f32::max))).collect()
}

/// An RMS level as a 0-to-1 loudness: a square root lifts quiet speech
/// into view, the way voice-message waveforms are usually drawn.
fn loudness(rms: f32) -> f32 {
    (rms * 4.).sqrt().clamp(0., 1.)
}

/// `levels` (one per frame) squeezed to at most `points`, each the loudest
/// of the frames it covers, as loudness 0 to 1.
pub fn waveform(levels: &[f32], points: usize) -> Vec<f32> {
    if levels.is_empty() || points == 0 {
        return Vec::new();
    }
    let points = points.min(levels.len());
    (0..points)
        .map(|i| {
            let start = i * levels.len() / points;
            let end = ((i + 1) * levels.len() / points).max(start + 1);
            loudness(levels[start..end].iter().copied().fold(0., f32::max))
        })
        .collect()
}

/// An Ogg/Opus file as 48 kHz mono samples, the encoder's pre-skip dropped.
/// Packets of any Opus frame size; stereo is mixed down.
pub fn decode(bytes: &[u8]) -> Result<Vec<f32>> {
    let stream = ogg::read(bytes)?;
    let channels = if stream.channels >= 2 { opus::Channels::Stereo } else { opus::Channels::Mono };
    let count = if stream.channels >= 2 { 2 } else { 1 };
    let mut decoder = opus::Decoder::new(SAMPLE_RATE, channels)?;
    // 120 ms, the longest Opus packet, per channel.
    let mut buffer = vec![0f32; 5760 * count];
    let mut out = Vec::new();
    for packet in &stream.packets {
        let samples = decoder.decode_float(packet, &mut buffer, false)?;
        if count == 1 {
            out.extend_from_slice(&buffer[..samples]);
        } else {
            out.extend(buffer[..samples * 2].as_chunks::<2>().0.iter().map(|[l, r]| (l + r) / 2.));
        }
    }
    let skip = usize::from(stream.pre_skip).min(out.len());
    out.drain(..skip);
    Ok(out)
}

struct Playhead {
    samples: Arc<Vec<f32>>,
    at: usize,
    playing: bool,
    volume: f32,
}

/// How long the speaker stays open once nothing plays: long enough for the
/// end to be heard and for a quick pause.
const LINGER: Duration = Duration::from_secs(1);

/// The speaker, open for a [`VoicePlayer`].
struct Speaker {
    _playback: Playback,
    /// Heard with the ring switch on silent, and not cut off when a
    /// microphone gives the audio session back. Given back after it stops.
    #[cfg(target_os = "ios")]
    _session: crate::devices::Listening,
}

impl Speaker {
    fn open(head: &Arc<Mutex<Playhead>>, device: Option<&str>) -> Result<Speaker> {
        #[cfg(target_os = "ios")]
        let session = crate::devices::Listening::claim();
        let source = head.clone();
        let playback = Playback::start(device, move |frame: &mut [f32; FRAME]| {
            frame.fill(0.);
            let Ok(mut head) = source.lock() else { return };
            if !head.playing {
                return;
            }
            let (at, len, volume) = (head.at, head.samples.len(), head.volume);
            let take = FRAME.min(len.saturating_sub(at));
            for (out, sample) in frame.iter_mut().zip(&head.samples[at..at + take]) {
                *out = sample * volume;
            }
            head.at += take;
            if head.at >= len {
                head.playing = false;
            }
        })?;
        Ok(Speaker {
            _playback: playback,
            #[cfg(target_os = "ios")]
            _session: session,
        })
    }
}

/// Decoded audio, playing through the speaker. The speaker is only open
/// while it plays, so a finished or paused message doesn't hold it (or, on a
/// phone, keep other apps' music stopped).
pub struct VoicePlayer {
    head: Arc<Mutex<Playhead>>,
    closed: Arc<AtomicBool>,
    /// Opens and closes the speaker, so nothing here waits for it.
    keeper: std::thread::Thread,
}

impl Drop for VoicePlayer {
    fn drop(&mut self) {
        // Silent at once; the keeper closes the speaker.
        if let Ok(mut head) = self.head.lock() {
            head.playing = false;
        }
        self.closed.store(true, Ordering::Relaxed);
        self.keeper.unpark();
    }
}

/// Keep the speaker open while `head` plays, until `closed`.
fn keep_speaker(speaker: Speaker, head: Arc<Mutex<Playhead>>, closed: Arc<AtomicBool>, device: Option<String>) {
    let mut speaker = Some(speaker);
    let mut quiet: Option<Instant> = None;
    while !closed.load(Ordering::Relaxed) {
        let playing = head.lock().is_ok_and(|h| h.playing);
        if playing {
            quiet = None;
            if speaker.is_none() {
                match Speaker::open(&head, device.as_deref()) {
                    Ok(opened) => speaker = Some(opened),
                    Err(e) => {
                        tracing::warn!("playing a voice message: {e}");
                        if let Ok(mut head) = head.lock() {
                            head.playing = false;
                        }
                    }
                }
            }
        } else if speaker.is_none() {
            // Until it's played again, or dropped.
            std::thread::park();
            continue;
        } else if quiet.get_or_insert_with(Instant::now).elapsed() >= LINGER {
            speaker = None;
            quiet = None;
        }
        std::thread::park_timeout(Duration::from_millis(50));
    }
}

impl VoicePlayer {
    /// Start playing `samples` (48 kHz mono) on `device` (the default when
    /// `None`). Waits for the speaker to open: off the UI thread.
    pub fn start(samples: Vec<f32>, device: Option<&str>) -> Result<VoicePlayer> {
        let head = Arc::new(Mutex::new(Playhead { samples: Arc::new(samples), at: 0, playing: true, volume: 1. }));
        let speaker = Speaker::open(&head, device)?;
        let closed = Arc::new(AtomicBool::new(false));
        let (kept, close, device) = (head.clone(), closed.clone(), device.map(str::to_owned));
        let keeper = std::thread::Builder::new()
            .name("horo-voice-note".into())
            .spawn(move || keep_speaker(speaker, kept, close, device))
            .map_err(|e| DeviceError::Cpal(e.to_string()))?;
        Ok(VoicePlayer { head, closed, keeper: keeper.thread().clone() })
    }

    pub fn is_playing(&self) -> bool {
        self.head.lock().map(|h| h.playing).unwrap_or(false)
    }

    /// Pause, or play; from the end, play starts over.
    pub fn toggle(&self) {
        if let Ok(mut head) = self.head.lock() {
            if !head.playing && head.at >= head.samples.len() {
                head.at = 0;
            }
            head.playing = !head.playing;
        }
        self.keeper.unpark();
    }

    /// Pause, if it's playing.
    pub fn pause(&self) {
        if let Ok(mut head) = self.head.lock() {
            head.playing = false;
        }
    }

    /// Where it's at and how long it is, in seconds.
    pub fn position(&self) -> (f64, f64) {
        let rate = f64::from(SAMPLE_RATE);
        self.head.lock().map(|h| (h.at as f64 / rate, h.samples.len() as f64 / rate)).unwrap_or((0., 0.))
    }

    /// Jump to `fraction` (0 to 1) of the way through.
    pub fn seek(&self, fraction: f64) {
        if let Ok(mut head) = self.head.lock() {
            head.at = ((head.samples.len() as f64) * fraction.clamp(0., 1.)) as usize;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waveforms_take_the_loudest_and_stay_in_range() {
        let levels = [0.0, 0.25, 0.0, 1.0];
        assert_eq!(waveform(&levels, 2), vec![loudness(0.25), 1.0]);
        assert!(waveform(&[0.5; 1000], WAVEFORM_POINTS).iter().all(|&p| (0. ..=1.).contains(&p)));
        assert_eq!(waveform(&[0.5; 1000], WAVEFORM_POINTS).len(), WAVEFORM_POINTS);
        assert!(waveform(&[], 10).is_empty());
    }

    #[test]
    fn the_meter_moves_with_the_recording_not_the_screen() {
        // Three whole bars and a started one, which isn't shown yet.
        let levels = [[0.0; 4], [0.25; 4], [1.0; 4]].concat().into_iter().chain([1.0]).collect::<Vec<_>>();
        assert_eq!(meter(&levels, 36), vec![0.0, loudness(0.25), 1.0]);
        assert_eq!(meter(&levels, 2), vec![loudness(0.25), 1.0]);
        assert!(meter(&[1.0; 3], 36).is_empty());
    }

    /// It plays to the end, gives the speaker back, and plays again.
    #[test]
    #[ignore = "opens the device's audio"]
    fn a_player_lets_go_of_the_speaker_and_plays_again() {
        let wait = |ms| std::thread::sleep(Duration::from_millis(ms));
        let player = VoicePlayer::start(vec![0.; SAMPLE_RATE as usize / 2], None).expect("the loudspeaker opens");
        // The keeper, the player and an open speaker each hold the playhead.
        assert_eq!(Arc::strong_count(&player.head), 3);
        assert!(player.is_playing());
        wait(1000);
        assert!(!player.is_playing(), "it ends");
        wait(1500);
        assert_eq!(Arc::strong_count(&player.head), 2, "the speaker is closed");
        player.toggle();
        wait(400);
        assert!(player.position().0 > 0., "it starts over");
        assert_eq!(Arc::strong_count(&player.head), 3, "with the speaker open");
    }

    #[test]
    fn a_recording_survives_ogg_and_opus() {
        // A second of a 440 Hz tone, encoded as the recorder does, written
        // as Ogg, read and decoded back.
        let mut encoder = Encoder::new().unwrap();
        let mut packets = Vec::new();
        for f in 0..50 {
            let mut frame = [0f32; FRAME];
            for (i, s) in frame.iter_mut().enumerate() {
                let t = (f * FRAME + i) as f32 / SAMPLE_RATE as f32;
                *s = 0.3 * (2. * std::f32::consts::PI * 440. * t).sin();
            }
            packets.push(encoder.encode(&frame).unwrap());
        }
        let file = ogg::write(&packets, FRAME as u64, DEFAULT_PRE_SKIP);
        // For checking with another decoder: `HORO_OGG_OUT=x.ogg cargo test`.
        if let Some(path) = std::env::var_os("HORO_OGG_OUT") {
            std::fs::write(path, &file).unwrap();
        }
        let samples = decode(&file).unwrap();
        assert_eq!(samples.len(), 50 * FRAME - DEFAULT_PRE_SKIP as usize);
        let rms = (samples[FRAME..].iter().map(|s| s * s).sum::<f32>() / (samples.len() - FRAME) as f32).sqrt();
        assert!(rms > 0.1, "the tone came back too quiet: {rms}");
    }
}
