//! The call's pieces of the window, as the WebView build has them:
//!
//! - [`panel`]: "voice connected" at the foot of the room list, where
//!   Discord keeps it: status, the room (click to go there), mute, leave.
//! - [`roster`]: who's in a voice room, under it in the list; live from the
//!   call while we're in it, from the room's call membership otherwise.
//! - [`strip`]: everyone in the call, above the room's timeline while it's
//!   the call's room, with a ring on whoever is speaking.
//! - [`ringing`]: someone calling you, with answer and decline.
//!
//! The room header's call button lives with the header, in `shell`.

use std::collections::HashMap;

use gpui::{
    AnyElement, App, AppContext, Entity, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, div, prelude::FluentBuilder,
};
use gpui_component::{
    Sizable,
    Icon,
    button::{Button, ButtonVariants},
    h_flex,
    slider::Slider,
    v_flex,
};
use horo_core::dto::RoomSummary;
use horo_rtc::call::screen_key;

use crate::theme::{corner, space, text, zpx};
use crate::{
    call::{CallStatus, CallView, FocusMode, ParticipantMenu, user_of},
    store::{Known, Store},
    theme::Palette,
    views::{
        avatar::{avatar, avatar_of, speaking_ring},
        menu, motion,
        verification::scrim,
    },
};

pub fn icon(path: &'static str) -> Icon {
    Icon::default().path(path)
}

/// Someone in a call, as listed.
#[derive(Clone)]
struct Person {
    user_id: String,
    /// Their identity in the call (one device), when known.
    identity: Option<String>,
    /// Their camera is on.
    camera: bool,
    /// They're sharing their screen.
    screen: bool,
    /// They're sharing screen audio.
    screen_audio: bool,
    /// Their name, or "you".
    name: String,
    /// Their own name, for the monogram, and their picture.
    real_name: String,
    avatar: Option<String>,
    speaking: bool,
    /// Only known for ourselves.
    muted: bool,
}

fn localpart(user_id: &str) -> &str {
    user_id.trim_start_matches('@').split(':').next().unwrap_or(user_id)
}

/// Everyone in our call, ourselves first, one entry per person (several
/// devices of one person are collapsed unless multiple devices are actively
/// sending video; duplicate sessions for the same identity are always merged).
fn people(call: &CallView, profiles: &HashMap<String, Known>) -> Vec<Person> {
    let mut out: Vec<Person> = Vec::new();
    let mut add = |identity: &str, name: &str, muted: bool, me: bool, camera: bool, screen: bool, screen_audio: bool| {
        let user = user_of(identity).to_owned();
        let has_video = camera || screen;
        let mut person = person(&user, profiles, call.is_speaking(&user), muted);
        person.identity = Some(identity.to_owned());
        person.camera = camera;
        person.screen = screen;
        person.screen_audio = screen_audio;
        if me {
            person.name = "you".into();
        } else if !profiles.get(&user).is_some_and(|k| k.name.is_some()) && !name.is_empty() && name != identity {
            // The call's own name for them until their profile arrives.
            person.name = name.to_owned();
            person.real_name = name.to_owned();
        }
        // Never duplicate the exact same MatrixRTC identity (e.g. ghost SFU session).
        if let Some(existing) = out.iter_mut().find(|p| p.identity.as_deref() == Some(identity)) {
            if has_video || (!existing.camera && !existing.screen) {
                *existing = person;
            }
            return;
        }
        // Collapse multiple devices of the same user into one tile unless both
        // have active video; a video session replaces a voice-only ghost.
        if let Some(ix) = out.iter().position(|p| p.user_id == user && !me) {
            let existing_has_video = out[ix].camera || out[ix].screen;
            if !has_video {
                return;
            }
            if !existing_has_video {
                out[ix] = person;
                return;
            }
        }
        out.push(person);
    };
    if let Some(me) = &call.identity {
        // Our own flags, so the roster shows our camera / screen icons too.
        add(me, "", call.muted, true, call.camera, call.sharing, false);
    }
    for p in &call.participants {
        add(&p.identity, &p.name, p.muted, false, p.camera, p.screen, p.screen_audio);
    }
    out
}

/// Someone, by what their profile says (their username until it's in).
fn person(user: &str, profiles: &HashMap<String, Known>, speaking: bool, muted: bool) -> Person {
    let known = profiles.get(user);
    let name = known.and_then(|k| k.name.clone()).unwrap_or_else(|| localpart(user).to_owned());
    Person { user_id: user.to_owned(), identity: None, camera: false, screen: false, screen_audio: false, real_name: name.clone(), name, avatar: known.and_then(|k| k.avatar.clone()), speaking, muted }
}

/// Ask for the profiles of the people shown that we don't know yet.
fn want(store: &Entity<Store>, people: &[Person], cx: &mut App) {
    let users: Vec<String> = people.iter().map(|p| p.user_id.clone()).filter(|u| !store.read(cx).profiles.contains_key(u)).collect();
    if !users.is_empty() {
        let store = store.clone();
        cx.defer(move |cx| store.update(cx, |s, cx| s.want_profiles(users, cx)));
    }
}

pub fn panel(store: &Entity<Store>, palette: &Palette, cx: &mut App) -> Option<AnyElement> {
    let state = store.read(cx);
    let call = state.call.clone()?;
    let room_name = state.rooms.iter().find(|r| r.id == call.room_id).map(|r| r.name.clone()).unwrap_or_else(|| call.room_id.clone());
    let (status, colour) = match &call.status {
        CallStatus::Connected => ("voice connected".to_owned(), palette.online),
        CallStatus::Connecting => ("connecting…".to_owned(), palette.idle),
        CallStatus::Reconnecting => ("reconnecting…".to_owned(), palette.idle),
        CallStatus::Failed(why) => (format!("couldn't connect: {why}"), palette.danger),
    };
    let failed = matches!(call.status, CallStatus::Failed(_));

    let (open, leave, expand, pop_out) = (store.clone(), store.clone(), store.clone(), store.clone());
    let room_id = call.room_id.clone();
    let pip_hidden = call.pip_hidden && has_video(&call);
    let corner: AnyElement = if failed {
        Button::new("call-dismiss").ghost().label("dismiss").on_click(move |_, _, cx| leave.update(cx, |s, cx| s.clear_failed_call(cx))).into_any_element()
    } else {
        h_flex()
            .gap_1()
            .when(pip_hidden, |row| {
                row.child(
                    Button::new("call-pip-show")
                        .ghost()
                        .small()
                        .icon(icon("icons/video.svg"))
                        .tooltip("show mini call window")
                        .on_click(move |_, _, cx| pop_out.update(cx, |s, cx| s.set_call_pip_hidden(false, cx))),
                )
            })
            .child(
                Button::new("call-expand-panel")
                    .ghost()
                    .small()
                    .icon(icon("icons/maximize-2.svg"))
                    .tooltip("fill the window with the call")
                    .on_click(move |_, _, cx| expand.update(cx, |s, cx| s.set_call_fullscreen(true, cx))),
            )
            .into_any_element()
    };

    Some(
        v_flex()
            .gap_1()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(palette.border_subtle)
            .child(
                h_flex().gap_2().child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                    // A failure is read in full (it says what to fix); the
                    // other states fit on a line.
                    h_flex()
                        .gap_2()
                        .items_start()
                        .child(div().flex_none().mt(zpx(5.)).size(zpx(8.)).rounded_full().bg(colour))
                        .child(div().min_w_0().text_sm().text_color(colour).map(|d| if failed { d } else { d.truncate() }).child(status)),
                )
                    .child(
                        div()
                            .id("call-room")
                            .truncate()
                            .text_xs()
                            .text_color(palette.text_tertiary)
                            .cursor_pointer()
                            .hover(|d| d.text_color(palette.text))
                            .child(room_name)
                            .on_click(move |_, _, cx| {
                                let room_id = room_id.clone();
                                open.update(cx, |s, cx| s.open_room(room_id, cx))
                            }),
                    ),
                )
                .child(corner),
            )
            .when(!failed, |d| d.child(controls(store, &call, "panel")))
            .into_any_element(),
    )
}

/// Who the room says is in its call, when it isn't the one we're in.
fn inside(room: &RoomSummary, profiles: &HashMap<String, Known>) -> Vec<Person> {
    room.call_participants
        .iter()
        .map(|user| {
            let mut p = person(user, profiles, false, false);
            if let Some(media) = room.call_media.get(user) {
                p.camera = media.camera;
                p.screen = media.screen;
            }
            p
        })
        .collect()
}

/// A call somebody else is having, as a card: the room, who's there, and a
/// button to join them. The card itself opens the room. `place` is the space
/// it's in; `alone`, it's as wide as the list.
#[cfg(not(desktop))]
pub fn active_card(room: &RoomSummary, place: Option<String>, alone: bool, store: &Entity<Store>, palette: &Palette, cx: &mut App) -> AnyElement {
    let people = inside(room, &store.read(cx).profiles);
    want(store, &people, cx);
    let names: Vec<String> = people.iter().map(|p| p.real_name.clone()).collect();
    const SHOWN: usize = 4;
    let faces = people.iter().take(SHOWN).enumerate().map(|(i, p)| {
        div().flex_none().when(i > 0, |d| d.ml(zpx(-8.))).child(avatar(&p.user_id, &p.real_name, p.avatar.as_deref(), zpx(28.), cx)).into_any_element()
    });
    let faces: Vec<AnyElement> = faces.collect();
    let sharing = people.iter().any(|p| p.screen);
    let video = people.iter().any(|p| p.camera);
    let (open, join) = (store.clone(), store.clone());
    let (open_id, join_id) = (room.id.clone(), room.id.clone());
    let pressed = gpui::Hsla { a: 0.1, ..palette.text };
    v_flex()
        .id(SharedString::from(format!("active-{}", room.id)))
        .flex_none()
        .map(|d| if alone { d.w_full() } else { d.w(zpx(264.)) })
        .gap(zpx(10.))
        .p(zpx(12.))
        .rounded(zpx(16.))
        .bg(palette.raised)
        .border_1()
        .border_color(palette.border_subtle)
        .active(|d| d.bg(pressed))
        .on_click(move |_, _, cx| open.update(cx, |s, cx| s.open_room(open_id.clone(), cx)))
        .child(
            h_flex()
                .gap(zpx(10.))
                .child(super::avatar::room_avatar(room, zpx(36.), cx))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().truncate().text_size(zpx(15.)).font_weight(FontWeight::BOLD).child(room.name.clone()))
                        .child(div().truncate().text_size(zpx(13.)).text_color(palette.text_secondary).child(crate::rooms::who(&names))),
                )
                .when(video, |d| d.child(icon("icons/video.svg").size(zpx(15.)).flex_none().text_color(palette.accent)))
                .when(sharing, |d| d.child(icon("icons/screen-share.svg").size(zpx(15.)).flex_none().text_color(palette.accent))),
        )
        .child(
            h_flex()
                .gap(zpx(8.))
                .child(h_flex().flex_none().children(faces))
                .child(div().flex_1().min_w_0().truncate().text_size(zpx(12.)).text_color(palette.text_tertiary).children(place))
                .child(
                    div()
                        .id(SharedString::from(format!("active-join-{}", room.id)))
                        .flex_none()
                        .px(zpx(14.))
                        .py(zpx(7.))
                        .rounded_full()
                        .bg(palette.online)
                        .text_color(palette.app)
                        .text_size(zpx(13.))
                        .font_weight(FontWeight::BOLD)
                        .active(|d| d.opacity(0.8))
                        .child("join")
                        .on_click(move |_, _, cx| {
                            // Not the card's own click too.
                            cx.stop_propagation();
                            join.update(cx, |s, cx| {
                                s.open_room(join_id.clone(), cx);
                                s.join_call(join_id.clone(), cx);
                            })
                        }),
                ),
        )
        .into_any_element()
}

