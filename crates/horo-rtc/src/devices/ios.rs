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
//! The session's notifications keep a call going through what iOS does to
//! it ([`Observers`]):
//! - an interruption (a phone call, Siri, an alarm) stops the unit; when it
//!   ends, the session and unit are opened again;
//! - a route change that moves the hardware rate (a Bluetooth headset runs
//!   at 16 kHz) opens them again at the new rate; one that keeps it is the
//!   unit's to follow;
//! - the media services restarting (rare, but it happens) means everything
//!   audio was is gone, so it's all opened again.
//!
//! Reopening that fails (another app still holds the audio) is tried again
//! every 300 ms until it works or the call ends.
//!
//! The app's Info.plist must say why it wants the microphone
//! (`NSMicrophoneUsageDescription`). The first use asks the user. A call
//! doesn't wait for the answer: you hear it, and VPIO records silence until
//! the microphone is allowed, when it's opened again.
//!
//! Outside a call (a voice message, the settings' meter) the microphone is
//! cpal's, as on the desktop, but the session is still this module's:
//! [`Microphone`] asks, and holds the session open for recording. A
//! [`Watch`] listens to the same notifications for them, as cpal takes every
//! route change for a lost device.

use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use block2::RcBlock;
use objc2::{
    rc::Retained,
    runtime::{AnyObject, Bool, NSObjectProtocol, ProtocolObject},
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSNumber};

use objc2_audio_toolbox::{
    AURenderCallbackStruct, AudioComponentDescription, AudioComponentFindNext, AudioComponentInstanceDispose,
    AudioComponentInstanceNew, AudioOutputUnitStart, AudioOutputUnitStop, AudioUnit, AudioUnitInitialize,
    AudioUnitRender, AudioUnitRenderActionFlags, AudioUnitSetProperty, AudioUnitUninitialize,
    kAudioOutputUnitProperty_EnableIO, kAudioOutputUnitProperty_SetInputCallback, kAudioUnitManufacturer_Apple,
    kAudioUnitProperty_SetRenderCallback, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Global,
    kAudioUnitScope_Input, kAudioUnitScope_Output, kAudioUnitSubType_VoiceProcessingIO, kAudioUnitType_Output,
};
use objc2_avf_audio::{
    AVAudioSession, AVAudioSessionCategoryOptions, AVAudioSessionCategoryPlayAndRecord, AVAudioSessionCategoryPlayback, AVAudioSessionInterruptionNotification,
    AVAudioSessionInterruptionType, AVAudioSessionInterruptionTypeKey, AVAudioSessionMediaServicesWereResetNotification,
    AVAudioSessionModeDefault, AVAudioSessionModeVoiceChat, AVAudioSessionRecordPermission, AVAudioSessionRouteChangeNotification,
    AVAudioSessionSetActiveOptions,
};
#[cfg(test)]
use objc2_avf_audio::{AVAudioSessionRouteChangeReason, AVAudioSessionRouteChangeReasonKey};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsPacked, kAudioFormatLinearPCM,
};
use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer, Observer, Producer, Split},
};

use super::{DeviceError, DeviceStats, FRAME, FromFrames, POLL, REOPEN_AFTER, Result, SAMPLE_RATE, ToFrames};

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
    /// The session's hardware rate, before conversion: it can change while
    /// the call runs (see [`Duplex::device_rate`]).
    rate: Arc<AtomicU32>,
    /// How often the session and unit were opened again (see [`Duplex::reopens`]).
    reopens: Arc<AtomicU64>,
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
        let rate = Arc::new(AtomicU32::new(0));
        let reopens = Arc::new(AtomicU64::new(0));
        let thread = {
            let shared = Shared {
                stop: stop.clone(),
                capture_stats: capture_stats.clone(),
                playback_stats: playback_stats.clone(),
                rate: rate.clone(),
                reopens: reopens.clone(),
            };
            std::thread::Builder::new()
                .name("horo-voice-io".into())
                .spawn(move || duplex_thread(voice_processing, on_frame, next_frame, shared, ready_tx))
                .map_err(|e| DeviceError::Cpal(e.to_string()))?
        };
        ready_rx.recv().map_err(|_| DeviceError::Cpal("audio unit thread died".into()))??;
        Ok(Duplex { stop, thread: Some(thread), capture_stats, playback_stats, rate, reopens })
    }

    /// The session's hardware rate now, before conversion; 0 while the
    /// unit is being opened again.
    pub fn device_rate(&self) -> u32 {
        self.rate.load(Ordering::Relaxed)
    }

    /// How often iOS made the call's audio start over: an interruption
    /// ending, a route change that moved the rate, the media services
    /// restarting.
    pub fn reopens(&self) -> u64 {
        self.reopens.load(Ordering::Relaxed)
    }
}

