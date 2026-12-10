//! Phase 0, spike 5: echo cancellation on iOS, driven from Rust.
//!
//! Plays a repeating chirp out of the loudspeaker while recording the
//! microphone, through two Audio Units:
//! - RemoteIO in `Measurement` mode: the raw microphone, echo and all;
//! - VoiceProcessingIO in `VoiceChat` mode: what FaceTime and WebRTC use,
//!   with Apple's echo canceller, noise suppression and gain control.
//!
//! The difference in captured level is how much of the loudspeaker's own
//! sound VPIO removes. A run with no playback gives the room's floor, so a
//! "reduction" that only reaches the noise floor reads as such.

use std::{ffi::c_void, ptr::NonNull, time::Duration};

use objc2_audio_toolbox::{
    AURenderCallbackStruct, AudioComponentDescription, AudioComponentFindNext,
    AudioComponentInstanceDispose, AudioComponentInstanceNew, AudioOutputUnitStart,
    AudioOutputUnitStop, AudioUnit, AudioUnitInitialize, AudioUnitRender,
    AudioUnitRenderActionFlags, AudioUnitSetProperty, kAudioOutputUnitProperty_EnableIO,
    kAudioOutputUnitProperty_SetInputCallback, kAudioUnitManufacturer_Apple,
    kAudioUnitProperty_SetRenderCallback, kAudioUnitProperty_StreamFormat,
    kAudioUnitScope_Global, kAudioUnitScope_Input, kAudioUnitScope_Output,
    kAudioUnitSubType_VoiceProcessingIO, kAudioUnitType_Output,
};
use objc2_avf_audio::{
    AVAudioSession, AVAudioSessionCategoryOptions, AVAudioSessionCategoryPlayAndRecord,
    AVAudioSessionModeMeasurement, AVAudioSessionModeVoiceChat,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp,
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsPacked,
    kAudioFormatLinearPCM,
};

/// `'rioc'`: not exported by objc2-audio-toolbox.
const SUBTYPE_REMOTE_IO: u32 = 0x7269_6f63;
/// Microphone and loudspeaker elements of an I/O unit.
const INPUT_BUS: u32 = 1;
const OUTPUT_BUS: u32 = 0;
/// Ignore the first second: AGC settles, the canceller adapts.
const WARMUP: f64 = 1.0;

#[derive(Debug, Clone, Copy)]
pub struct EchoReport {
    pub sample_rate: f64,
    /// Microphone level with nothing playing, dBFS.
    pub quiet: f64,
    /// Microphone level while the chirp plays, raw (RemoteIO).
    pub raw: f64,
    /// Microphone level while the chirp plays, through VPIO.
    pub vpio: f64,
}

/// Shared with the two real-time callbacks of one run.
struct Run {
    unit: AudioUnit,
    sample_rate: f64,
    play: bool,
    played: u64,
    captured: u64,
    sum_squares: f64,
    measured: u64,
    capture: Vec<f32>,
}

fn status(what: &str, code: i32) -> Result<(), String> {
    if code == 0 { Ok(()) } else { Err(format!("{what} failed: OSStatus {code}")) }
}

fn db(rms: f64) -> f64 {
    20.0 * rms.max(1e-9).log10()
}

/// A 300 Hz → 3 kHz sweep every half second: speech-band and not stationary,
/// so noise suppression can't take credit for what echo cancellation does.
fn chirp(n: u64, sample_rate: f64) -> f32 {
    let period = (sample_rate * 0.5) as u64;
    let t = (n % period) as f64 / sample_rate;
    let (f0, f1, len) = (300.0, 3000.0, 0.5);
    let phase = std::f64::consts::TAU * (f0 * t + (f1 - f0) * t * t / (2.0 * len));
    (phase.sin() * 0.5) as f32
}

unsafe extern "C-unwind" fn render(
    refcon: NonNull<c_void>,
    _flags: NonNull<AudioUnitRenderActionFlags>,
    _ts: NonNull<AudioTimeStamp>,
    _bus: u32,
    frames: u32,
    data: *mut AudioBufferList,
) -> i32 {
    let run = unsafe { &mut *(refcon.as_ptr() as *mut Run) };
    let Some(list) = (unsafe { data.as_mut() }) else { return 0 };
    let buffer = &mut list.mBuffers[0];
    let out = unsafe { std::slice::from_raw_parts_mut(buffer.mData as *mut f32, frames as usize) };
    for sample in out.iter_mut() {
        *sample = if run.play { chirp(run.played, run.sample_rate) } else { 0.0 };
        run.played += 1;
    }
    0
}