/// Who's in a voice room, listed under it.
pub fn roster(room: &RoomSummary, store: &Entity<Store>, palette: &Palette, cx: &mut App) -> Option<AnyElement> {
    let state = store.read(cx);
    let live = state.call.as_ref().filter(|c| c.room_id == room.id && c.status == CallStatus::Connected);
    let people: Vec<Person> = match live {
        Some(call) => people(call, &state.profiles),
        None => inside(room, &state.profiles),
    };
    let own_identity = live.and_then(|c| c.identity.clone());
    let volumes = live.map(|c| c.participant_volumes.clone()).unwrap_or_default();
    let in_live_call = live.is_some();
    want(store, &people, cx);
    if people.is_empty() {
        return None;
    }
    let mut rows = Vec::new();
    for (ix, person) in people.into_iter().enumerate() {
        let face = avatar(&person.user_id, &person.real_name, person.avatar.as_deref(), zpx(20.), cx);
        let remote_id = if in_live_call {
            person.identity.clone().filter(|id| own_identity.as_deref() != Some(id.as_str()))
        } else {
            None
        };
        let vol = remote_id.as_deref().and_then(|id| volumes.get(id).copied()).unwrap_or(1.0);
        let local_muted = vol <= 0.001;
        let pct = (vol * 100.0).round() as u32;
        let menu_info = remote_id.map(|id| (id, person.user_id.clone(), person.real_name.clone(), person.avatar.clone()));
        let badge = menu_info.as_ref().filter(|_| local_muted || pct != 100).map(|(id, uid, name, av)| {
            let s_badge = store.clone();
            let (id, uid, name, av) = (id.clone(), uid.clone(), name.clone(), av.clone());
            div()
                .id(("v-badge", ix))
                .ml_auto()
                .flex_none()
                .px(zpx(5.))
                .py(zpx(1.))
                .rounded(corner(4.))
                .cursor_pointer()
                .font_family(palette.mono_font.clone())
                .text_size(text(9.5))
                .text_color(if local_muted {
                    palette.danger
                } else if pct > 100 {
                    palette.idle
                } else {
                    palette.text_tertiary
                })
                .hover(|d| d.bg(palette.raised).text_color(palette.text))
                .child(if local_muted { "muted".to_owned() } else { format!("{pct}%") })
                .on_mouse_down(gpui::MouseButton::Left, move |event, _, cx| {
                    cx.stop_propagation();
                    let target = ParticipantMenu {
                        identity: id.clone(),
                        user_id: uid.clone(),
                        name: name.clone(),
                        avatar: av.clone(),
                        at: event.position,
                    };
                    s_badge.update(cx, |s, cx| s.open_participant_menu(target, cx));
                })
        });
        let row = h_flex()
            .id(("voice-roster-row", ix))
            .gap_2()
            .pl(zpx(40.))
            .pr(space(8.))
            .py(zpx(2.))
            .rounded(corner(6.))
            .items_center()
            .when(menu_info.is_some(), |d| d.hover(|d| d.bg(palette.raised)))
            .when_some(menu_info, |d, (id, uid, name, av)| {
                let s_ctx = store.clone();
                d.on_mouse_down(gpui::MouseButton::Right, move |event, _, cx| {
                    cx.stop_propagation();
                    let target = ParticipantMenu {
                        identity: id.clone(),
                        user_id: uid.clone(),
                        name: name.clone(),
                        avatar: av.clone(),
                        at: event.position,
                    };
                    s_ctx.update(cx, |s, cx| s.open_participant_menu(target, cx));
                })
            })
            .child(speaking_ring(face, zpx(20.), person.speaking && !local_muted, palette))
            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(if person.speaking && !local_muted { palette.text } else { palette.text_secondary }).child(person.name))
            .when(person.camera, |row| row.child(icon("icons/video.svg").size(zpx(12.)).text_color(palette.accent)))
            .when(person.screen, |row| row.child(icon("icons/screen-share.svg").size(zpx(12.)).text_color(palette.accent)))
            .when(person.muted, |row| row.child(icon("icons/mic-off.svg").size(zpx(12.)).text_color(palette.text_tertiary)))
            .children(badge);
        rows.push(row);
    }
    Some(v_flex().pb_1().children(rows).into_any_element())
}

/// What a tile in the call shows.
#[derive(Clone)]
enum Shows {
    /// Someone's shared screen.
    Screen { identity: String },
    /// Ours, while we share it: straight from the capture, not round the
    /// server. Never focused on its own (a hall of mirrors), only on a click.
    Sharing,
    /// Our camera, straight from it rather than round the server.
    OwnCamera,
    /// Someone's camera.
    Camera { identity: String },
    /// Someone without a picture: their face.
    Face,
}

/// One tile: what it shows, whose it is, and the key focusing it.
struct Tile {
    key: String,
    shows: Shows,
    person: Person,
}

/// Every tile in the call, in order: a shared screen before its sharer.
fn tiles(call: &CallView, store: &Entity<Store>, cx: &mut App) -> Vec<Tile> {
    let everyone = people(call, &store.read(cx).profiles);
    want(store, &everyone, cx);
    let mut out = Vec::new();
    for person in everyone {
        let id = person.identity.clone();
        let mine = id.is_some() && id == call.identity;
        let key = id.clone().unwrap_or_else(|| person.user_id.clone());
        // Our own share is drawn from the local capture just below.
        if person.screen
            && !mine
            && let Some(identity) = &id
        {
            out.push(Tile { key: screen_key(identity), shows: Shows::Screen { identity: identity.clone() }, person: person.clone() });
        }
        if mine && call.sharing {
            out.push(Tile { key: "sharing".into(), shows: Shows::Sharing, person: person.clone() });
        }
        let shows = if mine && call.camera {
            Shows::OwnCamera
        } else if person.camera
            && let Some(identity) = &id
        {
            Shows::Camera { identity: identity.clone() }
        } else {
            Shows::Face
        };
        out.push(Tile { key, shows, person });
    }
    out
}

/// How big a tile is drawn: so many design pixels, or all its parent has.
#[derive(Clone, Copy)]
enum Size {
    Fixed(f32, f32),
    Fill,
}

/// For `count` 16:9 tiles in `width` × `height` with `columns` columns,
/// the largest tile `(w, h)` that fits.
fn fit_for(count: usize, width: f32, height: f32, columns: usize) -> (f32, f32) {
    const GAP: f32 = 8.;
    let rows = count.max(1).div_ceil(columns);
    let w = (width - GAP * (columns - 1) as f32) / columns as f32;
    let h = (height - GAP * (rows - 1) as f32) / rows as f32;
    let w = w.min(h * 16. / 9.).floor().max(0.);
    (w, (w * 9. / 16.).floor().max(0.))
}

/// The biggest 16:9 tiles `count` of which fit in `width` × `height` with
/// gaps between them, returning `((tile_w, tile_h), columns)`.
/// When `prev_cols` is provided, keeps that column count unless another
/// layout is at least 12% wider so resizing across a boundary doesn't flicker.
fn fit_grid(count: usize, width: f32, height: f32, prev_cols: Option<usize>) -> ((f32, f32), usize) {
    let n = count.max(1);
    let mut best = ((0., 0.), 1);
    for columns in 1..=n {
        let size = fit_for(n, width, height, columns);
        if size.0 > best.0.0 {
            best = (size, columns);
        }
    }
    if let Some(prev) = prev_cols.filter(|&c| c >= 1 && c <= n) {
        let current = fit_for(n, width, height, prev);
        if current.0 > 0. && best.0.0 <= current.0 * 1.12 {
            return (current, prev);
        }
    }
    best
}

/// `width` × `height` shared out whole between `count` tiles of whatever
/// shape comes out, over the number of columns that keeps them nearest to
/// square: a phone's call, where people hold their cameras upright and 16:9
/// tiles would leave most of a tall screen empty. Returns
/// `((tile_w, tile_h), columns)`.
#[cfg_attr(desktop, allow(dead_code))]
fn share_out(count: usize, width: f32, height: f32) -> ((f32, f32), usize) {
    let n = count.max(1);
    let cell = |columns: usize| {
        let rows = n.div_ceil(columns);
        let w = (width - STAGE_GAP * (columns - 1) as f32) / columns as f32;
        let h = (height - STAGE_GAP * (rows - 1) as f32) / rows as f32;
        (w.floor().max(0.), h.floor().max(0.))
    };
    let skew = |(w, h): (f32, f32)| w.max(h) / w.min(h).max(1.);
    let columns = (1..=n).min_by(|&a, &b| skew(cell(a)).total_cmp(&skew(cell(b)))).unwrap_or(1);
    (cell(columns), columns)
}

/// The biggest 16:9 tiles `count` of which fit in `width` × `height` with
/// gaps between them, over whichever number of columns does best.
#[cfg(test)]
fn fit(count: usize, width: f32, height: f32) -> (f32, f32) {
    fit_grid(count, width, height, None).0
}

/// The size of the tiles beside a focused one.
const FILM: (f32, f32) = (176., 99.);

/// Masks the four square corners of a child element (macOS's and iOS's `gpui::surface`
/// ignores `corner_radii`, and `overflow_hidden` clips to a rectangle) by
/// painting a solid `mask_bg` border frame outside the tile whose inner
/// rounded cutout matches `radius` with GPUI's own quad SDF antialiasing.
#[cfg(apple)]
fn rounded_corner_mask(radius: gpui::Pixels, mask_bg: Hsla) -> AnyElement {
    gpui::canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let r = radius.min(bounds.size.width * 0.5).min(bounds.size.height * 0.5);
            if r <= gpui::px(0.) {
                return;
            }
            let expanded = gpui::Bounds {
                origin: gpui::point(bounds.origin.x - r, bounds.origin.y - r),
                size: gpui::size(bounds.size.width + r * 2., bounds.size.height + r * 2.),
            };
            window.paint_quad(gpui::quad(
                expanded,
                gpui::Corners::all(r * 2.),
                Hsla { a: 0., ..mask_bg },
                gpui::Edges::all(r),
                mask_bg,
                gpui::BorderStyle::Solid,
            ));
        },
    )
    .absolute()
    .inset_0()
    .into_any_element()
}