/// How many calls, microphones and players have the app's one audio session in use.
/// A call's setup suits a microphone too, so a microphone leaves it be, and
/// only the last of them gives the session back.
struct Users {
    calls: usize,
    microphones: usize,
    /// Videos and sounds open in a message.
    listening: usize,
}

static USERS: Mutex<Users> = Mutex::new(Users { calls: 0, microphones: 0, listening: 0 });

fn users() -> MutexGuard<'static, Users> {
    USERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Give the session back if nothing uses it, on a thread of its own: it
/// takes iOS a moment, and whoever stopped may be drawing the window.
fn release_session() {
    std::thread::spawn(|| {
        let users = users();
        if users.calls == 0 && users.microphones == 0 && users.listening == 0 {
            deactivate_session();
        }
    });
}

/// A call's hold on the session.
struct Call;

impl Call {
    fn claim() -> Call {
        users().calls += 1;
        Call
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        users().calls -= 1;
        release_session();
    }
}

/// A hold on the session for a microphone outside a call.
pub(super) struct Microphone;

impl Microphone {
    /// Ask for the microphone if that hasn't been done, waiting for the
    /// answer.
    pub(super) fn claim() -> Result<Microphone> {
        let allowed = match permission() {
            Some(allowed) => allowed,
            None => {
                let (tx, rx) = mpsc::channel();
                ask(move |allowed| {
                    let _ = tx.send(allowed);
                });
                rx.recv().unwrap_or(false)
            }
        };
        if !allowed {
            return Err(DeviceError::NotAllowed);
        }
        users().microphones += 1;
        Ok(Microphone)
    }

    /// Set the session up to record, unless a call has it already. Again
    /// after the stream was lost: an interruption ends the session too.
    pub(super) fn activate(&self) -> Result<()> {
        let users = users();
        if users.calls == 0 {
            activate_session(false)?;
        }
        Ok(())
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        users().microphones -= 1;
        release_session();
    }
}

/// A hold on the session for a video or a sound played from a message, so
/// it's heard with the ring switch on silent, as any player's is.
pub struct Listening(());

impl Listening {
    /// Hold the session for listening. Off the UI thread if it can be: iOS
    /// may be busy giving the session back.
    pub fn claim() -> Listening {
        let mut users = users();
        users.listening += 1;
        // A call's or a microphone's setup plays sound too: leave it be.
        // The player makes the session active itself when it starts.
        if users.calls == 0
            && users.microphones == 0
            && let Some(category) = unsafe { AVAudioSessionCategoryPlayback }
            && let Err(e) = unsafe { AVAudioSession::sharedInstance().setCategory_error(category) }
        {
            tracing::warn!("audio session category: {}", e.localizedDescription());
        }
        Listening(())
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        users().listening -= 1;
        release_session();
    }
}

/// Make the session active before something is played, if a player,
/// microphone or call holds it: an interruption or a spell in the background
/// ends it. Without a holder (a notification's sound) it's iOS's to manage.
pub(super) fn wake_session() -> Result<()> {
    let users = users();
    if users.calls == 0 && users.microphones == 0 && users.listening == 0 {
        return Ok(());
    }
    unsafe { AVAudioSession::sharedInstance().setActive_error(true) }
        .map_err(|e| DeviceError::Cpal(format!("audio session activation: {}", e.localizedDescription())))
}

/// How long a stream may stand still before it's opened again: iOS ends the
/// session of an app it suspends without always saying so.
const STALLED: Duration = Duration::from_secs(1);

