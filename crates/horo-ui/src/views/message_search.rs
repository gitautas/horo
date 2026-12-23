//! Message search (⌘⇧F, or "all history" in a room's own search): every room
//! or one, the newest first. It searches what's on this device at once, then
//! keeps fetching older history while it's open, adding what that turns up.

use std::{sync::Arc, time::Duration};

use chrono::{Local, NaiveDate, TimeZone};
use gpui::{
    AppContext, Context, Entity, FocusHandle, FontWeight, HighlightStyle, Hsla, InteractiveElement, IntoElement, KeyDownEvent, MouseDownEvent, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, StyledText, Task, Window, div, prelude::FluentBuilder,
};
use gpui_component::{
    Icon, IconName, h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use horo_core::matrix::search::{Hit, Kind, Progress, Query, Results, Search};
use matrix_sdk::ruma::OwnedRoomId;

use super::{timeline::SearchFilter, verification::scrim};
use crate::{
    backend::Backend,
    store::{MessageSearchRequest, Store},
    theme::{Palette, corner, space, text, zpx},
};

/// Results shown; the count says how many more there are.
const SHOWN: usize = 100;
/// Wait for a pause in typing before searching.
const DEBOUNCE: Duration = Duration::from_millis(180);

pub struct MessageSearch {
    store: Entity<Store>,
    focus: FocusHandle,
    input: Entity<InputState>,
    /// The room to keep to when `only_room`.
    room: Option<OwnedRoomId>,
    only_room: bool,
    search: Option<Arc<Search>>,
    results: Option<Results>,
    progress: Option<Progress>,
    error: Option<SharedString>,
    selected: usize,
    scroll: gpui::ScrollHandle,
    /// The search going on: replaced by the next, dropped with the panel.
    running: Option<Task<()>>,
}

impl MessageSearch {
    pub fn new(store: Entity<Store>, request: MessageSearchRequest, window: &mut Window, cx: &mut Context<Self>) -> MessageSearch {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("search messages…").default_value(request.query.clone()));
        cx.subscribe(&input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => this.restart(cx),
            InputEvent::PressEnter { .. } => this.open_selected(cx),
            _ => {}
        })
        .detach();
        input.update(cx, |s, cx| s.focus(window, cx));
        let only_room = request.room.is_some();
        let room = request.room.or_else(|| store.read(cx).room.clone()).and_then(|r| OwnedRoomId::try_from(r).ok());
        let mut this = MessageSearch {
            store,
            focus: cx.focus_handle(),
            input,
            only_room: only_room && room.is_some(),
            room,
            search: None,
            results: None,
            progress: None,
            error: None,
            selected: 0,
            scroll: gpui::ScrollHandle::new(),
            running: None,
        };
        this.restart(cx);
        this
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        let query = self.input.read(cx).value().to_string();
        let room = self.room.as_ref().filter(|_| self.only_room).map(|r| r.to_string());
        self.store.update(cx, |s, cx| {
            s.last_message_search = Some(MessageSearchRequest { room, query });
            s.message_search = None;
            cx.notify();
        });
    }

    /// Search for what's typed now, then go on fetching history and looking
    /// again until there's none left.
    fn restart(&mut self, cx: &mut Context<Self>) {
        self.selected = 0;
        self.error = None;
        self.progress = None;
        self.running = None;
        let query = match to_query(&SearchFilter::parse(&self.input.read(cx).value())) {
            Ok(query) => query,
            Err(why) => {
                self.results = None;
                self.error = Some(why.into());
                cx.notify();
                return;
            }
        };
        if query.is_empty() {
            self.results = None;
            cx.notify();
            return;
        }
        let scope = self.room.clone().filter(|_| self.only_room);
        self.running = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            if let Err(e) = Self::search(&this, query, scope, cx).await {
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(e.into());
                    cx.notify();
                });
            }
        }));
        cx.notify();
    }

    async fn search(this: &gpui::WeakEntity<Self>, query: Query, scope: Option<OwnedRoomId>, cx: &mut gpui::AsyncApp) -> Result<(), String> {
        let gone = |_| "closed".to_owned();
        let open = this.update(cx, |this, cx| {
            let state = Backend::global(cx).state.clone();
            this.search.clone().ok_or_else(|| Backend::global(cx).run(async move { state.core().await.map(|core| Arc::new(Search::new(core))) }))
        });
        let search = match open.map_err(gone)? {
            Ok(search) => search,
            Err(making) => {
                let search = making.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
                this.update(cx, |this, _| this.search = Some(search.clone())).map_err(gone)?;
                search
            }
        };
        let mut look = true;
        loop {
            if look {
                let finding = this
                    .update(cx, |_, cx| {
                        let (search, query, scope) = (search.clone(), query.clone(), scope.clone());
                        Backend::global(cx).run(async move { search.find(&query, scope.as_deref(), SHOWN).await })
                    })
                    .map_err(gone)?;
                let results = finding.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
                this.update(cx, |this, cx| {
                    this.keep_selected(&results);
                    this.results = Some(results);
                    cx.notify();
                })
                .map_err(gone)?;
            }
            let step = this
                .update(cx, |_, cx| {
                    let (search, scope) = (search.clone(), scope.clone());
                    Backend::global(cx).run(async move { search.fetch_older(scope.as_deref()).await })
                })
                .map_err(gone)?;
            let progress = step.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
            look = progress.found_messages;
            this.update(cx, |this, cx| {
                this.progress = Some(progress);
                cx.notify();
            })
            .map_err(gone)?;
            if progress.finished && !look {
                return Ok(());
            }
        }
    }

    /// New results go in by date: stay on the one that was selected.
    fn keep_selected(&mut self, next: &Results) {
        let current = self.results.as_ref().and_then(|r| r.hits.get(self.selected)).map(|h| h.event_id.as_str());
        self.selected = current.and_then(|id| next.hits.iter().position(|h| h.event_id == id)).unwrap_or(0);
    }

    fn open_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(hit) = self.results.as_ref().and_then(|r| r.hits.get(self.selected)) {
            let (room, event) = (hit.room_id.clone(), hit.event_id.clone());
            self.open_hit(room, event, cx);
        }
    }

    fn open_hit(&mut self, room: String, event_id: String, cx: &mut Context<Self>) {
        self.close(cx);
        self.store.update(cx, |s, cx| s.open_message(room, &event_id, cx));
    }

    fn row(&self, ix: usize, hit: &Hit, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let active = ix == self.selected;
        let room = self.store.read(cx).rooms.iter().find(|r| r.id == hit.room_id).map(|r| r.name.clone()).unwrap_or_else(|| "a room".to_owned());
        let who = hit.sender_name.clone().unwrap_or_else(|| hit.sender.trim_start_matches('@').split(':').next().unwrap_or_default().to_owned());
        let glyph = match hit.kind {
            Kind::Text => None,
            Kind::Image => Some("picture"),
            Kind::Video => Some("video"),
            Kind::Audio => Some("audio"),
            Kind::File => Some("file"),
            Kind::Sticker => Some("sticker"),
            Kind::Poll => Some("poll"),
        };
        let mark = HighlightStyle { color: Some(palette.accent), font_weight: Some(FontWeight::BOLD), ..HighlightStyle::default() };
        let snippet = StyledText::new(hit.snippet.clone()).with_highlights(hit.matched.iter().map(|r| (r.clone(), mark)));
        let (room_id, event_id) = (hit.room_id.clone(), hit.event_id.clone());
        v_flex()
            .id(SharedString::from(format!("hit/{}", hit.event_id)))
            .gap(zpx(3.))
            .px(space(12.))
            .py(space(8.))
            .rounded(corner(10.))
            .cursor_pointer()
            .when(active, |d| d.bg(palette.raised))
            .hover(|d| d.bg(if active { palette.raised } else { Hsla { a: 0.5, ..palette.raised } }))
            .on_click(cx.listener(move |this, _, _, cx| this.open_hit(room_id.clone(), event_id.clone(), cx)))
            .child(
                h_flex()
                    .gap(space(8.))
                    .text_size(text(11.5))
                    .text_color(palette.text_tertiary)
                    .child(div().flex_none().max_w(zpx(180.)).truncate().font_weight(FontWeight::BOLD).text_color(palette.text_secondary).child(who))
                    .child(div().flex_1().min_w_0().truncate().child(room))
                    .children(glyph.map(|g| div().flex_none().child(g)))
                    .child(div().flex_none().child(when(hit.timestamp))),
            )
            .child(div().w_full().text_size(text(13.5)).text_color(palette.text).child(snippet))
    }

    /// How much was searched, and what's still going on.
    fn status(&self) -> String {
        let found = match &self.results {
            Some(r) if r.total > r.hits.len() => format!("newest {} of {} · ", r.hits.len(), r.total),
            Some(r) if r.total == 1 => "1 message · ".to_owned(),
            Some(r) => format!("{} messages · ", r.total),
            None => String::new(),
        };
        let reach = match self.progress {
            _ if self.running.is_none() => return "from:  has:  before:  after:  \"exact phrase\"".to_owned(),
            Some(p) if p.finished && p.failed > 0 => format!("couldn't fetch older history of {} {}", p.failed, if p.failed == 1 { "room" } else { "rooms" }),
            Some(p) if p.finished => "searched everything".to_owned(),
            Some(p) if p.rooms > 1 => format!("looking further back… {} of {} rooms done", p.complete, p.rooms),
            _ => "looking further back…".to_owned(),
        };
        format!("{found}{reach}")
    }

    fn scope_chip(&self, id: &'static str, label: String, only_room: bool, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let active = self.only_room == only_room;
        div()
            .id(id)
            .max_w(zpx(220.))
            .truncate()
            .px(space(9.))
            .py(zpx(3.))
            .rounded_full()
            .border_1()
            .border_color(if active { palette.accent } else { palette.border_subtle })
            .bg(if active { Hsla { a: 0.16, ..palette.accent } } else { palette.raised })
            .text_size(text(11.5))
            .text_color(if active { palette.accent } else { palette.text_tertiary })
            .cursor_pointer()
            .child(label)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.input.update(cx, |s, cx| s.focus(window, cx));
                if this.only_room != only_room {
                    this.only_room = only_room;
                    this.results = None;
                    this.restart(cx);
                }
            }))
    }
}