/// One tile, drawn at `size`. Clicking it focuses it; clicking the focused
/// one goes back to everyone alike.
fn draw(tile: &Tile, size: Size, focused: bool, mask_bg: Hsla, store: &Entity<Store>, palette: &Palette, cx: &mut App) -> AnyElement {
    let (screens, own_screen, own_identity, watching_screens) = {
        let s = store.read(cx);
        let live = s.call_live.as_ref();
        (
            live.map(|l| l.screens.clone()),
            live.map(|l| l.own_screen.clone()),
            s.call.as_ref().and_then(|c| c.identity.clone()),
            s.call.as_ref().map(|c| c.watching_screens.clone()).unwrap_or_default(),
        )
    };
    let radius = zpx(16.);
    // Every picture is shown whole, letterboxed in its tile: a camera's
    // shape needn't be the tile's, and cropping cut people off.
    let fit = gpui::ObjectFit::Contain;
    let unwatched_remote_screen = match &tile.shows {
        Shows::Screen { identity } if !watching_screens.contains(identity) => Some(identity.clone()),
        _ => None,
    };
    if let Some(streamer_id) = unwatched_remote_screen {
        let person = &tile.person;
        let streamer_name = person.real_name.clone();
        let watch_store = store.clone();
        let watch_id = streamer_id.clone();
        return div()
            .id(gpui::SharedString::from(format!("watch-tile-{}", tile.key)))
            .relative()
            .flex_none()
            .overflow_hidden()
            .rounded(radius)
            .bg(palette.card)
            .border_1()
            .border_color(palette.border)
            .map(|d| match size {
                Size::Fixed(w, h) => d.w(zpx(w)).h(zpx(h)),
                Size::Fill => d.absolute().inset_0(),
            })
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(space(8.))
            .child(
                div()
                    .px(space(8.))
                    .py(zpx(2.))
                    .rounded_full()
                    .bg(palette.danger)
                    .text_size(text(10.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(palette.app)
                    .child("LIVE"),
            )
            .child(
                div()
                    .text_size(text(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text)
                    .child(format!("{streamer_name} is streaming")),
            )
            .child(
                Button::new(gpui::SharedString::from(format!("watch-btn-{}", tile.key)))
                    .small()
                    .primary()
                    .label("watch stream")
                    .on_click(move |_, _, cx| {
                        watch_store.update(cx, |s, cx| s.watch_screen(watch_id.clone(), cx));
                    }),
            )
            .into_any_element();
    }
    let picture = match &tile.shows {
        Shows::Screen { identity } => screens.as_ref().and_then(|s| camera_picture(s, &screen_key(identity), fit, radius, cx)),
        Shows::Camera { identity } => screens.as_ref().and_then(|s| camera_picture(s, identity, fit, radius, cx)),
        Shows::OwnCamera => own_camera(store, fit, radius, cx),
        Shows::Sharing => own_screen.as_ref().and_then(|s| camera_picture(s, crate::call::OWN_SCREEN, fit, radius, cx)),
        Shows::Face => None,
    };
    let person = &tile.person;
    let screen = matches!(tile.shows, Shows::Screen { .. } | Shows::Sharing);
    let label = match tile.shows {
        Shows::Sharing => "your screen".to_owned(),
        Shows::Screen { .. } => format!("{}'s screen", person.real_name),
        _ => person.name.clone(),
    };
    let key = tile.key.clone();
    let click = store.clone();
    let remote_menu = person
        .identity
        .clone()
        .filter(|id| own_identity.as_deref() != Some(id.as_str()))
        .map(|id| (id, person.user_id.clone(), person.real_name.clone(), person.avatar.clone()));
    let base = div()
        .id(gpui::SharedString::from(format!("tile-{key}")))
        .relative()
        .flex_none()
        .overflow_hidden()
        .rounded(radius)
        .cursor_pointer()
        .map(|d| match size {
            Size::Fixed(w, h) => d.w(zpx(w)).h(zpx(h)),
            // Over the whole stage, out of the flow: a percentage height
            // there didn't always resolve, and the tile grew to its
            // picture's own height, the stage cutting off the bottom.
            Size::Fill => d.absolute().inset_0(),
        })
        .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(if focused { "back to everyone" } else { "show bigger" }).build(window, cx))
        .on_click(move |_, _, cx| {
            let next = if focused { FocusMode::Grid } else { FocusMode::Pinned(key.clone()) };
            click.update(cx, |s, cx| s.set_call_focus(next, cx));
        })
        .when_some(remote_menu, |d, (id, uid, name, av)| {
            let s_ctx = store.clone();
            d.on_mouse_down(gpui::MouseButton::Right, move |event, _, cx| {
                cx.stop_propagation();
                let target = ParticipantMenu {
                    identity: id.clone(),
                    user_id: uid.clone(),
                    name: name.clone(),
                    avatar: av.clone(),
                    at: event.position,
                };
                s_ctx.update(cx, |s, cx| s.open_participant_menu(target, cx));
            })
        });
    let small = matches!(size, Size::Fixed(_, h) if h < 120.);
    // How big it really is on screen, for the call to ask for that much.
    let base = match (&tile.shows, store.read(cx).call_live.as_ref().map(|l| l.shown.clone())) {
        (Shows::Camera { identity }, Some(shown)) => {
            let identity = identity.clone();
            let measure = move |bounds: gpui::Bounds<gpui::Pixels>, window: &mut gpui::Window, _: &mut App| {
                let pixels = |length: gpui::Pixels| (f32::from(length) * window.scale_factor()).round() as u32;
                shown.drawn(&identity, pixels(bounds.size.width), pixels(bounds.size.height), std::time::Instant::now());
            };
            base.child(gpui::canvas(measure, |_, _, _, _| {}).absolute().inset_0())
        }
        _ => base,
    };

    if let Some(picture) = picture {
        let tile = base
            .bg(if screen { Hsla::black() } else { palette.inset })
            // Laid over the full tile box (never inset by a border, which
            // would skew the 16:9 box and leave letterbox gaps inside the
            // speaking indicator).
            .child(div().absolute().inset_0().child(picture));
        #[cfg(apple)]
        let tile = tile.child(rounded_corner_mask(radius, mask_bg));
        #[cfg(not(apple))]
        let _ = mask_bg;
        return tile
            // Speaking indicator painted over the outer edge of the tile so
            // it lines up flush with the video frame and shares its exact
            // rounded corner radius.
            .when(!screen && person.speaking, |d| {
                d.child(div().absolute().inset_0().rounded(radius).border_2().border_color(palette.online))
            })
            .child(
                h_flex()
                    .absolute()
                    .left(zpx(8.))
                    .bottom(zpx(8.))
                    .right(zpx(8.))
                    .child(
                        h_flex()
                            .gap_1()
                            .px(zpx(6.))
                            .py(zpx(2.))
                            .rounded(zpx(8.))
                            .bg(Hsla { a: 0.65, ..palette.app })
                            .min_w_0()
                            .child(div().truncate().text_xs().child(label))
                            .when(person.muted && !screen, |row| row.child(icon("icons/mic-off.svg").size(zpx(12.)).text_color(palette.danger))),
                    ),
            )
            .into_any_element();
    }
    if matches!(tile.shows, Shows::Sharing) {
        return base
            .child(
                v_flex()
                    .size_full()
                    .gap_2()
                    .items_center()
                    .justify_center()
                    .bg(palette.card)
                    .border_1()
                    .border_color(palette.accent)
                    .rounded(zpx(16.))
                    .child(icon("icons/screen-share.svg").size(zpx(28.)).text_color(palette.accent))
                    .when(!small, |d| d.child(div().text_xs().text_color(palette.text_secondary).child("you're sharing your screen"))),
            )
            .into_any_element();
    }
    // A face (or a picture still on its way).
    let face_size = match size {
        Size::Fixed(_, h) => (h * 0.54).min(72.),
        Size::Fill => 112.,
    };
    let face = avatar(&person.user_id, &person.real_name, person.avatar.as_deref(), zpx(face_size), cx);
    // The whole tile lights too, as a camera's does.
    base.bg(palette.card)
        .border_2()
        .border_color(if person.speaking { palette.online } else { gpui::transparent_black() })
        .child(
            v_flex()
                .size_full()
                .gap_1()
                .px_1()
                .items_center()
                .justify_center()
                .child(speaking_ring(face, zpx(face_size), person.speaking, palette))
                .child(
                    h_flex()
                        .gap_1()
                        .max_w_full()
                        .child(div().truncate().text_xs().child(label))
                        .when(person.muted, |row| row.child(icon("icons/mic-off.svg").size(zpx(12.)).text_color(palette.danger))),
                ),
        )
        .into_any_element()
}

/// The call's tiles: everyone alike, or one big with the rest beside it.
/// `full` when the call fills the window (bigger tiles, the big one
/// taking what room there is).
/// `area` is the room the tiles have, in design pixels, when the call
/// fills the window: everyone alike then shares it in one grid.
fn stage(call: &CallView, store: &Entity<Store>, palette: &Palette, full: bool, area: (f32, f32), cx: &mut App) -> AnyElement {
    stage_sized(call, store, palette, full, area, cx).0
}

/// [`stage`], plus the height a grid of tiles takes up (`None` when one tile
/// is focused and fills the area), so the mini window can hug its tiles.
fn stage_sized(call: &CallView, store: &Entity<Store>, palette: &Palette, full: bool, area: (f32, f32), cx: &mut App) -> (AnyElement, Option<f32>) {
    let mut tiles = tiles(call, store, cx);
    // In the mini PiP modal: when someone has video on, focus on video tiles
    // so they stay large; when it's voice-only, show everyone's avatar tile
    // with live speaking rings.
    if !full && tiles.iter().any(|t| !matches!(t.shows, Shows::Face)) {
        tiles.retain(|t| !matches!(t.shows, Shows::Face));
    }
    let first_screen = || tiles.iter().position(|t| matches!(t.shows, Shows::Screen { .. }));
    let focused = match &call.focus {
        FocusMode::Auto => first_screen(),
        FocusMode::Pinned(key) => tiles.iter().position(|t| &t.key == key).or_else(first_screen),
        FocusMode::Grid => None,
    };
    let mask_bg = if full { palette.app } else { palette.card };
    let Some(focused) = focused else {
        let (fitted, columns) = if full && cfg!(not(desktop)) {
            share_out(tiles.len(), area.0, area.1)
        } else if full {
            fit_grid(tiles.len(), area.0, area.1, None)
        } else {
            thread_local! {
                static LAST_PIP_COLS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
            }
            let (prev_n, prev_c) = LAST_PIP_COLS.with(|c| c.get());
            let prev = (prev_n == tiles.len() && prev_c > 0).then_some(prev_c);
            let result = fit_grid(tiles.len(), area.0, area.1, prev);
            LAST_PIP_COLS.with(|c| c.set((tiles.len(), result.1)));
            result
        };
        let rows: Vec<AnyElement> = tiles
            .chunks(columns.max(1))
            .map(|row| {
                let drawn: Vec<AnyElement> = row
                    .iter()
                    .map(|t| draw(t, Size::Fixed(fitted.0, fitted.1), false, mask_bg, store, palette, cx))
                    .collect();
                h_flex().gap_2().justify_center().items_center().children(drawn).into_any_element()
            })
            .collect();
        let row_count = rows.len().max(1) as f32;
        let height = row_count * fitted.1 + (row_count - 1.) * STAGE_GAP;
        let grid = v_flex().flex_1().min_h_0().w_full().gap_2().justify_center().items_center().children(rows).into_any_element();
        return (grid, Some(height));
    };
    let big = draw(&tiles[focused], Size::Fill, true, mask_bg, store, palette, cx);
    let others: Vec<AnyElement> = tiles
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != focused)
        .map(|(_, t)| {
            let sz = if full { FILM } else { (98., 56.) };
            draw(t, Size::Fixed(sz.0, sz.1), false, mask_bg, store, palette, cx)
        })
        .collect();
    let focused_view = v_flex()
        .flex_1()
        .min_h_0()
        .w_full()
        .gap_2()
        .child(div().relative().w_full().flex_1().min_h_0().child(big))
        .when(!others.is_empty(), |d| d.child(h_flex().flex_none().flex_wrap().gap_2().justify_center().children(others)))
        .into_any_element();
    (focused_view, None)
}

/// The space between grid rows (`gap_2`).
const STAGE_GAP: f32 = 8.;

/// Drag payload for repositioning the floating mini call modal.
#[derive(Clone, Copy)]
pub struct DraggedCallPip;

/// Drag payload for resizing the floating mini call window from any edge or corner.
#[derive(Clone, Copy)]
pub struct ResizedCallPip(pub crate::call::PipResizeEdge);

/// The room the call has in the window, in design pixels: all of it, less
/// what a phone's notch and home indicator take.
pub fn room_for_call(window: &gpui::Window) -> (f32, f32) {
    let (zoom, size, safe) = (crate::theme::zoom(), window.viewport_size(), window.insets().safe_area);
    (f32::from(size.width - safe.left - safe.right) / zoom, f32::from(size.height - safe.top - safe.bottom) / zoom)
}

/// Floating mini call window that snaps to any of the four viewport corners
/// (draggable from side to side and resizable from any edge or corner) whenever
/// someone in your live call has a camera on or is sharing a screen (unless
/// fullscreen or minimized).
pub fn floating(store: &Entity<Store>, palette: &Palette, window: &gpui::Window, cx: &mut App) -> Vec<AnyElement> {
    let state = store.read(cx);
    // Voice-only calls have nothing to look at: the sidebar's voice panel
    // covers them, and the window appears once a camera or screen share does.
    let Some(call) = state.call.clone().filter(|c| c.is_live() && has_video(c) && !c.fullscreen && !c.pip_hidden && !c.popped_out) else {
        return Vec::new();
    };
    let room_id = call.room_id.clone();
    let room_name = state
        .rooms
        .iter()
        .find(|r| r.id == call.room_id)
        .map(|r| r.name.clone())
        .unwrap_or_else(|| call.room_id.clone());
    let connecting = call.status == CallStatus::Connecting;
    let expand = store.clone();
    let popout = store.clone();
    let hide = store.clone();
    let open_room = store.clone();
    let drag_start = store.clone();
    let drop_drag = store.clone();
    let drop_resize = store.clone();
    let viewport = room_for_call(window);
    let raw_size = call.pip_size.unwrap_or(crate::call::PIP_DEFAULT_SIZE);
    let raw_pos = call.pip_pos.unwrap_or_else(|| crate::call::pip_corner_pos(call.pip_corner, raw_size, viewport));
    let ((right, bottom), (pip_w, pip_h)) = crate::call::clamp_pip_rect(raw_pos, raw_size, viewport);

    // If a drag or resize ended outside the window (no drop event), snap back cleanly.
    if call.pip_pos.is_some() && !cx.has_active_drag() {
        let store = store.clone();
        let was_dragging = call.is_pip_dragging();
        cx.defer(move |cx| {
            store.update(cx, |s, cx| {
                if was_dragging {
                    s.end_call_pip_drag(viewport, cx);
                } else {
                    s.end_call_pip_resize(cx);
                }
            });
        });
    }

    // Border (2) + header + body padding (+ connecting banner if shown). The
    // controls float over the video, so they take no height.
    let chrome_h = if connecting { 88. } else { 64. };
    // A finger can't hover: on a phone they're always there, under it.
    let chrome_h = if cfg!(desktop) { chrome_h } else { chrome_h + 40. };
    let stage_area = ((pip_w - 24.).max(80.), (pip_h - chrome_h).max(60.));
    // A grid of 16:9 tiles is often shorter than the window was sized: drop
    // the empty band by fitting the window to its tiles (resizing smaller
    // still shrinks the video).
    let (stage_view, grid_h) = stage_sized(&call, store, palette, false, stage_area, cx);
    let pip_h = grid_h.map_or(pip_h, |g| (chrome_h + g).clamp(crate::call::PIP_MIN_SIZE.1, pip_h));
    let (right, bottom) = if call.pip_pos.is_none() {
        crate::call::pip_corner_pos(call.pip_corner, (pip_w, pip_h), viewport)
    } else {
        (right, bottom)
    };

    let resize_handle = |id: &'static str, edge: crate::call::PipResizeEdge, cursor: gpui::CursorStyle, store: Entity<Store>| {
        div()
            .id(id)
            .absolute()
            .cursor(cursor)
            .on_mouse_down(gpui::MouseButton::Left, move |event, window, cx| {
                cx.stop_propagation();
                let z = crate::theme::zoom();
                let pos = (f32::from(event.position.x) / z, f32::from(event.position.y) / z);
                let viewport = room_for_call(window);
                store.update(cx, |s, _| s.begin_call_pip_resize(pos, viewport));
            })
            .on_drag(ResizedCallPip(edge), |_, _, _, cx| cx.new(|_| gpui::EmptyView))
    };

    let t_handle = resize_handle("call-pip-resize-t", crate::call::PipResizeEdge::Top, gpui::CursorStyle::ResizeUpDown, store.clone())
        .top_0()
        .left(zpx(12.))
        .right(zpx(12.))
        .h(zpx(6.));
    let b_handle = resize_handle("call-pip-resize-b", crate::call::PipResizeEdge::Bottom, gpui::CursorStyle::ResizeUpDown, store.clone())
        .bottom_0()
        .left(zpx(12.))
        .right(zpx(12.))
        .h(zpx(6.));
    let l_handle = resize_handle("call-pip-resize-l", crate::call::PipResizeEdge::Left, gpui::CursorStyle::ResizeLeftRight, store.clone())
        .left_0()
        .top(zpx(12.))
        .bottom(zpx(12.))
        .w(zpx(6.));
    let r_handle = resize_handle("call-pip-resize-r", crate::call::PipResizeEdge::Right, gpui::CursorStyle::ResizeLeftRight, store.clone())
        .right_0()
        .top(zpx(12.))
        .bottom(zpx(12.))
        .w(zpx(6.));

    let grip_color = palette.text_tertiary;
    let docked = call.pip_corner;
    let tl_handle = resize_handle("call-pip-resize-tl", crate::call::PipResizeEdge::TopLeft, gpui::CursorStyle::ResizeUpLeftDownRight, store.clone())
        .top_0()
        .left_0()
        .size(zpx(14.))
        .when(docked == crate::call::PipCorner::BottomRight, |d| {
            d.flex()
                .items_start()
                .justify_start()
                .p(zpx(4.))
                .child(div().size(zpx(6.)).rounded_tl(corner(2.)).border_l_2().border_t_2().border_color(grip_color).opacity(0.55))
        });
    let tr_handle = resize_handle("call-pip-resize-tr", crate::call::PipResizeEdge::TopRight, gpui::CursorStyle::ResizeUpRightDownLeft, store.clone())
        .top_0()
        .right_0()
        .size(zpx(12.))
        .when(docked == crate::call::PipCorner::BottomLeft, |d| {
            d.flex()
                .items_start()
                .justify_end()
                .p(zpx(4.))
                .child(div().size(zpx(6.)).rounded_tr(corner(2.)).border_r_2().border_t_2().border_color(grip_color).opacity(0.55))
        });
    let bl_handle = resize_handle("call-pip-resize-bl", crate::call::PipResizeEdge::BottomLeft, gpui::CursorStyle::ResizeUpRightDownLeft, store.clone())
        .bottom_0()
        .left_0()
        .size(zpx(14.))
        .when(docked == crate::call::PipCorner::TopRight, |d| {
            d.flex()
                .items_end()
                .justify_start()
                .p(zpx(4.))
                .child(div().size(zpx(6.)).rounded_bl(corner(2.)).border_l_2().border_b_2().border_color(grip_color).opacity(0.55))
        });
    let br_handle = resize_handle("call-pip-resize-br", crate::call::PipResizeEdge::BottomRight, gpui::CursorStyle::ResizeUpLeftDownRight, store.clone())
        .bottom_0()
        .right_0()
        .size(zpx(14.))
        .when(docked == crate::call::PipCorner::TopLeft, |d| {
            d.flex()
                .items_end()
                .justify_end()
                .p(zpx(4.))
                .child(div().size(zpx(6.)).rounded_br(corner(2.)).border_r_2().border_b_2().border_color(grip_color).opacity(0.55))
        });

    let mut out = Vec::with_capacity(2);
    if call.is_pip_dragging() {
        let target = crate::call::nearest_pip_corner((right, bottom), (pip_w, pip_h), viewport);
        let (tr, tb) = crate::call::pip_corner_pos(target, (pip_w, pip_h), viewport);
        out.push(
            div()
                .absolute()
                .bottom(zpx(tb))
                .right(zpx(tr))
                .w(zpx(pip_w))
                .h(zpx(pip_h))
                .rounded(corner(16.))
                .bg(Hsla { a: 0.08, ..palette.accent })
                .border_2()
                .border_color(Hsla { a: 0.45, ..palette.accent })
                .into_any_element(),
        );
    }

    let hover_store = store.clone();
    let controls_shown = call.pip_hovered;
    out.push(
        v_flex()
            .id("call-floating")
            .absolute()
            .bottom(zpx(bottom))
            .right(zpx(right))
            .w(zpx(pip_w))
            .h(zpx(pip_h))
            .occlude()
            .on_hover(move |hovered, _, cx| {
                let hovered = *hovered;
                hover_store.update(cx, |s, cx| s.set_call_pip_hovered(hovered, cx));
            })
            .on_drop(move |_: &DraggedCallPip, window, cx| {
                let viewport = room_for_call(window);
                drop_drag.update(cx, |s, cx| s.end_call_pip_drag(viewport, cx));
            })
            .on_drop(move |_: &ResizedCallPip, _, cx| {
                drop_resize.update(cx, |s, cx| s.end_call_pip_resize(cx));
            })
            .rounded(corner(16.))
            .bg(palette.card)
            .border_1()
            .border_color(palette.border)
            .shadow_lg()
            .overflow_hidden()
            .child(
                h_flex()
                    .id("call-floating-header")
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .gap(space(8.))
                    .px(space(12.))
                    .py(space(8.))
                    .border_b_1()
                    .border_color(palette.border_subtle)
                    .cursor_grab()
                    .on_mouse_down(gpui::MouseButton::Left, move |event, window, cx| {
                        let z = crate::theme::zoom();
                        let pos = (f32::from(event.position.x) / z, f32::from(event.position.y) / z);
                        let viewport = room_for_call(window);
                        drag_start.update(cx, |s, _| s.begin_call_pip_drag(pos, viewport));
                    })
                    .on_drag(DraggedCallPip, |_, _, _, cx| cx.new(|_| gpui::EmptyView))
                    .child(
                        h_flex()
                            .id("call-floating-room")
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap(space(7.))
                            .cursor_pointer()
                            .child(div().flex_none().size(zpx(8.)).rounded_full().bg(palette.online))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(text(12.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(palette.text)
                                    .child(room_name),
                            )
                            .on_click(move |_, _, cx| {
                                let id = room_id.clone();
                                open_room.update(cx, |s, cx| s.open_room(id, cx));
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            // A phone has the one window.
                            .when(cfg!(desktop), |row| {
                                row.child(
                                    Button::new("call-popout")
                                        .ghost()
                                        .small()
                                        .icon(gpui_component::Icon::new(gpui_component::IconName::ExternalLink))
                                        .tooltip("pop out into separate window")
                                        .on_click(move |_, _, cx| open_popout_window(popout.clone(), cx)),
                                )
                            })
                            .child(
                                Button::new("call-expand")
                                    .ghost()
                                    .small()
                                    .icon(icon("icons/maximize-2.svg"))
                                    .tooltip("fill the window")
                                    .on_click(move |_, _, cx| expand.update(cx, |s, cx| s.set_call_fullscreen(true, cx))),
                            )
                            .child(
                                Button::new("call-pip-hide")
                                    .ghost()
                                    .small()
                                    .icon(icon("icons/minimize-2.svg"))
                                    .tooltip("minimize mini call window")
                                    .on_click(move |_, _, cx| hide.update(cx, |s, cx| s.set_call_pip_hidden(true, cx))),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .p(space(10.))
                    .gap(space(8.))
                    .when(connecting, |col| col.child(div().flex_none().text_xs().text_color(palette.text_tertiary).child("joining the call…")))
                    .relative()
                    .child(stage_view)
                    .when(cfg!(not(desktop)), |col| col.child(h_flex().flex_none().justify_center().child(controls(store, &call, "float"))))
                    .when(cfg!(desktop), |col| col.child(
                        // Over the bottom of the video, shown only while the
                        // pointer is over the window, fading in and out.
                        gpui::AnimationExt::with_animation(
                            h_flex()
                                .absolute()
                                .left_0()
                                .right_0()
                                .bottom(space(18.))
                                .justify_center()
                                .child(
                                    controls(store, &call, "float")
                                        .p(space(4.))
                                        .rounded_full()
                                        .bg(Hsla { a: 0.82, ..palette.card })
                                        .border_1()
                                        .border_color(palette.border)
                                        .shadow_lg(),
                                ),
                            ("call-floating-controls", controls_shown as usize),
                            gpui::Animation::new(std::time::Duration::from_millis(180)).with_easing(gpui::ease_in_out),
                            move |row, t| row.opacity(if controls_shown { t } else { 1. - t }),
                        ),
                    )),
            )
            .child(t_handle)
            .child(b_handle)
            .child(l_handle)
            .child(r_handle)
            .child(tl_handle)
            .child(tr_handle)
            .child(bl_handle)
            .child(br_handle)
            .into_any_element(),
    );
    out
}

/// A standalone OS window for the active call (ideal for dual-monitor setups).
pub struct CallPopoutWindow {
    store: Entity<Store>,
}

impl CallPopoutWindow {
    fn new(store: Entity<Store>, cx: &mut gpui::Context<Self>) -> Self {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        crate::frames::observe(cx, |this: &CallPopoutWindow, cx| any_camera(&this.store, cx));
        cx.on_release(|this: &mut CallPopoutWindow, cx| {
            this.store.update(cx, |s, cx| s.set_call_popped_out(false, cx));
        })
        .detach();
        Self { store }
    }
}

impl gpui::Render for CallPopoutWindow {
    fn render(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let palette = cx.global::<Palette>().clone();
        let state = self.store.read(cx);
        let Some(call) = state.call.clone().filter(|c| c.is_live() && c.popped_out) else {
            window.remove_window();
            return div().into_any_element();
        };
        let room_name = state
            .rooms
            .iter()
            .find(|r| r.id == call.room_id)
            .map(|r| r.name.clone())
            .unwrap_or_else(|| call.room_id.clone());
        let (zoom, viewport) = (crate::theme::zoom(), window.viewport_size());
        let title_bar_h = if crate::views::title_bar::shown(window) { crate::views::title_bar::HEIGHT } else { 0. };
        let area = (
            (f32::from(viewport.width) / zoom - 32.).max(120.),
            ((f32::from(viewport.height) - title_bar_h) / zoom - 32. - 40. - 44. - 24.).max(120.),
        );
        let dock_back = self.store.clone();
        let bar_title = format!("horo — {room_name}");
        v_flex()
            .id("call-popout-window")
            .size_full()
            .bg(palette.app)
            .text_color(palette.text)
            .font_family(palette.body_font.clone())
            .children(crate::views::title_bar::render(bar_title, &palette, window))
            .child(
                v_flex()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .p_4()
                    .gap_3()
                    .child(
                        h_flex()
                            .gap_2()
                            .pl(if cfg!(target_os = "macos") { zpx(64.) } else { zpx(0.) })
                            .items_center()
                            .child(icon("icons/phone-call.svg").size(zpx(16.)).text_color(palette.online))
                            .child(div().flex_1().truncate().font_family(palette.heading_font.clone()).text_lg().font_weight(FontWeight::SEMIBOLD).child(room_name))
                            .child(
                                Button::new("call-popout-dock")
                                    .ghost()
                                    .icon(icon("icons/minimize-2.svg"))
                                    .tooltip("dock back into main window")
                                    .on_click(move |_, window, cx| {
                                        dock_back.update(cx, |s, cx| s.set_call_popped_out(false, cx));
                                        window.remove_window();
                                    }),
                            ),
                    )
                    .child(stage(&call, &self.store, &palette, true, area, cx))
                    .child(h_flex().flex_none().justify_center().child(controls(&self.store, &call, "popout")))
                    .children(mixer(&self.store, &palette, window, cx))
                    .children(stats_popover(&self.store, &palette, cx))
                    .children(participant_menu(&self.store, &palette, window, cx)),
            )
            .into_any_element()
    }
}

/// Open the active call in a separate OS window.
pub fn open_popout_window(store: Entity<Store>, cx: &mut App) {
    let room_name = {
        let s = store.read(cx);
        let Some(call) = s.call.as_ref().filter(|c| c.is_live()) else { return };
        if call.popped_out {
            return;
        }
        s.rooms.iter().find(|r| r.id == call.room_id).map(|r| r.name.clone()).unwrap_or_else(|| "call".into())
    };
    store.update(cx, |s, cx| s.set_call_popped_out(true, cx));
    let bounds = gpui::Bounds::centered(None, gpui::size(gpui::px(640.), gpui::px(460.)), cx);
    let options = gpui::WindowOptions {
        window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
        titlebar: Some(gpui::TitlebarOptions {
            title: Some(format!("horo — {room_name}").into()),
            appears_transparent: true,
            traffic_light_position: Some(gpui::point(gpui::px(14.), gpui::px(14.))),
        }),
        window_min_size: Some(gpui::size(gpui::px(360.), gpui::px(280.))),
        app_id: Some("horo".into()),
        ..Default::default()
    };
    let s_for_win = store.clone();
    if cx
        .open_window(options, move |window, cx| {
            let view = cx.new(|cx| CallPopoutWindow::new(s_for_win, cx));
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
        .is_err()
    {
        store.update(cx, |s, cx| s.set_call_popped_out(false, cx));
    }
}

/// The call filling the window: its tiles as big as they'll go, and its
/// controls under them. Escape (or the button) puts it back.
pub fn fullscreen(store: &Entity<Store>, palette: &Palette, window: &gpui::Window, cx: &mut App) -> Option<AnyElement> {
    let state = store.read(cx);
    let call = state.call.clone().filter(|c| c.fullscreen && c.is_live())?;
    // The window in design pixels, less the padding, the title row, the
    // controls and the gaps between them.
    let viewport = room_for_call(window);
    let area = (viewport.0 - 32., viewport.1 - 32. - 40. - 44. - 24.);
    let room_name = state.rooms.iter().find(|r| r.id == call.room_id).map(|r| r.name.clone()).unwrap_or_else(|| call.room_id.clone());
    let back = store.clone();
    Some(
        v_flex()
            .id("call-fullscreen")
            .absolute()
            .inset_0()
            .occlude()
            .bg(palette.app)
            .p_4()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    // Clear of the window's traffic lights on macOS.
                    .pl(if cfg!(target_os = "macos") { zpx(64.) } else { zpx(0.) })
                    .child(icon("icons/phone-call.svg").size(zpx(16.)).text_color(palette.online))
                    .child(div().flex_1().truncate().font_family(palette.heading_font.clone()).text_lg().font_weight(FontWeight::SEMIBOLD).child(room_name))
                    .child(
                        Button::new("call-shrink")
                            .ghost()
                            .icon(icon("icons/minimize-2.svg"))
                            .tooltip("back to the room (esc)")
                            .on_click(move |_, _, cx| back.update(cx, |s, cx| s.set_call_fullscreen(false, cx))),
                    ),
            )
            .child(stage(&call, store, palette, true, area, cx))
            .child(h_flex().justify_center().child(controls(store, &call, "full")))
            .into_any_element(),
    )
}

/// Draggable `0%–200%` volume slider with scale labels. Double-clicking
/// anywhere on the slider resets it to the default (`100%`).
fn volume_slider(
    slider: &Entity<gpui_component::slider::SliderState>,
    palette: &Palette,
    on_reset: impl Fn(&mut gpui::Window, &mut App) + 'static,
) -> impl IntoElement {
    let slider_reset = slider.clone();
    v_flex()
        .gap(zpx(2.))
        .child(
            div()
                .mx(gpui::px(-8.))
                .px(gpui::px(8.))
                .capture_any_mouse_down(move |event: &gpui::MouseDownEvent, window, cx| {
                    if event.button == gpui::MouseButton::Left && event.click_count >= 2 {
                        cx.stop_propagation();
                        slider_reset.update(cx, |s, cx| s.set_value(1.0, window, cx));
                        on_reset(window, cx);
                    }
                })
                .child(Slider::new(slider)),
        )
        .child(
            h_flex()
                .justify_between()
                .text_size(text(9.5))
                .text_color(palette.text_tertiary)
                .child("0%")
                .child("100%")
                .child("200%"),
        )
}

/// Right-click context menu for a remote call participant: smooth draggable
/// volume slider (`0%–200%`), optional separate screen-share audio slider,
/// local mute, reset, full mixer shortcut, and profile.
pub fn participant_menu(store: &Entity<Store>, palette: &Palette, window: &mut gpui::Window, cx: &mut App) -> Option<AnyElement> {
    let target = store.read(cx).call_participant_menu.clone()?;
    let call = store.read(cx).call.clone().filter(|c| c.is_live())?;
    let vol = call.participant_volumes.get(&target.identity).copied().unwrap_or(1.0);
    let pct = (vol * 100.0).round() as u32;
    let muted = vol <= 0.001;
    let slider = store.update(cx, |s, cx| s.call_volume_slider(&target.identity, cx));
    if (slider.read(cx).value().start() - vol).abs() > 0.005 {
        slider.update(cx, |s, cx| s.set_value(vol, window, cx));
    }

    let has_screen = call
        .participants
        .iter()
        .any(|p| p.identity == target.identity && (p.screen || p.screen_audio))
        || call.screen_audio_volumes.contains_key(&target.identity);
    let screen_vol = call.screen_audio_volumes.get(&target.identity).copied().unwrap_or(1.0);
    let screen_pct = (screen_vol * 100.0).round() as u32;
    let screen_muted = screen_vol <= 0.001;
    let screen_slider = has_screen.then(|| {
        let s = store.update(cx, |st, cx| st.call_screen_volume_slider(&target.identity, cx));
        if (s.read(cx).value().start() - screen_vol).abs() > 0.005 {
            s.update(cx, |st, cx| st.set_value(screen_vol, window, cx));
        }
        s
    });

    let face = avatar(&target.user_id, &target.name, target.avatar.as_deref(), zpx(22.), cx);
    let (close_out, s_mute, s_vol_reset, s_screen_mute, s_screen_reset, s_reset, s_mixer, s_profile) = (
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
    );
    let (id_mute, id_vol_reset, id_screen_mute, id_screen_reset, id_reset, uid_profile) = (
        target.identity.clone(),
        target.identity.clone(),
        target.identity.clone(),
        target.identity.clone(),
        target.identity.clone(),
        target.user_id.clone(),
    );
    let at = target.at;

    let card = menu::frame("call-participant-menu", palette)
        .when(cfg!(desktop), |d| d.w(zpx(248.)))
        .on_mouse_down_out(move |_, _, cx| close_out.update(cx, |s, cx| s.close_participant_menu(cx)))
        .child(
            v_flex()
                .gap(zpx(8.))
                .px(space(10.))
                .pt(space(8.))
                .pb(space(6.))
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap(space(8.))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap(space(7.))
                                .child(face)
                                .child(div().truncate().text_xs().font_weight(FontWeight::BOLD).text_color(palette.text).child(target.name)),
                        )
                        .child(
                            div()
                                .font_family(palette.mono_font.clone())
                                .text_size(text(11.))
                                .text_color(if muted {
                                    palette.danger
                                } else if pct > 100 {
                                    palette.idle
                                } else {
                                    palette.text_secondary
                                })
                                .child(if muted { "muted".to_owned() } else { format!("{pct}%") }),
                        ),
                )
                .child(volume_slider(&slider, palette, move |_, cx| {
                    let id = id_vol_reset.clone();
                    s_vol_reset.update(cx, |s, cx| s.set_participant_volume(id, 1.0, cx));
                }))
                .when_some(screen_slider, |col, screen_slider| {
                    col.child(
                        v_flex()
                            .gap(zpx(4.))
                            .pt(zpx(4.))
                            .border_t_1()
                            .border_color(palette.border_subtle)
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(space(8.))
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap(zpx(5.))
                                            .child(icon("icons/screen-share.svg").size(zpx(12.)).text_color(palette.text_tertiary))
                                            .child(div().text_xs().text_color(palette.text_secondary).child("screen audio")),
                                    )
                                    .child(
                                        div()
                                            .id("pmenu-screen-mute-pill")
                                            .px(space(6.))
                                            .py(zpx(1.))
                                            .rounded(corner(5.))
                                            .cursor_pointer()
                                            .hover(|d| d.bg(palette.raised))
                                            .font_family(palette.mono_font.clone())
                                            .text_size(text(11.))
                                            .text_color(if screen_muted {
                                                palette.danger
                                            } else if screen_pct > 100 {
                                                palette.idle
                                            } else {
                                                palette.text_secondary
                                            })
                                            .child(if screen_muted { "muted".to_owned() } else { format!("{screen_pct}%") })
                                            .on_click(move |_, _, cx| {
                                                let id = id_screen_mute.clone();
                                                s_screen_mute.update(cx, |s, cx| s.set_screen_audio_volume(id, if screen_muted { 1.0 } else { 0.0 }, cx));
                                            }),
                                    ),
                            )
                            .child(volume_slider(&screen_slider, palette, move |_, cx| {
                                let id = id_screen_reset.clone();
                                s_screen_reset.update(cx, |s, cx| s.set_screen_audio_volume(id, 1.0, cx));
                            })),
                    )
                }),
        )
        .child(menu::separator(palette))
        .child(
            menu::item("pmenu-mute", "mute for me", true, Some(muted), palette).on_click(move |_, _, cx| {
                let id = id_mute.clone();
                s_mute.update(cx, |s, cx| s.set_participant_volume(id, if muted { 1.0 } else { 0.0 }, cx));
            }),
        )
        .when(pct != 100 || (has_screen && screen_pct != 100), |d| {
            d.child(
                menu::item("pmenu-reset", "reset volume to 100%", true, Some(false), palette).on_click(move |_, _, cx| {
                    let id = id_reset.clone();
                    s_reset.update(cx, |s, cx| {
                        s.set_participant_volume(id.clone(), 1.0, cx);
                        s.set_screen_audio_volume(id, 1.0, cx);
                    });
                }),
            )
        })
        .child(menu::separator(palette))
        .child(
            menu::item("pmenu-mixer", "open volume mixer…", true, None, palette).on_click(move |_, _, cx| {
                s_mixer.update(cx, |s, cx| s.open_call_mixer(cx));
            }),
        )
        .child(
            menu::item("pmenu-profile", "view profile", true, None, palette).on_click(move |_, _, cx| {
                let uid = uid_profile.clone();
                s_profile.update(cx, |s, cx| {
                    s.close_participant_menu(cx);
                    s.open_profile(uid, at, None, cx);
                });
            }),
        );

    Some(menu::place(at, card))
}

/// Floating per-user volume mixer popover (`0%–200%` draggable slider + local mute per speaker,
/// plus a separate screen-share audio slider when someone is sharing their screen),
/// accessible from the call controls or any participant's right-click context menu.
pub fn mixer(store: &Entity<Store>, palette: &Palette, window: &mut gpui::Window, cx: &mut App) -> Option<AnyElement> {
    let (call, profiles) = {
        let state = store.read(cx);
        let call = state.call.clone().filter(|c| c.is_live() && c.mixer_open)?;
        (call, state.profiles.clone())
    };
    let own_identity = call.identity.clone();
    let list = people(&call, &profiles);
    let remotes: Vec<Person> = list
        .into_iter()
        .filter(|p| p.identity.as_deref() != own_identity.as_deref())
        .collect();
    let any_custom = call.participant_volumes.values().any(|&v| (v - 1.0).abs() > 0.01)
        || call.screen_audio_volumes.values().any(|&v| (v - 1.0).abs() > 0.01);
    let close_out = store.clone();
    let close_btn = store.clone();
    let reset_store = store.clone();

    let rows: AnyElement = if remotes.is_empty() {
        div()
            .py(space(20.))
            .text_center()
            .text_xs()
            .text_color(palette.text_tertiary)
            .child("waiting for others to join the call…")
            .into_any_element()
    } else {
        v_flex()
            .gap(space(10.))
            .children(remotes.into_iter().enumerate().map(|(ix, p)| {
                let id = p.identity.clone().unwrap_or_else(|| p.user_id.clone());
                let vol = call.participant_volumes.get(&id).copied().unwrap_or(1.0);
                let pct = (vol * 100.0).round() as u32;
                let muted = vol <= 0.001;
                let slider = store.update(cx, |s, cx| s.call_volume_slider(&id, cx));
                if (slider.read(cx).value().start() - vol).abs() > 0.005 {
                    slider.update(cx, |s, cx| s.set_value(vol, window, cx));
                }
                let has_screen = p.screen || p.screen_audio || call.screen_audio_volumes.contains_key(&id);
                let screen_vol = call.screen_audio_volumes.get(&id).copied().unwrap_or(1.0);
                let screen_pct = (screen_vol * 100.0).round() as u32;
                let screen_muted = screen_vol <= 0.001;
                let screen_slider = has_screen.then(|| {
                    let s = store.update(cx, |st, cx| st.call_screen_volume_slider(&id, cx));
                    if (s.read(cx).value().start() - screen_vol).abs() > 0.005 {
                        s.update(cx, |st, cx| st.set_value(screen_vol, window, cx));
                    }
                    s
                });
                let face = avatar(&p.user_id, &p.real_name, p.avatar.as_deref(), zpx(26.), cx);
                let s_mute = store.clone();
                let s_vol_reset = store.clone();
                let s_screen_mute = store.clone();
                let s_screen_reset = store.clone();
                let id_mute = id.clone();
                let id_vol_reset = id.clone();
                let id_screen_mute = id.clone();
                let id_screen_reset = id.clone();

                v_flex()
                    .gap(zpx(6.))
                    .p(space(9.))
                    .rounded(corner(12.))
                    .bg(palette.app)
                    .border_1()
                    .border_color(if p.speaking { palette.online } else { palette.border_subtle })
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap(space(8.))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap(space(8.))
                                    .child(face)
                                    .child(div().truncate().text_xs().font_weight(FontWeight::BOLD).text_color(palette.text).child(p.name)),
                            )
                            .child(
                                div()
                                    .id(("mix-mute", ix))
                                    .px(space(7.))
                                    .py(zpx(2.))
                                    .rounded(corner(6.))
                                    .cursor_pointer()
                                    .bg(if muted { Hsla { a: 0.16, ..palette.danger } } else { palette.card })
                                    .hover(|d| d.bg(palette.raised))
                                    .font_family(palette.mono_font.clone())
                                    .text_size(text(10.5))
                                    .text_color(if muted {
                                        palette.danger
                                    } else if pct > 100 {
                                        palette.idle
                                    } else {
                                        palette.text_secondary
                                    })
                                    .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("click to mute / unmute voice locally").build(window, cx))
                                    .child(if muted { "muted".to_owned() } else { format!("{pct}%") })
                                    .on_click(move |_, _, cx| {
                                        let id = id_mute.clone();
                                        s_mute.update(cx, |s, cx| s.set_participant_volume(id, if muted { 1.0 } else { 0.0 }, cx));
                                    }),
                            ),
                    )
                    .child(volume_slider(&slider, palette, move |_, cx| {
                        let id = id_vol_reset.clone();
                        s_vol_reset.update(cx, |s, cx| s.set_participant_volume(id, 1.0, cx));
                    }))
                    .when_some(screen_slider, |card, screen_slider| {
                        card.child(
                            v_flex()
                                .gap(zpx(4.))
                                .pt(zpx(6.))
                                .border_t_1()
                                .border_color(palette.border_subtle)
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(space(8.))
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .gap(zpx(5.))
                                                .child(icon("icons/screen-share.svg").size(zpx(12.)).text_color(palette.text_tertiary))
                                                .child(div().text_xs().text_color(palette.text_secondary).child("screen audio")),
                                        )
                                        .child(
                                            div()
                                                .id(("mix-screen-mute", ix))
                                                .px(space(7.))
                                                .py(zpx(2.))
                                                .rounded(corner(6.))
                                                .cursor_pointer()
                                                .bg(if screen_muted { Hsla { a: 0.16, ..palette.danger } } else { palette.card })
                                                .hover(|d| d.bg(palette.raised))
                                                .font_family(palette.mono_font.clone())
                                                .text_size(text(10.5))
                                                .text_color(if screen_muted {
                                                    palette.danger
                                                } else if screen_pct > 100 {
                                                    palette.idle
                                                } else {
                                                    palette.text_secondary
                                                })
                                                .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("click to mute / unmute screen audio locally").build(window, cx))
                                                .child(if screen_muted { "muted".to_owned() } else { format!("{screen_pct}%") })
                                                .on_click(move |_, _, cx| {
                                                    let id = id_screen_mute.clone();
                                                    s_screen_mute.update(cx, |s, cx| s.set_screen_audio_volume(id, if screen_muted { 1.0 } else { 0.0 }, cx));
                                                }),
                                        ),
                                )
                                .child(volume_slider(&screen_slider, palette, move |_, cx| {
                                    let id = id_screen_reset.clone();
                                    s_screen_reset.update(cx, |s, cx| s.set_screen_audio_volume(id, 1.0, cx));
                                })),
                        )
                    })
            }))
            .into_any_element()
    };

    Some(
        v_flex()
            .id("call-mixer-popover")
            .occlude()
            .absolute()
            .bottom(space(78.))
            .right(space(18.))
            .w(zpx(320.))
            .max_h(zpx(400.))
            .rounded(corner(16.))
            .bg(palette.card)
            .border_1()
            .border_color(palette.border)
            .shadow_lg()
            .overflow_hidden()
            .on_mouse_down_out(move |_, _, cx| close_after_press(&close_out, cx, Store::close_call_mixer))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .px(space(14.))
                    .py(space(10.))
                    .border_b_1()
                    .border_color(palette.border_subtle)
                    .child(div().text_sm().font_weight(FontWeight::BOLD).text_color(palette.text).child("volume mixer"))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(space(6.))
                            .when(any_custom, |row| {
                                row.child(
                                    div()
                                        .id("mix-reset-all")
                                        .px(space(7.))
                                        .py(zpx(2.))
                                        .rounded(corner(6.))
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(palette.accent)
                                        .hover(|d| d.bg(palette.raised))
                                        .child("reset")
                                        .on_click(move |_, _, cx| reset_store.update(cx, |s, cx| s.reset_participant_volumes(cx))),
                                )
                            })
                            .child(
                                div()
                                    .id("mix-close")
                                    .px(space(6.))
                                    .py(zpx(2.))
                                    .rounded(corner(6.))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(palette.text_tertiary)
                                    .hover(|d| d.bg(palette.raised).text_color(palette.text))
                                    .child("✕")
                                    .on_click(move |_, _, cx| close_btn.update(cx, |s, cx| s.close_call_mixer(cx))),
                            ),
                    ),
            )
            .child(div().id("mix-scroll").flex_1().min_h_0().overflow_y_scroll().p(space(10.)).child(rows))
            .map(|card| motion::rise_absolute("call-mixer-in", card, gpui::px(0.)))
            .into_any_element(),
    )
}

