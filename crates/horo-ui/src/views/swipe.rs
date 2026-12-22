//! A phone's swipe back, from the left edge (or, on Android, either one, and
//! its Back button too): the screen on top follows the finger, then glides
//! the rest of the way once it's let go.

use std::time::{Duration, Instant};

use gpui::{BackGestureEvent, BackGesturePhase, Context, Window};

/// Where the swipe is: following the finger (how far the screen has been
/// pulled toward the right edge, 0 to 1), or, let go, gliding from where the
/// finger left it to off the screen (1) or back into place (0).
#[derive(Clone, Copy)]
pub enum Swipe {
    Following(f32),
    Settling { from: f32, to: f32, start: Instant, length: Duration },
}

/// Take one step of the gesture. `slot` is where the view keeps its swipe, and
/// `back` is what going back does, run once the screen is off the edge.
pub fn follow<V: 'static>(this: &mut V, event: &BackGestureEvent, slot: fn(&mut V) -> &mut Option<Swipe>, back: fn(&mut V, &mut Context<V>), cx: &mut Context<V>) {
    let committed = match event.phase {
        BackGesturePhase::Started | BackGesturePhase::Progressed => {
            *slot(this) = Some(Swipe::Following(event.progress.clamp(0., 1.)));
            cx.notify();
            return;
        }
        BackGesturePhase::Committed => true,
        BackGesturePhase::Cancelled => false,
    };
    let from = match slot(this) {
        Some(Swipe::Following(p)) => *p,
        _ => event.progress.clamp(0., 1.),
    };
    let to = if committed { 1. } else { 0. };
    let length = Duration::from_secs_f32((0.3 * (to - from).abs()).max(0.1));
    let start = Instant::now();
    *slot(this) = Some(Swipe::Settling { from, to, start, length });
    cx.notify();
    cx.spawn(async move |this, cx| {
        cx.background_executor().timer(length).await;
        this.update(cx, |this, cx| {
            // (Unless another swipe took over in the meantime.)
            if !matches!(slot(this), Some(Swipe::Settling { start: s, .. }) if *s == start) {
                return;
            }
            *slot(this) = None;
            if committed {
                back(this, cx);
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
}

/// How far across the screen is now, while a swipe is under way. Keeps the
/// window drawing while it glides.
pub fn progress(swipe: Option<Swipe>, window: &Window) -> Option<f32> {
    swipe.map(|swipe| match swipe {
        Swipe::Following(p) => p,
        Swipe::Settling { from, to, start, length } => {
            let t = (start.elapsed().as_secs_f32() / length.as_secs_f32()).min(1.);
            if t < 1. {
                window.request_animation_frame();
            }
            // Fast at first, easing into place, as iOS's own does.
            from + (to - from) * (1. - (1. - t).powi(3))
        }
    })
}

/// Something a finger pulls aside, a message or a picture: it follows the
/// finger, then glides to its place once it's let go.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Tug {
    by: (f32, f32),
    let_go: Option<Instant>,
}

impl Tug {
    const GLIDE: Duration = Duration::from_millis(200);

    /// A finger took hold of it.
    pub fn held() -> Tug {
        Tug::default()
    }

    /// Let go `by` this far from its place.
    pub fn gliding(by: (f32, f32)) -> Tug {
        Tug { by, let_go: Some(Instant::now()) }
    }

    /// How far a finger has it from its place; none once it's let go.
    pub fn pulled(&self) -> Option<(f32, f32)> {
        self.let_go.is_none().then_some(self.by)
    }

    pub fn pull(&mut self, x: f32, y: f32) {
        self.by.0 += x;
        self.by.1 += y;
    }

    /// How far from its place it is now.
    pub fn at(&self) -> (f32, f32) {
        let Some(let_go) = self.let_go else { return self.by };
        let t = (let_go.elapsed().as_secs_f32() / Self::GLIDE.as_secs_f32()).min(1.);
        let left = (1. - t).powi(3);
        (self.by.0 * left, self.by.1 * left)
    }

    /// Keep the window drawing until it's in its place.
    pub fn animate(&self, window: &Window) {
        if self.let_go.is_some_and(|let_go| let_go.elapsed() < Self::GLIDE) {
            window.request_animation_frame();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Tug;

    #[test]
    fn a_tug_follows_the_finger_until_let_go() {
        let mut tug = Tug::held();
        tug.pull(-30., 0.);
        tug.pull(-10., 2.);
        assert_eq!(tug.pulled(), Some((-40., 2.)));
        assert_eq!(tug.at(), (-40., 2.));
        let let_go = Tug::gliding(tug.at());
        assert_eq!(let_go.pulled(), None);
        std::thread::sleep(Tug::GLIDE);
        assert_eq!(let_go.at(), (0., 0.));
    }
}
