//! A room's timeline, read-only for now: messages, day dividers, the read
//! marker, newest at the bottom, older pages fetched as you scroll up.
//!
//! Items come from horo-core's timeline (`timeline::open` for the current
//! ones, then `Event::Timeline` diffs through the [`Store`]); gpui's `list`
//! renders only what's on screen and follows the same diffs as splices, so
//! a new message doesn't re-lay-out the whole history.

use std::{collections::{HashMap, HashSet}, rc::Rc};

use chrono::{DateTime, Local, TimeZone};
use gpui::{
    AnyElement, App, AppContext, Context, Entity, Hsla, EventEmitter, InteractiveElement, KeyDownEvent, ListOffset, StatefulInteractiveElement, FontWeight, IntoElement, ListAlignment, ListState, ParentElement, Render, ScrollDelta, ScrollEvent, ScrollSource, SharedString, Styled, TouchPhase,
    WeakEntity, Window, div, img, linear_color_stop, linear_gradient, list, AnimationExt, prelude::FluentBuilder, StyledImage,
};
use gpui_component::{
    Icon, IconName, h_flex,
    input::{Input, InputEvent, InputState, Position, Textarea, TextareaState},
    v_flex,
};
use horo_core::{
    dto::{ContentDto, Diff, EventItemDto, MediaInfoDto, ReactionDto, RoomMembership, TimelineItemDto, TimelineRowKind, TimelineUpdate},
    matrix::{rooms, spaces::SpaceInvitePreview, timeline},
};
use matrix_sdk::ruma::OwnedRoomId;

use crate::theme::zpx;
use crate::{
    backend::Backend,
    media::Media,
    packs,
    rich::{self, Block},
    store::{Lightbox, LightboxItem, RecordingStarted, Store, apply_diff},
    theme::{Palette, corner, heading, space, text},
    views::{
        avatar::{accent_for, avatar},
        menu, motion,
        content::{self, Open},
        emoji_picker::{EmojiPicker, PickerEvent},
        space_settings::banner_gradient,
        swipe::Tug,
        voice::icon,
    },
};

/// Messages from one sender this close together share a header (Discord's 7m window).
const GROUP_WINDOW_MS: u64 = 7 * 60 * 1000;
/// Fetch older history when this close to the top.
const PAGINATE_WITHIN: usize = 8;
/// Fill pages fetched on open until this many messages show…
const FILL_UNTIL: usize = 30;
/// …but no more than this many, so a room of hidden events can't spin.
const MAX_FILL_PAGES: u32 = 8;
/// Pages fetched, at most, looking for where a restart left a timeline.
const MAX_RESUME_PAGES: u32 = 10;
/// How far a finger pulls a message to the left for letting go to reply to it,
/// and how far it moves at most.
const REPLY_PULL: f32 = 56.;
const REPLY_PULL_MAX: f32 = 84.;

pub struct Timeline {
    room_id: OwnedRoomId,
    /// The thread this is, or `None` for the room's main timeline.
    thread_root: Option<String>,
    /// What the core's updates for this timeline are addressed to.
    key: String,
    store: Entity<Store>,
    /// Parsed `formatted_body`s, by their HTML.
    rich: HashMap<String, Rc<Vec<Block>>>,
    items: Vec<TimelineItemDto>,
    list: ListState,
    /// The zoom the rows were last measured at.
    zoom_epoch: u64,
    /// The initial items are in; until then diffs wait in `early`.
    loaded: bool,
    early: Vec<Vec<Diff<TimelineItemDto>>>,
    paginating: bool,
    at_start: bool,
    /// Showing what's around an old message: newer ones are being fetched,
    /// or there are none newer.
    paginating_forward: bool,
    at_end: bool,
    /// Pages fetched to fill the screen since the room opened.
    fill_pages: u32,
    /// Pages fetched looking for where a restart left this timeline.
    resume_pages: u32,
    error: Option<SharedString>,
    /// A read marker is due to go out shortly.
    marking_read: bool,
    /// The room's unread count when last looked at.
    unread: u64,
    /// The message whose delete button is asking "sure?".
    confirm_delete: Option<String>,
    /// The last action on a message that failed.
    notice: Option<SharedString>,
    /// The emoji picker, open for reacting to a message: which, where.
    picker: Option<(String, gpui::Point<gpui::Pixels>, Entity<EmojiPicker>)>,
    /// The video or sound playing in its message (one at a time).
    playing: Option<InlineMedia>,
    /// A message's right-click menu: which, and where.
    menu: Option<(String, gpui::Point<gpui::Pixels>)>,
    /// Messages whose spoilers the reader has clicked to reveal.
    revealed_spoilers: HashSet<String>,
    /// Remote GIFs the reader has clicked to load, by URL: not by message,
    /// as an edit can point the same message at another server.
    loaded_gifs: HashSet<String>,
    /// True when the viewport is scrolled up away from the newest messages.
    scrolled_up: bool,
    /// In-room message search (⌘F / Ctrl+F).
    search: Option<Entity<InputState>>,
    search_matches: Vec<usize>,
    search_cursor: usize,
    /// How many older history pages we've auto-loaded for the current search.
    search_pages: u32,
    /// Pinned messages popover (`m.room.pinned_events`).
    pins_open: bool,
    pins: Option<Vec<TimelineItemDto>>,
    pinned_ids: HashSet<String>,
    /// Which pinned message is shown in the top Telegram-style banner (newest first).
    pin_cursor: usize,
    /// Cached OpenGraph link previews keyed by URL.
    link_previews: HashMap<String, LinkPreviewState>,
    /// Cached rich Matrix Space / room invite previews keyed by raw invite link.
    invite_previews: HashMap<String, InvitePreviewState>,
    /// Invite links currently being joined (shows "Joining…" on the card button).
    joining_invites: HashSet<String>,
    /// A message a finger is pulling aside to reply to it, or let go of.
    replying: Option<(String, Tug)>,
    /// Message currently being edited inline in the timeline.
    editing: Option<InlineEdit>,
    /// Messages that just came in, easing into their places.
    arrivals: motion::Arrivals,
    /// Message text being forwarded to another room/DM, plus its room filter input.
    forwarding: Option<(String, Entity<InputState>)>,
    /// Multi-selected message event IDs (in selection order) for bulk copy / forward / delete.
    selected_events: Vec<String>,
}

struct InlineEdit {
    event_id: String,
    input: Entity<TextareaState>,
    error: Option<SharedString>,
    saving: bool,
}

#[derive(Clone)]
enum LinkPreviewState {
    Loading,
    Ready(horo_core::link_preview::LinkPreview),
    None,
}

#[derive(Clone)]
enum InvitePreviewState {
    Loading,
    Ready(Box<SpaceInvitePreview>),
    None,
}

/// A video or a sound played inside its message: fetched to a file, then
/// played.
struct InlineMedia {
    event_id: String,
    /// The fetched file, for "open in player".
    path: Option<std::path::PathBuf>,
    state: PlayState,
    /// Where the progress bar was last drawn, for a press on it to seek.
    bar: Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
}

enum PlayState {
    Loading,
    /// The system's player: video, and audio other than Ogg/Opus.
    #[cfg(plays_media)]
    Playing(crate::video::VideoPlayer),
    /// horo-rtc's, for Ogg/Opus voice messages, on every platform.
    Voice(horo_rtc::voice::VoicePlayer),
    Failed(SharedString),
}

impl PlayState {
    /// Where it's at and how long it is, once something's playing.
    fn position(&self) -> Option<(f64, f64)> {
        match self {
            #[cfg(plays_media)]
            PlayState::Playing(player) => Some(player.position()),
            PlayState::Voice(player) => Some(player.position()),
            _ => None,
        }
    }

    fn is_playing(&self) -> bool {
        match self {
            #[cfg(plays_media)]
            PlayState::Playing(player) => player.is_playing(),
            PlayState::Voice(player) => player.is_playing(),
            _ => false,
        }
    }

    fn toggle(&self) {
        match self {
            #[cfg(plays_media)]
            PlayState::Playing(player) => player.toggle(),
            PlayState::Voice(player) => player.toggle(),
            _ => {}
        }
    }

    fn pause(&self) {
        match self {
            #[cfg(plays_media)]
            PlayState::Playing(player) if player.is_playing() => player.toggle(),
            PlayState::Voice(player) => player.pause(),
            _ => {}
        }
    }

    fn seek(&self, fraction: f64) {
        match self {
            #[cfg(plays_media)]
            PlayState::Playing(player) => player.seek(fraction),
            PlayState::Voice(player) => player.seek(fraction),
            _ => {}
        }
    }
}

/// What the timeline asks of the composer under it.
#[derive(Debug, Clone)]
pub enum TimelineAction {
    Reply { event_id: String, who: String, preview: String },
    FocusComposer,
}

impl EventEmitter<TimelineAction> for Timeline {}

