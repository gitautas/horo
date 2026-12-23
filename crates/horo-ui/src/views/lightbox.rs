//! A picture full-size over the window: the thumbnail at once, the
//! original when it arrives. Clicking the backdrop closes it; clicking the
//! picture zooms in around the cursor (Signal-style), dragging pans while
//! zoomed, clicking again (without dragging) zooms back out, and scrolling
//! smoothly adjusts zoom. "copy" (or ⌘C) puts the picture on the clipboard.
//! Fingers pull it sideways to the next one, up or down to close it, and
//! pinch to zoom.

use std::sync::Arc;

use gpui::{
    AnyElement, App, AppContext, ClipboardItem, DispatchPhase, HitboxBehavior, Image, ImageFormat, CursorStyle, Entity, Hsla, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, PinchEvent, Pixels, Point, ScrollDelta, ScrollEvent, ScrollSource, StatefulInteractiveElement, Styled, StyledImage, TouchDragEvent, TouchPhase, Window, canvas, div, img, point, prelude::FluentBuilder, px,
};
use gpui_component::{h_flex, v_flex};

use crate::{
    media::Media,
    store::{Lightbox, LightboxItem, PanDrag, Store},
    theme::Palette,
    views::{content, swipe::Tug},
};

/// Clear space around the picture.
const MARGIN: f32 = 32.;
/// Extra horizontal clearance when prev/next gallery arrows are shown.
const GALLERY_MARGIN_X: f32 = 80.;
/// Room under it for its name.
const CAPTION: f32 = 40.;
/// Maximum zoom factor.
const MAX_ZOOM: f32 = 5.0;
/// Pointer movement (logical px) that turns a click into a pan drag.
const DRAG_THRESHOLD: f32 = 4.0;
/// How far a finger pulls the picture for letting go to show the next one…
const PULL_ASIDE: f32 = 48.;
/// …or to close it.
const PULL_AWAY: f32 = 90.;

/// `natural` scaled down (never up) to fit in `room`.
pub fn fit_within(natural: (f32, f32), room: (f32, f32)) -> (f32, f32) {
    let (w, h) = natural;
    if w <= 0. || h <= 0. {
        return room;
    }
    let scale = (room.0 / w).min(room.1 / h).min(1.);
    (w * scale, h * scale)
}

/// Target zoom factor on a single click: matches natural pixel density for
/// large photos, clamped to a comfortable `[2.2, 3.5]` range.
pub fn click_zoom_target(natural: (f32, f32), fitted: (f32, f32)) -> f32 {
    if fitted.0 <= 0. || fitted.1 <= 0. {
        return 2.5;
    }
    (natural.0 / fitted.0).max(natural.1 / fitted.1).clamp(2.2, 3.5)
}

/// Clamp `pan` so a zoomed picture of size `zoomed` stays within `viewport`
/// without exposing empty margin past its edges.
pub fn clamp_pan(pan: (f32, f32), zoomed: (f32, f32), viewport: (f32, f32)) -> (f32, f32) {
    let max_x = ((zoomed.0 - viewport.0) / 2.0).max(0.0);
    let max_y = ((zoomed.1 - viewport.1) / 2.0).max(0.0);
    (pan.0.clamp(-max_x, max_x), pan.1.clamp(-max_y, max_y))
}

/// Pan offset that keeps the point under `cursor` anchored when zooming from
/// `old_zoom` to `new_zoom`.
fn zoom_pan(pan: (f32, f32), old_zoom: f32, new_zoom: f32, cursor: (f32, f32), center: (f32, f32), fitted: (f32, f32), viewport: (f32, f32)) -> (f32, f32) {
    if new_zoom <= 1.01 {
        return (0.0, 0.0);
    }
    let ratio = new_zoom / old_zoom.max(0.001);
    let dx = cursor.0 - center.0;
    let dy = cursor.1 - center.1;
    let next = (dx - (dx - pan.0) * ratio, dy - (dy - pan.1) * ratio);
    clamp_pan(next, (fitted.0 * new_zoom, fitted.1 * new_zoom), viewport)
}

