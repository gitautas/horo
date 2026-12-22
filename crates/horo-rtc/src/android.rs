//! horo's own Java on Android (`apps/android/android/java/lt/uwu/horo`),
//! called from Rust: permissions, keeping a call going, opening links, saving
//! files, and (from horo-ui) the camera and the media player. android-activity
//! tells `ndk_context` about the app before any of horo runs.

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI32, Ordering},
        mpsc,
    },
    time::Duration,
};

use jni::{
    Env, EnvUnowned, JavaVM, errors::LogErrorAndDefault, jni_sig, jni_str,
    objects::{JClass, JClassLoader, JObject, JString, JValue},
    refs::{Global, LoaderContext},
    strings::JNIStr,
};

/// One of horo's Java classes, found the first time it's used.
pub struct Class {
    name: &'static JNIStr,
    found: OnceLock<Global<JClass<'static>>>,
}

impl Class {
    /// `name` in full, with dots: `lt.uwu.horo.Phone`.
    pub const fn new(name: &'static JNIStr) -> Class {
        Class { name, found: OnceLock::new() }
    }

    /// Threads Rust starts only see Android's own classes: horo's come from
    /// the app's class loader.
    pub fn get(&self, env: &mut Env, app: &JObject) -> jni::errors::Result<&Global<JClass<'static>>> {
        if let Some(found) = self.found.get() {
            return Ok(found);
        }
        let loader = env.call_method(app, jni_str!("getClassLoader"), jni_sig!("()Ljava/lang/ClassLoader;"), &[])?.l()?;
        let loader = env.cast_local::<JClassLoader>(loader)?;
        let class = LoaderContext::Loader(&loader).load_class(env, self.name, true)?;
        let class = env.new_global_ref(class)?;
        Ok(self.found.get_or_init(|| class))
    }
}

/// Run `f` with Java at hand and the app's `Context`. What Java throws comes
/// back as the error.
pub fn with_java<T>(f: impl FnOnce(&mut Env, &JObject) -> jni::errors::Result<T>) -> Result<T, String> {
    let android = ndk_context::android_context();
    // SAFETY: the VM android-activity was started with, valid for as long as
    // the process is.
    let vm = unsafe { JavaVM::from_raw(android.vm().cast()) };
    vm.attach_current_thread(|env| {
        // SAFETY: a global reference to the app's Context, never deleted.
        let app = unsafe { JObject::from_raw(env, android.context().cast()) };
        f(env, &app)
    })
    .map_err(|e: jni::errors::Error| e.to_string())
}

static PHONE: Class = Class::new(jni_str!("lt.uwu.horo.Phone"));
static CALL_SERVICE: Class = Class::new(jni_str!("lt.uwu.horo.CallService"));
static OPENER: Class = Class::new(jni_str!("lt.uwu.horo.Opener"));
static SAVER: Class = Class::new(jni_str!("lt.uwu.horo.Saver"));

/// Something Android asks the user about before horo may use it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Microphone,
    Camera,
}

/// Permissions the user said no to since horo started. Android says "not
/// allowed" both before asking and after a no.
static REFUSED: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];

/// The question on screen now, if there is one, and who's waiting.
static ASKED: Mutex<Option<(i32, mpsc::Sender<bool>)>> = Mutex::new(None);

/// How long an unanswered question is waited for: Android drops it without a
/// word when the app is closed under it.
const PATIENCE: Duration = Duration::from_secs(300);

impl Permission {
    fn name(self) -> &'static str {
        match self {
            Permission::Microphone => "android.permission.RECORD_AUDIO",
            Permission::Camera => "android.permission.CAMERA",
        }
    }

    fn granted(self) -> bool {
        let granted = with_java(|env, app| {
            let phone = PHONE.get(env, app)?;
            let name = env.new_string(self.name())?;
            env.call_static_method(phone, jni_str!("allowed"), jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Z"), &[JValue::Object(app), JValue::Object(&name)])?.z()
        });
        granted.unwrap_or_else(|e| {
            tracing::warn!("checking {}: {e}", self.name());
            false
        })
    }

    /// Whether horo may use it: `None` when the user hasn't been asked since
    /// it started.
    pub fn allowed(self) -> Option<bool> {
        if self.granted() {
            Some(true)
        } else if REFUSED[self as usize].load(Ordering::Relaxed) {
            Some(false)
        } else {
            None
        }
    }

    /// Whether horo may use it, asking the user when they haven't allowed it
    /// and waiting for the answer: off the UI thread. After two noes Android
    /// answers for them, without asking.
    pub fn claim(self) -> bool {
        static NEXT: AtomicI32 = AtomicI32::new(1);
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        // Android turns a second question away while one is on screen.
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        if self.granted() {
            return true;
        }
        let request = NEXT.fetch_add(1, Ordering::Relaxed);
        let (answer, answered) = mpsc::channel();
        *ASKED.lock().unwrap_or_else(|e| e.into_inner()) = Some((request, answer));
        let asked = with_java(|env, app| {
            let phone = PHONE.get(env, app)?;
            let name = env.new_string(self.name())?;
            env.call_static_method(phone, jni_str!("ask"), jni_sig!("(Ljava/lang/String;I)V"), &[JValue::Object(&name), JValue::Int(request)])?.v()
        });
        if let Err(e) = asked {
            tracing::warn!("asking for {}: {e}", self.name());
            return false;
        }
        let allowed = answered.recv_timeout(PATIENCE).unwrap_or(false);
        tracing::info!("{}: {}", self.name(), if allowed { "allowed" } else { "refused" });
        REFUSED[self as usize].store(!allowed, Ordering::Relaxed);
        allowed
    }
}