/// Floating connection stats popover (jitter buffer delay, packet loss, echo
/// canceller status, and active streams).
/// Floating call soundboard popover with one-click built-in sound pads.
pub fn soundboard_popover(store: &Entity<Store>, palette: &Palette, cx: &mut App) -> Option<AnyElement> {
    let (open, muted) = {
        let state = store.read(cx);
        let open = state.call.as_ref().is_some_and(|c| c.is_live() && c.soundboard_open);
        (open, state.prefs.soundboard_muted)
    };
    if !open {
        return None;
    }
    let close_out = store.clone();
    let close_btn = store.clone();
    let mute_store = store.clone();
    let mut grid = v_flex().gap(space(6.));
    for pair in crate::sounds::SOUNDBOARD_PRESETS.chunks(2) {
        let mut row = h_flex().gap(space(6.));
        for &(id, name, emoji) in pair {
            let play_store = store.clone();
            row = row.child(
                div()
                    .id(SharedString::from(format!("sb-{id}")))
                    .flex_1()
                    .px(space(10.))
                    .py(space(7.))
                    .rounded(corner(10.))
                    .bg(palette.inset)
                    .border_1()
                    .border_color(palette.border_subtle)
                    .cursor_pointer()
                    .hover(|d| d.border_color(palette.accent).bg(palette.card))
                    .on_click(move |_, _, cx| {
                        play_store.update(cx, |s, cx| s.play_soundboard_preset(id, cx));
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .gap(space(6.))
                            .child(div().text_sm().child(emoji))
                            .child(div().text_xs().text_color(palette.text).truncate().child(name)),
                    ),
            );
        }
        grid = grid.child(row);
    }

    Some(
        div()
            .id("call-soundboard-popover")
            .occlude()
            .absolute()
            .right(space(22.))
            .bottom(space(78.))
            .w(zpx(270.))
            .p(space(12.))
            .rounded(corner(16.))
            .bg(palette.raised)
            .border_1()
            .border_color(palette.border)
            .shadow_lg()
            .on_mouse_down_out(move |_, _, cx| close_after_press(&close_out, cx, Store::close_call_soundboard))
            .child(
                v_flex()
                    .gap(space(10.))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_xs().font_weight(FontWeight::BOLD).text_color(palette.text).child("soundboard"))
                            .child(
                                h_flex()
                                    .gap(space(6.))
                                    .items_center()
                                    .child(
                                        Button::new("sb-mute-toggle")
                                            .small()
                                            .ghost()
                                            .label(if muted { "unmute" } else { "mute" })
                                            .on_click(move |_, _, cx| {
                                                mute_store.update(cx, |s, cx| s.update_prefs(|p| p.soundboard_muted = !muted, cx));
                                            }),
                                    )
                                    .child(
                                        div()
                                            .id("sb-close")
                                            .px(space(6.))
                                            .py(zpx(2.))
                                            .rounded(corner(6.))
                                            .cursor_pointer()
                                            .text_xs()
                                            .text_color(palette.text_tertiary)
                                            .hover(|d| d.bg(palette.inset).text_color(palette.text))
                                            .child("✕")
                                            .on_click(move |_, _, cx| close_btn.update(cx, |s, cx| s.close_call_soundboard(cx))),
                                    ),
                            ),
                    )
                    .child(grid),
            )
            .map(|card| motion::rise_absolute("call-soundboard-in", card, gpui::px(0.)))
            .into_any_element(),
    )
}