impl Timeline {
    pub fn new(room_id: OwnedRoomId, thread_root: Option<String>, store: &Entity<Store>, cx: &mut Context<Self>) -> Timeline {
        let key = timeline::timeline_key(&room_id, thread_root.as_deref());
        let list = ListState::new(0, ListAlignment::Bottom, zpx(400.));
        let this = cx.weak_entity();
        list.set_scroll_handler(move |event, _, cx| {
            let visible_end = event.visible_range.end;
            let is_scrolled = event.is_scrolled;
            let paginate = event.visible_range.start < PAGINATE_WITHIN;
            let near_end = event.visible_range.end + PAGINATE_WITHIN >= event.count;
            let _ = this.update(cx, |timeline, cx| {
                // Count real visible messages below the viewport (ignoring hidden
                // call/state bookkeeping items at the tail).
                let tail = timeline.items.get(visible_end.min(timeline.items.len())..).unwrap_or(&[]);
                let below = tail.iter().filter(|i| seen(i) == Seen::Shown).count();
                let next = if !is_scrolled || below <= 2 {
                    false
                } else if below >= 25 {
                    true
                } else {
                    timeline.scrolled_up
                };
                if timeline.scrolled_up != next {
                    timeline.scrolled_up = next;
                    cx.notify();
                }
                // Where we are, for a restart to come back to. Read once the
                // scroll is done: this handler runs while the list holds its
                // own state borrowed, so asking it for its position here panics.
                if is_scrolled {
                    let this = cx.weak_entity();
                    cx.defer(move |cx| {
                        let _ = this.update(cx, |timeline, cx| {
                            let anchor = timeline.anchor();
                            timeline.store.update(cx, |s, _| s.scroll_anchor = anchor);
                        });
                    });
                } else {
                    timeline.store.update(cx, |s, _| s.scroll_anchor = None);
                }
                if paginate {
                    timeline.paginate(cx);
                }
                if near_end {
                    timeline.paginate_forward(cx);
                }
            });
        });
        // Presence dots change with the store, and so does the room's unread
        // count: a reply in a thread that starts further up than what's loaded
        // raises it without changing anything here.
        cx.observe(store, |this, store, cx| {
            let unread = store.read(cx).rooms.iter().find(|r| r.id == this.room_id.as_str()).map_or(0, |r| r.notification_count);
            if unread > std::mem::replace(&mut this.unread, unread) {
                this.mark_read(cx);
            }
            cx.notify();
        })
        .detach();
        // Android's player decodes in its own time: a paused video that was
        // moved along shows its new picture when it's there.
        #[cfg(target_os = "android")]
        crate::frames::observe(cx, |this: &Timeline, _| this.playing.is_some());
        cx.subscribe(store, |this, _, update: &TimelineUpdate, cx| {
            if update.room_id == this.key {
                this.on_update(update.diffs.clone(), cx);
            }
        })
        .detach();
        cx.subscribe(store, |this, _, _: &RecordingStarted, cx| {
            match &this.playing {
                // It would start once it's fetched.
                Some(InlineMedia { state: PlayState::Loading, .. }) => this.playing = None,
                Some(playing) => playing.state.pause(),
                None => return,
            }
            cx.notify();
        })
        .detach();

        let timeline = Timeline {
            room_id: room_id.clone(),
            thread_root: thread_root.clone(),
            key,
            store: store.clone(),
            rich: HashMap::new(),
            items: Vec::new(),
            list,
            loaded: false,
            early: Vec::new(),
            paginating: false,
            at_start: false,
            paginating_forward: false,
            at_end: false,
            fill_pages: 0,
            resume_pages: 0,
            error: None,
            marking_read: false,
            unread: 0,
            confirm_delete: None,
            notice: None,
            picker: None,
            playing: None,
            menu: None,
            revealed_spoilers: HashSet::new(),
            loaded_gifs: HashSet::new(),
            zoom_epoch: 0,
            scrolled_up: false,
            search: None,
            search_matches: Vec::new(),
            search_cursor: 0,
            search_pages: 0,
            pins_open: false,
            pins: None,
            pinned_ids: HashSet::new(),
            pin_cursor: 0,
            link_previews: HashMap::new(),
            invite_previews: HashMap::new(),
            joining_invites: HashSet::new(),
            replying: None,
            editing: None,
            arrivals: motion::Arrivals::default(),
            forwarding: None,
            selected_events: Vec::new(),
        };

        let backend = Backend::global(cx);
        let task = backend.run({
            let (host, state) = (backend.host.clone(), backend.state.clone());
            async move { timeline::open(&host, &state.core().await?, &room_id, thread_root).await }
        });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |timeline, cx| match outcome {
                Ok(Ok(items)) => timeline.loaded(items, cx),
                Ok(Err(e)) => timeline.failed(e.to_string(), cx),
                Err(e) => timeline.failed(e.to_string(), cx),
            })
        })
        .detach();
        timeline
    }

    fn loaded(&mut self, items: Vec<TimelineItemDto>, cx: &mut Context<Self>) {
        self.list.reset(items.len());
        self.items = items;
        self.loaded = true;
        for diffs in std::mem::take(&mut self.early) {
            self.on_update(diffs, cx);
        }
        // The room comes in as one.
        self.arrivals.clear();
        // A fresh room often opens with a handful of events: fill the screen.
        if self.shown_messages() < FILL_UNTIL {
            self.fill_pages = 1;
            self.paginate(cx);
        }
        self.mark_read(cx);
        self.report_people(cx);
        if self.thread_root.is_none() {
            self.load_pins(cx);
        }
        self.store.update(cx, |s, _| s.scroll_anchor = None);
        self.resume_scroll(cx);
        if let Some(target) = self.around().map(str::to_owned) {
            // A little of what came before it in view too.
            if let Some(ix) = self.items.iter().position(|i| i.event.as_ref().and_then(|e| e.event_id.as_deref()) == Some(target.as_str())) {
                self.list.scroll_to(ListOffset { item_ix: ix.saturating_sub(3), offset_in_item: gpui::px(0.) });
            }
            self.paginate_forward(cx);
        }
        if self.search.is_some() {
            self.recompute_search_matches(false, cx);
        }
        cx.notify();
    }

    /// The old message this is a view around, rather than the room's newest
    /// or a thread.
    fn around(&self) -> Option<&str> {
        timeline::around_what(self.thread_root.as_deref()?)
    }

    fn in_thread(&self) -> bool {
        self.thread_root.is_some() && self.around().is_none()
    }

    /// Fetch newer messages, in a view around an old one: the others follow
    /// the room's end by themselves.
    fn paginate_forward(&mut self, cx: &mut Context<Self>) {
        if self.around().is_none() || self.paginating_forward || self.at_end || !self.loaded {
            return;
        }
        self.paginating_forward = true;
        let backend = Backend::global(cx);
        let task = backend.run({
            let (state, room_id, thread) = (backend.state.clone(), self.room_id.clone(), self.thread_root.clone());
            async move { timeline::paginate_forward(&*state.core().await?, &room_id, thread.as_deref()).await }
        });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |timeline, cx| {
                timeline.paginating_forward = false;
                match outcome {
                    Ok(Ok(at_end)) => timeline.at_end = at_end,
                    Ok(Err(e)) => tracing::warn!("paginating {} forward: {e}", timeline.room_id),
                    Err(e) => tracing::warn!("paginating {} forward: {e}", timeline.room_id),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The first message at or below the top of the view, and how far
    /// into it the view starts.
    fn anchor(&self) -> Option<crate::resume::ScrollAnchor> {
        let top = self.list.logical_scroll_top();
        let (ix, event_id) = self.items.iter().enumerate().skip(top.item_ix).find_map(|(ix, i)| Some((ix, i.event.as_ref()?.event_id.clone()?)))?;
        let offset = if ix == top.item_ix { f32::from(top.offset_in_item) } else { 0. };
        Some(crate::resume::ScrollAnchor { timeline: self.key.clone(), event_id, offset })
    }

    /// Scroll back to where a restart left this timeline, paging back
    /// (a few pages at most) until that message is in.
    fn resume_scroll(&mut self, cx: &mut Context<Self>) {
        let Some(anchor) = self.store.read(cx).resume_scroll.clone() else { return };
        if anchor.timeline != self.key {
            // Another timeline opened first: that place is gone.
            self.store.update(cx, |s, _| s.resume_scroll = None);
            return;
        }
        if let Some(ix) = self.items.iter().position(|i| i.event.as_ref().and_then(|e| e.event_id.as_deref()) == Some(anchor.event_id.as_str())) {
            self.list.scroll_to(ListOffset { item_ix: ix, offset_in_item: gpui::px(anchor.offset) });
            self.store.update(cx, |s, _| {
                s.resume_scroll = None;
                s.scroll_anchor = Some(anchor);
            });
            cx.notify();
        } else if self.at_start || self.resume_pages >= MAX_RESUME_PAGES {
            self.store.update(cx, |s, _| s.resume_scroll = None);
        } else if !self.paginating {
            self.resume_pages += 1;
            self.paginate(cx);
        }
    }

    /// Whether the divider or marker at `ix` has nothing drawn under it.
    fn empty_divider(&self, ix: usize) -> bool {
        empty_divider(self.items.get(ix..).unwrap_or_default().iter().map(seen))
    }

    /// Messages actually drawn: not call bookkeeping, dividers or markers.
    fn shown_messages(&self) -> usize {
        self.items.iter().filter_map(|i| i.event.as_deref()).filter(|e| worth_showing(&e.content)).count()
    }

    /// The room or thread is on screen, so what's in it has been seen: move the read
    /// marker (which clears its unread badge), at most once a second.
    fn mark_read(&mut self, cx: &mut Context<Self>) {
        // An old message on screen says nothing about the newest.
        if self.marking_read || self.around().is_some() {
            return;
        }
        self.marking_read = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
            let Ok(task) = this.update(cx, |timeline, cx| {
                timeline.marking_read = false;
                let backend = Backend::global(cx);
                let (state, room_id, thread) = (backend.state.clone(), timeline.room_id.clone(), timeline.thread_root.clone());
                backend.run(async move { timeline::mark_as_read(&*state.core().await?, &room_id, thread.as_deref()).await })
            }) else {
                return;
            };
            if let Ok(Err(e)) = task.await {
                tracing::debug!("marking read: {e}");
            }
        })
        .detach();
    }

    fn failed(&mut self, error: String, cx: &mut Context<Self>) {
        tracing::warn!("timeline {}: {error}", self.room_id);
        self.error = Some(error.into());
        cx.notify();
    }

    fn on_update(&mut self, diffs: Vec<Diff<TimelineItemDto>>, cx: &mut Context<Self>) {
        if !self.loaded {
            self.early.push(diffs);
            return;
        }
        let before = motion::Arrivals::tail(&self.items);
        let anew = diffs.iter().any(|d| matches!(d, Diff::Reset { .. }));
        // The same messages read again: the reader stays where they are, seen
        // from the first message in view.
        let top = self.list.logical_scroll_top();
        let event_id = |i: &TimelineItemDto| i.event.as_ref()?.event_id.clone();
        let place = anew.then(|| self.items.iter().skip(top.item_ix).enumerate().find_map(|(below, i)| Some((below, event_id(i)?)))).flatten();
        if anew {
            self.at_start = false;
            self.at_end = false;
        }
        for diff in diffs {
            if let Some((range, count)) = apply_diff(&mut self.items, diff) {
                // The item after a change can gain or lose its header (it may
                // now continue, or no longer continue, the group above).
                let end = (range.start + count + 1).min(self.items.len());
                let start = range.start;
                self.splice(range, count, cx);
                if range_after(end, self.items.len()) {
                    self.list.remeasure_items(end - 1..end);
                }
                // A message landing in (or leaving) a day can show or hide
                // its divider, and the "new" marker above it.
                let before = &self.items[..start.min(self.items.len())];
                let day = before.iter().rposition(|i| i.kind == TimelineRowKind::DateDivider);
                let marker = self.items.iter().position(|i| i.kind == TimelineRowKind::ReadMarker);
                for ix in [day, marker].into_iter().flatten() {
                    self.list.remeasure_items(ix..ix + 1);
                }
            }
        }
        if let Some((below, id)) = place
            && let Some(ix) = self.items.iter().position(|i| event_id(i).as_ref() == Some(&id))
        {
            self.list.scroll_to(ListOffset { item_ix: ix.saturating_sub(below), ..top });
        }
        if !anew {
            self.arrivals.note(&before, &self.items);
        }
        self.mark_read(cx);
        self.report_people(cx);
        if self.thread_root.is_none() {
            self.load_pins(cx);
        }
        self.resume_scroll(cx);
        if self.search.is_some() {
            self.recompute_search_matches(false, cx);
        }
        cx.notify();
    }

    fn paginate(&mut self, cx: &mut Context<Self>) {
        if self.paginating || self.at_start || !self.loaded {
            return;
        }
        self.paginating = true;
        let backend = Backend::global(cx);
        let task = backend.run({
            let (state, room_id, thread) = (backend.state.clone(), self.room_id.clone(), self.thread_root.clone());
            async move { timeline::paginate_back(&*state.core().await?, &room_id, thread.as_deref()).await }
        });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |timeline, cx| {
                timeline.paginating = false;
                match outcome {
                    Ok(Ok(at_start)) => {
                        timeline.at_start = at_start;
                        // Keep filling while what's shown can't scroll (a room
                        // of call bookkeeping and joins shows almost nothing),
                        // so the reader never needs to scroll an unscrollable
                        // list to ask for more. Capped, as the WebView build's.
                        if !at_start && timeline.fill_pages < MAX_FILL_PAGES && timeline.shown_messages() < FILL_UNTIL {
                            timeline.fill_pages += 1;
                            timeline.paginate(cx);
                        }
                        if timeline.search.is_some() {
                            let had_matches = !timeline.search_matches.is_empty();
                            timeline.recompute_search_matches(!had_matches, cx);
                            if !at_start
                                && timeline.search_matches.is_empty()
                                && timeline.search_pages < MAX_SEARCH_PAGES
                                && timeline.search.as_ref().is_some_and(|s| !s.read(cx).value().trim().is_empty())
                            {
                                timeline.search_pages += 1;
                                timeline.paginate(cx);
                            }
                        }
                        timeline.resume_scroll(cx);
                    }
                    Ok(Err(e)) => tracing::warn!("paginating {}: {e}", timeline.room_id),
                    Err(e) => tracing::warn!("paginating {}: {e}", timeline.room_id),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Close the core's timeline: it streams until closed.
    pub fn close(&self, cx: &App) {
        let backend = Backend::global(cx);
        let (state, room_id, thread) = (backend.state.clone(), self.room_id.clone(), self.thread_root.clone());
        let task = backend.run(async move {
            if let Ok(core) = state.core().await {
                let _ = timeline::close(&core, &room_id, thread.as_deref()).await;
            }
        });
        drop(task);
    }

    /// Open (or refocus) the ⌘F in-room message search bar.
    pub fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.search {
            input.update(cx, |s, cx| s.focus(window, cx));
            cx.notify();
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("search messages in this room…"));
        cx.subscribe(&input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => this.update_search(cx),
            InputEvent::PressEnter { .. } => this.step_search(1, cx),
            _ => {}
        })
        .detach();
        input.update(cx, |s, cx| s.focus(window, cx));
        self.search = Some(input);
        self.search_matches.clear();
        self.search_cursor = 0;
        cx.notify();
    }

    fn close_search(&mut self, cx: &mut Context<Self>) {
        self.search = None;
        self.search_matches.clear();
        self.search_cursor = 0;
        cx.notify();
    }

    fn update_search(&mut self, cx: &mut Context<Self>) {
        self.search_pages = 0;
        self.recompute_search_matches(true, cx);
        let has_query = self.search.as_ref().is_some_and(|s| !s.read(cx).value().trim().is_empty());
        if has_query && self.search_matches.is_empty() && !self.at_start {
            self.search_pages = 1;
            self.paginate(cx);
        }
        cx.notify();
    }

    fn recompute_search_matches(&mut self, scroll_to_first: bool, cx: &mut Context<Self>) {
        let Some(input) = &self.search else { return };
        let raw = input.read(cx).value().trim().to_owned();
        self.search_matches.clear();
        if !raw.is_empty() {
            let filter = SearchFilter::parse(&raw);
            for (ix, item) in self.items.iter().enumerate().rev() {
                if item.kind != TimelineRowKind::Event {
                    continue;
                }
                let Some(event) = item.event.as_deref() else { continue };
                if !worth_showing(&event.content) || is_system(&event.content) {
                    continue;
                }
                if filter.matches(event, &self.pinned_ids) {
                    self.search_matches.push(ix);
                }
            }
        }
        if self.search_matches.is_empty() {
            self.search_cursor = 0;
        } else if self.search_cursor >= self.search_matches.len() {
            self.search_cursor = 0;
        }
        if scroll_to_first && let Some(&ix) = self.search_matches.first() {
            self.search_cursor = 0;
            self.list.scroll_to_reveal_item(ix);
        }
    }

    fn step_search(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.search_matches.len();
        if len == 0 {
            return;
        }
        self.search_cursor = (self.search_cursor as isize + delta).rem_euclid(len as isize) as usize;
        if let Some(&ix) = self.search_matches.get(self.search_cursor) {
            self.list.scroll_to_reveal_item(ix);
        }
        cx.notify();
    }

    fn jump_to_present(&mut self, cx: &mut Context<Self>) {
        if self.around().is_some() {
            self.store.update(cx, |s, cx| s.open_thread(None, cx));
            return;
        }
        self.list.scroll_to(ListOffset { item_ix: self.items.len(), offset_in_item: zpx(0.) });
        self.scrolled_up = false;
        cx.notify();
    }

    /// Toggle the Discord-style pinned messages popover at the top-right.
    pub fn toggle_pins(&mut self, cx: &mut Context<Self>) {
        self.pins_open = !self.pins_open;
        if self.pins_open {
            self.load_pins(cx);
        }
        cx.notify();
    }

    /// Close the pinned messages; whether they were open.
    pub fn close_pins(&mut self, cx: &mut Context<Self>) -> bool {
        let open = std::mem::take(&mut self.pins_open);
        if open {
            cx.notify();
        }
        open
    }

    fn load_pins(&mut self, cx: &mut Context<Self>) {
        self.pins = None;
        let room_id = self.room_id.clone();
        let backend = Backend::global(cx);
        let state = backend.state.clone();
        let task = backend.run(async move { timeline::pinned_events(&*state.core().await?, &room_id).await });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |this, cx| {
                match outcome {
                    Ok(Ok(items)) => {
                        this.pinned_ids = items
                            .iter()
                            .filter_map(|i| i.event.as_deref().and_then(|e| e.event_id.clone()))
                            .collect();
                        this.pins = Some(items);
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("couldn't load pinned messages: {e}");
                        this.pins = Some(Vec::new());
                    }
                    Err(e) => {
                        tracing::warn!("couldn't load pinned messages: {e}");
                        this.pins = Some(Vec::new());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_pin(&mut self, event_id: String, pin: bool, cx: &mut Context<Self>) {
        let room_id = self.room_id.clone();
        let backend = Backend::global(cx);
        let state = backend.state.clone();
        let eid = event_id.clone();
        let task = backend.run(async move { timeline::pin_event(&*state.core().await?, &room_id, &eid, pin).await });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |this, cx| match outcome {
                Ok(Ok(_)) => {
                    if pin {
                        this.pinned_ids.insert(event_id);
                    } else {
                        this.pinned_ids.remove(&event_id);
                    }
                    this.pin_cursor = 0;
                    this.load_pins(cx);
                    cx.notify();
                }
                Ok(Err(e)) => {
                    this.notice = Some(format!("couldn't update pins: {e}").into());
                    cx.notify();
                }
                Err(e) => {
                    this.notice = Some(format!("couldn't update pins: {e}").into());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn start_forward(&mut self, body: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("forward to room or dm…"));
        input.update(cx, |s, cx| s.focus(window, cx));
        cx.subscribe(&input, |_, _, _: &InputEvent, cx| cx.notify()).detach();
        self.forwarding = Some((body, input));
        cx.notify();
    }

    fn forward_to(&mut self, target_room: String, target_name: String, body: String, cx: &mut Context<Self>) {
        self.forwarding = None;
        cx.notify();
        let Ok(room_id) = OwnedRoomId::try_from(target_room.as_str()) else { return };
        let store = self.store.clone();
        let backend = Backend::global(cx);
        let task = backend.run({
            let state = backend.state.clone();
            async move { timeline::forward(&*state.core().await?, &room_id, &body).await }
        });
        cx.spawn(async move |_, cx| {
            let outcome = task.await;
            store.update(cx, |s, cx| match outcome {
                Ok(Ok(())) => s.show_banner(crate::store::Tone::Info, format!("forwarded to {target_name}"), cx),
                Ok(Err(e)) => s.show_banner(crate::store::Tone::Error, format!("couldn't forward: {e}"), cx),
                Err(e) => s.show_banner(crate::store::Tone::Error, format!("couldn't forward: {e}"), cx),
            });
        })
        .detach();
    }

    fn forward_modal(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (body, input) = self.forwarding.clone()?;
        let query = input.read(cx).value().trim().to_lowercase();
        let rooms: Vec<horo_core::dto::RoomSummary> = self
            .store
            .read(cx)
            .rooms
            .iter()
            .filter(|r| !r.is_space && r.membership == horo_core::dto::RoomMembership::Joined)
            .filter(|r| query.is_empty() || r.name.to_lowercase().contains(&query))
            .take(12)
            .cloned()
            .collect();
        let preview: String = body.replace('\n', " ").chars().take(120).collect();

        Some(
            div()
                .id("forward-scrim")
                .occlude()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(Hsla { a: 0.55, ..palette.app })
                .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.forwarding = None;
                        cx.notify();
                    }
                }))
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| {
                    this.forwarding = None;
                    cx.notify();
                }))
                .child(
                    v_flex()
                        .id("forward-card")
                        .w(zpx(380.))
                        .max_h(zpx(460.))
                        .p(space(14.))
                        .gap(space(10.))
                        .rounded(corner(18.))
                        .bg(palette.card)
                        .border_1()
                        .border_color(palette.border)
                        .shadow_lg()
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .child(div().font_family(palette.heading_font.clone()).text_base().font_weight(FontWeight::BOLD).child("forward message"))
                                .child(
                                    div()
                                        .id("forward-close")
                                        .px(zpx(6.))
                                        .py(zpx(2.))
                                        .rounded(corner(6.))
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(palette.text_tertiary)
                                        .hover(|d| d.bg(palette.raised).text_color(palette.text))
                                        .child("✕")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.forwarding = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .px(space(10.))
                                .py(space(7.))
                                .rounded(corner(10.))
                                .bg(palette.app)
                                .border_1()
                                .border_color(palette.border_subtle)
                                .text_xs()
                                .text_color(palette.text_secondary)
                                .truncate()
                                .child(preview),
                        )
                        .child(
                            div()
                                .px(space(10.))
                                .py(space(6.))
                                .rounded(corner(10.))
                                .bg(palette.inset)
                                .border_1()
                                .border_color(palette.border_subtle)
                                .child(Input::new(&input).appearance(false)),
                        )
                        .child(
                            v_flex()
                                .id("forward-list")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scroll()
                                .gap(zpx(3.))
                                .children(rooms.into_iter().enumerate().map(|(ix, r)| {
                                    let (rid, rname, fwd_body) = (r.id.clone(), r.name.clone(), body.clone());
                                    let face = avatar(&r.id, &r.name, r.avatar_url.as_deref(), zpx(24.), cx);
                                    h_flex()
                                        .id(("fwd-room", ix))
                                        .gap(space(8.))
                                        .px(space(8.))
                                        .py(space(6.))
                                        .rounded(corner(10.))
                                        .items_center()
                                        .cursor_pointer()
                                        .hover(|d| d.bg(palette.raised))
                                        .child(face)
                                        .child(div().flex_1().min_w_0().truncate().text_sm().text_color(palette.text).child(r.name))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.forward_to(rid.clone(), rname.clone(), fwd_body.clone(), cx);
                                        }))
                                })),
                        )
                        .map(|card| motion::rise("forward-card-in", card)),
                )
                .map(|over| motion::fade("forward-in", over))
                .into_any_element(),
        )
    }

    /// Telegram-style pinned message banner anchored at the top of the room:
    /// shows the active pinned message with stacked left accent bars, clicking
    /// jumps to it and cycles through pins; a button on the right opens all pins.
    fn pinned_banner(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.thread_root.is_some() {
            return None;
        }
        let pins = self.pins.as_ref()?;
        let events: Vec<&EventItemDto> = pins.iter().rev().filter_map(|i| i.event.as_deref()).collect();
        let total = events.len();
        if total == 0 {
            return None;
        }
        let idx = self.pin_cursor % total;
        let active = events[idx];
        let sender = active.sender_name.clone().unwrap_or_else(|| localpart(&active.sender).to_owned());
        let (raw_body, _) = body_text(&active.content);
        let preview = raw_body.replace('\n', " ");
        let target_id = active.event_id.clone();
        let title = if total == 1 {
            format!("Pinned Message · {sender}")
        } else {
            format!("Pinned Message #{} of {} · {sender}", total - idx, total)
        };
        // Telegram-style stacked vertical accent bars (up to 4 segments).
        let segments = total.min(4);
        let active_seg = if total <= 4 { idx } else { (idx * segments) / total };
        let bars = v_flex().flex_none().gap(zpx(2.)).h(zpx(28.)).justify_center().children((0..segments).map(|s| {
            div()
                .w(zpx(2.5))
                .flex_1()
                .rounded_full()
                .bg(if s == active_seg { palette.accent } else { palette.border })
        }));

        Some(
            h_flex()
                .id("pinned-banner")
                .flex_none()
                .w_full()
                .items_center()
                .gap(space(10.))
                .px(space(18.))
                .py(space(7.))
                .bg(palette.card)
                .border_b_1()
                .border_color(palette.border_subtle)
                .cursor_pointer()
                .hover(|d| d.bg(palette.raised))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(eid) = &target_id
                        && let Some(row_ix) = this.items.iter().position(|i| i.event.as_deref().and_then(|e| e.event_id.as_deref()) == Some(eid.as_str()))
                    {
                        this.list.scroll_to_reveal_item(row_ix);
                    }
                    if total > 1 {
                        this.pin_cursor = (this.pin_cursor + 1) % total;
                    }
                    cx.notify();
                }))
                .child(bars)
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(zpx(1.))
                        .child(div().truncate().text_size(text(11.5)).font_weight(FontWeight::BOLD).text_color(palette.accent).child(title))
                        .child(div().truncate().text_size(text(12.5)).text_color(palette.text_secondary).child(preview)),
                )
                .when(total > 1, |row| {
                    row.child(
                        div()
                            .id("pinned-banner-all")
                            .flex_none()
                            .px(space(8.))
                            .py(zpx(3.))
                            .rounded(corner(8.))
                            .bg(palette.inset)
                            .border_1()
                            .border_color(palette.border_subtle)
                            .text_size(text(11.))
                            .text_color(palette.text_secondary)
                            .hover(|d| d.border_color(palette.accent).text_color(palette.text))
                            .child(format!("all ({total})"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_pins(cx);
                            })),
                    )
                })
                .when_some(active.event_id.clone(), |row, eid| {
                    row.child(
                        div()
                            .id("pinned-banner-unpin")
                            .flex_none()
                            .px(space(6.))
                            .py(zpx(2.))
                            .rounded(corner(6.))
                            .text_xs()
                            .text_color(palette.text_tertiary)
                            .hover(|d| d.bg(palette.inset).text_color(palette.text))
                            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("unpin message").build(window, cx))
                            .child("✕")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.set_pin(eid.clone(), false, cx);
                            })),
                    )
                })
                .into_any_element(),
        )
    }

    fn pins_popover(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.pins_open {
            return None;
        }
        let body: AnyElement = match &self.pins {
            None => div().py(space(28.)).text_center().text_xs().text_color(palette.text_tertiary).child("loading pinned messages…").into_any_element(),
            Some(items) => {
                let events: Vec<&EventItemDto> = items.iter().filter_map(|i| i.event.as_deref()).collect();
                if events.is_empty() {
                    div()
                        .py(space(28.))
                        .px(space(16.))
                        .text_center()
                        .text_xs()
                        .text_color(palette.text_tertiary)
                        .child("no pinned messages yet — right-click a message to pin it~")
                        .into_any_element()
                } else {
                    v_flex()
                        .gap(space(8.))
                        .p(space(10.))
                        .children(events.into_iter().enumerate().map(|(ix, ev)| {
                            let who = ev.sender_name.clone().unwrap_or_else(|| localpart(&ev.sender).to_owned());
                            let (snippet, _) = body_text(&ev.content);
                            let eid = ev.event_id.clone();
                            let jump_id = ev.event_id.clone();
                            v_flex()
                                .id(("pin-card", ix))
                                .gap(space(4.))
                                .p(space(10.))
                                .rounded(corner(12.))
                                .bg(palette.app)
                                .border_1()
                                .border_color(palette.border_subtle)
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap(space(6.))
                                        .child(
                                            h_flex()
                                                .gap(space(6.))
                                                .min_w_0()
                                                .child(avatar(&ev.sender, &who, ev.sender_avatar.as_deref(), zpx(20.), cx))
                                                .child(div().truncate().text_xs().font_weight(FontWeight::BOLD).text_color(accent_for(&ev.sender)).child(who))
                                                .child(div().flex_none().font_family(palette.mono_font.clone()).text_size(text(10.)).text_color(palette.text_tertiary).child(time_label(ev.timestamp))),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_none()
                                                .gap(space(4.))
                                                .when_some(jump_id, |d, target_id| {
                                                    d.child(
                                                        div()
                                                            .id(("pin-jump", ix))
                                                            .px(space(6.))
                                                            .py(zpx(2.))
                                                            .rounded(corner(6.))
                                                            .cursor_pointer()
                                                            .text_size(text(10.5))
                                                            .text_color(palette.accent)
                                                            .hover(|d| d.bg(palette.raised))
                                                            .child("jump")
                                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                                if let Some(pos) = this.items.iter().position(|i| i.event.as_deref().and_then(|e| e.event_id.as_deref()) == Some(target_id.as_str())) {
                                                                    this.list.scroll_to_reveal_item(pos);
                                                                    let below = this.items[pos + 1..].iter().filter(|i| seen(i) == Seen::Shown).count();
                                                                    if below >= 6 {
                                                                        this.scrolled_up = true;
                                                                    }
                                                                    this.pins_open = false;
                                                                    cx.notify();
                                                                }
                                                            })),
                                                    )
                                                })
                                                .when_some(eid, |d, unpin_id| {
                                                    d.child(
                                                        div()
                                                            .id(("pin-unpin", ix))
                                                            .px(space(6.))
                                                            .py(zpx(2.))
                                                            .rounded(corner(6.))
                                                            .cursor_pointer()
                                                            .text_size(text(10.5))
                                                            .text_color(palette.text_tertiary)
                                                            .hover(|d| d.bg(palette.raised).text_color(palette.danger))
                                                            .child("✕")
                                                            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("unpin").build(window, cx))
                                                            .on_click(cx.listener(move |this, _, _, cx| this.set_pin(unpin_id.clone(), false, cx))),
                                                    )
                                                }),
                                        ),
                                )
                                .child(div().text_size(text(12.5)).text_color(palette.text_secondary).child(snippet))
                        }))
                        .into_any_element()
                }
            }
        };

        Some(
            v_flex()
                .id("pins-popover")
                .occlude()
                .absolute()
                .top(space(10.))
                .right(space(22.))
                .w(zpx(380.))
                .max_w(gpui::relative(0.85))
                .max_h(zpx(440.))
                .rounded(corner(16.))
                .bg(palette.card)
                .border_1()
                .border_color(palette.border)
                .shadow_lg()
                .overflow_hidden()
                // After the press: the pins button has to find it still open.
                .on_mouse_down_out(cx.listener(|_, _, window, cx| {
                    cx.defer_in(window, |this, _, cx| {
                        this.pins_open = false;
                        cx.notify();
                    });
                }))
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .px(space(14.))
                        .py(space(10.))
                        .border_b_1()
                        .border_color(palette.border_subtle)
                        .child(div().text_sm().font_weight(FontWeight::BOLD).text_color(palette.text).child("pinned messages"))
                        .child(
                            div()
                                .id("pins-close")
                                .px(space(6.))
                                .py(zpx(2.))
                                .rounded(corner(6.))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(palette.text_tertiary)
                                .hover(|d| d.bg(palette.raised).text_color(palette.text))
                                .child("✕")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pins_open = false;
                                    cx.notify();
                                })),
                        ),
                )
                .child(div().id("pins-scroll").flex_1().min_h_0().overflow_y_scroll().child(body))
                .map(|card| motion::drop_absolute("pins-in", card))
                .into_any_element(),
        )
    }

    fn search_bar(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let input = self.search.as_ref()?;
        let has_query = !input.read(cx).value().trim().is_empty();
        let total = self.search_matches.len();
        let count_label = if !has_query {
            String::new()
        } else if total == 0 && self.paginating {
            "searching older…".to_owned()
        } else if total == 0 && !self.at_start {
            "no matches yet".to_owned()
        } else if total == 0 {
            "no matches".to_owned()
        } else {
            format!("{} / {}", self.search_cursor + 1, total)
        };
        let raw_query = input.read(cx).value().to_string();
        let chip = |id: &'static str, token: &'static str, label: &'static str| {
            let active = !token.ends_with(':') && raw_query.split_whitespace().any(|t| t.eq_ignore_ascii_case(token));
            div()
                .id(id)
                .px(space(7.))
                .py(zpx(2.))
                .rounded_full()
                .bg(if active { gpui::Hsla { a: 0.16, ..palette.accent } } else { palette.raised })
                .border_1()
                .border_color(if active { palette.accent } else { palette.border_subtle })
                .text_size(text(10.5))
                .text_color(if active { palette.accent } else { palette.text_tertiary })
                .cursor_pointer()
                .hover(|d| d.text_color(palette.text).border_color(palette.accent))
                .child(label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(search) = &this.search {
                        let cur = search.read(cx).value().to_string();
                        let next = if !token.ends_with(':') && cur.split_whitespace().any(|t| t.eq_ignore_ascii_case(token)) {
                            cur.split_whitespace().filter(|t| !t.eq_ignore_ascii_case(token)).collect::<Vec<_>>().join(" ")
                        } else if cur.trim().is_empty() {
                            token.to_owned()
                        } else {
                            format!("{} {token}", cur.trim_end())
                        };
                        search.update(cx, |s, cx| {
                            s.set_value(next, window, cx);
                            s.focus(window, cx);
                        });
                        this.update_search(cx);
                    }
                }))
        };
        Some(
            v_flex()
                .flex_none()
                .gap(zpx(6.))
                .mx(space(22.))
                .mt(space(10.))
                .child(
                    h_flex()
                        .items_center()
                        .gap(space(8.))
                        .px(space(12.))
                        .py(space(6.))
                        .rounded(corner(12.))
                        .bg(palette.card)
                        .border_1()
                        .border_color(palette.border)
                        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                            if event.keystroke.key == "escape" {
                                cx.stop_propagation();
                                this.close_search(cx);
                            }
                        }))
                        .child(Icon::new(IconName::Search).size(zpx(14.)).text_color(palette.text_tertiary))
                        .child(div().flex_1().min_w_0().text_size(text(13.)).child(Input::new(input).appearance(false)))
                        .when(!count_label.is_empty(), |d| {
                            d.child(div().flex_none().font_family(palette.mono_font.clone()).text_size(text(11.)).text_color(palette.text_tertiary).child(count_label))
                        })
                        .when(has_query && !self.at_start && !self.paginating, |d| {
                            d.child(
                                div()
                                    .id("search-load-older")
                                    .px(space(7.))
                                    .py(zpx(2.))
                                    .rounded(corner(6.))
                                    .bg(palette.raised)
                                    .border_1()
                                    .border_color(palette.border_subtle)
                                    .cursor_pointer()
                                    .text_size(text(10.5))
                                    .text_color(palette.accent)
                                    .hover(|d| d.border_color(palette.accent))
                                    .child("search older")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.search_pages = 0;
                                        this.paginate(cx);
                                    })),
                            )
                        })
                        .child(
                            div()
                                .id("search-everything")
                                .flex_none()
                                .px(space(7.))
                                .py(zpx(2.))
                                .rounded(corner(6.))
                                .bg(palette.raised)
                                .border_1()
                                .border_color(palette.border_subtle)
                                .cursor_pointer()
                                .text_size(text(10.5))
                                .text_color(palette.accent)
                                .hover(|d| d.border_color(palette.accent))
                                .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("search the room's whole history").build(window, cx))
                                .child("all history")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let query = this.search.as_ref().map(|s| s.read(cx).value().to_string()).unwrap_or_default();
                                    let room = this.room_id.to_string();
                                    this.close_search(cx);
                                    this.store.update(cx, |s, cx| s.search_messages(Some(room), query, cx));
                                })),
                        )
                        .child(
                            div()
                                .id("search-prev")
                                .px(space(6.))
                                .py(zpx(2.))
                                .rounded(corner(6.))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(if total > 0 { palette.text_secondary } else { palette.text_tertiary })
                                .hover(|d| d.bg(palette.raised))
                                .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("older match").build(window, cx))
                                .child("↑")
                                .on_click(cx.listener(|this, _, _, cx| this.step_search(1, cx))),
                        )
                        .child(
                            div()
                                .id("search-next")
                                .px(space(6.))
                                .py(zpx(2.))
                                .rounded(corner(6.))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(if total > 0 { palette.text_secondary } else { palette.text_tertiary })
                                .hover(|d| d.bg(palette.raised))
                                .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("newer match").build(window, cx))
                                .child("↓")
                                .on_click(cx.listener(|this, _, _, cx| this.step_search(-1, cx))),
                        )
                        .child(
                            div()
                                .id("search-close")
                                .px(space(6.))
                                .py(zpx(2.))
                                .rounded(corner(6.))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(palette.text_tertiary)
                                .hover(|d| d.bg(palette.raised).text_color(palette.text))
                                .child("✕")
                                .on_click(cx.listener(|this, _, _, cx| this.close_search(cx))),
                        ),
                )
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap(space(6.))
                        .px(space(4.))
                        .child(chip("sf-image", "has:image", "has:image"))
                        .child(chip("sf-video", "has:video", "has:video"))
                        .child(chip("sf-audio", "has:audio", "has:audio"))
                        .child(chip("sf-link", "has:link", "has:link"))
                        .child(chip("sf-file", "has:file", "has:file"))
                        .child(chip("sf-pinned", "is:pinned", "is:pinned"))
                        .child(chip("sf-from", "from:", "from:"))
                        .child(chip("sf-before", "before:", "before:"))
                        .child(chip("sf-after", "after:", "after:")),
                )
                .when(has_query && total > 0, |col| {
                    let preview_rows: Vec<AnyElement> = self
                        .search_matches
                        .iter()
                        .enumerate()
                        .take(30)
                        .filter_map(|(match_idx, &item_ix)| {
                            let ev = self.items.get(item_ix)?.event.as_deref()?;
                            let who = ev.sender_name.as_deref().unwrap_or_else(|| localpart(&ev.sender)).to_owned();
                            let (raw_txt, _) = body_text(&ev.content);
                            let snippet: String = raw_txt.replace('\n', " ").chars().take(90).collect();
                            let active = match_idx == self.search_cursor;
                            let time = time_label(ev.timestamp);
                            Some(
                                h_flex()
                                    .id(SharedString::from(format!("sr-{match_idx}")))
                                    .w_full()
                                    .items_center()
                                    .gap(space(8.))
                                    .px(space(10.))
                                    .py(zpx(4.))
                                    .rounded(corner(8.))
                                    .bg(if active { gpui::Hsla { a: 0.14, ..palette.accent } } else { palette.raised })
                                    .cursor_pointer()
                                    .hover(|d| d.bg(palette.card))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.search_cursor = match_idx;
                                        this.list.scroll_to_reveal_item(item_ix);
                                        cx.notify();
                                    }))
                                    .child(div().flex_none().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(palette.text).child(who))
                                    .child(div().flex_1().min_w_0().truncate().text_xs().text_color(palette.text_secondary).child(snippet))
                                    .child(div().flex_none().font_family(palette.mono_font.clone()).text_size(text(10.)).text_color(palette.text_tertiary).child(time))
                                    .into_any_element(),
                            )
                        })
                        .collect();
                    col.child(
                        v_flex()
                            .id("search-results-list")
                            .max_h(zpx(180.))
                            .overflow_y_scroll()
                            .gap(zpx(3.))
                            .px(space(2.))
                            .children(preview_rows),
                    )
                })
                .into_any_element(),
        )
    }
}

