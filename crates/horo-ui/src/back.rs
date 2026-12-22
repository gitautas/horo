//! Android's Back (`lt.uwu.horo.Back`): the button, or a swipe from either
//! side of the screen. It closes whatever is open over the screens (a menu, a
//! picture, a dialog), or else pulls the screen itself away to the one
//! before, as iOS's swipe from the left edge does.

use std::sync::{Mutex, OnceLock};

use gpui::{App, BackGestureEvent, BackGesturePhase, Context, Entity, Pixels, PlatformInput, Point, Window, point, px};
use horo_rtc::android::{Class, with_java};
use jni::{
    EnvUnowned, jni_sig, jni_str,
    objects::JClass,
    sys::{jboolean, jfloat, jint},
};
use tokio::sync::mpsc;

use crate::views::shell::Shell;

static BACK: Class = Class::new(jni_str!("lt.uwu.horo.Back"));

/// Who hears from Java: the newest shell.
static HEARD: Mutex<Option<mpsc::UnboundedSender<Step>>> = Mutex::new(None);

/// Has a swipe back take the finger from whatever it was doing in the window,
/// and tells where it goes; or, with `None`, the swipe is over.
type TakeTouches = fn(Option<fn(f32)>);
static TAKE_TOUCHES: OnceLock<TakeTouches> = OnceLock::new();

/// gpui's Android platform, which gets the touches.
pub fn swipes_with(take: TakeTouches) {
    let _ = TAKE_TOUCHES.set(take);
}

/// A step of a Back.
enum Step {
    /// A swipe, from this place on the screen (in its pixels).
    Started { x: f32, y: f32, from_right: bool },
    /// Android says where the finger is now. From version 15 it doesn't know
    /// (it's always where it started), and the touches do.
    Told { x: f32 },
    Touched { x: f32 },
    /// Let go to go back, or the button.
    Committed,
    Cancelled,
}

/// Whether there's a shell to hear it.
fn tell(step: Step) -> bool {
    let heard = HEARD.lock().unwrap_or_else(|e| e.into_inner());
    heard.as_ref().is_some_and(|heard| heard.send(step).is_ok())
}

/// `Back.nativeStep`, on Android's UI thread.
#[unsafe(no_mangle)]
extern "system" fn Java_lt_uwu_horo_Back_nativeStep(_env: EnvUnowned, _class: JClass, phase: jint, x: jfloat, y: jfloat, from_right: jboolean) -> jboolean {
    let (step, swiping) = match phase {
        0 => (Step::Started { x, y, from_right }, true),
        1 => return tell(Step::Told { x }),
        2 => (Step::Committed, false),
        _ => (Step::Cancelled, false),
    };
    let heard = tell(step);
    if let Some(take) = TAKE_TOUCHES.get() {
        take((heard && swiping).then_some(|x| {
            tell(Step::Touched { x });
        }));
    }
    heard
}

/// Nothing to go back to: put the app in the background.
fn leave() {
    let left = with_java(|env, app| {
        let back = BACK.get(env, app)?;
        env.call_static_method(back, jni_str!("leave"), jni_sig!("()V"), &[])?.v()
    });
    if let Err(e) = left {
        tracing::warn!("back: {e}");
    }
}

/// Take Android's Backs from here on.
pub fn listen(window: &Window, cx: &mut Context<Shell>) {
    let (heard, mut steps) = mpsc::unbounded_channel();
    *HEARD.lock().unwrap_or_else(|e| e.into_inner()) = Some(heard);
    cx.spawn_in(window, async move |shell, cx| {
        let mut swipe = None;
        while let Some(step) = steps.recv().await {
            // Signed out: the login screen has nothing before it.
            let Some(shell) = shell.upgrade() else {
                if matches!(step, Step::Committed) {
                    leave();
                }
                break;
            };
            if cx.update(|window, cx| take(&shell, step, &mut swipe, window, cx)).is_err() {
                break;
            }
        }
    })
    .detach();
}

/// A swipe pulling a screen away.
struct Pull {
    start: Point<Pixels>,
    from_right: bool,
    /// How far, 0 to 1.
    progress: f32,
    /// The touches say where the finger is.
    touched: bool,
}

/// Outside any view's update: the screens hear of it as gpui's own event.
fn take(shell: &Entity<Shell>, step: Step, swipe: &mut Option<Pull>, window: &mut Window, cx: &mut App) {
    let scale = window.scale_factor();
    let screen = window.viewport_size();
    let send = |phase, pull: &Pull, window: &mut Window, cx: &mut App| {
        let event = BackGestureEvent { phase, start_position: pull.start, progress: pull.progress };
        window.dispatch_event(PlatformInput::BackGesture(event), cx).default_prevented
    };
    match step {
        Step::Started { x, y, from_right } => {
            // What's open over the screen closes once it's let go.
            *swipe = None;
            if shell.read(cx).topmost(cx).is_some() {
                return;
            }
            let start = point(px(x / scale).clamp(px(0.), screen.width - px(1.)), px(y / scale).clamp(px(0.), screen.height - px(1.)));
            let pull = Pull { start, from_right, progress: 0., touched: false };
            if send(BackGesturePhase::Started, &pull, window, cx) {
                *swipe = Some(pull);
            }
        }
        Step::Told { x } | Step::Touched { x } => {
            let Some(pull) = swipe else { return };
            pull.touched |= matches!(step, Step::Touched { .. });
            if pull.touched && matches!(step, Step::Told { .. }) {
                return;
            }
            pull.progress = pulled(f32::from(pull.start.x), x / scale, f32::from(screen.width), pull.from_right);
            send(BackGesturePhase::Progressed, pull, window, cx);
        }
        Step::Cancelled => {
            if let Some(pull) = swipe.take() {
                send(BackGesturePhase::Cancelled, &pull, window, cx);
            }
        }
        Step::Committed => {
            if let Some(pull) = swipe.take() {
                send(BackGesturePhase::Committed, &pull, window, cx);
            } else if let Some(close) = shell.read(cx).topmost(cx) {
                shell.update(cx, |shell, cx| close(shell, window, cx));
            } else {
                // The button: the screen goes as if it had been swiped.
                let pull = Pull { start: point(screen.width / 2., screen.height / 2.), from_right: false, progress: 0., touched: false };
                if send(BackGesturePhase::Started, &pull, window, cx) {
                    send(BackGesturePhase::Committed, &pull, window, cx);
                } else if !shell.update(cx, |shell, cx| shell.leave_screen(cx)) {
                    leave();
                }
            }
        }
    }
}

/// How far to have pulled the screen, 0 to 1. It stays under a finger from
/// the left; one from the right moves the other way, so the screen only
/// starts to go.
fn pulled(start: f32, x: f32, width: f32, from_right: bool) -> f32 {
    let moved = (x - start) / width.max(1.);
    if from_right { -moved.clamp(-1., 0.) * 0.15 } else { moved.clamp(0., 1.) }
}