/// Says when a cpal stream has to be opened again. cpal calls it lost at
/// every route change, and setting the session up is one: reopening for that
/// set the session up again, so it never ended. As in a call, only a new
/// hardware rate, the end of an interruption or the media services
/// restarting need it, and a stream that has stopped moving.
pub(super) struct Watch {
    events: Arc<Events>,
    _observers: Observers,
    /// Something else (a phone call, Siri) has the audio.
    interrupted: bool,
    /// When samples last moved.
    moved: Instant,
}

impl Watch {
    pub(super) fn start() -> Watch {
        let events = Arc::new(Events::default());
        let observers = Observers::register(&events);
        Watch { events, _observers: observers, interrupted: false, moved: Instant::now() }
    }

    /// Why the stream open at `rate` must be opened again, if it must;
    /// `moved` is whether samples went through it since the last time.
    pub(super) fn reopen(&mut self, rate: u32, moved: bool) -> Option<String> {
        if moved {
            self.moved = Instant::now();
        }
        if self.events.interrupted.load(Ordering::Relaxed) {
            self.interrupted = true;
        }
        // Not every interruption is said to be over, but horo in front again
        // means whatever it was has gone.
        if self.events.in_front.swap(false, Ordering::Relaxed) {
            self.interrupted = false;
        }
        let why = self.events.take_reopen(Some(rate));
        let why = why.or_else(|| (!self.interrupted && self.moved.elapsed() >= STALLED).then(|| "it stopped moving".to_owned()));
        if why.is_some() {
            self.interrupted = false;
            self.moved = Instant::now();
        }
        why
    }

    /// The stream was opened again: it has until [`STALLED`] to move.
    pub(super) fn opened(&mut self) {
        self.moved = Instant::now();
    }
}

/// Whether the user allowed the microphone, if they've been asked.
// This and asking have newer homes on AVAudioApplication, from iOS 17; horo
// runs on 15.
#[allow(deprecated)]
fn permission() -> Option<bool> {
    match unsafe { AVAudioSession::sharedInstance().recordPermission() } {
        AVAudioSessionRecordPermission::Granted => Some(true),
        AVAudioSessionRecordPermission::Denied => Some(false),
        _ => None,
    }
}

/// Ask the user for the microphone; `answered` runs on a thread of iOS's.
#[allow(deprecated)]
fn ask(answered: impl Fn(bool) + Send + 'static) {
    let block = RcBlock::new(move |allowed: Bool| answered(allowed.as_bool()));
    unsafe { AVAudioSession::sharedInstance().requestRecordPermission(&block) };
}

