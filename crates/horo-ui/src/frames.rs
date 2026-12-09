//! Moving pictures in a call (cameras, shared screens, our own preview):
//! the window redraws when one of them has a new picture, not on every
//! display refresh. Before, any camera in the call redrew the whole window
//! at the display's rate (120 Hz on ProMotion) whether a picture had
//! changed or not.
//!
//! Each new picture pokes [`poke`] from whichever thread made it; one task
//! on the main thread turns pokes into a notify of [`Clock`], at most once
//! every [`MIN_GAP`], and the views that show video observe it.
//!
//! On macOS each remote picture is also made into the buffer gpui draws on
//! the thread that decoded it ([`prepare`]), so the main thread only hands
//! it to the GPU.

use std::time::Duration;

use gpui::{App, AppContext, Context, Entity, Global};

/// Pictures arrive at about 30 a second per camera; a few cameras out of
/// step shouldn't redraw the window more often than this.
const MIN_GAP: Duration = Duration::from_millis(16);

/// Pokes since the main thread last looked; a permit is kept while nobody
/// waits, so a burst of pokes is one wake.
static WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// A new picture somewhere: redraw the windows that show video.
pub fn poke() {
    WAKE.notify_one();
}

/// Notified once per batch of new pictures.
pub struct Clock;

struct Global_(Entity<Clock>);
impl Global for Global_ {}

/// Start turning pokes into redraws, and have the call hand its pictures
/// over ready to draw. Once per app.
pub fn init(cx: &mut App) {
    horo_rtc::call::set_picture_hook(horo_rtc::call::PictureHook { prepare, stored: poke });
    let clock = cx.new(|_| Clock);
    cx.set_global(Global_(clock.clone()));
    cx.spawn(async move |cx| {
        loop {
            WAKE.notified().await;
            clock.update(cx, |_, cx| cx.notify());
            cx.background_executor().timer(MIN_GAP).await;
        }
    })
    .detach();
}

/// Redraw `view` whenever there's a new picture and `shows_video` says it
/// shows one.
pub fn observe<V: 'static>(cx: &mut Context<V>, shows_video: impl Fn(&V, &App) -> bool + 'static) {
    let Some(clock) = cx.try_global::<Global_>().map(|g| g.0.clone()) else { return };
    cx.observe(&clock, move |view, _, cx| {
        if shows_video(view, cx) {
            cx.notify();
        }
    })
    .detach();
}

/// A picture made into a buffer gpui's `surface` draws, shared with the
/// main thread. A pixel buffer isn't written once it's handed over.
#[cfg(target_os = "macos")]
pub struct Surface(pub objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>);
// SAFETY: see above; CoreVideo buffers are reference counted atomically.
#[cfg(target_os = "macos")]
unsafe impl Send for Surface {}
#[cfg(target_os = "macos")]
unsafe impl Sync for Surface {}

#[cfg(target_os = "macos")]
fn prepare(_identity: &str, frame: &horo_rtc::video::Frame) -> Option<horo_rtc::call::Display> {
    let buffer = crate::video::pixel_buffer(frame)?;
    Some(std::sync::Arc::new(Surface(buffer)))
}

/// Elsewhere pictures become images on the main thread, as before.
#[cfg(not(target_os = "macos"))]
fn prepare(_identity: &str, _frame: &horo_rtc::video::Frame) -> Option<horo_rtc::call::Display> {
    None
}
