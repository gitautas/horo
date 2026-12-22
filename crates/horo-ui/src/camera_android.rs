//! The camera, on Android: Camera2, through `lt.uwu.horo.Camera`, which
//! hands over upright pictures of up to 720p (see `android`). Android takes
//! the camera away while horo isn't on screen; Java opens it again when horo
//! is back.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use horo_rtc::{
    android::{Class, Permission, with_java},
    video::Frame,
};
use jni::{
    jni_sig, jni_str,
    objects::{JObject, JString, JValue},
    refs::Global,
};

use crate::android::{Latest, Sink, Told};

static CAMERA: Class = Class::new(jni_str!("lt.uwu.horo.Camera"));

/// A camera the phone has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraInfo {
    /// Camera2's id.
    pub id: String,
    pub name: String,
    /// The one used when none is chosen: the one facing you.
    pub is_default: bool,
}

/// The phone's cameras: the front one, the back one, and any plugged in.
/// Android also lists extra lenses, which the main ones switch to by
/// themselves; those are left out.
pub fn cameras() -> Vec<CameraInfo> {
    let listed = with_java(|env, app| {
        let class = CAMERA.get(env, app)?;
        let lines = env.call_static_method(class, jni_str!("list"), jni_sig!("(Landroid/content/Context;)Ljava/lang/String;"), &[JValue::Object(app)])?.l()?;
        env.cast_local::<JString>(lines)?.try_to_string(env)
    });
    match listed {
        Ok(lines) => named(&lines),
        Err(e) => {
            tracing::warn!("listing cameras: {e}");
            Vec::new()
        }
    }
}

fn named(lines: &str) -> Vec<CameraInfo> {
    let mut found: Vec<CameraInfo> = Vec::new();
    for (id, facing) in lines.lines().filter_map(|line| line.split_once('\t')) {
        let name = format!("{facing} camera");
        if facing == "external" || !found.iter().any(|c| c.name == name) {
            found.push(CameraInfo { id: id.to_owned(), name, is_default: false });
        }
    }
    if let Some(default) = found.iter().position(|c| c.name == "front camera").or((!found.is_empty()).then_some(0)) {
        found[default].is_default = true;
    }
    found
}

/// Whether we may use the camera: `None` when the user hasn't been asked
/// (opening it asks).
pub fn allowed() -> Option<bool> {
    Permission::Camera.allowed()
}

/// Ask for the camera; `done` hears the answer (on some other thread).
pub fn ask(done: impl Fn(bool) + Send + 'static) {
    let asking = std::thread::Builder::new().name("horo camera ask".into()).spawn(move || done(Permission::Camera.claim()));
    if let Err(e) = asking {
        tracing::warn!("asking for the camera: {e}");
    }
}

/// Called with each picture, on the camera's thread (a call's encoder).
pub type OnFrame = Box<dyn Fn(&Frame) + Send + Sync>;

/// A camera, running. Dropping it turns it off.
pub struct Camera {
    java: Global<JObject<'static>>,
    _sink: Sink,
    latest: Latest<Frame>,
    /// It faces away from you: shown as it is, not as a mirror would.
    faces_away: bool,
}

impl Camera {
    /// Start `id` (the one facing you when `None`, or when that one's gone).
    /// Blocks until its first picture: off the UI thread.
    pub fn start(id: Option<&str>) -> Result<Camera, String> {
        Camera::start_with(id, None)
    }

    /// As [`Camera::start`], with `on_frame` hearing every picture.
    pub fn start_with(id: Option<&str>, on_frame: Option<OnFrame>) -> Result<Camera, String> {
        if !Permission::Camera.claim() {
            return Err("horo isn't allowed to use it. allow the camera for horo in the phone's settings.".into());
        }
        let cameras = cameras();
        let camera = cameras.iter().find(|c| Some(c.id.as_str()) == id).or_else(|| cameras.iter().find(|c| c.is_default)).ok_or("no camera found")?;
        let latest = Latest::default();
        let (started, first) = mpsc::channel::<Result<(), String>>();
        let keep = latest.clone();
        let sink = Sink::new(move |told| match told {
            Told::Picture(frame) => {
                if let Some(on_frame) = &on_frame {
                    on_frame(&frame);
                }
                keep.set(frame);
                let _ = started.send(Ok(()));
            }
            Told::Lost(why) => {
                let _ = started.send(Err(why));
            }
            Told::Drawn(_) => {}
        });
        let java = with_java(|env, app| {
            let class = CAMERA.get(env, app)?;
            let id = env.new_string(&camera.id)?;
            let opened = env
                .call_static_method(
                    class,
                    jni_str!("open"),
                    jni_sig!("(Landroid/content/Context;Ljava/lang/String;J)Llt/uwu/horo/Camera;"),
                    &[JValue::Object(app), JValue::Object(&id), JValue::Long(sink.id())],
                )?
                .l()?;
            env.new_global_ref(opened)
        })?;
        // From here on dropping it closes it.
        let camera = Camera { java, _sink: sink, latest, faces_away: camera.name == "back camera" };
        match first.recv_timeout(Duration::from_secs(10)) {
            Ok(started) => started.map(|()| camera),
            Err(_) => Err("it didn't start sending pictures".into()),
        }
    }

    /// The newest picture and its number.
    pub fn latest(&self) -> Option<(u64, Arc<Frame>)> {
        self.latest.get()
    }

    /// Whether to show it as a mirror would, which is how people expect to
    /// see themselves (what's sent stays the right way round).
    pub fn mirrored(&self) -> bool {
        !self.faces_away
    }

    /// The newest picture as the preview shows it, drawn under `key`.
    pub fn mirrored_image(&self, key: &str, cx: &mut gpui::App) -> Option<Arc<gpui::RenderImage>> {
        let (seq, frame) = self.latest()?;
        crate::picture::image(key, seq, &frame, self.mirrored(), cx)
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        let closed = with_java(|env, _| env.call_method(&self.java, jni_str!("close"), jni_sig!("()V"), &[])?.v());
        if let Err(e) = closed {
            tracing::warn!("closing the camera: {e}");
        }
    }
}