/// The picture the lightbox is showing: the original once it has arrived,
/// the thumbnail until then.
pub fn shown_image(store: &Entity<Store>, cx: &mut App) -> Option<Arc<Image>> {
    let shown = store.read(cx).lightbox.as_ref()?.current()?.clone();
    image_of(&shown, cx)
}

fn image_of(item: &LightboxItem, cx: &mut App) -> Option<Arc<Image>> {
    item.mxc
        .as_deref()
        .and_then(|mxc| Media::image(mxc, None, cx))
        .or_else(|| item.thumbnail.as_deref().and_then(|mxc| Media::image(mxc, Some((800, 800)), cx)))
}

/// The original's size as the event gives it, so a thumbnail standing in is
/// drawn the size the original will be; the file's own header when the event
/// doesn't say.
fn natural_size(item: &LightboxItem, image: &Image) -> Option<(f32, f32)> {
    item.width
        .zip(item.height)
        .map(|(w, h)| (w as f32, h as f32))
        .or_else(|| imagesize::blob_size(image.bytes()).ok().map(|s| (s.width as f32, s.height as f32)))
}

fn xy(at: Point<Pixels>) -> (f32, f32) {
    (f32::from(at.x), f32::from(at.y))
}

/// Where letting go of a picture leads.
#[derive(Debug, PartialEq)]
enum Leads {
    Back,
    Step(isize),
    Away,
}

fn leads(pulled: (f32, f32), can_prev: bool, can_next: bool) -> Leads {
    let (x, y) = pulled;
    if y.abs() > x.abs() {
        return if y.abs() >= PULL_AWAY { Leads::Away } else { Leads::Back };
    }
    match x {
        x if x <= -PULL_ASIDE && can_next => Leads::Step(1),
        x if x >= PULL_ASIDE && can_prev => Leads::Step(-1),
        _ => Leads::Back,
    }
}

/// A finger pulling the picture, one step; whether that closes it.
fn pull(lb: &mut Lightbox, phase: TouchPhase, moved: (f32, f32), viewport: (f32, f32)) -> bool {
    if phase == TouchPhase::Started {
        lb.tug = Some(Tug::held());
    }
    let (can_prev, can_next) = (lb.can_prev(), lb.can_next());
    // (What's still coming once it's let go is the scroll's momentum.)
    let Some(tug) = &mut lb.tug else { return false };
    let Some((x, _)) = tug.pulled() else { return false };
    // Nothing on that side: it only gives a little.
    let to = x + moved.0;
    let stuck = (to < 0. && !can_next) || (to > 0. && !can_prev);
    tug.pull(if stuck { moved.0 * 0.3 } else { moved.0 }, moved.1);
    let at = tug.at();
    match phase {
        TouchPhase::Started | TouchPhase::Moved => return false,
        TouchPhase::Ended => match leads(at, can_prev, can_next) {
            Leads::Away => return true,
            Leads::Step(by) => {
                lb.step(by);
                // The next one comes in from its own side, where it was.
                lb.tug = Some(Tug::gliding((at.0 + by as f32 * viewport.0, 0.)));
            }
            Leads::Back => *tug = Tug::gliding(at),
        },
        TouchPhase::Cancelled => *tug = Tug::gliding(at),
    }
    false
}

/// Two fingers on the picture, one step: it stays under them as they spread
/// and move.
fn pinch(lb: &mut Lightbox, phase: TouchPhase, at: (f32, f32), delta: f32, fitted: (f32, f32), viewport: (f32, f32)) {
    match phase {
        TouchPhase::Started => {
            lb.tug = None;
            lb.drag = None;
            lb.pinch = Some(at);
        }
        TouchPhase::Moved => {
            let was = lb.pinch.replace(at).unwrap_or(at);
            let next = (lb.zoom * (1. + delta)).clamp(1., MAX_ZOOM);
            let pan = (lb.pan.0 + at.0 - was.0, lb.pan.1 + at.1 - was.1);
            let center = (viewport.0 / 2., viewport.1 / 2.);
            lb.pan = zoom_pan(pan, lb.zoom, next, at, center, fitted, viewport);
            lb.zoom = next;
        }
        TouchPhase::Ended | TouchPhase::Cancelled => {
            lb.pinch = None;
            if lb.zoom <= 1.02 {
                lb.reset_zoom();
            }
        }
    }
}