/// What [`Duplex`] shares with its thread.
struct Shared {
    stop: Arc<AtomicBool>,
    capture_stats: Arc<DeviceStats>,
    playback_stats: Arc<DeviceStats>,
    rate: Arc<AtomicU32>,
    reopens: Arc<AtomicU64>,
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
    shared: Shared,
    ready: mpsc::Sender<Result<()>>,
) {
    let Shared { stop, capture_stats, playback_stats, rate, reopens } = shared;
    // Listening before the first open, so nothing in between is missed.
    let events = Arc::new(Events::default());
    let _observers = Observers::register(&events);
    let _session = Call::claim();
    match permission() {
        Some(true) => {}
        Some(false) => tracing::warn!("call audio: not allowed the microphone; nobody will hear it"),
        None => {
            let events = events.clone();
            ask(move |allowed| events.allowed.store(allowed, Ordering::Relaxed));
        }
    }
    let mut current = match open(voice_processing, &mut next_frame, &capture_stats, &playback_stats) {
        Ok(opened) => Some(opened),
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    rate.store(current.as_ref().map_or(0, |o| o.rate), Ordering::Relaxed);
    let _ = ready.send(Ok(()));

    // When to open again, while there's nothing open.
    let mut retry_at: Option<Instant> = None;
    let mut scratch = vec![0f32; 4096];
    while !stop.load(Ordering::Relaxed) {
        if let Some(why) = events.take_reopen(current.as_ref().map(|o| o.rate)) {
            tracing::info!("call audio: {why}; opening it again");
            reopens.fetch_add(1, Ordering::Relaxed);
            current = None;
            rate.store(0, Ordering::Relaxed);
            retry_at = Some(Instant::now());
        }
        if current.is_none() && retry_at.is_some_and(|at| Instant::now() >= at) {
            match open(voice_processing, &mut next_frame, &capture_stats, &playback_stats) {
                Ok(opened) => {
                    rate.store(opened.rate, Ordering::Relaxed);
                    current = Some(opened);
                    retry_at = None;
                }
                Err(e) => {
                    tracing::warn!("call audio: still can't open it: {e}");
                    retry_at = Some(Instant::now() + REOPEN_AFTER);
                }
            }
        }
        if let Some(o) = &mut current {
            loop {
                let n = o.from_mic.pop_slice(&mut scratch);
                if n == 0 {
                    break;
                }
                o.to_frames.push(&scratch[..n], |frame| {
                    capture_stats.frames.fetch_add(1, Ordering::Relaxed);
                    on_frame(frame);
                });
            }
            fill(&mut o.to_speaker, &mut o.from_frames, o.target, &mut next_frame, &playback_stats);
        }
        std::thread::sleep(POLL);
    }
}

/// The session and the unit, opened at the rate the session had then, with
/// the rings and resamplers for that rate. Dropping it stops the unit.
struct Open {
    /// Held for its `Drop`, which stops the unit.
    _unit: Unit,
    from_mic: HeapCons<f32>,
    to_speaker: HeapProd<f32>,
    to_frames: ToFrames,
    from_frames: FromFrames,
    rate: u32,
    /// How much to keep queued for the loudspeaker: 40 ms.
    target: usize,
}

fn open(
    voice_processing: bool,
    next_frame: &mut impl FnMut(&mut [f32; FRAME]),
    capture_stats: &Arc<DeviceStats>,
    playback_stats: &Arc<DeviceStats>,
) -> Result<Open> {
    let rate = activate_session(voice_processing)?;
    // Half a second of headroom each way, as on the desktop.
    let (mic, from_mic) = HeapRb::<f32>::new(rate as usize / 2).split();
    let (mut to_speaker, speaker) = HeapRb::<f32>::new(rate as usize / 2).split();
    let to_frames = ToFrames::new(rate).map_err(DeviceError::Resampler)?;
    let mut from_frames = FromFrames::new(rate).map_err(DeviceError::Resampler)?;
    // Prime the loudspeaker before the unit starts, so its first callback
    // isn't empty.
    let target = (rate as usize / 1000) * 40;
    fill(&mut to_speaker, &mut from_frames, target, next_frame, playback_stats);
    let io = Io {
        unit: std::ptr::null_mut(),
        mic,
        speaker,
        scratch: vec![0.0; MAX_SLICE],
        capture_stats: capture_stats.clone(),
        playback_stats: playback_stats.clone(),
    };
    let unit = Unit::start(voice_processing, rate, io)?;
    Ok(Open { _unit: unit, from_mic, to_speaker, to_frames, from_frames, rate, target })
}

/// What the session's notifications said, for the thread to act on. Set
/// from whatever thread posts them; taken by the Duplex's.
#[derive(Default)]
struct Events {
    /// An interruption began: the unit has stopped.
    interrupted: AtomicBool,
    /// It ended: open again.
    resumed: AtomicBool,
    /// The route changed: open again if the rate moved.
    route_changed: AtomicBool,
    /// The media services restarted: open again.
    reset: AtomicBool,
    /// The user allowed the microphone: open again, as what's open hears
    /// silence.
    allowed: AtomicBool,
    /// The app came to the front (only [`Watch`] looks).
    in_front: AtomicBool,
}

impl Events {
    /// Whether to open the session and unit again, and why. `open_rate` is
    /// the rate of what's open now, if anything is.
    fn take_reopen(&self, open_rate: Option<u32>) -> Option<String> {
        if self.interrupted.swap(false, Ordering::Relaxed) {
            tracing::info!("call audio: interrupted");
        }
        // Read all of them, so none is left to fire later for nothing.
        let (resumed, reset) = (self.resumed.swap(false, Ordering::Relaxed), self.reset.swap(false, Ordering::Relaxed));
        let route_changed = self.route_changed.swap(false, Ordering::Relaxed);
        let allowed = self.allowed.swap(false, Ordering::Relaxed);
        if reset {
            return Some("the media services restarted".into());
        }
        if resumed {
            return Some("the interruption is over".into());
        }
        if allowed {
            return Some("the microphone was allowed".into());
        }
        if route_changed && let Some(was) = open_rate {
            let now = session_rate();
            if now != was {
                return Some(format!("the route changed the rate from {was} to {now} Hz"));
            }
        }
        None
    }
}

/// The session's notifications, observed for as long as this lives.
struct Observers(Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>);

impl Observers {
    fn register(events: &Arc<Events>) -> Observers {
        let center = NSNotificationCenter::defaultCenter();
        let mut tokens = Vec::new();
        let mut observe = |name: Option<&'static objc2_foundation::NSNotificationName>, on: Box<dyn Fn(&NSNotification)>| {
            let Some(name) = name else { return };
            let block = RcBlock::new(move |n: NonNull<NSNotification>| on(unsafe { n.as_ref() }));
            // No queue: the block runs on the posting thread, and only
            // stores a flag.
            tokens.push(unsafe { center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block) });
        };
        let e = events.clone();
        observe(
            unsafe { AVAudioSessionInterruptionNotification },
            Box::new(move |n| match interruption_type(n) {
                Some(AVAudioSessionInterruptionType::Began) => e.interrupted.store(true, Ordering::Relaxed),
                Some(AVAudioSessionInterruptionType::Ended) => e.resumed.store(true, Ordering::Relaxed),
                _ => {}
            }),
        );
        let e = events.clone();
        observe(unsafe { AVAudioSessionRouteChangeNotification }, Box::new(move |_| e.route_changed.store(true, Ordering::Relaxed)));
        let e = events.clone();
        observe(unsafe { AVAudioSessionMediaServicesWereResetNotification }, Box::new(move |_| e.reset.store(true, Ordering::Relaxed)));
        let e = events.clone();
        // UIKit's `UIApplicationDidBecomeActiveNotification`, by its name.
        observe(Some(objc2_foundation::ns_string!("UIApplicationDidBecomeActiveNotification")), Box::new(move |_| e.in_front.store(true, Ordering::Relaxed)));
        Observers(tokens)
    }
}