#[cfg(plays_media)]
fn open_player(path: &std::path::Path, video: bool) -> PlayState {
    match crate::video::VideoPlayer::open(path, video) {
        Some(player) => PlayState::Playing(player),
        None => PlayState::Failed("couldn't play it here".into()),
    }
}

#[cfg(not(plays_media))]
fn open_player(_: &std::path::Path, _: bool) -> PlayState {
    PlayState::Failed("can't play it here on this system".into())
}

/// "1:05", or "1:02:05" past an hour.
fn clock(seconds: f64) -> String {
    let s = seconds.max(0.) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// How many bars a waveform is drawn with, at most.
const WAVE_BARS: usize = 48;

/// A voice message's waveform (MSC3246: values 0 to 1024) as `WAVE_BARS`
/// rounded bars, each the loudest of the samples it covers; played up to
/// `played` (0 to 1) in the accent.
fn wave_heights(samples: &[u16], bars: usize) -> Vec<f32> {
    if samples.is_empty() || bars == 0 {
        return Vec::new();
    }
    let bars = bars.min(samples.len());
    (0..bars)
        .map(|i| {
            let (start, end) = (i * samples.len() / bars, ((i + 1) * samples.len() / bars).max(i * samples.len() / bars + 1));
            let loudest = samples[start..end].iter().copied().max().unwrap_or(0);
            (f32::from(loudest.min(1024)) / 1024.).max(0.08)
        })
        .collect()
}

fn wave(samples: &[u16], played: f32, palette: &Palette) -> AnyElement {
    let heights = wave_heights(samples, WAVE_BARS);
    let count = heights.len().max(1) as f32;
    let mut row = h_flex().w_full().h(zpx(22.)).items_center().justify_between();
    for (i, height) in heights.into_iter().enumerate() {
        let lit = (i as f32 + 0.5) / count <= played;
        row = row.child(div().w(zpx(2.5)).h(zpx(22. * height)).rounded_full().bg(if lit { palette.accent } else { palette.border_strong }));
    }
    row.into_any_element()
}

fn range_after(end: usize, len: usize) -> bool {
    end > 0 && end <= len
}

/// A row as far as whether a divider over it is worth drawing.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Seen {
    /// A day's divider.
    Day,
    /// The "new" marker.
    Marker,
    /// Something drawn: a message, a system line, the timeline's start.
    Shown,
    /// Not drawn: call bookkeeping.
    Hidden,
}

fn seen(item: &TimelineItemDto) -> Seen {
    match item.kind {
        TimelineRowKind::DateDivider => Seen::Day,
        TimelineRowKind::ReadMarker => Seen::Marker,
        TimelineRowKind::Event => match item.event.as_deref() {
            Some(event) if worth_showing(&event.content) => Seen::Shown,
            _ => Seen::Hidden,
        },
        TimelineRowKind::TimelineStart => Seen::Shown,
    }
}

/// Whether the divider at `ix` stands over nothing: a day whose only
/// events are hidden ones, or a "new" with nothing drawn after it. Drawn,
/// they'd stack up as a ladder of empty days.
/// `rows` starts at the divider itself.
fn empty_divider(mut rows: impl Iterator<Item = Seen>) -> bool {
    match rows.next() {
        // Up to the next day's divider.
        Some(Seen::Day) => !rows.take_while(|r| *r != Seen::Day).any(|r| r == Seen::Shown),
        Some(Seen::Marker) => !rows.any(|r| r == Seen::Shown),
        _ => false,
    }
}

/// How many of your recent reactions the hover bar offers.
const HOVER_REACTIONS: usize = 3;

impl Timeline {
    /// The bar that shows over a message on hover: quick reactions, then
    /// icon buttons for react, reply, thread, edit, and delete (matching
    /// MessageRow.tsx).
    fn actions(&self, event: &EventItemDto, name: &str, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = event.event_id.clone()?;
        let confirming = self.confirm_delete.as_deref() == Some(id.as_str());
        let picking = self.picker.as_ref().is_some_and(|(eid, ..)| eid == &id);
        let text_button = |key: &str, label: &str, colour| {
            div()
                .id(SharedString::from(format!("{key}/{id}")))
                .px_2()
                .py(zpx(2.))
                .rounded(palette.radius_sm)
                .text_xs()
                .text_color(colour)
                .cursor_pointer()
                .hover(|b| b.bg(palette.inset))
                .child(label.to_owned())
        };
        let icon_button = |key: &str, icon_path: &'static str, tip: &'static str, colour: Hsla| {
            div()
                .id(SharedString::from(format!("{key}/{id}")))
                .size(zpx(26.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(corner(9.))
                .cursor_pointer()
                .hover(|b| b.bg(Hsla { a: 0.08, ..palette.text }))
                .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tip).build(window, cx))
                .child(icon(icon_path).size(zpx(15.)).text_color(colour))
        };
        let mut bar = h_flex()
            .absolute()
            .top(zpx(-10.))
            .right_4()
            .p(zpx(3.))
            .gap(zpx(2.))
            .rounded(corner(12.))
            .bg(palette.raised)
            .border_1()
            .border_color(palette.border)
            .shadow_sm()
            // Or a link under it is pressed too.
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation());
        bar = if confirming || picking { bar.visible() } else { bar.invisible().group_hover("message", |s| s.visible()) };
        let reactable = !matches!(event.content, ContentDto::Redacted);
        let any = reactable || event.can_reply || (event.is_editable && editable_body(&event.content).is_some()) || event.is_own;
        if !any {
            return None;
        }
        // Your recent reactions, one click each, then a divider and the action icons.
        if reactable && !confirming {
            let (recent, known) = {
                let store = self.store.read(cx);
                (store.prefs.recent_reactions.clone(), packs::image_lookup(&store.packs))
            };
            let has_recent = !recent.is_empty();
            // Only the latest few, to keep the bar short; the picker has
            // the rest.
            for (i, key) in recent.into_iter().take(HOVER_REACTIONS).enumerate() {
                // A custom emote is remembered by its address (or a
                // shortcode another client used): drawn as its picture.
                let picture = packs::reaction_image(&key, &known);
                let name = picture.as_ref().map(|(_, name)| name.clone()).unwrap_or_else(|| key.clone());
                let face = match picture.and_then(|(url, _)| Media::image(&url, Some((52, 52)), cx)) {
                    Some(image) => img(image).size(zpx(18.)).object_fit(gpui::ObjectFit::Contain).into_any_element(),
                    None => div().child(key.clone()).into_any_element(),
                };
                let (event_id, tip) = (id.clone(), format!("react with {name}"));
                bar = bar.child(
                    div()
                        .id(SharedString::from(format!("quick-{i}/{id}")))
                        .size(zpx(26.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(corner(9.))
                        .cursor_pointer()
                        .text_size(text(15.))
                        .hover(|b| b.bg(Hsla { a: 0.08, ..palette.text }))
                        .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
                        .child(face)
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_reaction(event_id.clone(), key.clone(), cx))),
                );
            }
            if has_recent {
                bar = bar.child(div().w(zpx(1.)).h(zpx(16.)).mx(zpx(2.)).bg(palette.border_subtle));
            }
            let event_id = id.clone();
            bar = bar.child(
                icon_button("more-reactions", "icons/smile.svg", "more reactions", palette.text_secondary)
                    // On press, as the composer's emoji button.
                    .on_mouse_down(gpui::MouseButton::Left, cx.listener(move |this, press: &gpui::MouseDownEvent, window, cx| {
                        // Beside the button, which can then be pressed again.
                        let beside = gpui::point(press.position.x - zpx(26.), press.position.y);
                        this.open_picker(event_id.clone(), beside, window, cx)
                    })),
            );
        }