pub fn stats_popover(store: &Entity<Store>, palette: &Palette, cx: &mut App) -> Option<AnyElement> {
    let open = store.read(cx).call.as_ref().is_some_and(|c| c.is_live() && c.stats_open);
    if !open {
        return None;
    }
    let stats = store.read(cx).call_stats_snapshot()?;
    let (status_label, status_color) = match &stats.status {
        CallStatus::Connected => ("connected", palette.online),
        CallStatus::Connecting => ("connecting…", palette.idle),
        CallStatus::Reconnecting => ("reconnecting…", palette.idle),
        CallStatus::Failed(_) => ("disconnected", palette.danger),
    };
    let total = stats.packets_received + stats.packets_lost;
    let loss_pct = if total > 0 { (stats.packets_lost as f64 / total as f64) * 100.0 } else { 0.0 };
    let echo_label = match (stats.echo_cancelling, stats.echo_delay_ms) {
        (true, Some(ms)) => format!("active ({ms} ms)"),
        (true, None) => "active".to_owned(),
        (false, _) => "off".to_owned(),
    };
    let row = |label: &'static str, value: String, color: Hsla| {
        h_flex()
            .items_center()
            .justify_between()
            .child(div().text_xs().text_color(palette.text_tertiary).child(label))
            .child(div().font_family(palette.mono_font.clone()).text_xs().text_color(color).child(value))
    };
    let close_out = store.clone();
    let close_btn = store.clone();

    Some(
        v_flex()
            .id("call-stats-popover")
            .occlude()
            .absolute()
            .bottom(space(78.))
            .right(space(18.))
            .w(zpx(270.))
            .rounded(corner(16.))
            .bg(palette.card)
            .border_1()
            .border_color(palette.border)
            .shadow_lg()
            .overflow_hidden()
            .on_mouse_down_out(move |_, _, cx| close_after_press(&close_out, cx, Store::close_call_stats))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .px(space(14.))
                    .py(space(10.))
                    .border_b_1()
                    .border_color(palette.border_subtle)
                    .child(div().text_sm().font_weight(FontWeight::BOLD).text_color(palette.text).child("connection info"))
                    .child(
                        div()
                            .id("stats-close")
                            .px(space(6.))
                            .py(zpx(2.))
                            .rounded(corner(6.))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(palette.text_tertiary)
                            .hover(|d| d.bg(palette.raised).text_color(palette.text))
                            .child("✕")
                            .on_click(move |_, _, cx| close_btn.update(cx, |s, cx| s.close_call_stats(cx))),
                    ),
            )
            .child(
                v_flex()
                    .gap(zpx(8.))
                    .p(space(12.))
                    .child(row("status", status_label.to_owned(), status_color))
                    .child(row("audio codec", "Opus · 48 kHz".to_owned(), palette.text_secondary))
                    .child(row("jitter buffer", format!("{} ms", stats.jitter_ms), if stats.jitter_ms > 120 { palette.idle } else { palette.text_secondary }))
                    .child(row("packet loss", format!("{loss_pct:.1}% ({}/{total})", stats.packets_lost), if loss_pct > 2.0 { palette.danger } else { palette.text_secondary }))
                    .child(row("echo canceller", echo_label, palette.text_secondary))
                    .child(row("remote audio tracks", stats.tracks.to_string(), palette.text_secondary))
                    .child(row("video streams", stats.video_streams.to_string(), palette.text_secondary)),
            )
            .map(|card| motion::rise_absolute("call-stats-in", card, gpui::px(0.)))
            .into_any_element(),
    )
}

