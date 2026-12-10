//! A call's microphone and loudspeaker on iOS: one I/O audio unit for both,
//! as Apple's echo canceller needs.
//!
//! VoiceProcessingIO (VPIO) is what FaceTime and WebRTC use: it removes the
//! loudspeaker's sound from the microphone itself, with noise suppression
//! and gain control, so a call on iOS skips horo's software canceller. It
//! can only cancel what it plays, which is why [`Duplex`] owns both
//! directions where the desktop opens a [`super::Capture`] and a
//! [`super::Playback`]. Without echo cancellation the same code drives
//! RemoteIO, the plain unit.
//!
//! Measured in the phone spike (docs/spikes/gpui-mobile.md): VPIO took a
//! loudspeaker chirp down 33.6 dB, to the room's noise floor.
//!
//! As on the desktop, the real-time callbacks only move samples through
//! lock-free rings; a thread of [`Duplex`]'s own converts them to and from
//! 48 kHz frames and calls the call's code.
//!
//! Not handled yet: interruptions (a phone call, Siri) and route changes
//! that change the session's rate (Bluetooth headsets); both end in
//! silence until the call's audio is started again. The app must have
//! asked for the microphone first, and its Info.plist must say why
//! (`NSMicrophoneUsageDescription`), or VPIO records silence.

use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
};

use objc2_audio_toolbox::{
    AURenderCallbackStruct, AudioComponentDescription, AudioComponentFindNext, AudioComponentInstanceDispose,
    AudioComponentInstanceNew, AudioOutputUnitStart, AudioOutputUnitStop, AudioUnit, AudioUnitInitialize,
    AudioUnitRender, AudioUnitRenderActionFlags, AudioUnitSetProperty, AudioUnitUninitialize,
    kAudioOutputUnitProperty_EnableIO, kAudioOutputUnitProperty_SetInputCallback, kAudioUnitManufacturer_Apple,
    kAudioUnitProperty_SetRenderCallback, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Global,
    kAudioUnitScope_Input, kAudioUnitScope_Output, kAudioUnitSubType_VoiceProcessingIO, kAudioUnitType_Output,
};
use objc2_avf_audio::{
    AVAudioSession, AVAudioSessionCategoryOptions, AVAudioSessionCategoryPlayAndRecord, AVAudioSessionModeDefault,
    AVAudioSessionModeVoiceChat, AVAudioSessionSetActiveOptions,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsPacked, kAudioFormatLinearPCM,
};
use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer, Observer, Producer, Split},
};

use super::{DeviceError, DeviceStats, FRAME, FromFrames, POLL, Result, SAMPLE_RATE, ToFrames};

/// `'rioc'`: not exported by objc2-audio-toolbox.
const SUBTYPE_REMOTE_IO: u32 = 0x7269_6f63;
/// The microphone and loudspeaker elements of an I/O unit.
const INPUT_BUS: u32 = 1;
const OUTPUT_BUS: u32 = 0;
/// The most frames the unit asks for at once that the input callback can
/// take without allocating (iOS asks for a few hundred).
const MAX_SLICE: usize = 4096;

/// A running microphone and loudspeaker on one audio unit. Dropping it
/// stops the unit and gives the audio session back.
pub struct Duplex {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// Microphone frames delivered, and samples lost to a full ring.
    pub capture_stats: Arc<DeviceStats>,
    /// Loudspeaker frames requested, and samples played as silence because
    /// the ring ran dry.
    pub playback_stats: Arc<DeviceStats>,
    /// The session's hardware rate, before conversion.
    pub device_rate: u32,
}

impl Duplex {
    /// Start the microphone and loudspeaker together: `on_frame` gets every
    /// 20 ms the microphone hears, `next_frame` fills every 20 ms for the
    /// loudspeaker, both on a thread of the Duplex's own. With
    /// `voice_processing`, Apple's echo canceller sits between them.
    pub fn start(
        voice_processing: bool,
        on_frame: impl FnMut(&[f32; FRAME]) + Send + 'static,
        next_frame: impl FnMut(&mut [f32; FRAME]) + Send + 'static,
    ) -> Result<Duplex> {
        let stop = Arc::new(AtomicBool::new(false));
        let capture_stats = Arc::new(DeviceStats::default());
        let playback_stats = Arc::new(DeviceStats::default());
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = {
            let (stop, capture_stats, playback_stats) = (stop.clone(), capture_stats.clone(), playback_stats.clone());
            std::thread::Builder::new()
                .name("horo-voice-io".into())
                .spawn(move || {
                    duplex_thread(voice_processing, on_frame, next_frame, stop, capture_stats, playback_stats, ready_tx)
                })
                .map_err(|e| DeviceError::Cpal(e.to_string()))?
        };
        let device_rate = ready_rx.recv().map_err(|_| DeviceError::Cpal("audio unit thread died".into()))??;
        Ok(Duplex { stop, thread: Some(thread), capture_stats, playback_stats, device_rate })
    }
}

