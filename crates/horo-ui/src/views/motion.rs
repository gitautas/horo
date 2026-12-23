//! The small movements: what opens fades in while it settles the last few
//! pixels into its place, quickly enough never to be waited for. Closing is
//! instant, so nothing lingers in the way of what's next.

use std::{
    collections::HashSet,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use gpui::{Animation, AnimationElement, AnimationExt, AnyElement, Div, ElementId, IntoElement, ParentElement, Pixels, SpringAnimation, SpringConfig, SpringPlayback, Styled, Window, div};
use horo_core::dto::{TimelineItemDto, TimelineRowKind};

use crate::theme::zpx;

/// How long something takes to come in.
const LENGTH: Duration = Duration::from_millis(140);
/// How far from its place it starts.
const DISTANCE: f32 = 6.;

/// Whether the system asks for less motion: things still fade, but stay put.
/// (Not gpui's own switch for it, which would also freeze every GIF.)
static STILL: AtomicBool = AtomicBool::new(false);

/// Ask the system again: at startup, and whenever the window comes forward,
/// as its settings may have been open in between.
pub fn refresh() {
    STILL.store(asks_for_less_motion(), Ordering::Relaxed);
}

#[cfg(target_os = "macos")]
fn asks_for_less_motion() -> bool {
    use objc2::{class, msg_send, rc::Retained, runtime::AnyObject};
    // SAFETY: AppKit's own accessors, with the types they're declared with.
    unsafe {
        let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        msg_send![&*workspace, accessibilityDisplayShouldReduceMotion]
    }
}

#[cfg(target_os = "ios")]
fn asks_for_less_motion() -> bool {
    #[link(name = "UIKit", kind = "framework")]
    unsafe extern "C" {
        fn UIAccessibilityIsReduceMotionEnabled() -> objc2::runtime::Bool;
    }
    // SAFETY: takes nothing, returns a BOOL.
    unsafe { UIAccessibilityIsReduceMotionEnabled() }.as_bool()
}

#[cfg(not(apple))]
fn asks_for_less_motion() -> bool {
    false
}

fn still() -> bool {
    STILL.load(Ordering::Relaxed)
}

/// Fast at first, easing into place.
fn ease(t: f32) -> f32 {
    1. - (1. - t).powi(3)
}

/// Fade `element` in the first time it's drawn, `moved` by what's left of
/// `from` on the way. `id` is its own: a new one plays it again.
pub fn enter<E: Styled + IntoElement + 'static>(id: impl Into<ElementId>, element: E, from: f32, moved: impl Fn(E, Pixels) -> E + 'static) -> AnimationElement<E> {
    let from = if still() { 0. } else { from };
    element.with_animation(id, Animation::new(LENGTH).with_easing(ease), move |element, t| moved(element.opacity(t), zpx(from * (1. - t))))
}

/// Fade in where it is.
pub fn fade<E: Styled + IntoElement + 'static>(id: impl Into<ElementId>, element: E) -> AnimationElement<E> {
    enter(id, element, 0., |element, _| element)
}

/// Fade in, coming up from just below. For what's laid out in place: this
/// makes it `relative`.
pub fn rise<E: Styled + IntoElement + 'static>(id: impl Into<ElementId>, element: E) -> AnimationElement<E> {
    enter(id, element, DISTANCE, |element, by| element.relative().top(by))
}

/// Fade in, coming down from just above; otherwise as [`rise`].
pub fn drop<E: Styled + IntoElement + 'static>(id: impl Into<ElementId>, element: E) -> AnimationElement<E> {
    enter(id, element, -DISTANCE, |element, by| element.relative().top(by))
}

/// [`rise`] for what's `absolute` and held by its bottom edge, `margin` from it.
pub fn rise_absolute<E: Styled + IntoElement + 'static>(id: impl Into<ElementId>, element: E, margin: Pixels) -> AnimationElement<E> {
    enter(id, element, DISTANCE, move |element, by| element.mb(margin - by))
}

/// [`drop`] for what's `absolute` and held by its top edge.
pub fn drop_absolute<E: Styled + IntoElement + 'static>(id: impl Into<ElementId>, element: E) -> AnimationElement<E> {
    enter(id, element, -DISTANCE, |element, by| element.mt(by))
}

/// "loading…" and the like: nothing at first, so what loads at once never
/// flashes it.
pub fn after_a_moment<E: Styled + IntoElement + 'static>(id: impl Into<ElementId>, element: E) -> AnimationElement<E> {
    element.with_animation(id, Animation::new(Duration::from_millis(400)), |element, t| element.opacity((t * 2. - 1.).max(0.)))
}