impl Drop for Observers {
    fn drop(&mut self) {
        let center = NSNotificationCenter::defaultCenter();
        for token in &self.0 {
            let token: &AnyObject = token.as_ref();
            unsafe { center.removeObserver(token) };
        }
    }
}

/// Whether an interruption notification says one began or ended.
fn interruption_type(n: &NSNotification) -> Option<AVAudioSessionInterruptionType> {
    let info = n.userInfo()?;
    let key: &AnyObject = unsafe { AVAudioSessionInterruptionTypeKey }?.as_ref();
    let value = info.objectForKey(key)?;
    let number = value.downcast::<NSNumber>().ok()?;
    Some(AVAudioSessionInterruptionType(number.unsignedIntegerValue()))
}

/// The session's hardware rate now.
fn session_rate() -> u32 {
    unsafe { AVAudioSession::sharedInstance().sampleRate() }.round() as u32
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
        let options = AVAudioSessionCategoryOptions::DefaultToSpeaker | AVAudioSessionCategoryOptions::AllowBluetoothHFP;
        // Only when it isn't so already: setting it is a route change, which
        // whatever else is playing has to follow.
        if !(session.category().isEqualToString(category) && session.mode().isEqualToString(mode) && session.categoryOptions() == options) {
            session.setCategory_mode_options_error(category, mode, options).map_err(|e| failed("category", e))?;
        }
        // Preferences only: the hardware may run at another rate (a
        // Bluetooth headset's 16 kHz), which the resamplers take care of.
        let _ = session.setPreferredSampleRate_error(SAMPLE_RATE as f64);
        let _ = session.setPreferredIOBufferDuration_error(0.01);
        session.setActive_error(true).map_err(|e| failed("activation", e))?;
        Ok(session_rate())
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
            let rate = duplex.device_rate();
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

    /// Post a session notification the way iOS does.
    fn post(name: Option<&'static objc2_foundation::NSNotificationName>, interruption: Option<AVAudioSessionInterruptionType>) {
        use objc2_foundation::{NSDictionary, NSString};
        let center = NSNotificationCenter::defaultCenter();
        let info = interruption.map(|kind| {
            let key: &NSString = unsafe { AVAudioSessionInterruptionTypeKey }.unwrap();
            let value = NSNumber::numberWithUnsignedInteger(kind.0);
            let dict = NSDictionary::<NSString, NSNumber>::from_slices(&[key], &[&*value]);
            unsafe { Retained::cast_unchecked::<NSDictionary>(dict) }
        });
        unsafe { center.postNotificationName_object_userInfo(name.unwrap(), None, info.as_deref()) };
    }

    /// Frames the microphone delivers in `wait`.
    fn heard_in(duplex: &Duplex, wait: Duration) -> u64 {
        let before = duplex.capture_stats.frames.load(Ordering::Relaxed);
        std::thread::sleep(wait);
        duplex.capture_stats.frames.load(Ordering::Relaxed) - before
    }

    /// Post a route change with its reason, the way iOS does.
    fn post_route_change(reason: AVAudioSessionRouteChangeReason) {
        use objc2_foundation::{NSDictionary, NSString};
        let key: &NSString = unsafe { AVAudioSessionRouteChangeReasonKey }.unwrap();
        let value = NSNumber::numberWithUnsignedInteger(reason.0);
        let info = NSDictionary::<NSString, NSNumber>::from_slices(&[key], &[&*value]);
        let info = unsafe { Retained::cast_unchecked::<NSDictionary>(info) };
        let center = NSNotificationCenter::defaultCenter();
        unsafe { center.postNotificationName_object_userInfo(AVAudioSessionRouteChangeNotification.unwrap(), None, Some(&info)) };
    }

    /// A voice message's microphone, with something playing beside it. On a
    /// phone, setting the session up is itself a route change; it used to
    /// make both of them open again, over and over, and cut holes in the
    /// recording. (The simulator doesn't post it, so the test does.)
    #[test]
    #[ignore = "opens the device's audio"]
    fn a_recording_has_no_holes() {
        use super::super::{Capture, Playback};
        let speaker = Playback::start(None, |frame: &mut [f32; FRAME]| frame.fill(0.0)).expect("the loudspeaker starts");
        let microphone = Capture::start(None, |_: &[f32; FRAME]| {}).expect("the microphone starts");
        let before = speaker.stats.frames.load(Ordering::Relaxed);
        for _ in 0..4 {
            post_route_change(AVAudioSessionRouteChangeReason::CategoryChange);
            std::thread::sleep(Duration::from_secs(1));
        }
        let (heard, played) = (microphone.stats.frames.load(Ordering::Relaxed), speaker.stats.frames.load(Ordering::Relaxed) - before);
        eprintln!("heard={heard} played={played}");
        // Four seconds are 200 frames; allow for start-up.
        assert!(heard >= 180, "the microphone delivered {heard} frames");
        assert!(played >= 180, "the loudspeaker asked for {played} frames");
    }

    /// What iOS posts, posted by hand: an interruption and its end, the
    /// media services restarting, and a route change that keeps the rate.
    /// The first two open the session and unit again, the last doesn't,
    /// and audio flows after each.
    #[test]
    #[ignore = "opens the device's audio"]
    fn duplex_starts_over_when_ios_says_so() {
        let duplex = Duplex::start(true, |_: &[f32; FRAME]| {}, |frame: &mut [f32; FRAME]| frame.fill(0.0)).expect("the audio unit starts");
        assert!(heard_in(&duplex, Duration::from_millis(500)) >= 15, "audio flows at the start");

        post(unsafe { AVAudioSessionInterruptionNotification }, Some(AVAudioSessionInterruptionType::Began));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(duplex.reopens(), 0, "an interruption beginning doesn't reopen");
        post(unsafe { AVAudioSessionInterruptionNotification }, Some(AVAudioSessionInterruptionType::Ended));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(duplex.reopens(), 1, "its end does");
        assert!(heard_in(&duplex, Duration::from_millis(500)) >= 15, "audio flows after the interruption");

        post(unsafe { AVAudioSessionMediaServicesWereResetNotification }, None);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(duplex.reopens(), 2, "a media services reset reopens");
        assert!(heard_in(&duplex, Duration::from_millis(500)) >= 15, "audio flows after the reset");

        post(unsafe { AVAudioSessionRouteChangeNotification }, None);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(duplex.reopens(), 2, "a route change at the same rate doesn't");
        assert!(duplex.device_rate() > 0);
        eprintln!("rate={} reopens={}", duplex.device_rate(), duplex.reopens());

    }
}