/// Close a popover pressed outside of, but after the press: its own button has
/// to find it still open, or it would open it again.
fn close_after_press(store: &Entity<Store>, cx: &mut App, close: fn(&mut Store, &mut gpui::Context<Store>)) {
    let store = store.clone();
    cx.defer(move |cx| store.update(cx, close));
}

/// A popover's button: it acts on the press, as the popover is closed by the
/// time of the click. A keyboard only clicks.
fn on_press(button: Button, store: Entity<Store>, toggle: fn(&mut Store, &mut gpui::Context<Store>)) -> Button {
    let by_key = store.clone();
    button.on_mouse_down(gpui::MouseButton::Left, move |_, _, cx| store.update(cx, toggle)).on_click(move |click, _, cx| {
        if click.is_keyboard() {
            by_key.update(cx, toggle);
        }
    })
}

/// Our camera, screen, microphone, hearing, volume mixer and the way out.
fn controls(store: &Entity<Store>, call: &CallView, prefix: &'static str) -> gpui::Div {
    let row = h_flex().gap_1();
    #[cfg(screen_share)]
    let row = {
        let (share, sharing) = (store.clone(), call.sharing);
        row.child(
            Button::new(SharedString::from(format!("{prefix}-call-screen")))
                .ghost()
                .icon(icon(if sharing { "icons/screen-share-off.svg" } else { "icons/screen-share.svg" }))
                .tooltip(if sharing { "stop sharing your screen" } else { "share your screen" })
                .when(sharing, |b| b.primary())
                .on_click(move |_, _, cx| share.update(cx, |s, cx| s.set_call_screen(!sharing, cx))),
        )
    };
    #[cfg(camera)]
    let row = {
        let (camera, camera_on) = (store.clone(), call.camera);
        row.child(
            Button::new(SharedString::from(format!("{prefix}-call-camera")))
                .ghost()
                .icon(icon(if camera_on { "icons/video.svg" } else { "icons/video-off.svg" }))
                .tooltip(if camera_on { "turn your camera off" } else { "turn your camera on" })
                .when(camera_on, |b| b.primary())
                .on_click(move |_, _, cx| camera.update(cx, |s, cx| s.set_call_camera(!camera_on, cx))),
        )
    };
    #[cfg(all(camera, not(desktop)))]
    let row = {
        let flip = store.clone();
        row.when(call.camera, |row| {
            row.child(
                Button::new(SharedString::from(format!("{prefix}-call-flip")))
                    .ghost()
                    .icon(icon("icons/switch-camera.svg"))
                    .tooltip("use the other camera")
                    .on_click(move |_, _, cx| flip.update(cx, |s, cx| s.flip_call_camera(cx))),
            )
        })
    };
    let (mute, deafen, sb_store, mixer_store, stats_store, leave) =
        (store.clone(), store.clone(), store.clone(), store.clone(), store.clone(), store.clone());
    let (muted, deafened, sb_open, mixer_open, stats_open) = (call.muted, call.deafened, call.soundboard_open, call.mixer_open, call.stats_open);
    row.child(
        Button::new(SharedString::from(format!("{prefix}-call-mute")))
            .ghost()
            .icon(icon(if muted { "icons/mic-off.svg" } else { "icons/mic.svg" }))
            .tooltip(if muted { "unmute" } else { "mute" })
            .when(muted, |b| b.danger())
            .on_click(move |_, _, cx| mute.update(cx, |s, cx| s.set_call_muted(!muted, cx))),
    )
    .child(
        Button::new(SharedString::from(format!("{prefix}-call-deafen")))
            .ghost()
            .icon(icon(if deafened { "icons/headphone-off.svg" } else { "icons/headphones.svg" }))
            .tooltip(if deafened { "undeafen" } else { "deafen" })
            .when(deafened, |b| b.danger())
            .on_click(move |_, _, cx| deafen.update(cx, |s, cx| s.set_call_deafened(!deafened, cx))),
    )
    .child(
        Button::new(SharedString::from(format!("{prefix}-call-soundboard")))
            .ghost()
            .icon(icon("icons/bell.svg"))
            .tooltip("soundboard")
            .when(sb_open, |b| b.primary())
            .map(|b| on_press(b, sb_store, Store::toggle_call_soundboard)),
    )
    .child(
        Button::new(SharedString::from(format!("{prefix}-call-mixer")))
            .ghost()
            .icon(gpui_component::Icon::new(gpui_component::IconName::Settings2))
            .tooltip("per-user volume mixer")
            .when(mixer_open, |b| b.primary())
            .map(|b| on_press(b, mixer_store, Store::toggle_call_mixer)),
    )
    .child(
        Button::new(SharedString::from(format!("{prefix}-call-stats")))
            .ghost()
            .icon(gpui_component::Icon::new(gpui_component::IconName::Info))
            .tooltip("connection stats")
            .when(stats_open, |b| b.primary())
            .map(|b| on_press(b, stats_store, Store::toggle_call_stats)),
    )
    .child(
        Button::new(SharedString::from(format!("{prefix}-call-leave")))
            .danger()
            .icon(icon("icons/phone-off.svg"))
            .tooltip("leave the call")
            .on_click(move |_, _, cx| leave.update(cx, |s, cx| s.leave_call(cx))),
    )
}