/// Keep `element` as tall as `height`, gliding there when it changes. The
/// first time it's drawn it's simply that tall.
pub fn glide_height(id: impl Into<ElementId>, element: Div, height: f32) -> AnyElement {
    // Critically damped: it arrives without overshooting.
    let spring = SpringConfig::new(700., 53., 1.);
    let playback = if still() { SpringPlayback::Completed } else { SpringPlayback::Running };
    element
        .with_spring(id, SpringAnimation::new(spring).to(height).with_epsilon(0.2).playback(playback), |element, height: f32| element.h(zpx(height.max(0.))))
        .into_any_element()
}

/// Messages that just came in, each easing into its place. By hand rather
/// than with [`rise`]: a list draws a row anew whenever it scrolls into view,
/// which would play it again.
#[derive(Default)]
pub struct Arrivals(Vec<(String, Instant)>);

impl Arrivals {
    /// More than this at once is catching up, not a conversation.
    const MOST: usize = 4;
    /// How far back to look for a row that was already there.
    const TAIL: usize = 32;

    /// The newest rows, before an update.
    pub fn tail(items: &[TimelineItemDto]) -> HashSet<String> {
        items.iter().rev().take(Self::TAIL).map(|i| i.id.clone()).collect()
    }

    /// The messages an update added below what was there (`before`, from
    /// [`Arrivals::tail`]). None for older ones loading in above, or for one
    /// of ours whose place the sent copy took.
    fn added(before: &HashSet<String>, items: &[TimelineItemDto]) -> Vec<String> {
        let new: Vec<String> = items
            .iter()
            .rev()
            .take_while(|i| i.kind != TimelineRowKind::Event || !before.contains(&i.id))
            .filter(|i| i.kind == TimelineRowKind::Event)
            .map(|i| i.id.clone())
            .take(Self::MOST + 1)
            .collect();
        if new.len() > Self::MOST { Vec::new() } else { new }
    }

    pub fn note(&mut self, before: &HashSet<String>, items: &[TimelineItemDto]) {
        let now = Instant::now();
        self.0.extend(Self::added(before, items).into_iter().map(|id| (id, now)));
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Forget those in place, and keep the window drawing until the rest are.
    pub fn animate(&mut self, window: &Window) {
        self.0.retain(|(_, since)| since.elapsed() < LENGTH);
        if !self.0.is_empty() {
            window.request_animation_frame();
        }
    }

    /// `row` as far into its place as it is by now.
    pub fn place(&self, id: &str, row: AnyElement) -> AnyElement {
        let Some((_, since)) = self.0.iter().find(|(i, _)| i == id) else { return row };
        let t = ease((since.elapsed().as_secs_f32() / LENGTH.as_secs_f32()).min(1.));
        let from = if still() { 0. } else { DISTANCE };
        div().relative().w_full().top(zpx(from * (1. - t))).opacity(t).child(row).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, kind: TimelineRowKind) -> TimelineItemDto {
        TimelineItemDto { id: id.into(), kind, timestamp: None, event: None }
    }

    fn messages(ids: &[&str]) -> Vec<TimelineItemDto> {
        ids.iter().map(|id| row(id, TimelineRowKind::Event)).collect()
    }

    #[test]
    fn only_messages_added_at_the_end_arrive() {
        let before = Arrivals::tail(&messages(&["a", "b"]));
        assert!(Arrivals::added(&before, &messages(&["a", "b"])).is_empty());
        assert_eq!(Arrivals::added(&before, &messages(&["a", "b", "c"])), ["c"]);
        // Older ones loading in above.
        assert!(Arrivals::added(&before, &messages(&["y", "z", "a", "b"])).is_empty());
        // Ours, taken out and put back as sent.
        assert!(Arrivals::added(&before, &messages(&["b", "a"])).is_empty());
    }

    #[test]
    fn a_new_day_or_marker_between_does_not_hide_an_arrival() {
        let before = Arrivals::tail(&messages(&["a"]));
        let mut items = messages(&["a"]);
        items.push(row("day", TimelineRowKind::DateDivider));
        items.extend(messages(&["b"]));
        items.push(row("read", TimelineRowKind::ReadMarker));
        items.extend(messages(&["c"]));
        assert_eq!(Arrivals::added(&before, &items), ["c", "b"]);
    }

    #[test]
    fn catching_up_just_appears() {
        let before = Arrivals::tail(&messages(&["a"]));
        assert_eq!(Arrivals::added(&before, &messages(&["a", "b", "c", "d", "e"])).len(), 4);
        assert!(Arrivals::added(&before, &messages(&["a", "b", "c", "d", "e", "f"])).is_empty());
        // A gap in the sync: none of what was there is left.
        assert!(Arrivals::added(&before, &messages(&["1", "2", "3", "4", "5", "6"])).is_empty());
    }
}