/// Pan from where the drag started to `at`.
fn drag_to(lb: &mut Lightbox, at: (f32, f32), fitted: (f32, f32), viewport: (f32, f32)) {
    if let Some(PanDrag { start_mouse, start_pan, moved }) = &mut lb.drag {
        let (dx, dy) = (at.0 - start_mouse.0, at.1 - start_mouse.1);
        if *moved || dx.hypot(dy) >= DRAG_THRESHOLD {
            *moved = true;
            let zoomed = (fitted.0 * lb.zoom, fitted.1 * lb.zoom);
            lb.pan = clamp_pan((start_pan.0 + dx, start_pan.1 + dy), zoomed, viewport);
        }
    }
}

/// The drag is over: a click while zoomed (it never moved) zooms back out.
fn drop_drag(lb: &mut Lightbox) {
    if lb.drag.take().is_some_and(|drag| !drag.moved) {
        lb.reset_zoom();
    }
}

/// A finger on a zoomed picture, taken from the start: as a scroll it would
/// only go straight across or straight down.
fn finger_pan(store: &Entity<Store>, fitted: (f32, f32), viewport: (f32, f32)) -> impl IntoElement {
    let store = store.clone();
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            window.on_mouse_event(move |ev: &TouchDragEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                if ev.phase == TouchPhase::Started {
                    if !hitbox.is_hovered(window) {
                        return;
                    }
                    window.prevent_default();
                }
                let at = xy(ev.position);
                store.update(cx, |s, cx| {
                    s.update_lightbox(
                        |lb| match ev.phase {
                            TouchPhase::Started => lb.drag = Some(PanDrag { start_mouse: at, start_pan: lb.pan, moved: false }),
                            TouchPhase::Moved => drag_to(lb, at, fitted, viewport),
                            TouchPhase::Ended => drop_drag(lb),
                            TouchPhase::Cancelled => lb.drag = None,
                        },
                        cx,
                    )
                });
                cx.stop_propagation();
            });
        },
    )
    .absolute()
    .inset_0()
}

/// Takes the rest of the scroll that pulled the picture away, until it stops
/// or a finger is on the screen again.
fn catch_fling(store: &Entity<Store>) -> AnyElement {
    let store = store.clone();
    div()
        .absolute()
        .inset_0()
        .on_scroll(move |ev: &ScrollEvent, _, cx| {
            if ev.touch_phase != TouchPhase::Started {
                cx.stop_propagation();
            }
            if ev.touch_phase != TouchPhase::Moved {
                store.update(cx, |s, cx| {
                    s.flung = false;
                    cx.notify();
                });
            }
        })
        .into_any_element()
}

/// `bytes` re-encoded as PNG: the one picture type every app pastes
/// (on macOS most ignore JPEG or WebP on the pasteboard). A GIF gives its
/// first frame. `None` when it is PNG already or won't decode.
pub fn clipboard_png(format: ImageFormat, bytes: &[u8]) -> Option<Vec<u8>> {
    let format = match format {
        ImageFormat::Jpeg => image::ImageFormat::Jpeg,
        ImageFormat::Webp => image::ImageFormat::WebP,
        ImageFormat::Gif => image::ImageFormat::Gif,
        _ => return None,
    };
    let decoded = image::load_from_memory_with_format(bytes, format).ok()?;
    let mut png = Vec::new();
    decoded.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
    Some(png)
}

/// Puts the lightbox's picture on the clipboard, re-encoding off the main
/// thread (a big photo takes a moment), and says so.
pub fn copy_image(store: &Entity<Store>, cx: &mut App) {
    let Some(image) = shown_image(store, cx) else { return };
    let store = store.clone();
    let png = cx.background_spawn({
        let image = image.clone();
        async move { clipboard_png(image.format, image.bytes()) }
    });
    cx.spawn(async move |cx| {
        let copied = match png.await {
            Some(png) => Image::from_bytes(ImageFormat::Png, png),
            None => (*image).clone(),
        };
        cx.update(|cx| {
            cx.write_to_clipboard(ClipboardItem { entries: vec![gpui::ClipboardEntry::Image(copied)] });
            store.update(cx, |s, cx| s.show_banner(crate::store::Tone::Info, "picture copied", cx));
        });
    })
    .detach();
}