        if event.can_reply && !confirming {
            let (event_id, who) = (id.clone(), name.to_owned());
            let preview = reply_preview(&event.content);
            bar = bar.child(icon_button("reply", "icons/reply.svg", "reply", palette.text_secondary).on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(TimelineAction::Reply { event_id: event_id.clone(), who: who.clone(), preview: preview.clone() })
            })));
        }
        // Inside a thread every reply is already in it.
        if !self.in_thread() && reactable && !confirming {
            let root = event.thread_root.clone().unwrap_or_else(|| id.clone());
            bar = bar.child(icon_button("thread", "icons/messages-square.svg", "reply in thread", palette.text_secondary).on_click(cx.listener(move |this, _, _, cx| {
                this.store.update(cx, |s, cx| s.open_thread(Some(root.clone()), cx))
            })));
        }
        if event.is_editable && !confirming
            && let Some(body) = editable_body(&event.content)
        {
            let event_id = id.clone();
            bar = bar.child(icon_button("edit", "icons/pencil.svg", "edit", palette.text_secondary).on_click(cx.listener(move |this, _, window, cx| {
                this.start_edit(event_id.clone(), body.clone(), window, cx);
            })));
        }
        if event.is_own && !matches!(event.content, ContentDto::Redacted) {
            if confirming {
                let event_id = id.clone();
                bar = bar
                    .child(div().px_2().text_xs().text_color(palette.text_secondary).child("delete it?"))
                    .child(text_button("delete-yes", "delete", palette.danger).on_click(cx.listener(move |this, _, _, cx| this.redact(event_id.clone(), cx))))
                    .child(text_button("delete-no", "keep", palette.text_secondary).on_click(cx.listener(|this, _, _, cx| {
                        this.confirm_delete = None;
                        cx.notify();
                    })));
            } else {
                let event_id = id.clone();
                bar = bar.child(icon_button("delete", "icons/trash.svg", "delete", palette.danger).on_click(cx.listener(move |this, _, _, cx| {
                    this.confirm_delete = Some(event_id.clone());
                    cx.notify();
                })));
            }
        }
        Some(bar.into_any_element())
    }

    fn open_profile(&mut self, user_id: String, at: gpui::Point<gpui::Pixels>, avatar: Option<String>, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.open_profile(user_id, at, avatar, cx));
    }

    /// Tell the store who's in view, so their presence is polled. The
    /// newest few hundred items' senders are plenty.
    fn report_people(&self, cx: &mut Context<Self>) {
        let people = self.items.iter().rev().take(300).filter_map(|i| i.event.as_ref().map(|e| e.sender.clone())).collect();
        self.store.update(cx, |s, cx| s.set_people_on_screen(people, cx));
    }

    fn open_picker(&mut self, event_id: String, at: gpui::Point<gpui::Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        // Pressed again, its button closes it.
        if self.picker.take().is_some_and(|(id, ..)| id == event_id) {
            cx.notify();
            return;
        }
        let store = self.store.clone();
        // No stickers: a reaction is a string, and a sticker can't be one.
        let picker = cx.new(|cx| EmojiPicker::new(store, false, window, cx));
        let target = event_id.clone();
        cx.subscribe(&picker, move |this, _, event: &PickerEvent, cx| {
            // Not another message's, opened by the press that closes this one.
            this.picker.take_if(|(id, ..)| *id == target);
            if let PickerEvent::Pick(picked) = event {
                this.toggle_reaction(target.clone(), packs::reaction_key(picked), cx);
            }
            cx.notify();
        })
        .detach();
        self.picker = Some((event_id, at, picker));
        cx.notify();
    }

    fn toggle_reaction(&mut self, event_id: String, key: String, cx: &mut Context<Self>) {
        // Remembered even if sending fails: picking it is what says what
        // you reach for.
        self.store.update(cx, |s, cx| s.update_prefs(|p| p.note_reaction(&key), cx));
        let backend = Backend::global(cx);
        let task = backend.run({
            let (state, room_id, thread) = (backend.state.clone(), self.room_id.clone(), self.thread_root.clone());
            async move { timeline::toggle_reaction(&*state.core().await?, &room_id, thread.as_deref(), &event_id, &key).await }
        });
        cx.spawn(async move |this, cx| {
            let error = match task.await {
                Ok(Ok(_)) => return,
                Ok(Err(e)) => e.to_string(),
                Err(e) => e.to_string(),
            };
            let _ = this.update(cx, |t, cx| t.failed_action(format!("couldn't react: {error}"), cx));
        })
        .detach();
    }

    fn redact(&mut self, event_id: String, cx: &mut Context<Self>) {
        self.confirm_delete = None;
        let backend = Backend::global(cx);
        let task = backend.run({
            let (state, room_id, thread) = (backend.state.clone(), self.room_id.clone(), self.thread_root.clone());
            async move { timeline::redact(&*state.core().await?, &room_id, thread.as_deref(), &event_id, None).await }
        });
        cx.spawn(async move |this, cx| {
            let error = match task.await {
                Ok(Ok(())) => return,
                Ok(Err(e)) => e.to_string(),
                Err(e) => e.to_string(),
            };
            let _ = this.update(cx, |t, cx| t.failed_action(format!("couldn't delete: {error}"), cx));
        })
        .detach();
        cx.notify();
    }

    /// Try a message of ours that couldn't be sent again, or drop it.
    fn settle_unsent(&mut self, transaction_id: String, retry: bool, cx: &mut Context<Self>) {
        let backend = Backend::global(cx);
        let task = backend.run({
            let (state, room_id) = (backend.state.clone(), self.room_id.clone());
            async move {
                let core = state.core().await?;
                if retry {
                    timeline::retry_unsent(&core, &room_id, &transaction_id).await
                } else {
                    timeline::remove_unsent(&core, &room_id, &transaction_id).await
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let error = match task.await {
                Ok(Ok(())) => return,
                Ok(Err(e)) => e.to_string(),
                Err(e) => e.to_string(),
            };
            let what = if retry { "send it again" } else { "remove it" };
            let _ = this.update(cx, |t, cx| t.failed_action(format!("couldn't {what}: {error}"), cx));
        })
        .detach();
    }

    /// Under a message of ours that couldn't be sent: whether it's tried again
    /// by itself (`retried`), and what else can be done about it.
    fn unsent_line(&self, transaction_id: String, retried: bool, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let link = |label: &'static str, retry: bool| {
            let id = transaction_id.clone();
            div()
                .id(SharedString::from(format!("unsent-{retry}/{id}")))
                // Room for a finger, up to the text above and the other link.
                .px(space(5.))
                .mx(space(-5.))
                .py(zpx(6.))
                .my(zpx(-6.))
                .cursor_pointer()
                .text_color(palette.accent)
                .hover(|d| d.underline())
                .child(label)
                .on_click(cx.listener(move |this, click: &gpui::ClickEvent, _, cx| {
                    // By the second click of a double one, another message's
                    // link may have moved here.
                    if click.click_count() < 2 {
                        this.settle_unsent(id.clone(), retry, cx);
                    }
                }))
        };
        h_flex()
            .flex_wrap()
            .mt(zpx(6.))
            .gap(space(10.))
            .text_size(text(11.5))
            .child(div().text_color(palette.danger).child(if retried { "couldn't send yet — still trying" } else { "couldn't send" }))
            .child(link(if retried { "try now" } else { "try again" }, true))
            .child(link("remove", false))
            .into_any_element()
    }

    /// An action failed: say so where the user is looking.
    fn failed_action(&mut self, error: String, cx: &mut Context<Self>) {
        tracing::warn!("{error}");
        self.notice = Some(error.into());
        cx.notify();
    }

    /// Open an inline editor right where `event_id` sits in the timeline.
    pub fn start_edit(&mut self, event_id: String, body: String, window: &mut Window, cx: &mut Context<Self>) {
        let last_line = body.matches('\n').count() as u32;
        let input = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx);
            state.set_auto_grow(1, 10, cx);
            state.set_submit_on_enter(true, cx);
            state.set_value(body, window, cx);
            state.set_cursor_position(Position::new(last_line, u32::MAX), window, cx);
            state
        });
        cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { shift: false, .. } => this.submit_edit(window, cx),
            InputEvent::Change => {
                this.reveal_edited();
                cx.notify();
            }
            _ => {}
        })
        .detach();
        input.update(cx, |state, cx| state.focus(window, cx));
        self.menu = None;
        self.confirm_delete = None;
        self.set_editing(Some(InlineEdit { event_id, input, error: None, saving: false }), cx);
        cx.notify();
    }

    fn set_editing(&mut self, editing: Option<InlineEdit>, cx: &App) {
        let before = self.edited_row();
        self.editing = editing;
        let top = self.list.logical_scroll_top();
        for ix in before.into_iter().chain(self.edited_row()) {
            self.splice(ix..ix + 1, 1, cx);
            // Replacing the row at the top of the view scrolls to its start.
            if ix == top.item_ix {
                self.list.scroll_to(top);
            }
        }
    }

    /// The row being edited.
    fn edited_row(&self) -> Option<usize> {
        let editing = self.editing.as_ref()?;
        self.items.iter().position(|i| i.event.as_ref().and_then(|e| e.event_id.as_ref()) == Some(&editing.event_id))
    }

    /// Tell the list `range` is now `count` new rows. The one being edited
    /// comes with its editor's focus: the list goes on drawing it when it's
    /// scrolled out of view, or the keyboard would reach no one.
    fn splice(&self, range: std::ops::Range<usize>, count: usize, cx: &App) {
        let edited = self.edited_row();
        let focus = |ix| self.editor_focus(cx).filter(|_| edited == Some(ix));
        let rows = range.start..range.start + count;
        self.list.splice_focusable(range, rows.map(focus));
    }

    /// The keyboard's place in the message being edited.
    pub fn editor_focus(&self, cx: &App) -> Option<gpui::FocusHandle> {
        self.editing.as_ref().map(|editing| gpui::Focusable::focus_handle(&editing.input, cx))
    }

    /// Typing in a message scrolled out of view brings it back.
    fn reveal_edited(&mut self) {
        let Some(ix) = self.edited_row() else { return };
        let view = self.list.viewport_bounds();
        let whole = |row: &gpui::Bounds<gpui::Pixels>| row.top() >= view.top() && row.bottom() <= view.bottom();
        let tall = |row: &gpui::Bounds<gpui::Pixels>| row.size.height > view.size.height && row.intersects(&view);
        if self.list.bounds_for_item(ix).is_some_and(|row| whole(&row) || tall(&row)) {
            return;
        }
        self.list.scroll_to_reveal_item(ix);
        // Among the newest again, there's nothing to jump to.
        self.scrolled_up &= self.items[ix + 1..].iter().filter(|i| seen(i) == Seen::Shown).count() > 2;
    }

    /// Start inline-editing the newest editable message of ours (for Up arrow).
    pub fn edit_last(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let found = self.items.iter().enumerate().rev().find_map(|(ix, item)| {
            let e = item.event.as_deref()?;
            if !e.is_editable {
                return None;
            }
            Some((ix, e.event_id.clone()?, editable_body(&e.content)?))
        });
        let Some((ix, event_id, body)) = found else {
            return false;
        };
        self.list.scroll_to_reveal_item(ix);
        self.start_edit(event_id, body, window, cx);
        true
    }

    /// Leave inline edit mode without saving and return focus to the composer.
    fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        if self.editing.is_some() {
            self.set_editing(None, cx);
            cx.notify();
            cx.emit(TimelineAction::FocusComposer);
        }
    }

    /// Save the inline edit to Matrix.
    fn submit_edit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.as_mut() else { return };
        if editing.saving {
            return;
        }
        let body = editing.input.read(cx).value().trim().to_owned();
        if body.is_empty() {
            self.cancel_edit(cx);
            return;
        }
        let event_id = editing.event_id.clone();
        editing.saving = true;
        editing.error = None;
        cx.notify();

        let backend = Backend::global(cx);
        let task = backend.run({
            let (state, room_id, thread_root, event_id) = (backend.state.clone(), self.room_id.clone(), self.thread_root.clone(), event_id.clone());
            async move {
                let core = state.core().await?;
                timeline::edit(&core, &room_id, thread_root.as_deref(), &event_id, &body, true).await
            }
        });
        cx.spawn(async move |this, cx| {
            let failure = match task.await {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e.to_string()),
                Err(e) => Some(e.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                let matches = this.editing.as_ref().is_some_and(|e| e.event_id == event_id);
                if !matches {
                    return;
                }
                match failure {
                    None => {
                        this.set_editing(None, cx);
                        cx.emit(TimelineAction::FocusComposer);
                    }
                    Some(err) => {
                        if let Some(editing) = this.editing.as_mut() {
                            editing.saving = false;
                            editing.error = Some(err.into());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn inline_editor(&self, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let Some(editing) = self.editing.as_ref() else {
            return div().into_any_element();
        };
        let saving = editing.saving;
        let error = editing.error.clone();
        v_flex()
            .w_full()
            .max_w(zpx(640.))
            .mt(zpx(4.))
            .gap(zpx(4.))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.cancel_edit(cx);
                }
            }))
            .child(
                div()
                    .w_full()
                    .px(space(10.))
                    .py(space(6.))
                    .rounded(corner(12.))
                    .bg(palette.card)
                    .border_1()
                    .border_color(palette.accent)
                    .text_size(crate::theme::message_text())
                    .child(Textarea::new(&editing.input).appearance(false)),
            )
            .child(
                h_flex()
                    .gap(zpx(4.))
                    .text_size(text(11.))
                    .text_color(palette.text_tertiary)
                    .when(saving, |row| row.child("saving…"))
                    .when(!saving, |row| {
                        row.child("escape to")
                            .child(
                                div()
                                    .id("inline-edit-cancel")
                                    .cursor_pointer()
                                    .text_color(palette.accent)
                                    .hover(|d| d.underline())
                                    .child("cancel")
                                    .on_click(cx.listener(|this, _, _, cx| this.cancel_edit(cx))),
                            )
                            .child("• enter to")
                            .child(
                                div()
                                    .id("inline-edit-save")
                                    .cursor_pointer()
                                    .text_color(palette.accent)
                                    .hover(|d| d.underline())
                                    .child("save")
                                    .on_click(cx.listener(|this, _, window, cx| this.submit_edit(window, cx))),
                            )
                    }),
            )
            .when_some(error, |col, err| col.child(div().text_size(text(11.)).text_color(palette.danger).child(err)))
            .into_any_element()
    }

    /// The newest message from someone else, for the down arrow.
    pub fn last_replyable(&self) -> Option<TimelineAction> {
        self.items.iter().rev().filter_map(|i| i.event.as_deref()).find_map(|e| {
            if e.is_own || !e.can_reply || is_system(&e.content) {
                return None;
            }
            Some(TimelineAction::Reply {
                event_id: e.event_id.clone()?,
                who: e.sender_name.clone().unwrap_or_else(|| e.sender.clone()),
                preview: reply_preview(&e.content),
            })
        })
    }
}

/// The text an edit starts from: the plain body of a text-like message.
fn editable_body(content: &ContentDto) -> Option<String> {
    match content {
        ContentDto::Text { body, .. } | ContentDto::Emote { body, .. } | ContentDto::Notice { body, .. } => Some(body.clone()),
        _ => None,
    }
}

/// One line saying what's being replied to.
fn reply_preview(content: &ContentDto) -> String {
    body_text(content).0.replace('\n', " ")
}

impl Render for Timeline {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Rc::new(cx.global::<Palette>().clone());
        // Zoomed: every row's height changed.
        let epoch = self.store.read(cx).zoom_epoch;
        if epoch != self.zoom_epoch {
            self.zoom_epoch = epoch;
            self.list.remeasure();
        }
        // Something playing wants its next frame (or time) drawn.
        if self.playing.as_ref().is_some_and(|p| p.state.is_playing()) {
            window.request_animation_frame();
        }
        if let Some((_, tug)) = &self.replying {
            tug.animate(window);
        }
        self.arrivals.animate(window);
        if let Some(error) = &self.error {
            return div().size_full().flex().items_center().justify_center().text_color(palette.danger).child(error.clone()).into_any_element();
        }
        if !self.loaded {
            let loading = div().size_full().flex().items_center().justify_center().text_color(palette.text_tertiary).child("loading…");
            return motion::after_a_moment("timeline-loading", loading).into_any_element();
        }
        let jump_bar = (self.scrolled_up || self.around().is_some()).then(|| {
            h_flex()
                .id("jump-to-present")
                .absolute()
                .bottom(zpx(34.))
                .left(space(22.))
                .right(space(22.))
                .justify_between()
                .items_center()
                .px(space(14.))
                .py(space(7.))
                .rounded(corner(12.))
                .bg(palette.raised)
                .border_1()
                .border_color(palette.border)
                .shadow_md()
                .cursor_pointer()
                .hover(|d| d.bg(palette.card).border_color(palette.accent))
                .on_click(cx.listener(|this, _, _, cx| this.jump_to_present(cx)))
                .child(div().text_xs().text_color(palette.text_secondary).child("you're viewing older messages"))
                .child(div().text_xs().font_weight(FontWeight::BOLD).text_color(palette.accent).child("jump to present ↓"))
                .map(|bar| motion::rise_absolute("jump-in", bar, gpui::px(0.)))
        });

        let this: WeakEntity<Self> = cx.weak_entity();
        let palette_for_rows = palette.clone();
        v_flex()
            .relative()
            .size_full()
            .children(self.pinned_banner(&palette, cx))
            .children(self.search_bar(&palette, cx))
            .child(motion::fade(
                "timeline-in",
                div().flex_1().min_h_0().w_full().child(
                    list(self.list.clone(), move |ix, _, cx| {
                        this.update(cx, |timeline, cx| timeline.render_item(ix, &palette_for_rows, cx))
                            .unwrap_or_else(|_| div().into_any_element())
                    })
                    .size_full(),
                ),
            ))
            .child(self.footer(&palette, cx))
            .children(self.selection_bar(&palette, cx))
            .children(jump_bar)
            .children(self.pins_popover(&palette, cx))
            .children(self.forward_modal(&palette, cx))
            .children(self.message_menu(&palette, cx))
            .children(self.picker.as_ref().map(|(_, at, picker)| menu::place_picker(*at, gpui::Anchor::TopRight, picker.clone())))
            .children(self.notice.clone().map(|notice| {
                h_flex()
                    .id("timeline-notice")
                    .mx_4()
                    .mt_1()
                    .px_3()
                    .py_1()
                    .rounded(palette.radius_md)
                    .bg(gpui::Hsla { a: 0.12, ..palette.danger })
                    .text_xs()
                    .text_color(palette.danger)
                    .cursor_pointer()
                    .child(notice)
                    .child(div().flex_1())
                    .child("dismiss")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.notice = None;
                        cx.notify();
                    }))
            }))
            .into_any_element()
    }
}

impl Timeline {
    /// Close the message menu; whether one was open.
    pub fn close_menu(&mut self, cx: &mut Context<Self>) -> bool {
        let open = self.menu.take().is_some();
        if open {
            cx.notify();
        }
        open
    }

    /// A finger moving sideways on message `id`: to the left, it pulls the
    /// message along, and letting go far enough replies to it. (To the right
    /// is the way back to the rooms.)
    fn pull_to_reply(&mut self, id: &str, scroll: &ScrollEvent, cx: &mut Context<Self>) {
        let (ScrollSource::Touch, ScrollDelta::Pixels(moved)) = (scroll.source, scroll.delta) else { return };
        let x = f32::from(moved.x);
        if scroll.touch_phase == TouchPhase::Started {
            if x >= 0. || f32::from(moved.y) != 0. {
                return;
            }
            self.replying = Some((id.to_owned(), Tug::held()));
        }
        // (What's still coming once it's let go is the scroll's momentum.)
        let Some((_, tug)) = self.replying.as_mut().filter(|(of, tug)| of == id && tug.pulled().is_some()) else { return };
        tug.pull(x, 0.);
        if matches!(scroll.touch_phase, TouchPhase::Ended | TouchPhase::Cancelled) {
            let (pulled, _) = tug.at();
            *tug = Tug::gliding((pulled.clamp(-REPLY_PULL_MAX, 0.), 0.));
            if scroll.touch_phase == TouchPhase::Ended
                && pulled <= -REPLY_PULL
                && let Some(event) = self.items.iter().filter_map(|i| i.event.as_deref()).find(|e| e.event_id.as_deref() == Some(id))
            {
                cx.emit(TimelineAction::Reply {
                    event_id: id.to_owned(),
                    who: event.sender_name.clone().unwrap_or_else(|| event.sender.clone()),
                    preview: reply_preview(&event.content),
                });
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Something is open over the messages, or being done to them.
    #[cfg(target_os = "android")]
    pub fn has_open(&self) -> bool {
        self.menu.is_some()
            || self.picker.is_some()
            || self.forwarding.is_some()
            || self.pins_open
            || self.editing.is_some()
            || !self.selected_events.is_empty()
            || self.search.is_some()
    }

    /// Close the topmost of it.
    #[cfg(target_os = "android")]
    pub fn close_open(&mut self, cx: &mut Context<Self>) {
        if self.menu.is_some() || self.picker.is_some() {
            self.menu = None;
            self.picker = None;
        } else if self.forwarding.is_some() {
            self.forwarding = None;
        } else if self.pins_open {
            self.pins_open = false;
        } else if self.editing.is_some() {
            self.set_editing(None, cx);
        } else if !self.selected_events.is_empty() {
            self.selected_events.clear();
        } else {
            self.close_search(cx);
        }
        cx.notify();
    }

    /// A message's right-click menu: the hover bar's actions, and copying.
    fn message_menu(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (id, at) = self.menu.clone()?;
        let event = self.items.iter().filter_map(|i| i.event.as_deref()).find(|e| e.event_id.as_deref() == Some(id.as_str()))?.clone();
        let close = |this: &mut Timeline, cx: &mut Context<Timeline>| {
            this.menu = None;
            cx.notify();
        };
        let reactable = !matches!(event.content, ContentDto::Redacted);
        let body = editable_body(&event.content);
        let name = event.sender_name.clone().unwrap_or_else(|| event.sender.clone());
        let mut list = menu::frame("message-menu", palette).on_mouse_down_out(cx.listener(move |this, _, _, cx| close(this, cx)));

        if reactable {
            let event_id = id.clone();
            list = list.child(menu::item("mm-react", "react…", true, None, palette).on_click(cx.listener(move |this, _, window, cx| {
                close(this, cx);
                this.open_picker(event_id.clone(), at, window, cx);
            })));
        }
        if event.can_reply {
            let (event_id, who, preview) = (id.clone(), name.clone(), reply_preview(&event.content));
            list = list.child(menu::item("mm-reply", "reply", true, None, palette).on_click(cx.listener(move |this, _, _, cx| {
                close(this, cx);
                cx.emit(TimelineAction::Reply { event_id: event_id.clone(), who: who.clone(), preview: preview.clone() });
            })));
        }
        if !self.in_thread() && reactable {
            let root = event.thread_root.clone().unwrap_or_else(|| id.clone());
            list = list.child(menu::item("mm-thread", "reply in thread", true, None, palette).on_click(cx.listener(move |this, _, _, cx| {
                close(this, cx);
                this.store.update(cx, |s, cx| s.open_thread(Some(root.clone()), cx));
            })));
        }
        if event.is_editable
            && let Some(body) = body.clone()
        {
            let event_id = id.clone();
            list = list.child(menu::item("mm-edit", "edit", true, None, palette).on_click(cx.listener(move |this, _, window, cx| {
                close(this, cx);
                this.start_edit(event_id.clone(), body.clone(), window, cx);
            })));
        }
        list = list.child(menu::separator(palette));
        if let Some(body) = body {
            let fwd_body = body.clone();
            list = list
                .child(menu::item("mm-copy", "copy text", true, None, palette).on_click(cx.listener(move |this, _, _, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(body.clone()));
                    close(this, cx);
                })))
                .child(menu::item("mm-forward", "forward…", true, None, palette).on_click(cx.listener(move |this, _, window, cx| {
                    close(this, cx);
                    this.start_forward(fwd_body.clone(), window, cx);
                })));
        }
        // A video plays right in the chat, with no room beside it for "save".
        if cfg!(target_os = "ios")
            && let ContentDto::Video { body, media } = &event.content
            && let Some(mxc) = media.mxc.clone()
        {
            let name = body.clone();
            list = list.child(menu::item("mm-save", "save video", true, None, palette).on_click(cx.listener(move |this, _, _, cx| {
                close(this, cx);
                content::save_media(mxc.clone(), name.clone(), Some(this.store.clone()), cx);
            })));
        }
        let link = format!("https://matrix.to/#/{}/{}", self.room_id, id);
        list = list.child(menu::item("mm-link", "copy link", true, None, palette).on_click(cx.listener(move |this, _, _, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(link.clone()));
            close(this, cx);
        })));
        if reactable {
            let sel_id = id.clone();
            let selected = self.selected_events.contains(&id);
            let sel_label = if selected { "deselect message" } else { "select message" };
            list = list.child(menu::item("mm-select", sel_label, true, Some(selected), palette).on_click(cx.listener(move |this, _, _, cx| {
                close(this, cx);
                this.toggle_selected(&sel_id, cx);
            })));
            let pin_id = id.clone();
            let pinned = self.pinned_ids.contains(&id);
            let label = if pinned { "unpin message" } else { "pin message" };
            list = list.child(menu::item("mm-pin", label, true, None, palette).on_click(cx.listener(move |this, _, _, cx| {
                close(this, cx);
                this.set_pin(pin_id.clone(), !pinned, cx);
            })));
            let room_id = self.room_id.to_string();
            let bookmarked = self.store.read(cx).prefs.bookmarks.iter().any(|b| b.room_id == room_id && b.event_id == id);
            let bm_label = if bookmarked { "remove bookmark" } else { "bookmark message" };
            let bm_event_id = id.clone();
            let bm_sender = name.clone();
            let bm_body = reply_preview(&event.content);
            let bm_room_name = self
                .store
                .read(cx)
                .rooms
                .iter()
                .find(|r| r.id == room_id)
                .map(|r| r.name.clone())
                .unwrap_or_else(|| room_id.clone());
            list = list.child(menu::item("mm-bookmark", bm_label, true, None, palette).on_click(cx.listener(move |this, _, _, cx| {
                close(this, cx);
                let saved_at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                let bm = crate::prefs::Bookmark {
                    room_id: room_id.clone(),
                    room_name: bm_room_name.clone(),
                    event_id: bm_event_id.clone(),
                    sender: bm_sender.clone(),
                    body: bm_body.clone(),
                    saved_at,
                };
                this.store.update(cx, |s, cx| s.toggle_bookmark(bm, cx));
            })));
        }
        list = list.child(menu::item("mm-unread", "mark as unread", true, None, palette).on_click(cx.listener(move |this, _, _, cx| {
            close(this, cx);
            let room_id = this.room_id.clone();
            let backend = Backend::global(cx);
            let state = backend.state.clone();
            drop(backend.run(async move {
                if let Ok(core) = state.core().await {
                    let _ = horo_core::matrix::rooms::set_marked_unread(&core, &room_id, true).await;
                }
            }));
        })));
        if event.is_own && reactable {
            let event_id = id.clone();
            list = list.child(menu::separator(palette)).child(menu::item("mm-delete", "delete", true, None, palette).text_color(palette.danger).on_click(
                // The bar on the message asks "delete it?", as its own
                // delete button does.
                cx.listener(move |this, _, _, cx| {
                    this.menu = None;
                    this.confirm_delete = Some(event_id.clone());
                    cx.notify();
                }),
            ));
        }
        Some(menu::place(at, list))
    }

    fn toggle_selected(&mut self, event_id: &str, cx: &mut Context<Self>) {
        if let Some(pos) = self.selected_events.iter().position(|id| id == event_id) {
            self.selected_events.remove(pos);
        } else {
            self.selected_events.push(event_id.to_owned());
        }
        cx.notify();
    }

    fn selected_event_dtos(&self) -> Vec<&EventItemDto> {
        self.items
            .iter()
            .filter_map(|i| i.event.as_deref())
            .filter(|e| e.event_id.as_deref().is_some_and(|id| self.selected_events.iter().any(|s| s == id)))
            .collect()
    }

    fn selection_bar(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        use gpui_component::{Sizable as _, button::{Button, ButtonVariants as _}};
        if self.selected_events.is_empty() {
            return None;
        }
        let count = self.selected_events.len();
        let own_ids: Vec<String> = self
            .selected_event_dtos()
            .into_iter()
            .filter(|e| e.is_own)
            .filter_map(|e| e.event_id.clone())
            .collect();
        let can_delete = !own_ids.is_empty();
        Some(
            h_flex()
                .id("multi-select-bar")
                .mx(space(22.))
                .mb(space(6.))
                .px(space(14.))
                .py(space(8.))
                .rounded(corner(12.))
                .bg(palette.raised)
                .border_1()
                .border_color(palette.accent)
                .shadow_md()
                .items_center()
                .gap(space(10.))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text)
                        .child(format!("{count} selected")),
                )
                .child(div().flex_1())
                .child(
                    Button::new("ms-copy")
                        .small()
                        .ghost()
                        .label("copy")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let joined = this
                                .selected_event_dtos()
                                .into_iter()
                                .map(|e| {
                                    let who = e.sender_name.as_deref().unwrap_or(&e.sender);
                                    let (txt, _) = body_text(&e.content);
                                    format!("{who}: {txt}")
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(joined));
                            this.selected_events.clear();
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("ms-forward")
                        .small()
                        .ghost()
                        .label("forward…")
                        .on_click(cx.listener(|this, _, window, cx| {
                            let joined = this
                                .selected_event_dtos()
                                .into_iter()
                                .map(|e| body_text(&e.content).0)
                                .filter(|s| !s.is_empty())
                                .collect::<Vec<_>>()
                                .join("\n");
                            this.selected_events.clear();
                            if !joined.is_empty() {
                                this.start_forward(joined, window, cx);
                            }
                            cx.notify();
                        })),
                )
                .when(can_delete, |bar| {
                    let ids = own_ids.clone();
                    bar.child(
                        Button::new("ms-delete")
                            .small()
                            .danger()
                            .label(format!("delete ({})", ids.len()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let to_delete = ids.clone();
                                this.selected_events.clear();
                                for eid in to_delete {
                                    this.redact(eid, cx);
                                }
                                cx.notify();
                            })),
                    )
                })
                .child(
                    Button::new("ms-cancel")
                        .small()
                        .ghost()
                        .label("cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.selected_events.clear();
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }
}