impl Drop for Duplex {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn duplex_thread(
    voice_processing: bool,
    mut on_frame: impl FnMut(&[f32; FRAME]),
    mut next_frame: impl FnMut(&mut [f32; FRAME]),
    stop: Arc<AtomicBool>,
    capture_stats: Arc<DeviceStats>,
    playback_stats: Arc<DeviceStats>,
    ready: mpsc::Sender<Result<u32>>,
) {
    let opened = activate_session(voice_processing).and_then(|rate| {
        // Half a second of headroom each way, as on the desktop.
        let (mic, from_mic) = HeapRb::<f32>::new(rate as usize / 2).split();
        let (mut to_speaker, speaker) = HeapRb::<f32>::new(rate as usize / 2).split();
        let to_frames = ToFrames::new(rate).map_err(DeviceError::Resampler)?;
        let mut from_frames = FromFrames::new(rate).map_err(DeviceError::Resampler)?;
        // Prime the loudspeaker before the unit starts, so its first
        // callback isn't empty.
        let target = (rate as usize / 1000) * 40;
        fill(&mut to_speaker, &mut from_frames, target, &mut next_frame, &playback_stats);
        let unit = Unit::start(
            voice_processing,
            rate,
            Io { unit: std::ptr::null_mut(), mic, speaker, scratch: vec![0.0; MAX_SLICE], capture_stats: capture_stats.clone(), playback_stats: playback_stats.clone() },
        )?;
        Ok((unit, from_mic, to_speaker, to_frames, from_frames, rate, target))
    });
    let (unit, mut from_mic, mut to_speaker, mut to_frames, mut from_frames, rate, target) = match opened {
        Ok(opened) => opened,
        Err(e) => {
            deactivate_session();
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(rate));

    let mut scratch = vec![0f32; rate as usize / 10];
    while !stop.load(Ordering::Relaxed) {
        loop {
            let n = from_mic.pop_slice(&mut scratch);
            if n == 0 {
                break;
            }
            to_frames.push(&scratch[..n], |frame| {
                capture_stats.frames.fetch_add(1, Ordering::Relaxed);
                on_frame(frame);
            });
        }
        fill(&mut to_speaker, &mut from_frames, target, &mut next_frame, &playback_stats);
        std::thread::sleep(POLL);
    }
    drop(unit);
    deactivate_session();
}

/// Keep `target` samples queued for the loudspeaker.
fn fill(
    to_speaker: &mut HeapProd<f32>,
    from_frames: &mut FromFrames,
    target: usize,
    next_frame: &mut impl FnMut(&mut [f32; FRAME]),
    stats: &DeviceStats,
) {
    let mut frame = [0f32; FRAME];
    while to_speaker.occupied_len() < target {
        next_frame(&mut frame);
        stats.frames.fetch_add(1, Ordering::Relaxed);
        from_frames.push(&frame, |samples| {
            to_speaker.push_slice(samples);
        });
    }
}

/// Set the app's audio session up for a call and return its hardware rate.
/// `VoiceChat` is the mode VPIO is tuned for; `DefaultToSpeaker` puts a call
/// on the loudspeaker rather than the earpiece unless something is plugged
/// in, and Bluetooth headsets can carry the microphone too.
fn activate_session(voice_processing: bool) -> Result<u32> {
    let failed = |what: &str, e: objc2::rc::Retained<objc2_foundation::NSError>| {
        DeviceError::Cpal(format!("audio session {what}: {}", e.localizedDescription()))
    };
    unsafe {
        let session = AVAudioSession::sharedInstance();
        let (category, mode) = (AVAudioSessionCategoryPlayAndRecord, if voice_processing { AVAudioSessionModeVoiceChat } else { AVAudioSessionModeDefault });
        let (Some(category), Some(mode)) = (category, mode) else {
            return Err(DeviceError::Cpal("audio session: category or mode missing".into()));
        };
        session
            .setCategory_mode_options_error(
                category,
                mode,
                AVAudioSessionCategoryOptions::DefaultToSpeaker | AVAudioSessionCategoryOptions::AllowBluetoothHFP,
            )
            .map_err(|e| failed("category", e))?;
        // Preferences only: the hardware may run at another rate (a
        // Bluetooth headset's 16 kHz), which the resamplers take care of.
        let _ = session.setPreferredSampleRate_error(SAMPLE_RATE as f64);
        let _ = session.setPreferredIOBufferDuration_error(0.01);
        session.setActive_error(true).map_err(|e| failed("activation", e))?;
        Ok(session.sampleRate().round() as u32)
    }
}

/// Give the session back, letting audio the call interrupted (music) resume.
fn deactivate_session() {
    unsafe {
        let session = AVAudioSession::sharedInstance();
        if let Err(e) = session.setActive_withOptions_error(false, AVAudioSessionSetActiveOptions::NotifyOthersOnDeactivation) {
            tracing::debug!("audio session deactivation: {}", e.localizedDescription());
        }
    }
}

/// What the real-time callbacks own. Nothing else touches it while the unit
/// runs.
struct Io {
    unit: AudioUnit,
    mic: HeapProd<f32>,
    speaker: HeapCons<f32>,
    /// Where the input callback renders the microphone into.
    scratch: Vec<f32>,
    capture_stats: Arc<DeviceStats>,
    playback_stats: Arc<DeviceStats>,
}

/// A started I/O unit. Dropping it stops and disposes of the unit, then
/// frees what its callbacks used.
struct Unit {
    unit: AudioUnit,
    io: *mut Io,
}

impl Unit {
    fn start(voice_processing: bool, rate: u32, io: Io) -> Result<Unit> {
        let subtype = if voice_processing { kAudioUnitSubType_VoiceProcessingIO } else { SUBTYPE_REMOTE_IO };
        unsafe {
            let mut desc = AudioComponentDescription {
                componentType: kAudioUnitType_Output,
                componentSubType: subtype,
                componentManufacturer: kAudioUnitManufacturer_Apple,
                componentFlags: 0,
                componentFlagsMask: 0,
            };
            let component = AudioComponentFindNext(std::ptr::null_mut(), NonNull::from(&mut desc));
            if component.is_null() {
                return Err(DeviceError::Cpal(format!("no audio unit {subtype:#x}")));
            }
            let mut unit: AudioUnit = std::ptr::null_mut();
            status("AudioComponentInstanceNew", AudioComponentInstanceNew(component, NonNull::from(&mut unit)))?;
            let io = Box::into_raw(Box::new(Io { unit, ..io }));
            let started = Unit { unit, io };
            started.configure(rate)?;
            Ok(started)
        }
    }

    /// Both directions on, mono f32 at `rate` each way, the callbacks set,
    /// started. On an error, dropping `self` cleans up.
    unsafe fn configure(&self, rate: u32) -> Result<()> {
        let unit = self.unit;
        let on: u32 = 1;
        unsafe {
            status("enabling the microphone", set(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Input, INPUT_BUS, &on))?;
            status("enabling the loudspeaker", set(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Output, OUTPUT_BUS, &on))?;
            let format = AudioStreamBasicDescription {
                mSampleRate: rate as f64,
                mFormatID: kAudioFormatLinearPCM,
                mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked | kAudioFormatFlagIsNonInterleaved,
                mBytesPerPacket: 4,
                mFramesPerPacket: 1,
                mBytesPerFrame: 4,
                mChannelsPerFrame: 1,
                mBitsPerChannel: 32,
                mReserved: 0,
            };
            // What we hand the loudspeaker, and what we take from the microphone.
            status("the loudspeaker's format", set(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, OUTPUT_BUS, &format))?;
            status("the microphone's format", set(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, INPUT_BUS, &format))?;
            let refcon = self.io as *mut c_void;
            let render_cb = AURenderCallbackStruct { inputProc: Some(render), inputProcRefCon: refcon };
            status("the render callback", set(unit, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, OUTPUT_BUS, &render_cb))?;
            let input_cb = AURenderCallbackStruct { inputProc: Some(input), inputProcRefCon: refcon };
            status("the input callback", set(unit, kAudioOutputUnitProperty_SetInputCallback, kAudioUnitScope_Global, INPUT_BUS, &input_cb))?;
            status("AudioUnitInitialize", AudioUnitInitialize(unit))?;
            status("AudioOutputUnitStart", AudioOutputUnitStart(unit))?;
        }
        Ok(())
    }
}

impl Drop for Unit {
    fn drop(&mut self) {
        unsafe {
            AudioOutputUnitStop(self.unit);
            AudioUnitUninitialize(self.unit);
            AudioComponentInstanceDispose(self.unit);
            // The unit is gone, so no callback can touch `io` any more.
            drop(Box::from_raw(self.io));
        }
    }
}

fn status(what: &str, code: i32) -> Result<()> {
    if code == 0 { Ok(()) } else { Err(DeviceError::Cpal(format!("{what} failed: OSStatus {code}"))) }
}

unsafe fn set<T>(unit: AudioUnit, id: u32, scope: u32, element: u32, value: &T) -> i32 {
    unsafe { AudioUnitSetProperty(unit, id, scope, element, value as *const T as *const c_void, size_of::<T>() as u32) }
}

/// Real-time: the loudspeaker wants `frames` samples. Pop them, or play
/// silence and count it.
unsafe extern "C-unwind" fn render(
    refcon: NonNull<c_void>,
    _flags: NonNull<AudioUnitRenderActionFlags>,
    _ts: NonNull<AudioTimeStamp>,
    _bus: u32,
    frames: u32,
    data: *mut AudioBufferList,
) -> i32 {
    let io = unsafe { &mut *(refcon.as_ptr() as *mut Io) };
    let Some(list) = (unsafe { data.as_mut() }) else { return 0 };
    if list.mNumberBuffers == 0 || list.mBuffers[0].mData.is_null() {
        return 0;
    }
    let out = unsafe { std::slice::from_raw_parts_mut(list.mBuffers[0].mData as *mut f32, frames as usize) };
    let got = io.speaker.pop_slice(out);
    if got < out.len() {
        out[got..].fill(0.0);
        io.playback_stats.glitches.fetch_add((out.len() - got) as u64, Ordering::Relaxed);
    }
    0
}

/// Real-time: the microphone has `frames` samples. Render them into the
/// scratch buffer and push them, counting what doesn't fit.
unsafe extern "C-unwind" fn input(
    refcon: NonNull<c_void>,
    flags: NonNull<AudioUnitRenderActionFlags>,
    ts: NonNull<AudioTimeStamp>,
    _bus: u32,
    frames: u32,
    _data: *mut AudioBufferList,
) -> i32 {
    let io = unsafe { &mut *(refcon.as_ptr() as *mut Io) };
    let frames_n = frames as usize;
    if frames_n > io.scratch.len() {
        io.capture_stats.glitches.fetch_add(frames as u64, Ordering::Relaxed);
        return 0;
    }
    let mut list = AudioBufferList {
        mNumberBuffers: 1,
        mBuffers: [AudioBuffer { mNumberChannels: 1, mDataByteSize: frames * 4, mData: io.scratch.as_mut_ptr() as *mut c_void }],
    };
    let code = unsafe { AudioUnitRender(io.unit, flags.as_ptr(), ts, INPUT_BUS, frames, NonNull::from(&mut list)) };
    if code != 0 {
        return code;
    }
    let pushed = io.mic.push_slice(&io.scratch[..frames_n]);
    if pushed < frames_n {
        io.capture_stats.glitches.fetch_add((frames_n - pushed) as u64, Ordering::Relaxed);
    }
    0
}

#[cfg(test)]
mod tests {
    use std::{sync::atomic::AtomicU64, time::Duration};

    use super::*;

    /// Opens the real audio unit, so it's ignored by default: run it on a
    /// simulator or phone with `--ignored`. A second of a 440 Hz tone out;
    /// both directions must move frames (the simulator's microphone is the
    /// Mac's, and without permission it records silence, which still counts).
    #[test]
    #[ignore = "opens the device's audio"]
    fn duplex_moves_frames_both_ways() {
        for voice_processing in [true, false] {
            let heard = Arc::new(AtomicU64::new(0));
            let mut n = 0u64;
            let duplex = Duplex::start(
                voice_processing,
                {
                    let heard = heard.clone();
                    move |_frame: &[f32; FRAME]| {
                        heard.fetch_add(1, Ordering::Relaxed);
                    }
                },
                move |frame: &mut [f32; FRAME]| {
                    for s in frame.iter_mut() {
                        *s = (std::f32::consts::TAU * 440.0 * n as f32 / SAMPLE_RATE as f32).sin() * 0.2;
                        n += 1;
                    }
                },
            )
            .expect("the audio unit starts");
            std::thread::sleep(Duration::from_secs(1));
            let (captured, played) = (heard.load(Ordering::Relaxed), duplex.playback_stats.frames.load(Ordering::Relaxed));
            let rate = duplex.device_rate;
            let (mic_glitches, speaker_glitches) =
                (duplex.capture_stats.glitches.load(Ordering::Relaxed), duplex.playback_stats.glitches.load(Ordering::Relaxed));
            drop(duplex);
            eprintln!(
                "voice_processing={voice_processing} rate={rate} captured={captured} played={played} mic_glitches={mic_glitches} speaker_glitches={speaker_glitches}"
            );
            // A second is 50 frames; allow for start-up.
            assert!(captured >= 30, "microphone delivered {captured} frames");
            assert!(played >= 30, "loudspeaker asked for {played} frames");
        }
    }
}