pub fn lightbox(store: &Entity<Store>, palette: &Palette, window: &Window, cx: &mut App) -> Option<AnyElement> {
    let Some(gallery) = store.read(cx).lightbox.clone() else {
        return store.read(cx).flung.then(|| catch_fling(store));
    };
    let shown = gallery.current()?.clone();
    let has_gallery = gallery.items.len() > 1;
    let image = shown_image(store, cx);
    let can_copy = image.is_some();
    // What it covers: a phone keeps the app clear of the status bar.
    let (viewport, safe) = (window.viewport_size(), window.insets().safe_area);
    let origin = xy(point(safe.left, safe.top));
    let vp = (f32::from(viewport.width - safe.left - safe.right), f32::from(viewport.height - safe.top - safe.bottom));
    let inside = move |at: Point<Pixels>| (f32::from(at.x) - origin.0, f32::from(at.y) - origin.1);
    // The picture's middle: a phone has the caption at the bottom, not under
    // the picture.
    let center = (vp.0 / 2., if cfg!(desktop) { (vp.1 - CAPTION) / 2. } else { vp.1 / 2. });
    let margin_x = match has_gallery {
        // A phone's pictures are as wide as the screen; swiping does what
        // the arrows do.
        _ if cfg!(not(desktop)) => 0.,
        true => GALLERY_MARGIN_X,
        false => MARGIN,
    };
    let room = ((vp.0 - 2. * margin_x).max(64.), (vp.1 - 2. * MARGIN - CAPTION).max(64.));
    let zoom = gallery.zoom;
    let zoomed = zoom > 1.01;
    let dragging = gallery.drag.is_some();
    let tugged = gallery.tug.filter(|_| !zoomed).map_or((0., 0.), |tug| {
        tug.animate(window);
        tug.at()
    });

    let mut fitted_size: Option<((f32, f32), (f32, f32))> = None;

    let picture = match image {
        Some(image) => {
            let natural = natural_size(&shown, &image).unwrap_or(room);
            let fitted = fit_within(natural, room);
            fitted_size = Some((natural, fitted));
            let (zw, zh) = (fitted.0 * zoom, fitted.1 * zoom);
            let pan = if zoomed { clamp_pan(gallery.pan, (zw, zh), vp) } else { (0.0, 0.0) };

            let cursor = if !zoomed {
                CursorStyle::PointingHand
            } else if dragging {
                CursorStyle::ClosedHand
            } else {
                CursorStyle::OpenHand
            };

            let s_down = store.clone();
            let s_click = store.clone();
            let el = div()
                .id("lightbox-picture")
                .cursor(cursor)
                .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    let pos = (f32::from(ev.position.x), f32::from(ev.position.y));
                    s_down.update(cx, |s, cx| {
                        s.update_lightbox(
                            |lb| {
                                if lb.zoom > 1.01 {
                                    lb.drag = Some(crate::store::PanDrag { start_mouse: pos, start_pan: lb.pan, moved: false });
                                }
                            },
                            cx,
                        );
                    });
                })
                .on_click(move |ev, _, cx| {
                    cx.stop_propagation();
                    let pos = inside(ev.position());
                    s_click.update(cx, |s, cx| {
                        s.update_lightbox(
                            |lb| {
                                if lb.zoom <= 1.01 {
                                    let target = click_zoom_target(natural, fitted);
                                    lb.pan = zoom_pan((0.0, 0.0), 1.0, target, pos, center, fitted, vp);
                                    lb.zoom = target;
                                    lb.drag = None;
                                }
                            },
                            cx,
                        );
                    });
                })
                .child(img(image).w(px(zw)).h(px(zh)).object_fit(gpui::ObjectFit::Contain));

            if zoomed {
                let left = (vp.0 - zw) / 2.0 + pan.0;
                let top = (vp.1 - zh) / 2.0 + pan.1;
                div()
                    .id("lightbox-zoom-stage")
                    .absolute()
                    .inset_0()
                    .overflow_hidden()
                    .child(el.absolute().left(px(left)).top(px(top)))
                    .into_any_element()
            } else {
                el.relative().left(px(tugged.0)).top(px(tugged.1)).into_any_element()
            }
        }
        None => div().relative().left(px(tugged.0)).top(px(tugged.1)).text_color(palette.text_tertiary).child("loading…").into_any_element(),
    };

    // The one beside it, while they move: a screen away.
    let beside = match tugged.0 {
        x if x < 0. => gallery.index.checked_add(1).map(|ix| (ix, x + vp.0)),
        x if x > 0. => gallery.index.checked_sub(1).map(|ix| (ix, x - vp.0)),
        _ => None,
    }
    .and_then(|(ix, x)| {
        let item = gallery.items.get(ix)?;
        let image = image_of(item, cx)?;
        let (w, h) = fit_within(natural_size(item, &image).unwrap_or(room), room);
        let (left, top) = (center.0 - w / 2. + x, center.1 - h / 2.);
        Some(div().absolute().left(px(left)).top(px(top)).child(img(image).w(px(w)).h(px(h)).object_fit(gpui::ObjectFit::Contain)))
    });

    let (close_backdrop, close_btn, reset_zoom_btn) = (store.clone(), store.clone(), store.clone());
    let zoom_badge = zoomed.then(|| {
        let pct = (zoom * 100.0).round() as u32;
        div()
            .id("lightbox-zoom-reset")
            .h(px(34.))
            .px(px(12.))
            .rounded_full()
            .bg(palette.raised)
            .border_1()
            .border_color(palette.border)
            .hover(|d| d.bg(palette.card))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .font_family(palette.mono_font.clone())
            .text_xs()
            .text_color(palette.text_secondary)
            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("reset zoom").build(window, cx))
            .child(format!("{pct}%"))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                reset_zoom_btn.update(cx, |s, cx| s.update_lightbox(crate::store::Lightbox::reset_zoom, cx));
            })
    });
    let save_target = shown.mxc.clone().or_else(|| shown.thumbnail.clone());
    let save_button = save_target.map(|mxc| {
        let (name, store) = (shown.name.clone(), store.clone());
        div()
            .id("lightbox-save")
            .h(px(34.))
            .px(px(14.))
            .rounded_full()
            .bg(palette.raised)
            .border_1()
            .border_color(palette.border)
            .hover(|d| d.bg(palette.card))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_xs()
            .text_color(palette.text_secondary)
            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("save this picture").build(window, cx))
            .child("save")
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                content::save_media(mxc.clone(), name.clone(), Some(store.clone()), cx);
            })
    });
    let copy_button = can_copy.then(|| {
        let store = store.clone();
        div()
            .id("lightbox-copy")
            .h(px(34.))
            .px(px(14.))
            .rounded_full()
            .bg(palette.raised)
            .border_1()
            .border_color(palette.border)
            .hover(|d| d.bg(palette.card))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_xs()
            .text_color(palette.text_secondary)
            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("copy this picture (⌘C)").build(window, cx))
            .child("copy")
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                copy_image(&store, cx);
            })
    });
    let close_button = div()
        .id("lightbox-close")
        .size(px(34.))
        .rounded_full()
        .bg(palette.raised)
        .border_1()
        .border_color(palette.border)
        .hover(|d| d.bg(palette.card))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_sm()
        .text_color(palette.text_secondary)
        .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("close (esc)").build(window, cx))
        .child("✕")
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            close_btn.update(cx, |s, cx| s.close_lightbox(cx));
        });

    let arrow_top = ((vp.1 - 44.) / 2.).max(64.);
    let arrows = has_gallery && cfg!(desktop);
    let prev_button = arrows.then(|| {
        let enabled = gallery.can_prev();
        let prev_store = store.clone();
        div()
            .id("lightbox-prev")
            .absolute()
            .left(px(18.))
            .top(px(arrow_top))
            .size(px(44.))
            .rounded_full()
            .bg(palette.raised)
            .border_1()
            .border_color(palette.border)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(22.))
            .text_color(if enabled { palette.text } else { palette.text_tertiary })
            .when(enabled, |d| {
                d.cursor_pointer()
                    .hover(|d| d.bg(palette.card).border_color(palette.accent))
                    .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("previous media (←)").build(window, cx))
            })
            .when(!enabled, |d| d.opacity(0.3).cursor_default())
            .child("‹")
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                if enabled {
                    prev_store.update(cx, |s, cx| s.step_lightbox(-1, cx));
                }
            })
    });
    let next_button = arrows.then(|| {
        let enabled = gallery.can_next();
        let next_store = store.clone();
        div()
            .id("lightbox-next")
            .absolute()
            .right(px(18.))
            .top(px(arrow_top))
            .size(px(44.))
            .rounded_full()
            .bg(palette.raised)
            .border_1()
            .border_color(palette.border)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(22.))
            .text_color(if enabled { palette.text } else { palette.text_tertiary })
            .when(enabled, |d| {
                d.cursor_pointer()
                    .hover(|d| d.bg(palette.card).border_color(palette.accent))
                    .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("next media (→)").build(window, cx))
            })
            .when(!enabled, |d| d.opacity(0.3).cursor_default())
            .child("›")
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                if enabled {
                    next_store.update(cx, |s, cx| s.step_lightbox(1, cx));
                }
            })
    });

    let caption = h_flex()
        .id("lightbox-caption")
        .cursor_default()
        .on_click(|_, _, cx| cx.stop_propagation())
        .flex_none()
        .items_center()
        .gap(px(10.))
        .child(
            div()
                .max_w(px(520.))
                .truncate()
                .text_sm()
                .text_color(palette.text_secondary)
                .child(shown.name),
        )
        .when(has_gallery, |row| {
            row.child(
                div()
                    .px(px(8.))
                    .py(px(2.))
                    .rounded_full()
                    .bg(palette.raised)
                    .border_1()
                    .border_color(palette.border_subtle)
                    .text_xs()
                    .text_color(palette.text_tertiary)
                    .child(format!("{} / {}", gallery.index + 1, gallery.items.len())),
            )
        });

    let (s_move, s_up, s_wheel, s_pinch) = (store.clone(), store.clone(), store.clone(), store.clone());
    let fitted = fitted_size.map(|(_, fitted)| fitted);
    // Pulled up or down, it lets the app show through again.
    let veil = 0.92 * (1. - tugged.1.abs() / vp.1.max(1.) * 1.5).max(0.3);

    Some(
        v_flex()
            .id("lightbox")
            .occlude()
            .absolute()
            .inset_0()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .bg(Hsla { a: veil, ..palette.app })
            .cursor_pointer()
            .on_click(move |_, _, cx| close_backdrop.update(cx, |s, cx| s.close_lightbox(cx)))
            .on_mouse_move(move |ev: &MouseMoveEvent, _, cx| {
                let Some(fitted) = fitted else { return };
                if s_move.read(cx).lightbox.as_ref().is_none_or(|lb| lb.drag.is_none()) {
                    return;
                }
                s_move.update(cx, |s, cx| s.update_lightbox(|lb| drag_to(lb, xy(ev.position), fitted, vp), cx));
            })
            .on_mouse_up(MouseButton::Left, move |_ev: &MouseUpEvent, _, cx| {
                if s_up.read(cx).lightbox.as_ref().is_none_or(|lb| lb.drag.is_none()) {
                    return;
                }
                cx.stop_propagation();
                s_up.update(cx, |s, cx| s.update_lightbox(drop_drag, cx));
            })
            .on_pinch(move |ev: &PinchEvent, window, cx| {
                let Some(fitted) = fitted else { return };
                window.prevent_default();
                cx.stop_propagation();
                s_pinch.update(cx, |s, cx| s.update_lightbox(|lb| pinch(lb, ev.phase, inside(ev.position), ev.delta, fitted, vp), cx));
            })
            .on_scroll(move |ev: &ScrollEvent, _, cx| {
                cx.stop_propagation();
                if let (ScrollSource::Touch, ScrollDelta::Pixels(moved)) = (ev.source, ev.delta) {
                    s_wheel.update(cx, |s, cx| {
                        let mut away = false;
                        s.update_lightbox(|lb| away = pull(lb, ev.touch_phase, xy(moved), vp), cx);
                        if away {
                            s.flung = true;
                            s.close_lightbox(cx);
                        }
                    });
                    return;
                }
                let Some(fitted) = fitted else { return };
                let dy = match ev.delta {
                    ScrollDelta::Pixels(p) => f32::from(p.y),
                    ScrollDelta::Lines(l) => l.y * 24.0,
                };
                if dy.abs() < 0.01 {
                    return;
                }
                let cursor = (f32::from(ev.position.x), f32::from(ev.position.y));
                s_wheel.update(cx, |s, cx| {
                    s.update_lightbox(
                        |lb| {
                            let old = lb.zoom;
                            let factor = (1.0 + dy * 0.004).clamp(0.7, 1.4);
                            let next = (old * factor).clamp(1.0, MAX_ZOOM);
                            if next <= 1.02 {
                                lb.reset_zoom();
                            } else {
                                let center = if old <= 1.01 { (vp.0 / 2.0, (vp.1 - CAPTION) / 2.0) } else { (vp.0 / 2.0, vp.1 / 2.0) };
                                lb.pan = zoom_pan(lb.pan, old, next, cursor, center, fitted, vp);
                                lb.zoom = next;
                            }
                        },
                        cx,
                    );
                });
            })
            .children(beside)
            .child(picture)
            .children(fitted.filter(|_| zoomed).map(|fitted| finger_pan(store, fitted, vp)))
            .when(!zoomed, |root| {
                if cfg!(desktop) {
                    return root.child(caption);
                }
                root.child(h_flex().absolute().bottom(px(18.)).left_0().right_0().justify_center().child(caption))
            })
            .child(
                h_flex()
                    // Over the picture, a zoomed one too.
                    .occlude()
                    .absolute()
                    .top(px(18.))
                    .right(px(18.))
                    .gap(px(8.))
                    .children(zoom_badge)
                    .children(copy_button)
                    .children(save_button)
                    .child(close_button),
            )
            .children(prev_button)
            .children(next_button)
            .map(|root| super::motion::fade("lightbox-in", root))
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_fit_without_growing() {
        // A tall photo in a wide window: as tall as the room, narrow.
        assert_eq!(fit_within((3072., 4096.), (1116., 676.)), (507., 676.));
        // A small one stays its size.
        assert_eq!(fit_within((200., 100.), (1116., 676.)), (200., 100.));
        // A wide one: as wide as the room.
        assert_eq!(fit_within((4000., 1000.), (1000., 700.)), (1000., 250.));
        assert_eq!(fit_within((0., 0.), (10., 20.)), (10., 20.));
    }

    #[test]
    fn gallery_steps_within_bounds_and_resets_zoom() {
        use crate::store::{Lightbox, LightboxItem};
        let item = |name: &str| LightboxItem { mxc: None, thumbnail: None, width: None, height: None, name: name.to_owned() };
        let mut lb = Lightbox::new(vec![item("a"), item("b"), item("c")], 1);
        lb.zoom = 2.5;
        lb.pan = (40.0, -20.0);
        assert!(lb.can_prev() && lb.can_next());
        assert!(lb.step(-1));
        assert_eq!(lb.index, 0);
        assert_eq!(lb.zoom, 1.0);
        assert_eq!(lb.pan, (0.0, 0.0));
        assert!(!lb.can_prev() && !lb.step(-1));
        assert!(lb.step(1));
        assert!(lb.step(1));
        assert_eq!(lb.index, 2);
        assert!(!lb.can_next() && !lb.step(1));
    }

    #[test]
    fn clipboard_gets_png() {
        let mut png = Vec::new();
        image::RgbImage::new(3, 2).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        // PNG goes as it is.
        assert!(clipboard_png(ImageFormat::Png, &png).is_none());
        let mut jpeg = Vec::new();
        image::RgbImage::new(3, 2).write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).unwrap();
        let out = clipboard_png(ImageFormat::Jpeg, &jpeg).unwrap();
        let back = image::load_from_memory_with_format(&out, image::ImageFormat::Png).unwrap();
        assert_eq!((back.width(), back.height()), (3, 2));
        assert!(clipboard_png(ImageFormat::Jpeg, b"not a picture").is_none());
    }

    #[test]
    fn pan_clamps_to_zoomed_overflow() {
        // Zoomed image smaller than viewport stays centered.
        assert_eq!(clamp_pan((100., -50.), (400., 300.), (1000., 800.)), (0., 0.));
        // Zoomed image larger than viewport clamps to half the overflow.
        assert_eq!(clamp_pan((500., -500.), (2000., 1400.), (1000., 800.)), (500., -300.));
        assert_eq!(clamp_pan((800., 800.), (2000., 1400.), (1000., 800.)), (500., 300.));
    }

    fn gallery(index: usize) -> Lightbox {
        let item = || LightboxItem { mxc: None, thumbnail: None, width: None, height: None, name: String::new() };
        Lightbox::new(vec![item(), item(), item()], index)
    }

    /// Pull a picture this far, in two steps, and let go.
    fn swipe(lb: &mut Lightbox, by: (f32, f32)) -> bool {
        let (half, screen) = ((by.0 / 2., by.1 / 2.), (400., 800.));
        assert!(!pull(lb, TouchPhase::Started, half, screen));
        assert!(!pull(lb, TouchPhase::Moved, half, screen));
        pull(lb, TouchPhase::Ended, (0., 0.), screen)
    }

    #[test]
    fn swiping_steps_through_the_pictures() {
        let mut lb = gallery(1);
        assert!(!swipe(&mut lb, (-120., 0.)));
        assert_eq!(lb.index, 2);
        // It comes in from the right, where it was.
        assert!(lb.tug.unwrap().at().0 > 0.);
        // Nothing after the last.
        swipe(&mut lb, (-300., 0.));
        assert_eq!(lb.index, 2);
        swipe(&mut lb, (120., 0.));
        assert_eq!(lb.index, 1);
        // Not far enough.
        swipe(&mut lb, (20., 0.));
        assert_eq!(lb.index, 1);
        // The scroll's momentum, once it's let go, does nothing more.
        assert!(!pull(&mut lb, TouchPhase::Moved, (-500., 0.), (400., 800.)));
        assert!(!pull(&mut lb, TouchPhase::Ended, (-500., 0.), (400., 800.)));
        assert_eq!(lb.index, 1);
    }

    #[test]
    fn swiping_up_or_down_closes_it() {
        assert!(swipe(&mut gallery(0), (0., 140.)));
        assert!(swipe(&mut gallery(0), (0., -140.)));
        assert!(!swipe(&mut gallery(0), (0., 40.)));
    }

    #[test]
    fn pinching_zooms_and_lets_go() {
        let (fitted, screen) = ((400., 300.), (400., 800.));
        let mut lb = gallery(0);
        pinch(&mut lb, TouchPhase::Started, (200., 400.), 0., fitted, screen);
        pinch(&mut lb, TouchPhase::Moved, (200., 400.), 1., fitted, screen);
        assert_eq!(lb.zoom, 2.);
        // Around the middle of the screen, the picture stays in the middle.
        assert_eq!(lb.pan, (0., 0.));
        pinch(&mut lb, TouchPhase::Moved, (200., 400.), 9., fitted, screen);
        assert_eq!(lb.zoom, MAX_ZOOM);
        pinch(&mut lb, TouchPhase::Moved, (200., 400.), -0.9, fitted, screen);
        pinch(&mut lb, TouchPhase::Ended, (200., 400.), 0., fitted, screen);
        assert_eq!((lb.zoom, lb.pan), (1., (0., 0.)));
    }
}