/// The room search's filters, as the core takes them.
fn to_query(filter: &SearchFilter) -> Result<Query, &'static str> {
    if filter.is_pinned {
        return Err("is:pinned works in a room's own search");
    }
    let start = |day: Option<NaiveDate>| {
        let midnight = Local.from_local_datetime(&day?.and_hms_opt(0, 0, 0)?);
        u64::try_from(midnight.earliest()?.timestamp_millis()).ok()
    };
    let next = |day: Option<NaiveDate>| day.and_then(|d| d.succ_opt());
    let kinds = [
        (filter.has_image, &[Kind::Image, Kind::Sticker][..]),
        (filter.has_video, &[Kind::Video]),
        (filter.has_audio, &[Kind::Audio]),
        (filter.has_file, &[Kind::File]),
        (filter.has_poll, &[Kind::Poll]),
        (filter.has_sticker, &[Kind::Sticker]),
    ];
    Ok(Query {
        terms: filter.terms.clone(),
        from: filter.from.clone(),
        mentions: filter.mentions.clone(),
        kinds: kinds.iter().filter(|(on, _)| *on).flat_map(|(_, kinds)| kinds.iter().copied()).collect(),
        has_link: filter.has_link,
        since: start(next(filter.after_date)).max(start(filter.during_date)),
        until: [start(filter.before_date), start(next(filter.during_date))].into_iter().flatten().min(),
    })
}

