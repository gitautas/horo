//! A call's [`Microphone`] and [`Speaker`] on real hardware.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

#[cfg(not(target_os = "ios"))]
use crate::devices::{Capture, Playback};
use crate::devices::FRAME;
#[cfg(target_os = "ios")]
use crate::devices::ios::Duplex;
use crate::audio::echo::{EchoCanceller, EchoStats};
#[cfg(not(target_os = "ios"))]
use crate::audio::echo::Processing;

use super::{Microphone, Result, Speaker};

/// Where a frame handed to the loudspeaker comes back from the microphone,
/// as a starting point: the playback queue (40 ms) plus both devices'
/// buffers and resamplers. AEC3 finds the exact delay itself; on a MacBook
/// Air's own speakers and microphone it measured 104–112 ms.
#[cfg(not(target_os = "ios"))]
const ECHO_DELAY_HINT: Duration = Duration::from_millis(100);

/// Which hardware a call uses.
#[derive(Debug, Clone)]
pub struct AudioDevices {
    /// A device id from `crate::devices::inputs()`; `None`, the default.
    pub input: Option<String>,
    pub output: Option<String>,
    /// Remove the loudspeaker's sound from the microphone (horo's software
    /// canceller: WebRTC's AEC3 in Rust, with noise suppression; on iOS,
    /// Apple's voice processing). Off only makes sense with headphones.
    pub cancel_echo: bool,
}

impl Default for AudioDevices {
    fn default() -> Self {
        AudioDevices { input: None, output: None, cancel_echo: true }
    }
}

/// Running audio for a call. Dropping it stops the devices. Either
/// device can be swapped while it runs ([`RunningAudio::set_input`],
/// [`RunningAudio::set_output`]): the call carries on through the new one.
pub struct RunningAudio {
    #[cfg(not(target_os = "ios"))]
    capture: Option<Capture>,
    #[cfg(not(target_os = "ios"))]
    playback: Option<Playback>,
    /// Keeps the call going with horo off screen.
    #[cfg(target_os = "android")]
    _in_call: crate::android::InCall,
    /// Both directions on one audio unit (see [`Duplex`]).
    #[cfg(target_os = "ios")]
    _duplex: Duplex,
    /// Kept for [`RunningAudio::set_input`] to reopen the microphone with;
    /// on iOS the audio unit's callback holds its own handle.
    #[cfg_attr(target_os = "ios", allow(dead_code))]
    microphone: Arc<Mutex<Microphone>>,
    speaker: Arc<Mutex<Speaker>>,
    devices: AudioDevices,
    echo: Option<EchoCanceller>,
    /// The chosen microphone or speaker wouldn't open (unplugged, say),
    /// so the system default is in use instead.
    fallen_back: Vec<FellBack>,
}

/// A device that wouldn't open at the start, and why.
#[derive(Debug, Clone)]
pub struct FellBack {
    /// "microphone" or "speaker".
    pub which: &'static str,
    pub reason: String,
}

impl RunningAudio {
    /// Whether an echo canceller is in the path.
    pub fn cancels_echo(&self) -> bool {
        // On iOS it's the audio unit's, not ours.
        self.echo.is_some() || (cfg!(target_os = "ios") && self.devices.cancel_echo)
    }

    /// How the echo canceller is doing.
    pub fn echo_stats(&self) -> Option<EchoStats> {
        self.echo.as_ref().map(EchoCanceller::stats)
    }

    /// Each live remote audio track's jitter buffer delay and packet counters.
    pub fn speaker_stats(&self) -> Vec<(Duration, crate::audio::jitter::JitterStats)> {
        self.speaker.lock().map(|s| s.stats()).unwrap_or_default()
    }

    /// Devices that wouldn't open at the start, the default used instead.
    pub fn fallen_back(&self) -> &[FellBack] {
        &self.fallen_back
    }

    /// Which devices are in use.
    pub fn devices(&self) -> &AudioDevices {
        &self.devices
    }

    /// Hear the call through another microphone (`None`, the default).
    /// If it won't open, the old one is opened again and the error
    /// returned.
    #[cfg(not(target_os = "ios"))]
    pub fn set_input(&mut self, device: Option<String>) -> Result<()> {
        if device == self.devices.input {
            return Ok(());
        }
        // The old one stops first: two feeding the call at once would send
        // every frame twice.
        self.capture = None;
        match capture(&self.microphone, device.as_deref()) {
            Ok(new) => {
                self.capture = Some(new);
                self.devices.input = device;
                Ok(())
            }
            Err(e) => {
                self.capture = capture(&self.microphone, self.devices.input.as_deref()).ok();
                Err(e)
            }
        }
    }

