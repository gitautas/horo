//! Pictures from Android's cameras and videos. Java hands each one to a
//! [`Sink`] by number (`lt.uwu.horo.Pictures` and `Screen`), so one that
//! arrives after its camera or video was closed goes nowhere.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, AtomicU64, Ordering},
    },
};

use gpui::RenderImage;
use horo_rtc::video::Frame;
use jni::{
    EnvUnowned,
    errors::LogErrorAndDefault,
    objects::{JByteBuffer, JClass, JString},
    sys::{jboolean, jint, jlong},
};

use crate::planes::Planes;

/// What a camera or a video tells whoever opened it.
pub enum Told {
    /// A camera's picture.
    Picture(Frame),
    /// A video's, ready to be shown.
    Drawn(RenderImage),
    /// It stopped, or never started, and why.
    Lost(String),
}

type Listener = Arc<dyn Fn(Told) + Send + Sync>;

/// The longer side of the largest pictures taken or drawn: a phone shows
/// none larger.
pub const LONGEST: usize = 1280;

/// Who hears from each number.
static LISTENERS: Mutex<Option<HashMap<i64, Listener>>> = Mutex::new(None);

/// Hears from a camera or a video until it's dropped.
pub struct Sink(i64);

impl Sink {
    pub fn new(told: impl Fn(Told) + Send + Sync + 'static) -> Sink {
        static NEXT: AtomicI64 = AtomicI64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        LISTENERS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(id, Arc::new(told));
        Sink(id)
    }

    /// The number Java knows it by.
    pub fn id(&self) -> jlong {
        self.0
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        if let Some(listeners) = LISTENERS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            listeners.remove(&self.0);
        }
    }
}

/// Found and let go of again before it's called: it may take a while.
fn listener(id: i64) -> Option<Listener> {
    LISTENERS.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(&id).cloned()
}

/// The newest picture, numbered so a view can tell it from the last, and
/// from any other camera's or video's.
pub struct Latest<T>(Arc<Mutex<Option<(u64, Arc<T>)>>>);

impl<T> Clone for Latest<T> {
    fn clone(&self) -> Self {
        Latest(self.0.clone())
    }
}

impl<T> Default for Latest<T> {
    fn default() -> Self {
        Latest(Arc::default())
    }
}

impl<T> Latest<T> {
    pub fn set(&self, picture: T) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        if let Ok(mut latest) = self.0.lock() {
            *latest = Some((NEXT.fetch_add(1, Ordering::Relaxed), Arc::new(picture)));
        }
    }

    pub fn get(&self) -> Option<(u64, Arc<T>)> {
        self.0.lock().ok()?.clone()
    }
}

/// `Pictures.nativePicture`: a picture for `sink`, only there until this
/// returns.
#[unsafe(no_mangle)]
extern "system" fn Java_lt_uwu_horo_Pictures_nativePicture<'l>(
    mut env: EnvUnowned<'l>,
    _class: JClass<'l>,
    sink: jlong,
    y: JByteBuffer<'l>,
    u: JByteBuffer<'l>,
    v: JByteBuffer<'l>,
    y_stride: jint,
    uv_stride: jint,
    uv_step: jint,
    left: jint,
    top: jint,
    width: jint,
    height: jint,
    turn: jint,
    full_range: jboolean,
) {
    let Some(told) = listener(sink) else { return };
    let frame = env
        .with_env(|env| -> jni::errors::Result<Option<Frame>> {
            let plane = |buffer: &JByteBuffer| -> jni::errors::Result<&[u8]> {
                // SAFETY: the picture's own memory, `capacity` bytes long,
                // which Java keeps until we return.
                Ok(unsafe { std::slice::from_raw_parts(env.get_direct_buffer_address(buffer)?, env.get_direct_buffer_capacity(buffer)?) })
            };
            let size = |n: jint| usize::try_from(n).unwrap_or(0);
            let planes = Planes {
                y: plane(&y)?,
                u: plane(&u)?,
                v: plane(&v)?,
                y_stride: size(y_stride),
                uv_stride: size(uv_stride),
                uv_step: size(uv_step),
                left: size(left),
                top: size(top),
                width: size(width),
                height: size(height),
                full_range,
            };
            Ok(planes.upright(turn.rem_euclid(360) as u32, LONGEST))
        })
        .resolve::<LogErrorAndDefault>();
    if let Some(frame) = frame {
        told(Told::Picture(frame));
        crate::frames::poke();
    }
}

/// `Screen.nativeDrawn`: a video's picture for `sink`, upright, BGRA.
#[unsafe(no_mangle)]
extern "system" fn Java_lt_uwu_horo_Screen_nativeDrawn<'l>(mut env: EnvUnowned<'l>, _class: JClass<'l>, sink: jlong, pixels: JByteBuffer<'l>, width: jint, height: jint) {
    let Some(told) = listener(sink) else { return };
    let bytes = env
        .with_env(|env| -> jni::errors::Result<Vec<u8>> {
            // SAFETY: the buffer's own memory, `capacity` bytes long, which
            // Java neither lets go of nor draws into until we return.
            Ok(unsafe { std::slice::from_raw_parts(env.get_direct_buffer_address(&pixels)?, env.get_direct_buffer_capacity(&pixels)?) }.to_vec())
        })
        .resolve::<LogErrorAndDefault>();
    if let Some(image) = crate::picture::ready(width.max(0) as u32, height.max(0) as u32, bytes) {
        told(Told::Drawn(image));
        crate::frames::poke();
    }
}

/// `Camera.nativeLost`: the camera behind `sink` stopped.
#[unsafe(no_mangle)]
extern "system" fn Java_lt_uwu_horo_Camera_nativeLost<'l>(mut env: EnvUnowned<'l>, _class: JClass<'l>, sink: jlong, why: JString<'l>) {
    let Some(told) = listener(sink) else { return };
    let why = env.with_env(|env| why.try_to_string(env)).resolve::<LogErrorAndDefault>();
    told(Told::Lost(why));
}
