//! Video and sound played inside the window, on Android: a `MediaPlayer`,
//! through `lt.uwu.horo.Player`, plays the sound itself and hands over each
//! picture (see `android`), ready to be shown.

use std::{path::Path, sync::Arc};

use gpui::{App, RenderImage};
use horo_rtc::android::{Class, with_java};
use jni::{
    jni_sig, jni_str,
    objects::{JObject, JValue},
    refs::Global,
    strings::JNIStr,
};

use crate::{
    android::{LONGEST, Latest, Sink, Told},
    picture,
};

static PLAYER: Class = Class::new(jni_str!("lt.uwu.horo.Player"));

/// What the picture is drawn under: one video plays at a time.
const KEY: &str = "inline-video";

/// A video or a sound, playing (or paused) in the window.
pub struct VideoPlayer {
    java: Global<JObject<'static>>,
    _sink: Sink,
    latest: Latest<RenderImage>,
}

impl VideoPlayer {
    /// Open a local file, playing from the start; `video` asks for its
    /// pictures too.
    pub fn open(path: &Path, video: bool) -> Option<VideoPlayer> {
        let latest = Latest::default();
        let sink = Sink::new({
            let latest = latest.clone();
            move |told| {
                if let Told::Drawn(image) = told {
                    latest.set(image);
                }
            }
        });
        let longest = if video { LONGEST as i32 } else { 0 };
        let opened = with_java(|env, app| {
            let class = PLAYER.get(env, app)?;
            let path = env.new_string(path.to_string_lossy())?;
            let opened = env
                .call_static_method(class, jni_str!("open"), jni_sig!("(Ljava/lang/String;IJ)Llt/uwu/horo/Player;"), &[JValue::Object(&path), JValue::Int(longest), JValue::Long(sink.id())])?
                .l()?;
            env.new_global_ref(opened)
        });
        match opened {
            Ok(java) => Some(VideoPlayer { java, _sink: sink, latest }),
            Err(e) => {
                tracing::warn!("opening a player: {e}");
                None
            }
        }
    }

    /// The newest picture.
    pub fn image(&self, cx: &mut App) -> Option<Arc<RenderImage>> {
        let (seq, image) = self.latest.get()?;
        picture::show(KEY, seq, || Some(image), cx)
    }

    fn yes(&self, what: &JNIStr) -> bool {
        with_java(|env, _| env.call_method(&self.java, what, jni_sig!("()Z"), &[])?.z()).unwrap_or(false)
    }

    fn number(&self, what: &JNIStr) -> i32 {
        with_java(|env, _| env.call_method(&self.java, what, jni_sig!("()I"), &[])?.i()).unwrap_or(0)
    }

    fn tell(&self, what: &JNIStr) {
        if let Err(e) = with_java(|env, _| env.call_method(&self.java, what, jni_sig!("()V"), &[])?.v()) {
            tracing::warn!("the player: {e}");
        }
    }

    /// Whether the phone can't play the file at all.
    pub fn failed(&self) -> bool {
        self.yes(jni_str!("hasFailed"))
    }

    pub fn is_playing(&self) -> bool {
        self.yes(jni_str!("isPlaying"))
    }

    /// Pause, or play on (from the start again, at the end).
    pub fn toggle(&self) {
        self.tell(jni_str!("toggle"));
    }

    /// Where it's at and how long it is, in seconds (the length is 0 until
    /// the file has been read).
    pub fn position(&self) -> (f64, f64) {
        (f64::from(self.number(jni_str!("position"))) / 1000., f64::from(self.number(jni_str!("length"))) / 1000.)
    }

    /// Jump to `fraction` (0 to 1) of the way through.
    pub fn seek(&self, fraction: f64) {
        let to = (f64::from(self.number(jni_str!("length"))) * fraction.clamp(0., 1.)) as i32;
        if let Err(e) = with_java(|env, _| env.call_method(&self.java, jni_str!("seek"), jni_sig!("(I)V"), &[JValue::Int(to)])?.v()) {
            tracing::warn!("the player: {e}");
        }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.tell(jni_str!("close"));
    }
}