fn when(ms: u64) -> String {
    let Some(at) = i64::try_from(ms).ok().and_then(|ms| Local.timestamp_millis_opt(ms).single()) else { return String::new() };
    let format = if at.date_naive() == Local::now().date_naive() { "%H:%M" } else { "%Y-%m-%d" };
    at.format(format).to_string()
}

impl Render for MessageSearch {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = cx.global::<Palette>().clone();
        let hits = self.results.as_ref().map(|r| r.hits.clone()).unwrap_or_default();
        let count = hits.len();
        let rows: Vec<_> = hits.iter().enumerate().map(|(ix, hit)| self.row(ix, hit, &palette, cx)).collect();
        let room_name = self.room.as_ref().and_then(|id| self.store.read(cx).rooms.iter().find(|r| r.id == id.as_str()).map(|r| r.name.clone()));
        let chips = room_name.map(|name| {
            h_flex()
                .gap(space(6.))
                .px(space(16.))
                .py(space(8.))
                .child(self.scope_chip("search-all", "all rooms".to_owned(), false, &palette, cx))
                .child(self.scope_chip("search-room", name, true, &palette, cx))
        });
        let empty = match (&self.error, &self.results, self.progress) {
            (Some(e), ..) => e.clone(),
            (_, Some(_), Some(p)) if p.finished => "no messages like that~".into(),
            (_, Some(_), _) => "nothing yet, still looking further back…".into(),
            _ if self.running.is_some() => "searching…".into(),
            _ => "find anything anyone said~".into(),
        };
        scrim(&palette).items_start().pt(zpx(72.)).px(space(24.)).child(
            v_flex()
                .id("message-search")
                .track_focus(&self.focus)
                .capture_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    match event.keystroke.key.as_str() {
                        "escape" => this.close(cx),
                        "down" if count > 0 => this.selected = (this.selected + 1) % count,
                        "up" if count > 0 => this.selected = (this.selected + count - 1) % count,
                        _ => return,
                    }
                    this.scroll.scroll_to_item(this.selected);
                    cx.stop_propagation();
                    cx.notify();
                }))
                .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| this.close(cx)))
                .w(zpx(620.))
                .max_w_full()
                .rounded(corner(18.))
                .bg(palette.card)
                .border_1()
                .border_color(palette.border)
                .shadow_lg()
                .overflow_hidden()
                .text_color(palette.text)
                .child(
                    h_flex()
                        .items_center()
                        .gap(space(10.))
                        .px(space(16.))
                        .py(space(12.))
                        .border_b_1()
                        .border_color(palette.border_subtle)
                        .child(Icon::new(IconName::Search).size(zpx(16.)).text_color(palette.text_tertiary))
                        .child(div().flex_1().text_size(text(15.)).child(Input::new(&self.input).appearance(false))),
                )
                .children(chips)
                .child(
                    v_flex()
                        .id("message-search-results")
                        .max_h(zpx(440.))
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .p(space(8.))
                        .gap(zpx(2.))
                        .when(rows.is_empty(), |d| {
                            d.child(div().py(space(28.)).text_center().text_size(text(13.)).text_color(palette.text_tertiary).child(empty))
                        })
                        .children(rows),
                )
                .child(
                    div()
                        .px(space(14.))
                        .py(space(8.))
                        .bg(palette.inset)
                        .border_t_1()
                        .border_color(palette.border_subtle)
                        .font_family(palette.mono_font.clone())
                        .text_size(text(10.5))
                        .text_color(palette.text_tertiary)
                        .child(self.status()),
                )
                .map(|card| super::motion::drop("message-search-card-in", card)),
        )
        .map(|over| super::motion::fade("message-search-in", over))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(raw: &str) -> Query {
        to_query(&SearchFilter::parse(raw)).unwrap()
    }

    #[test]
    fn typed_filters_reach_the_core() {
        let q = query("from:@Ann has:image \"Two Words\" cat");
        assert_eq!(q.from.as_deref(), Some("ann"));
        assert_eq!(q.kinds, [Kind::Image, Kind::Sticker]);
        assert_eq!(q.terms, ["two words", "cat"]);
        assert!(query("  ").is_empty());
        assert!(to_query(&SearchFilter::parse("is:pinned")).is_err());
    }

    #[test]
    fn days_are_whole_and_local() {
        let day = |d| u64::try_from(Local.with_ymd_and_hms(2026, 3, d, 0, 0, 0).unwrap().timestamp_millis()).unwrap();
        let q = query("after:2026-03-04 before:2026-03-10");
        assert_eq!((q.since, q.until), (Some(day(5)), Some(day(10))), "neither day itself");
        let q = query("during:2026-03-04");
        assert_eq!((q.since, q.until), (Some(day(4)), Some(day(5))));
    }
}