/// How many readers' faces show before it's just a number.
const MAX_FACES: usize = 5;

impl Timeline {
    /// Under the messages: who's typing, and who has read the last one.
    fn footer(&self, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let store = self.store.read(cx);
        let own = store.own_user_id().map(str::to_owned);
        // Typing is per room; a thread shows the room's typists too.
        let typing: Vec<String> = store
            .typing
            .get(self.room_id.as_str())
            .map(|users| users.iter().map(|u| u.display_name.clone().unwrap_or_else(|| localpart(&u.user_id).to_owned())).collect())
            .unwrap_or_default();
        let readers: Vec<String> = self
            .items
            .iter()
            .rev()
            // Receipts hang on messages, not on joins and name changes
            // (the core tracks them that way), so the newest message.
            .filter_map(|i| i.event.as_deref())
            .find(|e| !is_system(&e.content))
            .map(|e| e.read_receipts.iter().filter(|u| own.as_deref() != Some(u.as_str())).cloned().collect())
            .unwrap_or_default();

        let left = (!typing.is_empty()).then(|| {
            let dots = h_flex().gap(space(3.)).children((0..3).map(|i| {
                div()
                    .size(zpx(5.))
                    .rounded_full()
                    .bg(palette.accent_secondary)
                    .with_animation(
                        SharedString::from(format!("typing-dot-{i}")),
                        gpui::Animation::new(std::time::Duration::from_millis(1000)).repeat(),
                        move |dot, t| {
                            // Each dot a fifth of a second behind the last.
                            let phase = (t - i as f32 * 0.2).rem_euclid(1.);
                            dot.opacity(0.3 + 0.7 * (phase * std::f32::consts::PI).sin())
                        },
                    )
            }));
            let verb = if typing.len() == 1 { "is" } else { "are" };
            h_flex()
                .gap(space(9.))
                .text_size(text(12.5))
                .text_color(palette.text_secondary)
                .child(dots)
                .child(format!("{} {verb} typing~", join_names(&typing)))
                .map(|line| motion::fade("typing-in", line))
        });

        let right = (!readers.is_empty()).then(|| {
            // Anyone who has spoken in view brings their own face.
            // Anyone who has spoken in view brings their own face; the rest
            // come from their profiles, fetched once each.
            let profiles = &self.store.read(cx).profiles;
            let mut missing = Vec::new();
            let shown: Vec<(String, String, Option<String>)> = readers
                .iter()
                .take(MAX_FACES)
                .map(|user| {
                    let spoke = self.items.iter().rev().filter_map(|i| i.event.as_deref()).find(|e| &e.sender == user);
                    let (name, picture) = match (spoke, profiles.get(user)) {
                        (Some(e), _) if e.sender_avatar.is_some() => (e.sender_name.clone(), e.sender_avatar.clone()),
                        (spoke, Some(known)) => (known.name.clone().or_else(|| spoke.and_then(|e| e.sender_name.clone())), known.avatar.clone()),
                        (spoke, None) => {
                            missing.push(user.clone());
                            (spoke.and_then(|e| e.sender_name.clone()), None)
                        }
                    };
                    (user.clone(), name.unwrap_or_else(|| localpart(user).to_owned()), picture)
                })
                .collect();
            if !missing.is_empty() {
                let store = self.store.clone();
                cx.defer(move |cx| store.update(cx, |s, cx| s.want_profiles(missing, cx)));
            }
            let faces: Vec<AnyElement> = shown.iter().map(|(user, name, picture)| avatar(user, name, picture.as_deref(), zpx(18.), cx)).collect();
            let overflow = readers.len().saturating_sub(MAX_FACES);
            h_flex()
                .id("read-receipts")
                .gap(space(4.))
                .children(faces)
                .when(overflow > 0, |row| {
                    row.child(div().font_family(palette.mono_font.clone()).text_size(text(10.5)).text_color(palette.text_tertiary).child(format!("+{overflow}")))
                })
                .tooltip({
                    let label = SharedString::from(format!("seen by {}", readers.len()));
                    move |window, cx| gpui_component::tooltip::Tooltip::new(label.clone()).build(window, cx)
                })
        });

        h_flex()
            .flex_none()
            .h(zpx(28.))
            .pl(zpx(40.) + space(30.))
            .pr(space(30.))
            .gap(space(12.))
            .children(left)
            .child(div().flex_1())
            .children(right)
            .into_any_element()
    }

    fn render_item(&mut self, ix: usize, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let Some(item) = self.items.get(ix).cloned() else { return div().into_any_element() };
        let row = match item.kind {
            TimelineRowKind::DateDivider | TimelineRowKind::ReadMarker if self.empty_divider(ix) => div().into_any_element(),
            TimelineRowKind::DateDivider => divider(item.timestamp.map(day_label).unwrap_or_default(), palette.text_tertiary, palette.border_subtle),
            TimelineRowKind::ReadMarker => divider("new".into(), palette.accent_secondary, palette.accent_secondary),
            TimelineRowKind::TimelineStart => div()
                .w_full()
                .pt(space(14.))
                .pb(space(18.))
                .flex()
                .justify_center()
                .text_size(text(12.5))
                .text_color(palette.text_tertiary)
                .child("this is the very beginning~")
                .into_any_element(),
            TimelineRowKind::Event => match &item.event {
                // Call bookkeeping: the call UI already says who's in it.
                Some(event) if !worth_showing(&event.content) => div().into_any_element(),
                Some(event) if sets_room_up(event, self.items[..ix].iter().rev().filter_map(|i| i.event.as_deref())) => div().into_any_element(),
                Some(event) => {
                    // Replies always show the full header + avatar so the
                    // Discord-style curved reply spine connects cleanly to the avatar.
                    let continues = event.reply.is_none()
                        && self.items[..ix]
                            .iter()
                            .rev()
                            .find(|i| i.kind != TimelineRowKind::ReadMarker && i.event.as_deref().is_none_or(|e| worth_showing(&e.content)))
                            .and_then(|prev| prev.event.as_deref())
                            .is_some_and(|prev| continues_group(prev, event));
                    let search_hit = self.search_matches.get(self.search_cursor) == Some(&ix)
                        || (self.search.is_none() && event.event_id.is_some() && self.around() == event.event_id.as_deref());
                    let row = self.message(event, continues, search_hit, palette, cx);
                    self.arrivals.place(&item.id, row)
                }
                None => div().into_any_element(),
            },
        };
        // While older history loads, say so above the top row (as the
        // WebView build's spinner does); otherwise nothing.
        if ix == 0 && self.paginating && !self.at_start {
            return v_flex()
                .w_full()
                .child(div().w_full().py_2().flex().justify_center().text_xs().text_color(palette.text_tertiary).child("loading earlier messages…"))
                .child(row)
                .into_any_element();
        }
        row
    }
}

/// Same sender, close in time, both ordinary messages, and not a reply: no second header.
fn continues_group(prev: &EventItemDto, event: &EventItemDto) -> bool {
    prev.sender == event.sender
        && event.timestamp.saturating_sub(prev.timestamp) < GROUP_WINDOW_MS
        && event.reply.is_none()
        && !is_system(&prev.content)
        && !is_system(&event.content)
}

/// Not bookkeeping (a call's, say) nor a "started a call" notice left behind.
fn worth_showing(content: &ContentDto) -> bool {
    match content {
        ContentDto::CallInvite | ContentDto::RtcNotification { .. } => false,
        ContentDto::State { summary, .. } => summary.is_some(),
        ContentDto::Membership { change, .. } => membership_line(change, "", "").is_some(),
        _ => true,
    }
}

/// What happened to someone's membership, in words: `change` is the SDK's
/// name for it, `by` who did it, and `who` whose it is.
fn membership_line(change: &str, by: &str, who: &str) -> Option<String> {
    Some(match change {
        "joined" | "invitationaccepted" => format!("{who} joined"),
        "left" => format!("{who} left"),
        "invited" => format!("{by} invited {who}"),
        "invitationrejected" => format!("{who} turned down the invite"),
        "invitationrevoked" => format!("{by} took back the invite for {who}"),
        "kicked" => format!("{by} removed {who}"),
        "banned" | "kickedandbanned" => format!("{by} banned {who}"),
        "unbanned" => format!("{by} unbanned {who}"),
        "knocked" => format!("{who} asked to join"),
        "knockaccepted" => format!("{by} let {who} in"),
        "knockretracted" => format!("{who} no longer asks to join"),
        "knockdenied" => format!("{by} turned down {who}"),
        // Nothing that changed, or nothing that makes sense.
        _ => return None,
    })
}

/// Within this of making a room, its settings are part of making it.
const ROOM_SETUP_MS: u64 = 60_000;

/// Whether `event` is only the room being made: its maker joining it, or
/// giving it its first settings. `before` is what came before, newest first.
fn sets_room_up<'a>(event: &EventItemDto, before: impl Iterator<Item = &'a EventItemDto>) -> bool {
    let part_of_it = |e: &EventItemDto| match &e.content {
        // Worth knowing, however early.
        ContentDto::State { event_type, .. } => event_type != "m.room.encryption",
        ContentDto::Membership { change, user_id, .. } => change == "joined" && *user_id == e.sender,
        _ => false,
    };
    if !part_of_it(event) {
        return false;
    }
    for earlier in before {
        if earlier.sender != event.sender || !is_system(&earlier.content) || event.timestamp.saturating_sub(earlier.timestamp) > ROOM_SETUP_MS {
            return false;
        }
        if matches!(&earlier.content, ContentDto::State { event_type, .. } if event_type == "m.room.create") {
            return true;
        }
    }
    false
}

/// Membership, profile and state changes: a quiet line, not a message.
fn is_system(content: &ContentDto) -> bool {
    matches!(content, ContentDto::Membership { .. } | ContentDto::ProfileChange { .. } | ContentDto::State { .. } | ContentDto::CallInvite)
}

fn localpart(user_id: &str) -> &str {
    user_id.trim_start_matches('@').split(':').next().unwrap_or(user_id)
}

/// "a", "a and b", "a, b and c", "a, b and 2 others".
fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [a] => a.clone(),
        [a, b] => format!("{a} and {b}"),
        [a, b, c] => format!("{a}, {b} and {c}"),
        [a, b, rest @ ..] => format!("{a}, {b} and {} others", rest.len()),
    }
}

fn local(ms: u64) -> Option<DateTime<Local>> {
    Local.timestamp_millis_opt(ms as i64).single()
}

fn day_label(ms: u64) -> String {
    let Some(when) = local(ms) else { return String::new() };
    let today = Local::now().date_naive();
    match (today - when.date_naive()).num_days() {
        0 => "today".into(),
        1 => "yesterday".into(),
        _ => when.format("%A, %-d %B").to_string().to_lowercase(),
    }
}

fn time_label(ms: u64) -> String {
    local(ms).map(|t| t.format("%H:%M").to_string()).unwrap_or_default()
}

/// A day between messages, as TimelineView.tsx: a line, the day, a line.
fn divider(label: String, colour: gpui::Hsla, line: gpui::Hsla) -> AnyElement {
    h_flex()
        .w_full()
        .px(space(22.))
        .pt(zpx(18.))
        .pb(zpx(10.))
        .gap(space(12.))
        .child(div().flex_1().h(zpx(1.)).bg(line))
        .child(div().text_size(text(11.)).font_weight(FontWeight::SEMIBOLD).text_color(colour).child(label))
        .child(div().flex_1().h(zpx(1.)).bg(line))
        .into_any_element()
}

/// A one-line description, for what isn't drawn any richer.
fn body_text(content: &ContentDto) -> (String, bool) {
    match content {
        ContentDto::Text { body, .. } | ContentDto::Notice { body, .. } => (body.clone(), false),
        ContentDto::Emote { body, .. } => (format!("* {body}"), false),
        ContentDto::Image { body, .. } => (format!("🖼  {body}"), true),
        ContentDto::Video { body, .. } => (format!("🎞  {body}"), true),
        ContentDto::Audio { media, .. } if media.is_voice => ("🎙  voice message".into(), true),
        ContentDto::Audio { body, .. } => (format!("🎵  {body}"), true),
        ContentDto::File { body, .. } => (format!("📎  {body}"), true),
        ContentDto::Sticker { body, .. } => (format!("sticker: {body}"), true),
        ContentDto::Location { body, .. } => (format!("📍  {body}"), true),
        ContentDto::Poll { question, answers, ended, .. } => {
            let opts: Vec<&str> = answers.iter().map(|a| a.text.as_str()).collect();
            (format!("📊  {question}{}\n{}", if *ended { " (ended)" } else { "" }, opts.join(" · ")), true)
        }
        ContentDto::Redacted => ("message deleted".into(), true),
        ContentDto::UnableToDecrypt { .. } => ("can't decrypt this message yet".into(), true),
        ContentDto::Membership { change, display_name, user_id } => {
            (membership_line(change, "someone", display_name.as_deref().unwrap_or(localpart(user_id))).unwrap_or_default(), true)
        }
        ContentDto::ProfileChange { summary } => (summary.clone(), true),
        ContentDto::State { summary, .. } => (summary.clone().unwrap_or_default(), true),
        ContentDto::CallInvite => ("started a call".into(), true),
        #[allow(unreachable_patterns)]
        _ => ("unsupported message".into(), true),
    }
}

/// A row's stable id, for element ids inside it.
fn event_key(event: &EventItemDto) -> String {
    event.event_id.clone().or_else(|| event.transaction_id.clone()).unwrap_or_else(|| format!("{}-{}", event.sender, event.timestamp))
}

impl Timeline {
    /// The parsed blocks of `html`, parsed once.
    fn blocks(&mut self, html: &str) -> Rc<Vec<Block>> {
        if self.rich.len() > 2000 {
            self.rich.clear();
        }
        self.rich.entry(html.to_owned()).or_insert_with(|| Rc::new(rich::parse(html))).clone()
    }

    /// Play a video or a sound in its message. Ogg/Opus voice messages play
    /// here everywhere; anything else here on macOS and the phones, and
    /// elsewhere in the system's player.
    fn start_media(&mut self, event: &EventItemDto, body: &str, media: &MediaInfoDto, video: bool, cx: &mut Context<Self>) {
        let (Some(event_id), Some(mxc)) = (event.event_id.clone(), media.mxc.clone()) else { return };
        let (name, mime) = (body.to_owned(), media.mimetype.clone());
        let ogg = mime.as_deref().is_some_and(|m| m.starts_with("audio/ogg") || m.starts_with("audio/opus"));
        if !cfg!(plays_media) && !ogg {
            content::open_externally(mxc, name, mime, self.store.clone(), cx);
            return;
        }
        let speaker = self.store.read(cx).prefs.audio_output.clone();
        self.playing = Some(InlineMedia { event_id: event_id.clone(), path: None, state: PlayState::Loading, bar: Rc::new(std::cell::Cell::new(None)) });
        cx.notify();
        let download = content::download_temp(mxc, &name, mime.as_deref(), cx);
        cx.spawn(async move |this, cx| {
            let outcome = download.await;
            // An Ogg file (by its first bytes, whatever its label says) is
            // decoded here and played by horo-rtc, which waits for the speaker
            // to open: both off the UI thread.
            let voice = match &outcome {
                Ok(path) if !video => {
                    let path = path.clone();
                    cx.background_spawn(async move {
                        let bytes = std::fs::read(&path).ok()?;
                        bytes.starts_with(b"OggS").then(|| {
                            let samples = horo_rtc::voice::decode(&bytes).map_err(|e| e.to_string())?;
                            horo_rtc::voice::VoicePlayer::start(samples, speaker.as_deref()).map_err(|e| e.to_string())
                        })
                    })
                    .await
                }
                _ => None,
            };
            let _ = this.update(cx, |timeline, cx| {
                // Moved on to something else (or closed this) meanwhile.
                let Some(playing) = timeline.playing.as_mut().filter(|p| p.event_id == event_id) else { return };
                playing.state = match (outcome, voice) {
                    (Ok(path), Some(voice)) => {
                        playing.path = Some(path);
                        match voice {
                            Ok(player) => PlayState::Voice(player),
                            Err(e) => PlayState::Failed(format!("couldn't play it: {e}").into()),
                        }
                    }
                    (Ok(path), None) => {
                        let state = open_player(&path, video);
                        playing.path = Some(path);
                        state
                    }
                    (Err(e), _) => PlayState::Failed(format!("couldn't fetch it: {e}").into()),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Whether `event` is the one playing.
    fn is_playing(&self, event: &EventItemDto) -> bool {
        self.playing.as_ref().is_some_and(|p| Some(&p.event_id) == event.event_id.as_ref())
    }

    /// Play/pause, a bar to see and seek with, the time, and (for video)
    /// open in player and close.
    fn controls(&mut self, duration_ms: Option<u64>, waveform: Option<&[u16]>, video: bool, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let Some(playing) = self.playing.as_mut() else { return div().into_any_element() };
        let path = playing.path.clone();
        let bar = playing.bar.clone();
        let (state, fraction, time): (Option<bool>, f32, String) = match &mut playing.state {
            PlayState::Loading => (None, 0., "fetching it…".into()),
            PlayState::Failed(why) => return div().text_size(text(12.)).text_color(palette.danger).child(why.clone()).into_any_element(),
            // A phone's own player can't read every format (WebM, MKV).
            #[cfg(all(plays_media, not(desktop)))]
            PlayState::Playing(player) if player.failed() => {
                return div().text_size(text(12.)).text_color(palette.danger).child("this phone can't play this kind of file").into_any_element();
            }
            ready => {
                let (at, length) = ready.position().unwrap_or((0., 0.));
                let length = if length > 0. { length } else { duration_ms.unwrap_or(0) as f64 / 1000. };
                let time = if length > 0. { format!("{} / {}", clock(at), clock(length)) } else { clock(at) };
                (Some(ready.is_playing()), if length > 0. { (at / length).clamp(0., 1.) as f32 } else { 0. }, time)
            }
        };
        let button = |key: &'static str| {
            div().id(key).flex_none().size(zpx(28.)).flex().items_center().justify_center().rounded_full().cursor_pointer().hover(|d| d.bg(palette.inset))
        };
        let toggle = button("media-toggle")
            .child(icon(if state == Some(true) { "icons/pause.svg" } else { "icons/play.svg" }).size(zpx(15.)).text_color(palette.text))
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(playing) = &this.playing {
                    playing.state.toggle();
                }
                cx.notify();
            }));
        let record = bar.clone();
        let track = div()
            .id("media-bar")
            .relative()
            .flex_1()
            .min_w(zpx(60.))
            .h(zpx(if waveform.is_some() { 24. } else { 14. }))
            .flex()
            .items_center()
            .cursor_pointer()
            .child(match waveform {
                Some(samples) => wave(samples, fraction, palette),
                None => div().w_full().h(zpx(4.)).rounded_full().bg(palette.inset).child(div().h_full().w(gpui::relative(fraction)).rounded_full().bg(palette.accent)).into_any_element(),
            })
            // Where the bar was drawn, so a press on it knows how far along.
            .child(gpui::canvas(move |bounds, _, _| record.set(Some(bounds)), |_, _, _, _| {}).absolute().inset_0())
            .on_mouse_down(gpui::MouseButton::Left, cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                let Some(bounds) = bar.get() else { return };
                let along = f32::from(event.position.x - bounds.origin.x) / f32::from(bounds.size.width).max(1.);
                if let Some(playing) = &this.playing {
                    playing.state.seek(along.clamp(0., 1.) as f64);
                }
                cx.stop_propagation();
                cx.notify();
            }));
        h_flex()
            .w_full()
            .gap(space(8.))
            .child(toggle)
            .child(track)
            .child(div().flex_none().font_family(palette.mono_font.clone()).text_size(text(10.5)).text_color(palette.text_tertiary).child(time))
            .when(video, |row| {
                // A phone's row has no room for it.
                row.children(path.filter(|_| cfg!(desktop)).map(|path| {
                    div()
                        .id("media-external")
                        .flex_none()
                        .px(space(6.))
                        .rounded(corner(8.))
                        .cursor_pointer()
                        .text_size(text(11.))
                        .text_color(palette.text_secondary)
                        .hover(|d| d.bg(palette.inset))
                        .child("open in player")
                        .on_click(move |_, _, cx| cx.open_with_system(&path))
                }))
                .child(button("media-close").text_size(text(12.)).text_color(palette.text_tertiary).child("✕").on_click(cx.listener(|this, _, _, cx| {
                    this.playing = None;
                    cx.notify();
                })))
            })
            .into_any_element()
    }