/// Someone's camera (or screen, under its key), as an element filling its
/// tile: on macOS and iOS a surface over the newest picture (converted once per
/// picture, off the main thread, not once per redraw).
#[cfg(apple)]
fn camera_picture(screens: &horo_rtc::call::Screens, identity: &str, fit: gpui::ObjectFit, _radius: gpui::Pixels, _cx: &mut App) -> Option<AnyElement> {
    use std::{cell::RefCell, collections::HashMap};
    type Converted = (u64, objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>);
    thread_local! {
        static CONVERTED: RefCell<HashMap<String, Converted>> = RefCell::new(HashMap::new());
    }
    let Some(picture) = screens.get(identity) else {
        CONVERTED.with_borrow_mut(|cache| {
            cache.remove(identity);
        });
        return None;
    };
    // Made ready on the thread that decoded it (see `frames`).
    if let Some(surface) = picture.display.as_ref().and_then(|d| d.downcast_ref::<crate::frames::Surface>()) {
        return Some(gpui::surface(surface.0.clone()).size_full().object_fit(fit).into_any_element());
    }
    let buffer = CONVERTED.with_borrow_mut(|cache| {
        match cache.get(identity) {
            Some((seq, buffer)) if *seq == picture.seq => Some(buffer.clone()),
            _ => {
                let buffer = crate::video::pixel_buffer(&picture.frame)?;
                cache.insert(identity.to_owned(), (picture.seq, buffer.clone()));
                Some(buffer)
            }
        }
    })?;
    Some(gpui::surface(buffer).size_full().object_fit(fit).into_any_element())
}