/// `Phone.nativeAnswered`: the user answered question `request`.
#[unsafe(no_mangle)]
extern "system" fn Java_lt_uwu_horo_Phone_nativeAnswered(_env: EnvUnowned, _class: JClass, request: jni::sys::jint, allowed: jni::sys::jboolean) {
    let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, answer)) = asked.take_if(|(id, _)| *id == request) {
        let _ = answer.send(allowed);
    }
}

/// Keep the screen on, or let it sleep again.
pub fn keep_screen_on(on: bool) {
    let kept = with_java(|env, app| {
        let phone = PHONE.get(env, app)?;
        env.call_static_method(phone, jni_str!("keepScreenOn"), jni_sig!("(Z)V"), &[JValue::Bool(on)])?.v()
    });
    if let Err(e) = kept {
        tracing::warn!("keeping the screen on: {e}");
    }
}

/// Open a link in the phone's browser, or whichever app it's for; the error is
/// worded for the user. (gpui's `open_url` says it to them itself.)
pub fn open_link(url: &str) -> Result<(), String> {
    let why_not = with_java(|env, app| {
        let opener = OPENER.get(env, app)?;
        let url = env.new_string(url)?;
        let why_not = env
            .call_static_method(opener, jni_str!("link"), jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;"), &[JValue::Object(app), JValue::Object(&url)])?
            .l()?;
        if why_not.is_null() {
            return Ok(None);
        }
        env.cast_local::<JString>(why_not)?.try_to_string(env).map(Some)
    })?;
    why_not.map_or(Ok(()), Err)
}

/// How a save went: whether there was one, or why it failed.
type Saved = Result<bool, String>;

/// Who's waiting on each save dialog, by request.
static SAVING: Mutex<Option<HashMap<i32, tokio::sync::oneshot::Sender<Saved>>>> = Mutex::new(None);

/// Save a copy of `file` where the user says, in Android's own dialog, which
/// offers `name`. `mime` is what the file looks like inside, for a name without
/// an extension. False when they thought better of it; the error is worded for
/// the user. `file` has to stay until this answers.
pub async fn save_file(file: &Path, name: &str, mime: &str) -> Saved {
    static NEXT: AtomicI32 = AtomicI32::new(1);
    let request = NEXT.fetch_add(1, Ordering::Relaxed);
    let (saved, answer) = tokio::sync::oneshot::channel();
    SAVING.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(request, saved);
    let asked = with_java(|env, app| {
        let saver = SAVER.get(env, app)?;
        let (file, name, mime) = (env.new_string(file.to_string_lossy())?, env.new_string(name)?, env.new_string(mime)?);
        env.call_static_method(
            saver,
            jni_str!("ask"),
            jni_sig!("(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;I)V"),
            &[JValue::Object(&file), JValue::Object(&name), JValue::Object(&mime), JValue::Int(request)],
        )?
        .v()
    });
    if let Err(e) = asked {
        tracing::warn!("asking where to save: {e}");
        answer_save(request, Err("the save dialog didn't open".into()));
    }
    answer.await.unwrap_or(Ok(false))
}

fn answer_save(request: i32, saved: Saved) {
    let waiting = SAVING.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|saving| saving.remove(&request));
    if let Some(waiting) = waiting {
        let _ = waiting.send(saved);
    }
}

/// `Saver.nativeSaved`: save dialog `request` closed, and the copy is done.
#[unsafe(no_mangle)]
extern "system" fn Java_lt_uwu_horo_Saver_nativeSaved<'l>(mut env: EnvUnowned<'l>, _class: JClass<'l>, request: jni::sys::jint, saved: jni::sys::jboolean, why: JString<'l>) {
    let why = env.with_env(|env| if why.is_null() { Ok(None) } else { why.try_to_string(env).map(Some) }).resolve::<LogErrorAndDefault>();
    answer_save(request, why.map_or(Ok(saved), Err));
}

/// Lets a call carry on with horo off screen or the phone locked, until it's
/// dropped. Start it once the microphone is allowed: Android checks.
pub(crate) struct InCall(());

impl InCall {
    pub(crate) fn start() -> InCall {
        service(jni_str!("start"));
        InCall(())
    }
}

impl Drop for InCall {
    fn drop(&mut self) {
        service(jni_str!("stop"));
    }
}

fn service(what: &JNIStr) {
    let told = with_java(|env, app| {
        let class = CALL_SERVICE.get(env, app)?;
        env.call_static_method(class, what, jni_sig!("(Landroid/content/Context;)V"), &[JValue::Object(app)])?.v()
    });
    if let Err(e) = told {
        tracing::warn!("the call's service: {e}");
    }
}