    /// A video, as TimelineView's <video> shows it: a frame the size it
    /// plays at, with its poster (when it has one), a play button and its
    /// length; once playing, its frames and the controls under them.
    fn video(&mut self, event: &EventItemDto, body: &str, media: &MediaInfoDto, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        const MAX: (f32, f32) = if cfg!(desktop) { (400., 320.) } else { (280., 340.) };
        // Without a size in the event, a 16:9 frame (what most clips are)
        // rather than a tall 4:3 box, then the poster's own shape once in.
        let (w, h) = match media.width.zip(media.height) {
            Some(_) => crate::media::fit(media.width, media.height, MAX, 120.),
            None => (MAX.0, (MAX.0 * 9. / 16.).round()),
        };
        let poster = media
            .thumbnail_mxc
            .as_deref()
            .and_then(|mxc| Media::image(mxc, Some(((w * 2.) as u32, (h * 2.) as u32)), cx))
            .or_else(|| {
                // Videos uploaded without a Matrix thumbnail: extract a local
                // preview frame once (skipping huge >50 MB files).
                if media.thumbnail_mxc.is_none() && media.size.is_none_or(|s| s <= 50 * 1024 * 1024) {
                    media.mxc.as_deref().and_then(|mxc| Media::video_poster(mxc, media.mimetype.as_deref(), cx))
                } else {
                    None
                }
            });
        let (w, h) = match (&poster, media.width.zip(media.height)) {
            (Some(poster), None) => imagesize::blob_size(poster.bytes())
                .ok()
                .map(|s| crate::media::fit(Some(s.width as u64), Some(s.height as u64), MAX, 120.))
                .unwrap_or((w, h)),
            _ => (w, h),
        };
        let frame = div().relative().bg(gpui::black()).flex().items_center().justify_center().overflow_hidden();
        let on_its_way = media.mxc.as_ref().is_some_and(|mxc| self.store.read(cx).fetching.contains(mxc));
        let underway = on_its_way.then(|| content::underway(&format!("video/{}", event_key(event)), palette));
        if self.is_playing(event) {
            #[cfg(apple)]
            let picture = match &mut self.playing {
                Some(InlineMedia { state: PlayState::Playing(player), .. }) => player.frame().map(|f| gpui::surface(f).absolute().inset_0().size_full().into_any_element()),
                _ => None,
            };
            #[cfg(target_os = "android")]
            let picture = match &self.playing {
                Some(InlineMedia { state: PlayState::Playing(player), .. }) => player.image(cx).map(|i| img(i).absolute().inset_0().size_full().into_any_element()),
                _ => None,
            };
            #[cfg(not(plays_media))]
            let picture: Option<AnyElement> = None;
            let controls = self.controls(media.duration_ms, None, true, palette, cx);
            // Wide enough for the controls; a narrow video sits centred.
            let wide = w.max(MAX.0.min(300.));
            return v_flex()
                .w(zpx(wide))
                .max_w_full()
                .rounded(corner(10.))
                .overflow_hidden()
                .bg(palette.card)
                // Its black rounds itself: gpui clips to a rectangle.
                .child(content::fitted(wide, h, frame.rounded_t(corner(10.)).children(picture).children(underway)))
                .child(div().px(space(8.)).py(space(5.)).child(controls))
                .into_any_element();
        }
        let length = media.duration_ms.map(crate::views::content::duration);
        let size = media.size.map(|n| match n {
            n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / (1u64 << 20) as f64),
            n => format!("{} KB", (n >> 10).max(1)),
        });
        let has_poster = poster.is_some();
        let (event, body, media) = (event.clone(), body.to_owned(), media.clone());
        let frame = frame
            .id(SharedString::from(format!("video/{}", event_key(&event))))
            .rounded(corner(10.))
            .when(!has_poster, |d| d.bg(palette.card).border_1().border_color(palette.border_subtle))
            .cursor_pointer()
            .children(poster.map(|poster| img(poster).absolute().inset_0().size_full().aspect_ratio(w / h).rounded(corner(10.)).object_fit(gpui::ObjectFit::Cover)))
            .child(
                div()
                    .size(zpx(48.))
                    .rounded_full()
                    .bg(Hsla { a: 0.72, ..gpui::black() })
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|d| d.bg(Hsla { a: 0.85, ..gpui::black() }))
                    .child(icon("icons/play.svg").size(zpx(20.)).text_color(gpui::white())),
            )
            // No poster: what it is and how big, along the foot, as a file
            // would say it, instead of a name floating in a black box.
            .when(!has_poster, |d| {
                d.child(
                    h_flex()
                        .absolute()
                        .left(zpx(12.))
                        .right(zpx(12.))
                        .bottom(zpx(10.))
                        .gap(space(8.))
                        .child(icon("icons/video.svg").flex_none().size(zpx(14.)).text_color(palette.text_tertiary))
                        .child(div().flex_1().min_w_0().truncate().text_size(text(12.)).text_color(palette.text_secondary).child(body.clone()))
                        .children(size.map(|s| div().flex_none().font_family(palette.mono_font.clone()).text_size(text(10.5)).text_color(palette.text_tertiary).child(s))),
                )
            })
            .children(length.map(|length| {
                div()
                    .absolute()
                    .top(zpx(8.))
                    .right(zpx(8.))
                    .px(space(6.))
                    .py(zpx(1.))
                    .rounded(corner(6.))
                    .bg(Hsla { a: 0.72, ..gpui::black() })
                    .font_family(palette.mono_font.clone())
                    .text_size(text(10.5))
                    .text_color(gpui::white())
                    .child(length)
            }))
            .children(underway)
            .on_click(cx.listener(move |this, _, _, cx| this.start_media(&event, &body, &media, true, cx)));
        content::fitted(w, h, frame).into_any_element()
    }

    /// A sound or a voice message, as AudioBody: its icon, then play and
    /// the bar (or, once playing, the controls), then its length.
    fn audio(&mut self, event: &EventItemDto, body: &str, media: &MediaInfoDto, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let glyph = icon(if media.is_voice { "icons/mic.svg" } else { "icons/music.svg" }).flex_none().size(zpx(16.)).text_color(palette.accent_secondary);
        let middle = if self.is_playing(event) {
            self.controls(media.duration_ms, media.waveform.as_deref().filter(|w| !w.is_empty()), false, palette, cx)
        } else {
            let length = media.duration_ms;
            let waveform = media.waveform.clone().filter(|w| !w.is_empty());
            let (event, body, media) = (event.clone(), body.to_owned(), media.clone());
            h_flex()
                .w_full()
                .gap(space(8.))
                .child(
                    div()
                        .id(SharedString::from(format!("audio/{}", event_key(&event))))
                        .flex_none()
                        .size(zpx(28.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .cursor_pointer()
                        .hover(|d| d.bg(palette.inset))
                        .child(icon("icons/play.svg").size(zpx(15.)).text_color(palette.text))
                        .on_click(cx.listener(move |this, _, _, cx| this.start_media(&event, &body, &media, false, cx))),
                )
                .child(match waveform {
                    Some(samples) => div().flex_1().min_w(zpx(60.)).h(zpx(24.)).flex().items_center().child(wave(&samples, 0., palette)).into_any_element(),
                    None => div().flex_1().min_w(zpx(60.)).h(zpx(4.)).rounded_full().bg(palette.inset).into_any_element(),
                })
                .children(length.map(|ms| {
                    div().flex_none().font_family(palette.mono_font.clone()).text_size(text(10.5)).text_color(palette.text_tertiary).child(crate::views::content::duration(ms))
                }))
                .into_any_element()
        };
        h_flex()
            .mt(zpx(4.))
            .w(zpx(340.))
            .max_w_full()
            .gap(space(10.))
            .px(space(12.))
            .py(space(7.))
            .rounded(corner(16.))
            .bg(palette.card)
            .border_1()
            .border_color(palette.border_subtle)
            .child(glyph)
            .child(div().flex_1().min_w_0().child(middle))
            .into_any_element()
    }

    /// The message's body: formatted text, a picture, a card, or a line.
    fn body(&mut self, event: &EventItemDto, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let id = event_key(event);
        let store = self.store.clone();
        let this = cx.weak_entity();
        let reveal_key = id.clone();
        let rich_ctx = content::RichContext {
            store: store.clone(),
            spoilers_revealed: self.revealed_spoilers.contains(&id),
            on_reveal_spoiler: Rc::new(move |cx: &mut App| {
                let key = reveal_key.clone();
                let _ = this.update(cx, |t, cx| {
                    t.revealed_spoilers.insert(key);
                    cx.notify();
                });
            }),
        };
        match &event.content {
            ContentDto::Text { body, .. } if horo_core::gif::standalone_gif_url(body).is_some() => {
                let url = horo_core::gif::standalone_gif_url(body).unwrap();
                let auto = self.store.read(cx).prefs.link_previews && horo_core::gif::is_klipy_url(url);
                if auto || self.loaded_gifs.contains(url) {
                    return content::remote_gif(&id, url, palette, cx);
                }
                let url = url.to_owned();
                content::unloaded_gif(&id, &url, palette).on_click(cx.listener(move |this, _, _, cx| {
                    this.loaded_gifs.insert(url.clone());
                    cx.notify();
                })).into_any_element()
            }
            ContentDto::Text { formatted: Some(html), .. } | ContentDto::Notice { formatted: Some(html), .. } if !event.is_emoji_only => {
                let colour = if matches!(event.content, ContentDto::Notice { .. }) { palette.text_secondary } else { palette.text };
                let blocks = self.blocks(html);
                content::rich(&id, &blocks, colour, &rich_ctx, palette, cx)
            }
            ContentDto::Emote { formatted: Some(html), .. } => {
                let blocks = self.blocks(&format!("* {html}"));
                div().italic().child(content::rich(&id, &blocks, palette.text, &rich_ctx, palette, cx)).into_any_element()
            }
            ContentDto::Text { body, .. } | ContentDto::Notice { body, .. } if !event.is_emoji_only => {
                let colour = if matches!(event.content, ContentDto::Notice { .. }) { palette.text_secondary } else { palette.text };
                div().w_full().text_color(colour).child(content::linked_plain(&id, body, colour, &rich_ctx, palette)).into_any_element()
            }
            ContentDto::Emote { body, .. } => {
                div().w_full().italic().text_color(palette.text).child(content::linked_plain(&id, &format!("* {body}"), palette.text, &rich_ctx, palette)).into_any_element()
            }
            ContentDto::Image { body, media } => {
                let is_spoiler = body.starts_with("SPOILER_") || body.starts_with("||");
                if is_spoiler && !self.revealed_spoilers.contains(&id) {
                    let key = id.clone();
                    return div()
                        .id(SharedString::from(format!("spoiler-media/{id}")))
                        .w(zpx(280.))
                        .h(zpx(140.))
                        .rounded(corner(12.))
                        .bg(palette.raised)
                        .border_1()
                        .border_color(palette.border)
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(zpx(6.))
                        .cursor_pointer()
                        .hover(|d| d.border_color(palette.accent))
                        .child(
                            div()
                                .px(space(10.))
                                .py(zpx(3.))
                                .rounded_full()
                                .bg(palette.app)
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(palette.text)
                                .child("SPOILER"),
                        )
                        .child(div().text_xs().text_color(palette.text_tertiary).child("click to reveal image"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.revealed_spoilers.insert(key.clone());
                            cx.notify();
                        }))
                        .into_any_element();
                }
                let entity = cx.entity().clone();
                let store = store.clone();
                let key = event_key(event);
                let fallback = LightboxItem {
                    mxc: media.mxc.clone(),
                    thumbnail: media.thumbnail_mxc.clone().or_else(|| media.mxc.clone()),
                    width: media.width,
                    height: media.height,
                    name: body.clone(),
                };
                content::picture(&id, media, false, palette, cx, move |cx| {
                    let lightbox = entity.read(cx).lightbox_for(&key, fallback.clone());
                    store.update(cx, |s, cx| s.open_lightbox(lightbox, cx));
                })
            }
            ContentDto::Sticker { body, media } => {
                let store = store.clone();
                let item = LightboxItem {
                    mxc: media.mxc.clone(),
                    thumbnail: media.thumbnail_mxc.clone().or_else(|| media.mxc.clone()),
                    width: media.width,
                    height: media.height,
                    name: body.clone(),
                };
                content::picture(&id, media, true, palette, cx, move |cx| {
                    store.update(cx, |s, cx| s.open_lightbox(Lightbox::single(item.clone()), cx));
                })
            }
            ContentDto::Video { body, media } => self.video(event, body, media, palette, cx),
            ContentDto::Audio { body, media } => {
                self.audio(event, body, media, palette, cx)
            }
            ContentDto::File { body, media } => {
                // Android has an app to open most files with; its card can save too.
                let open = if cfg!(target_os = "android") { Open::Elsewhere(self.store.clone()) } else { Open::Save(self.store.clone()) };
                content::card(&id, "📎", body, media, open, palette, cx)
            }
            ContentDto::Poll { question, answers, total_votes, ended } => {
                let own = self.store.read(cx).own_user_id().map(str::to_owned);
                let poll_id = event.event_id.clone();
                let can_end = event.is_own && !*ended && poll_id.is_some();
                let total = *total_votes;
                let ended = *ended;
                let question_for_end = question.clone();
                let poll_id_for_end = poll_id.clone();
                v_flex()
                    .w(zpx(360.))
                    .max_w_full()
                    .p(space(12.))
                    .gap(zpx(8.))
                    .rounded(corner(14.))
                    .bg(palette.card)
                    .border_1()
                    .border_color(palette.border_subtle)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap(space(8.))
                            .child(div().text_sm().font_weight(FontWeight::BOLD).text_color(palette.text).child(question.clone()))
                            .when(ended, |r| {
                                r.child(
                                    div()
                                        .px(space(6.))
                                        .py(zpx(1.))
                                        .rounded_full()
                                        .bg(palette.raised)
                                        .text_size(text(10.))
                                        .text_color(palette.text_tertiary)
                                        .child("ended"),
                                )
                            }),
                    )
                    .children(answers.iter().enumerate().map(|(ix, ans)| {
                        let count = ans.voters.len();
                        let pct = if total > 0 { (count as f32 / total as f32).clamp(0.0, 1.0) } else { 0.0 };
                        let voted = own.as_deref().is_some_and(|me| ans.voters.iter().any(|u| u == me));
                        let pid = poll_id.clone();
                        let aid = ans.id.clone();
                        div()
                            .id(SharedString::from(format!("poll/{id}/{ix}")))
                            .relative()
                            .overflow_hidden()
                            .rounded(corner(10.))
                            .bg(palette.app)
                            .border_1()
                            .border_color(if voted { palette.accent } else { palette.border_subtle })
                            .when(!ended && pid.is_some(), |d| d.cursor_pointer().hover(|d| d.border_color(palette.accent)))
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .bottom_0()
                                    .left_0()
                                    .w(gpui::relative(pct))
                                    .bg(gpui::Hsla { a: if voted { 0.22 } else { 0.10 }, ..palette.accent }),
                            )
                            .child(
                                h_flex()
                                    .relative()
                                    .items_center()
                                    .justify_between()
                                    .px(space(10.))
                                    .py(zpx(7.))
                                    .gap(space(8.))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(if voted { FontWeight::BOLD } else { FontWeight::NORMAL })
                                            .text_color(palette.text)
                                            .child(if voted { format!("✓ {}", ans.text) } else { ans.text.clone() }),
                                    )
                                    .child(
                                        div()
                                            .font_family(palette.mono_font.clone())
                                            .text_size(text(10.5))
                                            .text_color(palette.text_tertiary)
                                            .child(format!("{count} ({:.0}%)", pct * 100.0)),
                                    ),
                            )
                            .when(!ended, |d| {
                                d.on_click(cx.listener(move |this, _, _, cx| {
                                    let Some(pid) = pid.clone() else { return };
                                    let aid = aid.clone();
                                    let room_id = this.room_id.clone();
                                    let thread = this.thread_root.clone();
                                    let backend = Backend::global(cx);
                                    let state = backend.state.clone();
                                    drop(backend.run(async move {
                                        if let Ok(core) = state.core().await {
                                            let _ = timeline::vote_poll(&core, &room_id, thread.as_deref(), &pid, aid).await;
                                        }
                                    }));
                                }))
                            })
                    }))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .pt(zpx(2.))
                            .child(
                                div()
                                    .text_size(text(10.5))
                                    .text_color(palette.text_tertiary)
                                    .child(if total == 1 { "1 vote".to_owned() } else { format!("{total} votes") }),
                            )
                            .when(can_end, |row| {
                                row.child(
                                    div()
                                        .id(SharedString::from(format!("poll-end/{id}")))
                                        .text_size(text(10.5))
                                        .text_color(palette.accent)
                                        .cursor_pointer()
                                        .hover(|d| d.underline())
                                        .child("close poll")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let Some(pid) = poll_id_for_end.clone() else { return };
                                            let summary = format!("Poll ended: {question_for_end}");
                                            let room_id = this.room_id.clone();
                                            let thread = this.thread_root.clone();
                                            let backend = Backend::global(cx);
                                            let state = backend.state.clone();
                                            drop(backend.run(async move {
                                                if let Ok(core) = state.core().await {
                                                    let _ = timeline::end_poll(&core, &room_id, thread.as_deref(), &pid, summary).await;
                                                }
                                            }));
                                        })),
                                )
                            }),
                    )
                    .into_any_element()
            }
            content => {
                let (text, muted) = body_text(content);
                div()
                    .w_full()
                    .text_color(if muted { palette.text_tertiary } else { palette.text })
                    .when(muted, |d| d.italic())
                    .when(event.is_emoji_only, |d| d.text_size(crate::theme::emoji_message_text()))
                    .child(content::plain(format!("select/{}", event_key(event)), text, palette))
                    .into_any_element()
            }
        }
    }

    /// Collect every picture in the loaded timeline in chronological order and
    /// point the lightbox at the clicked one so the user can step through
    /// previously/subsequently sent media with arrows.
    fn lightbox_for(&self, clicked_key: &str, fallback: LightboxItem) -> Lightbox {
        let mut items = Vec::new();
        let mut index = None;
        for ev in self.items.iter().filter_map(|i| i.event.as_deref()) {
            if let ContentDto::Image { body, media } = &ev.content {
                if event_key(ev) == clicked_key {
                    index = Some(items.len());
                }
                items.push(LightboxItem {
                    mxc: media.mxc.clone(),
                    thumbnail: media.thumbnail_mxc.clone().or_else(|| media.mxc.clone()),
                    width: media.width,
                    height: media.height,
                    name: body.clone(),
                });
            }
        }
        match index {
            Some(index) => Lightbox::new(items, index),
            None => Lightbox::single(fallback),
        }
    }

    /// Join (or navigate to) a Matrix Space / room from a rich invite card.
    fn join_invite(&mut self, preview: SpaceInvitePreview, cx: &mut Context<Self>) {
        let store_ref = self.store.read(cx);
        let already_space = !preview.room_id.is_empty() && store_ref.spaces.iter().any(|s| s.id == preview.room_id);
        let already_room = !preview.room_id.is_empty()
            && store_ref
                .rooms
                .iter()
                .any(|r| r.id == preview.room_id && r.membership == RoomMembership::Joined);
        if already_space {
            let id = preview.room_id.clone();
            self.store.update(cx, |s, cx| s.open_space(Some(id), cx));
            return;
        }
        if already_room {
            let id = preview.room_id.clone();
            self.store.update(cx, |s, cx| s.open_room(id, cx));
            return;
        }

        if self.joining_invites.contains(&preview.raw_link) {
            return;
        }
        let raw_link = preview.raw_link.clone();
        self.joining_invites.insert(raw_link.clone());
        cx.notify();

        let backend = Backend::global(cx);
        let is_space_hint = preview.is_space;
        let room_id_hint = preview.room_id.clone();
        let via = preview.via.clone();
        let raw_for_join = raw_link.clone();
        let task = backend.run({
            let state = backend.state.clone();
            async move {
                let core = state.core().await?;
                if is_space_hint
                    && let Ok(rid) = OwnedRoomId::try_from(room_id_hint.as_str())
                {
                    let res = rooms::join_space(&core, &rid, &via).await?;
                    return Ok::<_, horo_core::Error>((rid.to_string(), true, res.left_out));
                }
                let joined_id = rooms::join(&core, &raw_for_join, &via).await?;
                let is_space = OwnedRoomId::try_from(joined_id.as_str())
                    .ok()
                    .and_then(|rid| core.client.get_room(&rid))
                    .is_some_and(|r| r.is_space());
                if is_space && let Ok(rid) = OwnedRoomId::try_from(joined_id.as_str()) {
                    let left_out = rooms::join_space(&core, &rid, &via).await.map(|r| r.left_out).unwrap_or(0);
                    return Ok((joined_id, true, left_out));
                }
                Ok((joined_id, is_space, 0))
            }
        });

        let store = self.store.downgrade();
        cx.spawn(async move |this, cx| {
            let outcome = task
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
            match outcome {
                Ok((room_id, is_space, left_out)) => {
                    let _ = store.update(cx, |s, cx| s.refresh_spaces_now(cx));
                    let mut found_space = is_space;
                    for _ in 0..(5000 / 120) {
                        let (in_spaces, in_rooms) = store
                            .update(cx, |s, _| {
                                (
                                    s.spaces.iter().any(|sp| sp.id == room_id),
                                    s.rooms.iter().any(|r| r.id == room_id && !r.is_space && r.membership == RoomMembership::Joined),
                                )
                            })
                            .unwrap_or((false, false));
                        if in_spaces {
                            found_space = true;
                            break;
                        }
                        if in_rooms {
                            found_space = false;
                            break;
                        }
                        cx.background_executor().timer(std::time::Duration::from_millis(120)).await;
                    }
                    let _ = this.update(cx, |this, cx| {
                        this.joining_invites.remove(&raw_link);
                        if let Some(InvitePreviewState::Ready(p)) = this.invite_previews.get_mut(&raw_link) {
                            p.membership = RoomMembership::Joined;
                            if p.room_id.is_empty() {
                                p.room_id = room_id.clone();
                            }
                        }
                        let name = preview.name.clone();
                        this.store.update(cx, |s, cx| {
                            if found_space {
                                s.open_space(Some(room_id.clone()), cx);
                                if left_out > 0 {
                                    let which = if left_out == 1 { "one room is".to_owned() } else { format!("{left_out} rooms are") };
                                    s.show_banner(
                                        crate::store::Tone::Info,
                                        format!("joined {name}! {which} invite-only — ask someone there to let you in"),
                                        cx,
                                    );
                                } else {
                                    s.show_banner(crate::store::Tone::Info, format!("joined {name}!"), cx);
                                }
                            } else {
                                s.open_room(room_id.clone(), cx);
                                s.show_banner(crate::store::Tone::Info, format!("joined {name}!"), cx);
                            }
                        });
                        cx.notify();
                    });
                }
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.joining_invites.remove(&raw_link);
                        this.store.update(cx, |s, cx| {
                            s.show_banner(crate::store::Tone::Error, format!("couldn't join: {e}"), cx);
                        });
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    /// Rich Discord-style embed card for a Matrix Space / room invite link in a message.
    fn space_invite_card(&mut self, event: &EventItemDto, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let body = match &event.content {
            ContentDto::Text { body, .. } => body,
            _ => return None,
        };
        let link = rooms::first_invite_link(body)?;
        match self.invite_previews.get(&link).cloned() {
            Some(InvitePreviewState::Ready(preview)) => {
                let store_ref = self.store.read(cx);
                let already_joined = !preview.room_id.is_empty()
                    && (store_ref.spaces.iter().any(|s| s.id == preview.room_id)
                        || store_ref
                            .rooms
                            .iter()
                            .any(|r| r.id == preview.room_id && r.membership == RoomMembership::Joined));
                let is_joining = self.joining_invites.contains(&preview.raw_link);
                let seed = if !preview.room_id.is_empty() { preview.room_id.as_str() } else { preview.name.as_str() };

                let banner = {
                    if let Some(image) = preview
                        .profile
                        .banner_url
                        .as_deref()
                        .and_then(|mxc| Media::image(mxc, Some((680, 200)), cx))
                    {
                        div()
                            .relative()
                            .h(zpx(84.))
                            .w_full()
                            .overflow_hidden()
                            .child(img(image).size_full().object_fit(gpui::ObjectFit::Cover))
                    } else if let Some((a, b)) = preview.profile.banner.as_deref().and_then(banner_gradient) {
                        div().relative().h(zpx(84.)).w_full().bg(linear_gradient(
                            135.,
                            linear_color_stop(gpui::rgb(a), 0.),
                            linear_color_stop(gpui::rgb(b), 1.),
                        ))
                    } else {
                        let c1 = accent_for(seed);
                        let c2 = Hsla {
                            h: (c1.h + 0.08) % 1.0,
                            s: (c1.s + 0.08).min(1.0),
                            l: (c1.l + 0.12).min(0.75),
                            a: 1.0,
                        };
                        div().relative().h(zpx(84.)).w_full().bg(linear_gradient(
                            135.,
                            linear_color_stop(c1, 0.),
                            linear_color_stop(c2, 1.),
                        ))
                    }
                };

                let tag = preview
                    .profile
                    .tag
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.chars().take(4).collect::<String>());

                let est_label = preview.created_at.and_then(|ms| {
                    Local
                        .timestamp_millis_opt(ms as i64)
                        .single()
                        .map(|dt| format!("Est. {}", dt.format("%b %Y")))
                });

                let topic = preview.topic.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(|t| {
                    if t.chars().count() > 140 {
                        let clipped: String = t.chars().take(139).collect();
                        format!("{clipped}…")
                    } else {
                        t.to_owned()
                    }
                });

                let btn_label = if is_joining {
                    "Joining…"
                } else if already_joined {
                    if preview.is_space { "Go to Space" } else { "Go to Room" }
                } else if preview.membership == RoomMembership::Invited {
                    "Accept Invite"
                } else if preview.join_rule == "knock" {
                    "Request to Join"
                } else if preview.is_space {
                    "Join Space"
                } else {
                    "Join Room"
                };

                let btn_bg: Hsla = if is_joining {
                    gpui::rgb(0x1E6B3A).into()
                } else {
                    gpui::rgb(0x248046).into()
                };
                let btn_hover: Hsla = gpui::rgb(0x1A6334).into();

                let traits: Vec<_> = preview
                    .profile
                    .traits
                    .iter()
                    .filter(|t| !t.label.trim().is_empty())
                    .take(4)
                    .cloned()
                    .collect();

                let click_preview = preview.clone();
                let ev_key = event_key(event);

                Some(
                    v_flex()
                        .id(SharedString::from(format!("space-invite/{ev_key}")))
                        .mt(zpx(8.))
                        .w(zpx(340.))
                        .max_w_full()
                        .rounded(corner(16.))
                        .overflow_hidden()
                        .bg(palette.card)
                        .border_1()
                        .border_color(palette.border_subtle)
                        .child(banner)
                        .child(
                            v_flex()
                                .px(space(16.))
                                .pb(space(16.))
                                .child(
                                    div()
                                        .mt(zpx(-32.))
                                        .size(zpx(64.))
                                        .rounded(corner(16.))
                                        .p(zpx(4.))
                                        .bg(palette.card)
                                        .child(
                                            div()
                                                .size(zpx(56.))
                                                .rounded(corner(12.))
                                                .overflow_hidden()
                                                .child(avatar(seed, &preview.name, preview.avatar_url.as_deref(), zpx(56.), cx)),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .mt(zpx(10.))
                                        .gap(space(6.))
                                        .items_center()
                                        .child(
                                            div()
                                                .truncate()
                                                .font_family(palette.heading_font.clone())
                                                .font_weight(FontWeight::EXTRA_BOLD)
                                                .text_size(heading(16.))
                                                .text_color(palette.text)
                                                .child(preview.name.clone()),
                                        )
                                        .children(tag.map(|t| {
                                            div()
                                                .flex_none()
                                                .px(space(6.))
                                                .py(zpx(1.))
                                                .rounded(corner(6.))
                                                .bg(Hsla { a: 0.16, ..palette.accent })
                                                .font_family(palette.mono_font.clone())
                                                .text_size(text(10.))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(palette.accent)
                                                .child(t)
                                        })),
                                )
                                .when(preview.member_count > 0 || preview.canonical_alias.is_some(), |col| {
                                    col.child(
                                        h_flex()
                                            .mt(zpx(4.))
                                            .gap(space(10.))
                                            .items_center()
                                            .flex_wrap()
                                            .when(preview.member_count > 0, |row| {
                                                let count = preview.member_count;
                                                row.child(
                                                    h_flex()
                                                        .gap(zpx(5.))
                                                        .items_center()
                                                        .child(div().size(zpx(8.)).rounded_full().bg(palette.online))
                                                        .child(
                                                            div()
                                                                .text_size(text(12.))
                                                                .text_color(palette.text_secondary)
                                                                .child(format!(
                                                                    "{count} {}",
                                                                    if count == 1 { "Member" } else { "Members" }
                                                                )),
                                                        ),
                                                )
                                            })
                                            .when_some(preview.canonical_alias.clone().filter(|a| a != &preview.name), |row, alias| {
                                                row.child(
                                                    div()
                                                        .truncate()
                                                        .font_family(palette.mono_font.clone())
                                                        .text_size(text(11.))
                                                        .text_color(palette.text_tertiary)
                                                        .child(alias),
                                                )
                                            }),
                                    )
                                })
                                .children(est_label.map(|est| {
                                    div()
                                        .mt(zpx(3.))
                                        .text_size(text(12.))
                                        .text_color(palette.text_tertiary)
                                        .child(est)
                                }))
                                .children(topic.map(|t| {
                                    div()
                                        .mt(zpx(6.))
                                        .text_size(text(12.))
                                        .line_height(gpui::relative(1.4))
                                        .text_color(palette.text_secondary)
                                        .child(t)
                                }))
                                .when(!traits.is_empty(), |col| {
                                    col.child(
                                        h_flex()
                                            .mt(zpx(8.))
                                            .flex_wrap()
                                            .gap(zpx(5.))
                                            .children(traits.into_iter().map(|tr| {
                                                h_flex()
                                                    .gap(zpx(4.))
                                                    .items_center()
                                                    .px(space(8.))
                                                    .py(zpx(2.))
                                                    .rounded(corner(8.))
                                                    .bg(palette.raised)
                                                    .border_1()
                                                    .border_color(palette.border_subtle)
                                                    .text_size(text(11.))
                                                    .text_color(palette.text_secondary)
                                                    .when(!tr.emoji.is_empty(), |r| r.child(tr.emoji))
                                                    .child(tr.label)
                                            })),
                                    )
                                })
                                .child(
                                    div()
                                        .id(SharedString::from(format!("space-invite-btn/{ev_key}")))
                                        .mt(zpx(14.))
                                        .h(zpx(38.))
                                        .w_full()
                                        .rounded(corner(8.))
                                        .bg(btn_bg)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_size(text(13.5))
                                        .text_color(gpui::rgb(0xFFFFFF))
                                        .when(!is_joining, |d| {
                                            d.cursor_pointer()
                                                .hover(move |s| s.bg(btn_hover))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.join_invite((*click_preview).clone(), cx);
                                                }))
                                        })
                                        .child(btn_label),
                                ),
                        )
                        .into_any_element(),
                )
            }
            Some(InvitePreviewState::Loading | InvitePreviewState::None) => None,
            None => {
                self.invite_previews.insert(link.clone(), InvitePreviewState::Loading);
                let fetch_link = link.clone();
                let backend = Backend::global(cx);
                let task = backend.run({
                    let state = backend.state.clone();
                    async move {
                        let core = state.core().await?;
                        horo_core::matrix::spaces::preview_invite(&core, &fetch_link).await
                    }
                });
                cx.spawn(async move |this, cx| {
                    let result = task.await.ok().and_then(|r| r.ok());
                    let _ = this.update(cx, |this, cx| {
                        this.invite_previews.insert(
                            link,
                            match result {
                                Some(preview) => InvitePreviewState::Ready(Box::new(preview)),
                                None => InvitePreviewState::None,
                            },
                        );
                        cx.notify();
                    });
                })
                .detach();
                None
            }
        }
    }

    /// One message, as MessageRow.tsx lays it out: a 40px column with the
    /// face (or, continuing a group, the time on hover), then the sender in
    /// their accent, the time and any device warning, the reply, the body,
    /// reactions and the thread.
    fn link_preview(&mut self, event: &EventItemDto, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let store = self.store.read(cx);
        // A room that isn't in the list counts as encrypted, to be safe.
        let encrypted = store.rooms.iter().find(|r| r.id.as_str() == self.room_id.as_str()).is_none_or(|r| r.is_encrypted);
        let previewed = store.prefs.previewed_links(encrypted);
        if previewed == crate::prefs::PreviewedLinks::None {
            return None;
        }
        let body = match &event.content {
            ContentDto::Text { body, .. } => body,
            _ => return None,
        };
        if horo_core::gif::standalone_gif_url(body).is_some() {
            return None;
        }
        let url = horo_core::link_preview::first_url(body)?;
        let known_only = previewed == crate::prefs::PreviewedLinks::KnownSites;
        if known_only && !horo_core::link_preview::is_known_site(&url) {
            return None;
        }
        match self.link_previews.get(&url).cloned() {
            Some(LinkPreviewState::Ready(preview)) => {
                let open_url = preview.url.clone();
                let embed_image = preview.image.as_deref().and_then(|img_url| Media::remote_image(img_url, cx));
                if preview.is_direct_image {
                    let image = embed_image?;
                    let size = imagesize::blob_size(image.bytes()).ok();
                    let (w, h) = crate::media::fit(size.map(|s| s.width as u64), size.map(|s| s.height as u64), (380., 280.), 48.);
                    let frame = div()
                        .id(SharedString::from(format!("lp-img/{}", event_key(event))))
                        .rounded(corner(10.))
                        .overflow_hidden()
                        .cursor_pointer()
                        .on_click(move |_, _, cx| cx.open_url(&open_url))
                        .child(img(image).size_full().rounded(corner(10.)).object_fit(gpui::ObjectFit::Contain));
                    return Some(content::fitted(w, h, frame).mt(zpx(6.)).into_any_element());
                }
                let bar_color: Hsla = preview.color.map(|c| gpui::rgb(c).into()).unwrap_or(palette.accent);
                Some(
                    h_flex()
                        .id(SharedString::from(format!("lp/{}", event_key(event))))
                        .mt(zpx(6.))
                        .max_w(zpx(440.))
                        .rounded(corner(10.))
                        .overflow_hidden()
                        .bg(palette.card)
                        .border_1()
                        .border_color(palette.border_subtle)
                        .cursor_pointer()
                        .hover(|d| d.bg(palette.raised))
                        .on_click(move |_, _, cx| cx.open_url(&open_url))
                        .child(div().flex_none().w(zpx(3.5)).self_stretch().bg(bar_color))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(zpx(3.))
                                .px(space(12.))
                                .py(space(9.))
                                .child(div().text_size(text(11.)).text_color(palette.text_tertiary).child(preview.site))
                                .child(div().text_size(text(13.5)).font_weight(FontWeight::BOLD).text_color(palette.accent).child(preview.title))
                                .children(preview.description.map(|desc| div().text_size(text(12.)).text_color(palette.text_secondary).child(desc)))
                                .children(embed_image.map(|image| {
                                    div()
                                        .mt(zpx(6.))
                                        .max_w(zpx(380.))
                                        .max_h(zpx(210.))
                                        .rounded(corner(8.))
                                        .overflow_hidden()
                                        .child(img(image).w_full().max_h(zpx(210.)).object_fit(gpui::ObjectFit::Cover))
                                })),
                        )
                        .into_any_element(),
                )
            }
            Some(LinkPreviewState::Loading | LinkPreviewState::None) => None,
            None => {
                self.link_previews.insert(url.clone(), LinkPreviewState::Loading);
                let fetch_url = url.clone();
                let backend = Backend::global(cx);
                let task = backend.run(async move {
                    if known_only {
                        horo_core::link_preview::fetch_known_site(&fetch_url).await
                    } else {
                        horo_core::link_preview::fetch(&fetch_url).await
                    }
                });
                cx.spawn(async move |this, cx| {
                    let result = task.await.ok().flatten();
                    let _ = this.update(cx, |this, cx| {
                        this.link_previews.insert(
                            url,
                            match result {
                                Some(preview) => LinkPreviewState::Ready(preview),
                                None => LinkPreviewState::None,
                            },
                        );
                        cx.notify();
                    });
                })
                .detach();
                None
            }
        }
    }

    fn message(&mut self, event: &EventItemDto, continues: bool, search_hit: bool, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let name = event.sender_name.clone().unwrap_or_else(|| event.sender.trim_start_matches('@').split(':').next().unwrap_or_default().to_owned());

        if is_system(&event.content) {
            let (raw_line, _) = body_text(&event.content);
            let line = match &event.content {
                ContentDto::State { .. } | ContentDto::CallInvite => format!("{name} {raw_line}"),
                ContentDto::Membership { change, display_name, user_id } => {
                    membership_line(change, &name, display_name.as_deref().unwrap_or(localpart(user_id))).unwrap_or(raw_line)
                }
                _ => raw_line,
            };
            return h_flex()
                .w_full()
                .px(space(22.))
                .child(
                    h_flex()
                        .group("system-msg")
                        .w_full()
                        .gap(space(10.))
                        .py(space(6.))
                        .pl(zpx(40.) + space(12.) + space(8.))
                        .text_size(text(12.))
                        .text_color(palette.text_tertiary)
                        .child(div().flex_1().min_w_0().child(line))
                        .child(
                            div()
                                .flex_none()
                                .font_family(palette.mono_font.clone())
                                .text_size(text(10.5))
                                .invisible()
                                .group_hover("system-msg", |s| s.visible())
                                .child(time_label(event.timestamp)),
                        ),
                )
                .into_any_element();
        }

        let is_editing = self.editing.as_ref().is_some_and(|e| event.event_id.as_deref() == Some(e.event_id.as_str()));

        let body = if is_editing {
            self.inline_editor(palette, cx)
        } else {
            v_flex()
                .w_full()
                .max_w(zpx(640.))
                .text_size(crate::theme::message_text())
                .line_height(gpui::relative(1.375))
                .child(self.body(event, palette, cx))
                .when(event.is_edited, |d| d.child(div().text_size(text(10.)).text_color(palette.text_tertiary).child("(edited)")))
                .into_any_element()
        };

        let reply_header = event.reply.as_ref().map(|reply| {
            let sender_id = reply.sender.as_deref().unwrap_or_default();
            let raw_who = reply.sender_name.clone().or_else(|| reply.sender.clone()).unwrap_or_default();
            let who = if raw_who.starts_with('@') { raw_who } else { format!("@{raw_who}") };
            let reply_color = self
                .store
                .read(cx)
                .role_color_for(self.room_id.as_str(), sender_id)
                .unwrap_or_else(|| accent_for(sender_id));
            let reply_avatar_url = self
                .store
                .read(cx)
                .profiles
                .get(sender_id)
                .and_then(|k| k.avatar.clone())
                .or_else(|| {
                    self.items
                        .iter()
                        .filter_map(|i| i.event.as_deref())
                        .find(|e| e.event_id.as_deref() == Some(reply.event_id.as_str()) || e.sender == sender_id)
                        .and_then(|e| e.sender_avatar.clone())
                });
            let mini_face = avatar(sender_id, &who, reply_avatar_url.as_deref(), zpx(16.), cx);
            let target_id = reply.event_id.clone();
            let preview_text = reply.body.clone().unwrap_or_else(|| "…".into()).replace('\n', " ");

            h_flex()
                .id(SharedString::from(format!("reply/{}", event_key(event))))
                .w_full()
                .items_center()
                .gap(space(12.))
                .mb(zpx(2.))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(ix) = this.items.iter().position(|i| i.event.as_deref().and_then(|e| e.event_id.as_deref()) == Some(target_id.as_str())) {
                        this.list.scroll_to_reveal_item(ix);
                        cx.notify();
                    }
                }))
                // Curved L-shaped Discord reply spine aligned with the 40px avatar column below.
                .child(
                    div()
                        .w(zpx(40.))
                        .h(zpx(18.))
                        .flex_none()
                        .relative()
                        .child(
                            div()
                                .absolute()
                                .left(zpx(19.))
                                .top(zpx(8.))
                                .right(zpx(-4.))
                                .bottom(zpx(-4.))
                                .border_t_2()
                                .border_l_2()
                                .rounded_tl(zpx(6.))
                                .border_color(palette.border),
                        ),
                )
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap(space(6.))
                        .text_size(text(12.))
                        .text_color(palette.text_secondary)
                        .hover(|d| d.text_color(palette.text))
                        .child(mini_face)
                        .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).text_color(reply_color).child(who))
                        .child(div().min_w_0().truncate().child(preview_text)),
                )
        });

        let reactions = (!event.reactions.is_empty()).then(|| {
            let known = packs::image_lookup(&self.store.read(cx).packs);
            let chips: Vec<AnyElement> = event
                .reactions
                .iter()
                .map(|r| {
                    let chip = reaction(r, &known, palette, cx);
                    let tip: SharedString = r.senders.iter().map(|u| localpart(u)).collect::<Vec<_>>().join(", ").into();
                    match &event.event_id {
                        Some(id) => {
                            let (id, key) = (id.clone(), r.key.clone());
                            div()
                                .id(SharedString::from(format!("react/{id}/{key}")))
                                .cursor_pointer()
                                .when(!tip.is_empty(), |d| d.tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)))
                                .child(chip)
                                .on_click(cx.listener(move |this, _, _, cx| this.toggle_reaction(id.clone(), key.clone(), cx)))
                                .into_any_element()
                        }
                        None => chip,
                    }
                })
                .collect();
            h_flex().flex_wrap().gap(space(6.)).mt(zpx(7.)).children(chips)
        });

        let thread_target = event.event_id.clone();
        let thread = event.thread_summary.as_ref().filter(|_| !self.in_thread()).map(|t| {
            let latest = t.latest_body.clone().map(|b| b.replace('\n', " "));
            h_flex()
                .id(SharedString::from(format!("thread-chip/{}", thread_target.clone().unwrap_or_default())))
                .cursor_pointer()
                .hover(|d| d.bg(palette.raised))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(root) = thread_target.clone() {
                        this.store.update(cx, |s, cx| s.open_thread(Some(root), cx));
                    }
                }))
                .max_w(zpx(460.))
                .mt(zpx(8.))
                .gap(space(8.))
                .pl(space(8.))
                .pr(space(12.))
                .py(space(6.))
                .rounded_full()
                .bg(palette.card)
                .border_1()
                .border_color(palette.border_subtle)
                .font_weight(FontWeight::BOLD)
                .text_size(text(12.5))
                .text_color(palette.accent_quaternary)
                .child(div().flex_none().child(format!("{} {} in thread", t.num_replies, if t.num_replies == 1 { "reply" } else { "replies" })))
                .children(latest.map(|b| div().min_w_0().truncate().font_weight(FontWeight::NORMAL).text_color(palette.text_tertiary).child(b)))
        });

        let pending = event.send_state.as_ref().is_some_and(|s| matches!(s, horo_core::dto::SendStateDto::NotSentYet { .. }));
        let unsent = match &event.send_state {
            Some(horo_core::dto::SendStateDto::Failed { is_recoverable, .. }) => {
                event.transaction_id.clone().map(|id| self.unsent_line(id, *is_recoverable, palette, cx))
            }
            _ => None,
        };

        let shield = event.shield.as_ref().map(|shield| {
            let message = shield.message.clone();
            div()
                .id(SharedString::from(format!("shield/{}", event_key(event))))
                .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(message.clone()).build(window, cx))
                .child(
                    gpui_component::Icon::new(gpui_component::IconName::TriangleAlert)
                        .size(zpx(12.))
                        .text_color(if shield.colour == horo_core::dto::ShieldColour::Red { palette.danger } else { palette.text_tertiary }),
                )
        });

        let sender_color = self
            .store
            .read(cx)
            .role_color_for(self.room_id.as_str(), &event.sender)
            .unwrap_or_else(|| accent_for(&event.sender));
        let header = (!continues).then(|| {
            let (sender, hint) = (event.sender.clone(), event.sender_avatar.clone());
            h_flex()
                .mb(zpx(1.))
                .gap(space(8.))
                .flex_wrap()
                .child(
                    div()
                        .id(SharedString::from(format!("name/{}", event_key(event))))
                        .font_weight(FontWeight::EXTRA_BOLD)
                        .text_size(text(14.5))
                        .text_color(sender_color)
                        .cursor_pointer()
                        .hover(|d| d.underline())
                        .child(name.clone())
                        .on_click(cx.listener(move |this, click: &gpui::ClickEvent, _, cx| this.open_profile(sender.clone(), click.position(), hint.clone(), cx))),
                )
                .child(
                    div()
                        .font_family(palette.mono_font.clone())
                        .text_size(text(10.5))
                        .text_color(palette.text_tertiary)
                        .invisible()
                        .group_hover("message", |s| s.visible())
                        .child(time_label(event.timestamp)),
                )
                .children(shield)
        });

        let preview_card = if is_editing {
            None
        } else {
            self.space_invite_card(event, palette, cx).or_else(|| self.link_preview(event, palette, cx))
        };
        let content = v_flex()
            .flex_1()
            .min_w_0()
            .children(header)
            .child(body)
            .children(preview_card)
            .children(reactions)
            .children(thread)
            .children(unsent);

        let compact = self.store.read(cx).prefs.timeline_density == crate::prefs::TimelineDensity::Compact;
        let selecting = !self.selected_events.is_empty();
        let is_selected = event.event_id.as_deref().is_some_and(|id| self.selected_events.iter().any(|s| s == id));

        let column = if compact {
            div()
                .w(zpx(44.))
                .flex_none()
                .flex()
                .justify_end()
                .pt(zpx(2.))
                .font_family(palette.mono_font.clone())
                .text_size(text(10.))
                .text_color(palette.text_tertiary)
                .child(time_label(event.timestamp))
                .into_any_element()
        } else if continues {
            // The time, quietly, when the pointer is on the row.
            div()
                .w(zpx(40.))
                .flex_none()
                .flex()
                .justify_center()
                .pt(zpx(3.))
                .font_family(palette.mono_font.clone())
                .text_size(text(9.5))
                .text_color(palette.text_tertiary)
                .invisible()
                .group_hover("message", |s| s.visible())
                .child(time_label(event.timestamp))
                .into_any_element()
        } else {
            let picture = avatar(&event.sender, &name, event.sender_avatar.as_deref(), zpx(38.), cx);
            let (sender, hint) = (event.sender.clone(), event.sender_avatar.clone());
            div()
                .id(SharedString::from(format!("face/{}", event_key(event))))
                .w(zpx(40.))
                .flex_none()
                .flex()
                .justify_center()
                .pt(zpx(2.))
                .cursor_pointer()
                .child(picture)
                .on_click(cx.listener(move |this, click: &gpui::ClickEvent, _, cx| this.open_profile(sender.clone(), click.position(), hint.clone(), cx)))
                .into_any_element()
        };

        let actions = if is_editing || selecting { None } else { self.actions(event, &name, palette, cx) };
        let can_pull = event.can_reply && !is_editing && !selecting;
        let pulled = self.replying.as_ref().filter(|(id, _)| event.event_id.as_ref() == Some(id)).map(|(_, tug)| tug.at().0.clamp(-REPLY_PULL_MAX, 0.)).filter(|x| *x < 0.);

        h_flex()
            .w_full()
            .px(space(22.))
            .when(!continues, |d| d.pt(if compact { space(4.) } else { space(14.) }))
            // Here, not on the message: it moves out from under the finger.
            .when_some(event.event_id.clone().filter(|_| can_pull), |row, id| {
                row.on_scroll(cx.listener(move |this, scroll: &ScrollEvent, _, cx| this.pull_to_reply(&id, scroll, cx)))
            })
            .when_some(pulled, |row, x| {
                let ready = x <= -REPLY_PULL;
                row.relative().child(
                    div().absolute().top_0().bottom_0().right(space(22.)).flex().items_center().opacity((-x / REPLY_PULL).min(1.)).child(
                        div()
                            .size(zpx(32.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .bg(if ready { palette.accent } else { palette.raised })
                            .child(icon("icons/reply.svg").size(zpx(16.)).text_color(if ready { palette.text_on_accent } else { palette.text_secondary })),
                    ),
                )
            })
            .child(
                v_flex()
                    .group("message")
                    .relative()
                    .when_some(pulled, |row, x| row.left(gpui::px(x)))
                    .w_full()
                    .px(space(8.))
                    .py(if compact { zpx(1.5) } else { zpx(3.) })
                    .rounded(corner(8.))
                    .when(!event.is_highlighted && !search_hit && !is_editing && !is_selected, |row| row.hover(|row| row.bg(gpui::Hsla { a: 0.035, ..palette.text })))
                    .when(event.is_highlighted && !search_hit && !is_editing && !is_selected, |row| {
                        row.border_l_2()
                            .border_color(palette.idle)
                            .bg(gpui::Hsla { a: 0.09, ..palette.idle })
                            .hover(|row| row.bg(gpui::Hsla { a: 0.13, ..palette.idle }))
                    })
                    .when(is_selected, |row| {
                        row.border_l_2()
                            .border_color(palette.accent)
                            .bg(gpui::Hsla { a: 0.14, ..palette.accent })
                    })
                    .when(is_editing, |row| row.bg(gpui::Hsla { a: 0.06, ..palette.accent }))
                    .when(search_hit && !is_editing, |row| row.bg(gpui::Hsla { a: 0.16, ..palette.accent }))
                    .when(pending, |row| row.opacity(0.72))
                    .when_some(event.event_id.clone(), |row, id| {
                        let sel_id = id.clone();
                        row.on_mouse_down(
                            gpui::MouseButton::Right,
                            cx.listener(move |this, down: &gpui::MouseDownEvent, _, cx| {
                                this.menu = Some((id.clone(), down.position));
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .when(selecting, |row| {
                            row.cursor_pointer().on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.toggle_selected(&sel_id, cx);
                                    cx.stop_propagation();
                                }),
                            )
                        })
                    })
                    .children(reply_header)
                    .child(h_flex().w_full().items_start().gap(if compact { space(8.) } else { space(12.) }).child(column).child(content))
                    // Last, to be drawn over the words it covers.
                    .children(actions),
            )
            .into_any_element()
    }
}