unsafe extern "C-unwind" fn input(
    refcon: NonNull<c_void>,
    flags: NonNull<AudioUnitRenderActionFlags>,
    ts: NonNull<AudioTimeStamp>,
    _bus: u32,
    frames: u32,
    _data: *mut AudioBufferList,
) -> i32 {
    let run = unsafe { &mut *(refcon.as_ptr() as *mut Run) };
    if run.capture.len() < frames as usize {
        return 0; // never happens with the 4096-frame buffer; don't allocate here
    }
    let mut list = AudioBufferList {
        mNumberBuffers: 1,
        mBuffers: [AudioBuffer {
            mNumberChannels: 1,
            mDataByteSize: frames * 4,
            mData: run.capture.as_mut_ptr() as *mut c_void,
        }],
    };
    let code = unsafe {
        AudioUnitRender(run.unit, flags.as_ptr(), ts, INPUT_BUS, frames, NonNull::from(&mut list))
    };
    if code != 0 {
        return code;
    }
    for &s in &run.capture[..frames as usize] {
        if run.captured as f64 / run.sample_rate >= WARMUP {
            run.sum_squares += (s as f64) * (s as f64);
            run.measured += 1;
        }
        run.captured += 1;
    }
    0
}

unsafe fn set<T>(unit: AudioUnit, id: u32, scope: u32, element: u32, value: &T) -> i32 {
    unsafe {
        AudioUnitSetProperty(unit, id, scope, element, value as *const T as *const c_void, size_of::<T>() as u32)
    }
}

/// One run: open a unit, play (or not) and record for `seconds`, return dBFS.
fn measure(subtype: u32, play: bool, seconds: f64, sample_rate: f64) -> Result<f64, String> {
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
            return Err(format!("no audio unit {subtype:#x}"));
        }
        let mut unit: AudioUnit = std::ptr::null_mut();
        status("AudioComponentInstanceNew", AudioComponentInstanceNew(component, NonNull::from(&mut unit)))?;

        let run = Box::into_raw(Box::new(Run {
            unit,
            sample_rate,
            play,
            played: 0,
            captured: 0,
            sum_squares: 0.0,
            measured: 0,
            capture: vec![0.0; 4096],
        }));

        let result: Result<(), String> = (|| {
            let on: u32 = 1;
            status("enable mic", set(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Input, INPUT_BUS, &on))?;
            status("enable speaker", set(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Output, OUTPUT_BUS, &on))?;
            let format = AudioStreamBasicDescription {
                mSampleRate: sample_rate,
                mFormatID: kAudioFormatLinearPCM,
                mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked | kAudioFormatFlagIsNonInterleaved,
                mBytesPerPacket: 4,
                mFramesPerPacket: 1,
                mBytesPerFrame: 4,
                mChannelsPerFrame: 1,
                mBitsPerChannel: 32,
                mReserved: 0,
            };
            // What we hand the speaker, and what we take from the mic.
            status("speaker format", set(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, OUTPUT_BUS, &format))?;
            status("mic format", set(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, INPUT_BUS, &format))?;
            let render_cb = AURenderCallbackStruct { inputProc: Some(render), inputProcRefCon: run as *mut c_void };
            status("render callback", set(unit, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, OUTPUT_BUS, &render_cb))?;
            let input_cb = AURenderCallbackStruct { inputProc: Some(input), inputProcRefCon: run as *mut c_void };
            status("input callback", set(unit, kAudioOutputUnitProperty_SetInputCallback, kAudioUnitScope_Global, INPUT_BUS, &input_cb))?;
            status("AudioUnitInitialize", AudioUnitInitialize(unit))?;
            status("AudioOutputUnitStart", AudioOutputUnitStart(unit))?;
            std::thread::sleep(Duration::from_secs_f64(seconds));
            status("AudioOutputUnitStop", AudioOutputUnitStop(unit))?;
            Ok(())
        })();

        AudioComponentInstanceDispose(unit);
        // The unit is stopped and gone; no callback can touch `run` now.
        let run = Box::from_raw(run);
        result?;
        if run.measured == 0 {
            return Err("no microphone samples — is mic access allowed?".into());
        }
        Ok(db((run.sum_squares / run.measured as f64).sqrt()))
    }
}

fn session(voice_chat: bool) -> Result<f64, String> {
    unsafe {
        let session = AVAudioSession::sharedInstance();
        let mode = if voice_chat { AVAudioSessionModeVoiceChat } else { AVAudioSessionModeMeasurement };
        session
            .setCategory_mode_options_error(
                AVAudioSessionCategoryPlayAndRecord.unwrap(),
                mode.unwrap(),
                AVAudioSessionCategoryOptions::DefaultToSpeaker,
            )
            .map_err(|e| format!("audio session category: {e:?}"))?;
        session.setActive_error(true).map_err(|e| format!("audio session activate: {e:?}"))?;
        Ok(session.sampleRate())
    }
}

/// The whole test, about 11 s. Blocking: run it off the main thread.
pub fn run() -> Result<EchoReport, String> {
    let sample_rate = session(false)?;
    let quiet = measure(SUBTYPE_REMOTE_IO, false, 3.0, sample_rate)?;
    let raw = measure(SUBTYPE_REMOTE_IO, true, 4.0, sample_rate)?;
    let sample_rate = session(true)?;
    let vpio = measure(kAudioUnitSubType_VoiceProcessingIO, true, 4.0, sample_rate)?;
    Ok(EchoReport { sample_rate, quiet, raw, vpio })
}