/// What our camera sees now.
#[cfg(apple)]
fn own_camera(store: &Entity<Store>, fit: gpui::ObjectFit, _radius: gpui::Pixels, cx: &mut App) -> Option<AnyElement> {
    let buffer = store.update(cx, |s, _| s.call_live.as_mut()?.camera.as_mut()?.mirrored_frame())?;
    Some(gpui::surface(buffer).size_full().object_fit(fit).into_any_element())
}

/// Someone's camera (or screen, under its key) everywhere else: a gpui
/// image of the newest picture, made once per picture.
#[cfg(not(apple))]
fn camera_picture(screens: &horo_rtc::call::Screens, identity: &str, fit: gpui::ObjectFit, radius: gpui::Pixels, cx: &mut App) -> Option<AnyElement> {
    use gpui::StyledImage as _;
    let Some(picture) = screens.get(identity) else {
        crate::picture::forget(identity, cx);
        return None;
    };
    let image = crate::picture::image(identity, picture.seq, &picture.frame, false, cx)?;
    Some(gpui::img(image).size_full().object_fit(fit).rounded(radius).into_any_element())
}

/// What our camera sees now, everywhere else.
#[cfg(all(camera, not(apple)))]
fn own_camera(store: &Entity<Store>, fit: gpui::ObjectFit, radius: gpui::Pixels, cx: &mut App) -> Option<AnyElement> {
    use gpui::StyledImage as _;
    let camera = store.read(cx).call_live.as_ref()?.camera.as_ref()?;
    let (seq, frame) = camera.latest()?;
    // A phone's back camera shows what's there, not a mirror of it.
    #[cfg(target_os = "android")]
    let mirror = camera.mirrored();
    #[cfg(not(target_os = "android"))]
    let mirror = true;
    let image = crate::picture::image(crate::call::OWN_CAMERA, seq, &frame, mirror, cx)?;
    Some(gpui::img(image).size_full().object_fit(fit).rounded(radius).into_any_element())
}

/// Where there's no camera to start, nothing.
#[cfg(not(camera))]
fn own_camera(_store: &Entity<Store>, _fit: gpui::ObjectFit, _radius: gpui::Pixels, _cx: &mut App) -> Option<AnyElement> {
    None
}

/// Whether the call has anything to look at: a camera or a shared screen,
/// ours or anyone's.
fn has_video(call: &CallView) -> bool {
    call.camera || call.sharing || call.participants.iter().any(|p| p.camera || p.screen)
}

/// Whether anyone in our call has a camera on (the window then redraws
/// every frame for them).
pub fn any_camera(store: &Entity<Store>, cx: &App) -> bool {
    store.read(cx).call.as_ref().is_some_and(has_video)
}

/// Someone calling you: answer or decline, over everything.
pub fn ringing(store: &Entity<Store>, palette: &Palette, cx: &mut App) -> Option<AnyElement> {
    let state = store.read(cx);
    let incoming = state.incoming.clone()?;
    let room = state.rooms.iter().find(|r| r.id == incoming.room_id).cloned();
    let name = room.as_ref().map(|r| r.name.clone()).unwrap_or_else(|| incoming.room_id.clone());
    let video = room.as_ref().is_some_and(|r| r.is_video_room);
    let picture = avatar_of(room.as_ref().is_some_and(|r| r.is_direct), &incoming.room_id, &name, room.as_ref().and_then(|r| r.avatar_url.as_deref()), zpx(72.), cx);
    let (answer, decline) = (store.clone(), store.clone());
    Some(
        scrim(palette)
            .child(
                v_flex()
                    .w(zpx(320.))
                    .p_6()
                    .gap_4()
                    .items_center()
                    .rounded(zpx(24.))
                    .bg(palette.card)
                    .border_1()
                    .border_color(Hsla { a: 0.5, ..palette.online })
                    .shadow_lg()
                    .child(picture)
                    .child(div().font_family(palette.heading_font.clone()).text_size(zpx(24.)).font_weight(FontWeight::SEMIBOLD).child(name))
                    .child(div().text_sm().text_color(palette.text_secondary).child(if video { "incoming video call~" } else { "incoming call~" }))
                    .child(
                        h_flex()
                            .gap_3()
                            .child(
                                Button::new("call-decline")
                                    .danger()
                                    .icon(icon("icons/phone-off.svg"))
                                    .label("decline")
                                    .on_click(move |_, _, cx| decline.update(cx, |s, cx| s.stop_ringing(cx))),
                            )
                            .child(
                                Button::new("call-answer")
                                    .primary()
                                    .icon(icon("icons/phone.svg"))
                                    .label("answer")
                                    .on_click(move |_, _, cx| answer.update(cx, |s, cx| s.answer(cx))),
                            ),
                    )
                    .map(|card| motion::rise("ringing-card-in", card)),
            )
            .map(|over| motion::fade("ringing-in", over))
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::{fit, fit_grid, share_out};

    #[test]
    fn tiles_fill_the_window() {
        // One tile on a wide screen is as tall as the room allows.
        assert_eq!(fit(1, 1600., 900.), (1600., 900.));
        // Three on a 16:10 screen: two rows of two beat three across.
        let (w, h) = fit(3, 1600., 1000.);
        assert_eq!((w, h), (796., 447.));
        // Three on a very wide, short area: one row.
        assert_eq!(fit(3, 2400., 500.).0, 794.);
        // Four on a near-square area: two by two.
        let (w, _) = fit(4, 1000., 800.);
        assert_eq!(w, 496.);
    }

    #[test]
    fn a_phones_tiles_share_the_whole_screen() {
        assert_eq!(share_out(1, 360., 640.), ((360., 640.), 1));
        // Two held upright: one over the other; on its side, side by side.
        assert_eq!(share_out(2, 360., 648.), ((360., 320.), 1));
        assert_eq!(share_out(2, 648., 360.), ((320., 360.), 2));
        // Four: two by two.
        assert_eq!(share_out(4, 368., 648.), ((180., 320.), 2));
    }

    #[test]
    fn pip_grid_hysteresis_avoids_flickering_at_boundary() {
        // Near the 1-col vs 2-col boundary for 2 tiles, keeping prev_cols=2
        // prevents flipping to 1 column on tiny height changes.
        let (_, cols) = fit_grid(2, 330., 196., Some(2));
        assert_eq!(cols, 2);
        // Once the window is decisively taller, it switches cleanly to 1 column.
        let (_, cols) = fit_grid(2, 330., 240., Some(2));
        assert_eq!(cols, 1);
    }
}