fn reaction(r: &ReactionDto, known: &HashMap<String, horo_core::matrix::packs::PackImageDto>, palette: &Palette, cx: &mut App) -> AnyElement {
    // A custom emoji reacts with its mxc URI or a shortcode known from a pack.
    let key: AnyElement = match packs::reaction_image(&r.key, known) {
        Some((url, _)) => match Media::image(&url, Some((40, 40)), cx) {
            Some(image) => img(image).size(zpx(16.)).object_fit(gpui::ObjectFit::Contain).into_any_element(),
            None => div().size(zpx(16.)).into_any_element(),
        },
        None => div().text_size(zpx(13.)).child(r.key.clone()).into_any_element(),
    };
    h_flex()
        .gap(space(6.))
        .px(space(10.))
        .py(space(3.))
        .rounded_full()
        .border_1()
        .font_family(palette.mono_font.clone())
        .text_size(text(11.5))
        .when(r.pending, |d| d.opacity(0.55))
        .map(|d| {
            if r.mine {
                d.bg(gpui::Hsla { a: 0.16, ..palette.accent }).border_color(palette.accent).text_color(palette.accent)
            } else {
                d.bg(palette.raised).border_color(palette.border_subtle).text_color(palette.text_secondary)
            }
        })
        .child(key)
        .child(div().font_weight(FontWeight::BOLD).child(r.count.to_string()))
        .into_any_element()
}