    /// Play the call through another output (`None`, the default). If it
    /// won't open, the old one is opened again and the error returned.
    #[cfg(not(target_os = "ios"))]
    pub fn set_output(&mut self, device: Option<String>) -> Result<()> {
        if device == self.devices.output {
            return Ok(());
        }
        self.playback = None;
        match playback(&self.speaker, device.as_deref()) {
            Ok(new) => {
                self.playback = Some(new);
                self.devices.output = device;
                Ok(())
            }
            Err(e) => {
                self.playback = playback(&self.speaker, self.devices.output.as_deref()).ok();
                Err(e)
            }
        }
    }
}

/// On iOS the system picks the route (the user, from Control Center or a
/// headset); there's no device to choose, so this changes nothing.
#[cfg(target_os = "ios")]
impl RunningAudio {
    pub fn set_input(&mut self, _device: Option<String>) -> Result<()> {
        Ok(())
    }

    pub fn set_output(&mut self, _device: Option<String>) -> Result<()> {
        Ok(())
    }
}

#[cfg(not(target_os = "ios"))]
fn capture(microphone: &Arc<Mutex<Microphone>>, device: Option<&str>) -> Result<Capture> {
    let microphone = microphone.clone();
    Ok(Capture::start(device, move |frame: &[f32; FRAME]| {
        if let Ok(mut microphone) = microphone.lock() {
            microphone.push(frame);
        }
    })?)
}

#[cfg(not(target_os = "ios"))]
fn playback(speaker: &Arc<Mutex<Speaker>>, device: Option<&str>) -> Result<Playback> {
    let speaker = speaker.clone();
    Ok(Playback::start(device, move |frame: &mut [f32; FRAME]| match speaker.lock() {
        Ok(mut speaker) => speaker.pull(frame),
        Err(_) => frame.fill(0.0),
    })?)
}

/// On iOS: one audio unit for both directions. With `cancel_echo` it is
/// VoiceProcessingIO, whose canceller (and noise suppression and gain
/// control) replaces horo's, so frames reach the call untouched by ours.
#[cfg(target_os = "ios")]
pub fn start(microphone: Microphone, speaker: Speaker, devices: AudioDevices) -> Result<RunningAudio> {
    let (microphone, speaker) = (Arc::new(Mutex::new(microphone)), Arc::new(Mutex::new(speaker)));
    let (mic, spk) = (microphone.clone(), speaker.clone());
    let duplex = Duplex::start(
        devices.cancel_echo,
        move |frame: &[f32; FRAME]| {
            if let Ok(mut microphone) = mic.lock() {
                microphone.push(frame);
            }
        },
        move |frame: &mut [f32; FRAME]| match spk.lock() {
            Ok(mut speaker) => speaker.pull(frame),
            Err(_) => frame.fill(0.0),
        },
    )?;
    Ok(RunningAudio { _duplex: duplex, microphone, speaker, devices, echo: None, fallen_back: Vec::new() })
}

#[cfg(not(target_os = "ios"))]
pub fn start(mut microphone: Microphone, mut speaker: Speaker, devices: AudioDevices) -> Result<RunningAudio> {
    let echo = devices.cancel_echo.then(|| EchoCanceller::new(Processing::default(), ECHO_DELAY_HINT));
    microphone.set_echo_canceller(echo.clone());
    speaker.set_echo_canceller(echo.clone());
    let (microphone, speaker) = (Arc::new(Mutex::new(microphone)), Arc::new(Mutex::new(speaker)));
    let mut devices = devices;
    let mut fallen_back = Vec::new();
    // A chosen device that's gone (headphones off) shouldn't stop the
    // call: the system default stands in, and the caller is told.
    let capture = match capture(&microphone, devices.input.as_deref()) {
        Err(e) if devices.input.is_some() => {
            fallen_back.push(FellBack { which: "microphone", reason: e.to_string() });
            devices.input = None;
            capture(&microphone, None)?
        }
        opened => opened?,
    };
    let playback = match playback(&speaker, devices.output.as_deref()) {
        Err(e) if devices.output.is_some() => {
            fallen_back.push(FellBack { which: "speaker", reason: e.to_string() });
            devices.output = None;
            playback(&speaker, None)?
        }
        opened => opened?,
    };
    Ok(RunningAudio {
        capture: Some(capture),
        playback: Some(playback),
        #[cfg(target_os = "android")]
        _in_call: crate::android::InCall::start(),
        microphone,
        speaker,
        devices,
        echo,
        fallen_back,
    })
}