/// Structured room-search filter (`from:`, `has:image|link|file|video|audio|poll|sticker`,
/// `is:pinned`, `mentions:`, `before:YYYY-MM-DD`, `after:YYYY-MM-DD`, `during:YYYY-MM-DD`,
/// quoted `"exact phrases"`, plus free-text terms).
pub(super) struct SearchFilter {
    pub(super) from: Option<String>,
    pub(super) mentions: Option<String>,
    pub(super) has_image: bool,
    pub(super) has_link: bool,
    pub(super) has_file: bool,
    pub(super) has_video: bool,
    pub(super) has_audio: bool,
    pub(super) has_poll: bool,
    pub(super) has_sticker: bool,
    pub(super) is_pinned: bool,
    pub(super) before_date: Option<chrono::NaiveDate>,
    pub(super) after_date: Option<chrono::NaiveDate>,
    pub(super) during_date: Option<chrono::NaiveDate>,
    pub(super) terms: Vec<String>,
}

/// Maximum older history pages auto-fetched while searching when no matches
/// are found in the currently loaded window.
const MAX_SEARCH_PAGES: u32 = 8;

fn split_search_tokens(raw: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in raw.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                if !in_quotes && !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
            }
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    // Merge `key: value` (with space after colon) into `key:value` so typing
    // `has: audio` or `from: alice` works just like `has:audio` / `from:alice`.
    let mut merged = Vec::with_capacity(parts.len());
    let mut iter = parts.into_iter();
    while let Some(tok) = iter.next() {
        let lower = tok.to_ascii_lowercase();
        let is_prefix = matches!(lower.as_str(), "has:" | "from:" | "mentions:" | "is:" | "before:" | "after:" | "during:");
        if is_prefix && let Some(next) = iter.next() {
            merged.push(format!("{tok}{next}"));
        } else {
            merged.push(tok);
        }
    }
    merged
}

fn parse_search_date(s: &str) -> Option<chrono::NaiveDate> {
    chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok()
}

impl SearchFilter {
    pub(super) fn parse(raw: &str) -> Self {
        let mut f = Self {
            from: None,
            mentions: None,
            has_image: false,
            has_link: false,
            has_file: false,
            has_video: false,
            has_audio: false,
            has_poll: false,
            has_sticker: false,
            is_pinned: false,
            before_date: None,
            after_date: None,
            during_date: None,
            terms: Vec::new(),
        };
        for tok in split_search_tokens(raw) {
            let lower = tok.to_ascii_lowercase();
            if let Some(who) = lower.strip_prefix("from:") {
                if !who.is_empty() {
                    f.from = Some(who.trim_start_matches('@').to_owned());
                }
            } else if let Some(who) = lower.strip_prefix("mentions:") {
                if !who.is_empty() {
                    f.mentions = Some(who.trim_start_matches('@').to_owned());
                }
            } else if let Some(date) = lower.strip_prefix("before:") {
                f.before_date = parse_search_date(date);
            } else if let Some(date) = lower.strip_prefix("after:") {
                f.after_date = parse_search_date(date);
            } else if let Some(date) = lower.strip_prefix("during:") {
                f.during_date = parse_search_date(date);
            } else if lower == "is:pinned" || lower == "has:pin" {
                f.is_pinned = true;
            } else if let Some(kind) = lower.strip_prefix("has:") {
                match kind {
                    "image" | "img" | "photo" => f.has_image = true,
                    "link" | "url" => f.has_link = true,
                    "file" | "attachment" => f.has_file = true,
                    "video" => f.has_video = true,
                    "audio" | "voice" => f.has_audio = true,
                    "poll" => f.has_poll = true,
                    "sticker" => f.has_sticker = true,
                    _ => {}
                }
            } else {
                f.terms.push(lower);
            }
        }
        f
    }

    fn matches(&self, event: &EventItemDto, pinned_ids: &HashSet<String>) -> bool {
        let (text_body, _) = body_text(&event.content);
        let lower_body = text_body.to_lowercase();
        let sender = event.sender_name.as_deref().unwrap_or(event.sender.as_str()).to_lowercase();
        let sender_id = event.sender.to_lowercase();
        if let Some(who) = &self.from
            && !sender.contains(who)
            && !sender_id.contains(who)
        {
            return false;
        }
        if let Some(who) = &self.mentions
            && !lower_body.contains(who)
        {
            return false;
        }
        if self.has_image && !is_image_content(&event.content) {
            return false;
        }
        if self.has_video && !is_video_content(&event.content) {
            return false;
        }
        if self.has_audio && !is_audio_content(&event.content) {
            return false;
        }
        if self.has_file && !matches!(event.content, ContentDto::File { .. }) {
            return false;
        }
        if self.has_poll && !matches!(event.content, ContentDto::Poll { .. }) {
            return false;
        }
        if self.has_sticker && !matches!(event.content, ContentDto::Sticker { .. }) {
            return false;
        }
        if self.is_pinned && !event.event_id.as_deref().is_some_and(|id| pinned_ids.contains(id)) {
            return false;
        }
        if self.has_link && !(lower_body.contains("http://") || lower_body.contains("https://") || lower_body.contains("www.")) {
            return false;
        }
        if self.before_date.is_some() || self.after_date.is_some() || self.during_date.is_some() {
            let Some(date) = local(event.timestamp).map(|dt| dt.date_naive()) else { return false };
            if let Some(before) = self.before_date && date >= before {
                return false;
            }
            if let Some(after) = self.after_date && date <= after {
                return false;
            }
            if let Some(during) = self.during_date && date != during {
                return false;
            }
        }
        self.terms.iter().all(|t| lower_body.contains(t) || sender.contains(t))
    }
}

fn is_audio_content(content: &ContentDto) -> bool {
    match content {
        ContentDto::Audio { .. } => true,
        ContentDto::File { body, media } => {
            media.mimetype.as_deref().is_some_and(|m| m.starts_with("audio/"))
                || matches!(
                    body.rsplit('.').next().map(str::to_ascii_lowercase).as_deref(),
                    Some("mp3" | "ogg" | "opus" | "wav" | "flac" | "m4a" | "aac" | "weba")
                )
        }
        _ => false,
    }
}

fn is_image_content(content: &ContentDto) -> bool {
    match content {
        ContentDto::Image { .. } | ContentDto::Sticker { .. } => true,
        ContentDto::File { media, .. } => media.mimetype.as_deref().is_some_and(|m| m.starts_with("image/")),
        _ => false,
    }
}

fn is_video_content(content: &ContentDto) -> bool {
    match content {
        ContentDto::Video { .. } => true,
        ContentDto::File { media, .. } => media.mimetype.as_deref().is_some_and(|m| m.starts_with("video/")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{SearchFilter, Seen, clock, empty_divider, membership_line, sets_room_up, wave_heights};
    use horo_core::dto::{ContentDto, EventItemDto};

    fn event(sender: &str, timestamp: u64, content: ContentDto) -> EventItemDto {
        EventItemDto {
            event_id: None,
            transaction_id: None,
            sender: sender.into(),
            sender_name: None,
            sender_avatar: None,
            timestamp,
            is_own: false,
            is_editable: false,
            can_reply: false,
            is_highlighted: false,
            is_edited: false,
            is_emoji_only: false,
            send_state: None,
            shield: None,
            content,
            reactions: Vec::new(),
            reply: None,
            thread_root: None,
            thread_summary: None,
            read_receipts: Vec::new(),
        }
    }

    #[test]
    fn membership_reads_like_a_sentence() {
        let line = |change| membership_line(change, "ann", "bob");
        assert_eq!(line("invited").as_deref(), Some("ann invited bob"));
        assert_eq!(line("invitationaccepted").as_deref(), Some("bob joined"));
        assert_eq!(line("kickedandbanned").as_deref(), Some("ann banned bob"));
        assert_eq!(line("none"), None);
        assert_eq!(line("notimplemented"), None);
    }

    #[test]
    fn making_a_room_is_one_line() {
        let state = |kind: &str| ContentDto::State { event_type: kind.into(), state_key: String::new(), summary: Some("did it".into()) };
        let member = |change: &str, who: &str| ContentDto::Membership { change: change.into(), user_id: who.into(), display_name: None };
        let ann = "@ann:x";
        let room = [
            event(ann, 1_000, state("m.room.create")),
            event(ann, 1_010, member("joined", ann)),
            event(ann, 1_020, state("m.room.power_levels")),
            event(ann, 1_030, state("m.room.encryption")),
            event(ann, 1_040, state("m.room.name")),
            event(ann, 1_050, member("invited", "@bob:x")),
            event("@bob:x", 2_000, member("invitationaccepted", "@bob:x")),
            event(ann, 3_000, state("m.room.name")),
        ];
        let setup: Vec<bool> = (0..room.len()).map(|ix| sets_room_up(&room[ix], room[..ix].iter().rev())).collect();
        // Making it, encrypting it and inviting people show, and so does
        // what's changed once someone else is there.
        assert_eq!(setup, [false, true, true, false, true, false, false, false]);
        // A room renamed later on, still alone in it.
        let later = event(ann, 1_000_000, state("m.room.name"));
        assert!(!sets_room_up(&later, room[..5].iter().rev()));
    }

    #[test]
    fn search_filter_handles_spaces_after_colons_and_dates() {
        let f = SearchFilter::parse("has: audio from: @alice before: 2026-12-31");
        assert!(f.has_audio);
        assert_eq!(f.from.as_deref(), Some("alice"));
        assert_eq!(f.before_date, chrono::NaiveDate::from_ymd_opt(2026, 12, 31));
        assert!(f.terms.is_empty());
    }

    #[test]
    fn dividers_over_nothing_drawn_are_dropped() {
        use Seen::*;
        let rows = [Day, Shown, Day, Hidden, Marker, Day, Hidden, Day, Day, Shown];
        let empty = |ix: usize| empty_divider(rows[ix..].iter().copied());
        // A day with a message keeps its divider.
        assert!(!empty(0));
        // A day of only call bookkeeping (and the marker) loses it…
        assert!(empty(2));
        assert!(empty(5));
        assert!(empty(7));
        // …and the last day, with a message, keeps it.
        assert!(!empty(8));
        // "new" stays while anything drawn comes after it.
        assert!(!empty(4));
        assert!(empty_divider([Marker, Hidden, Day, Hidden].into_iter()));
        // Messages aren't dividers.
        assert!(!empty(1));
    }

    #[test]
    fn times_read_like_a_player() {
        assert_eq!(clock(0.), "0:00");
        assert_eq!(clock(65.4), "1:05");
        assert_eq!(clock(3725.), "1:02:05");
        assert_eq!(clock(-3.), "0:00");
    }

    #[test]
    fn waveforms_are_squeezed_to_their_loudest() {
        assert_eq!(wave_heights(&[0, 1024, 512, 256], 2), vec![1.0, 0.5]);
        assert_eq!(wave_heights(&[1024, 0], 8), vec![1.0, 0.08]);
        assert!(wave_heights(&[], 8).is_empty());
        assert_eq!(wave_heights(&vec![2048; 1000], 48).len(), 48);
    }
}
