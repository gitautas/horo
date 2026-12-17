//! The emoji picker, as EmojiPicker.tsx draws it: a search box, a rail of
//! categories, recent reactions and the Unicode set in a grid of eight, and
//! a footer naming what's under the pointer with the skin-tone swatches.
//!
//! Its owner places it (in a `deferred(anchored())` at the button that
//! opened it) and listens for [`PickerEvent`]: a pick, or a close (Escape,
//! or a press anywhere else). Your custom packs come first, then the
//! stickers when the owner can send one (the composer; a reaction can't be
//! a sticker), then the Unicode set; search covers shortcodes and names.

use std::rc::Rc;

use gpui::{AppContext as _, StyledImage as _};

use gpui::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, Hsla, InteractiveElement, IntoElement, KeyDownEvent, ListAlignment,
    ListOffset, ListState, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Window, div, list, prelude::FluentBuilder,
};
use gpui_component::{
    h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};

use crate::theme::zpx;
use crate::{
    emoji::{self, SkinTone, TONE_SAMPLES},
    media::Media,
    packs::{self, Picked},
    store::Store,
    theme::{Palette, corner, space, text},
    views::voice::icon,
};

pub const WIDTH: f32 = 340.;
pub const HEIGHT: f32 = 392.;
const COLUMNS: usize = 8;
const CELL: f32 = 34.;
const SEARCH_LIMIT: usize = 90;
const EMOTE_SEARCH_LIMIT: usize = 16;
/// The size pack images are drawn at in the grid.
const CELL_IMAGE: f32 = 26.;

pub enum PickerEvent {
    Pick(Picked),
    Close,
}

#[derive(Clone)]
enum Draw {
    Text(String),
    /// An `mxc://` picture.
    Image(String),
}

#[derive(Clone)]
struct Cell {
    draw: Draw,
    /// What picking it sends.
    pick: Picked,
    /// What the footer says on hover.
    name: SharedString,
}

impl Cell {
    fn unicode(shown: String, name: &str) -> Cell {
        Cell { draw: Draw::Text(shown.clone()), pick: Picked::Unicode(shown), name: name.to_owned().into() }
    }

    fn image(image: &horo_core::matrix::packs::PackImageDto, sticker: bool) -> Cell {
        let pick = if sticker { Picked::Sticker(image.clone()) } else { Picked::Emote(image.clone()) };
        Cell { draw: Draw::Image(image.url.clone()), pick, name: format!(":{}:", image.shortcode).into() }
    }
}

/// A cell's face: the character, or the picture (blank while it loads).
fn face(draw: &Draw, size: f32, cx: &mut gpui::App) -> AnyElement {
    match draw {
        Draw::Text(text) => div().child(text.clone()).into_any_element(),
        Draw::Image(mxc) => match Media::image(mxc, Some((64, 64)), cx) {
            Some(image) => gpui::img(image).size(zpx(size)).object_fit(gpui::ObjectFit::Contain).into_any_element(),
            None => div().size(zpx(size)).into_any_element(),
        },
    }
}

enum Row {
    Title(SharedString),
    Cells(Vec<Cell>),
    Nothing(SharedString),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerTab {
    Emoji,
    Gifs,
}

pub struct EmojiPicker {
    store: Entity<Store>,
    search: Entity<InputState>,
    list: ListState,
    rows: Rc<Vec<Row>>,
    /// The rail: each category's icon, title and first row.
    sections: Vec<(&'static str, SharedString, usize)>,
    hovered: Option<Cell>,
    focus: FocusHandle,
    /// Whether stickers & GIFs are on offer (the composer) or not (reactions).
    stickers: bool,
    tab: PickerTab,
    gif_results: Vec<horo_core::gif::GifResult>,
    gif_loading: bool,
    gif_error: Option<SharedString>,
    gif_epoch: u64,
}

impl EventEmitter<PickerEvent> for EmojiPicker {}

impl EmojiPicker {
    pub fn new(store: Entity<Store>, stickers: bool, window: &mut Window, cx: &mut Context<Self>) -> EmojiPicker {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("search emoji~"));
        cx.subscribe(&search, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                match this.tab {
                    PickerTab::Emoji => this.rebuild(cx),
                    PickerTab::Gifs => this.fetch_gifs(cx),
                }
            }
        })
        .detach();
        // A tone change redraws every hand.
        cx.observe(&store, |this, _, cx| this.rebuild(cx)).detach();
        // (Not on a phone, where that brings the keyboard up over the emoji;
        // taking it from the composer puts the keyboard away.)
        let focus = cx.focus_handle();
        if cfg!(desktop) {
            search.update(cx, |s, cx| s.focus(window, cx));
        } else {
            focus.focus(window, cx);
        }
        let mut picker = EmojiPicker {
            store,
            search,
            list: ListState::new(0, ListAlignment::Top, zpx(300.)),
            rows: Rc::new(Vec::new()),
            sections: Vec::new(),
            hovered: None,
            focus,
            stickers,
            tab: PickerTab::Emoji,
            gif_results: Vec::new(),
            gif_loading: false,
            gif_error: None,
            gif_epoch: 0,
        };
        picker.rebuild(cx);
        picker
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().trim().to_owned();
        let (tone, recent, pack_list) = {
            let store = self.store.read(cx);
            (store.prefs.skin_tone as SkinTone, store.prefs.recent_reactions.clone(), store.packs.clone())
        };
        let known = packs::image_lookup(&pack_list);
        let mut rows = Vec::new();
        let mut sections = Vec::new();
        let grid = |rows: &mut Vec<Row>, cells: Vec<Cell>| {
            for chunk in cells.chunks(COLUMNS) {
                rows.push(Row::Cells(chunk.to_vec()));
            }
        };
        if query.is_empty() {
            if !recent.is_empty() {
                rows.push(Row::Title("recent".into()));
                // Stored as sent: already toned, and a custom emote as its
                // address (or a shortcode another client used).
                let cells = recent
                    .iter()
                    .map(|key| match packs::reaction_image(key, &known) {
                        Some((url, name)) => {
                            let pick = match packs::reaction_shortcode(key).and_then(|code| known.get(code)) {
                                Some(image) => Picked::Emote(image.clone()),
                                None => Picked::Unicode(key.clone()),
                            };
                            Cell { draw: Draw::Image(url), pick, name: name.into() }
                        }
                        None => Cell::unicode(key.clone(), emoji::name_of(key).unwrap_or(key)),
                    })
                    .collect();
                grid(&mut rows, cells);
            }
            for pack in &pack_list {
                let images: Vec<Cell> = pack.images.iter().filter(|i| i.is_emoticon).map(|i| Cell::image(i, false)).collect();
                if images.is_empty() {
                    continue;
                }
                let icon = match pack.source {
                    horo_core::matrix::packs::PackSource::User | horo_core::matrix::packs::PackSource::Personal => "icons/circle-user.svg",
                    horo_core::matrix::packs::PackSource::Space | horo_core::matrix::packs::PackSource::Room => "icons/users.svg",
                };
                sections.push((icon, SharedString::from(pack.display_name.clone()), rows.len()));
                rows.push(Row::Title(pack.display_name.clone().into()));
                grid(&mut rows, images);
            }
            if self.stickers {
                let stickers: Vec<Cell> = packs::stickers_of(&pack_list).iter().map(|i| Cell::image(i, true)).collect();
                if !stickers.is_empty() {
                    sections.push(("icons/sticker.svg", "stickers".into(), rows.len()));
                    rows.push(Row::Title("stickers".into()));
                    grid(&mut rows, stickers);
                }
            }
            for group in emoji::groups() {
                sections.push((group.icon, SharedString::from(group.name.clone()), rows.len()));
                rows.push(Row::Title(group.name.clone().into()));
                grid(&mut rows, group.emojis.iter().map(|e| Cell::unicode(emoji::toned(e, tone), e.name)).collect());
            }
        } else {
            let emotes = packs::match_emotes(&packs::emote_lookup(&pack_list), &query, EMOTE_SEARCH_LIMIT);
            let found = emoji::search(&query, SEARCH_LIMIT);
            if emotes.is_empty() && found.is_empty() {
                rows.push(Row::Nothing(format!("nothing matches \"{query}\"").into()));
            }
            if !emotes.is_empty() {
                rows.push(Row::Title("your packs".into()));
                grid(&mut rows, emotes.iter().map(|i| Cell::image(i, false)).collect());
            }
            if !found.is_empty() {
                rows.push(Row::Title(format!("{} emoji", found.len()).into()));
                grid(&mut rows, found.into_iter().map(|e| Cell::unicode(emoji::toned(e, tone), e.name)).collect());
            }
        }
        // A rebuild for a tone change keeps the scroll; a new query starts
        // at the top.
        let same_shape = rows.len() == self.rows.len();
        self.rows = Rc::new(rows);
        self.sections = sections;
        if !same_shape {
            self.list.reset(self.rows.len());
        } else {
            self.list.splice(0..self.rows.len(), self.rows.len());
        }
        cx.notify();
    }

    fn switch_tab(&mut self, tab: PickerTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        let placeholder = match tab {
            PickerTab::Emoji => "search emoji~",
            PickerTab::Gifs => "search GIFs (KLIPY)~",
        };
        self.search.update(cx, |s, cx| {
            s.set_placeholder(placeholder, window, cx);
            s.set_value("", window, cx);
        });
        match tab {
            PickerTab::Emoji => self.rebuild(cx),
            PickerTab::Gifs => self.fetch_gifs(cx),
        }
    }

    fn fetch_gifs(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().trim().to_owned();
        let configured_key = self.store.read(cx).prefs.klipy_api_key.clone();
        let Some(api_key) = horo_core::gif::resolve_api_key(&configured_key) else {
            self.gif_results.clear();
            self.gif_loading = false;
            self.gif_error = None;
            cx.notify();
            return;
        };
        self.gif_epoch = self.gif_epoch.wrapping_add(1);
        let epoch = self.gif_epoch;
        self.gif_loading = true;
        self.gif_error = None;
        cx.notify();
        let backend = crate::backend::Backend::global(cx);
        let task = backend.run(async move {
            if query.is_empty() {
                horo_core::gif::trending(&api_key, 24).await
            } else {
                horo_core::gif::search(&api_key, &query, 24).await
            }
        });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |picker, cx| {
                if picker.gif_epoch != epoch {
                    return;
                }
                picker.gif_loading = false;
                match outcome {
                    Ok(Ok(items)) => {
                        picker.gif_results = items;
                        picker.gif_error = None;
                    }
                    Ok(Err(e)) => {
                        picker.gif_error = Some(e.to_string().into());
                    }
                    Err(e) => {
                        picker.gif_error = Some(e.to_string().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_favorite_gif(&mut self, gif: &horo_core::gif::GifResult, cx: &mut Context<Self>) {
        let fav = crate::prefs::FavoriteGif {
            id: gif.id.clone(),
            title: gif.title.clone(),
            url: gif.url.clone(),
            preview_url: gif.preview_url.clone(),
            width: gif.width,
            height: gif.height,
        };
        self.store.update(cx, |s, cx| {
            s.update_prefs(
                |p| {
                    if let Some(pos) = p.favorite_gifs.iter().position(|g| g.url == fav.url) {
                        p.favorite_gifs.remove(pos);
                    } else {
                        p.favorite_gifs.insert(0, fav);
                    }
                },
                cx,
            );
        });
        cx.notify();
    }

    fn render_gifs(&self, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let (favorites, has_key) = {
            let store = self.store.read(cx);
            (
                store.prefs.favorite_gifs.clone(),
                horo_core::gif::resolve_api_key(&store.prefs.klipy_api_key).is_some(),
            )
        };
        let query = self.search.read(cx).value().trim().to_owned();
        let mut items: Vec<(horo_core::gif::GifResult, bool)> = Vec::new();
        if query.is_empty() {
            for f in &favorites {
                items.push((
                    horo_core::gif::GifResult {
                        id: f.id.clone(),
                        title: f.title.clone(),
                        url: f.url.clone(),
                        preview_url: f.preview_url.clone(),
                        width: f.width,
                        height: f.height,
                    },
                    true,
                ));
            }
        }
        for g in &self.gif_results {
            let is_fav = favorites.iter().any(|f| f.url == g.url);
            if query.is_empty() && is_fav {
                continue;
            }
            items.push((g.clone(), is_fav));
        }

        let mut body = v_flex().id("gif-scroll").flex_1().min_h_0().overflow_y_scroll().px(space(10.)).pb(space(10.)).gap(space(8.));

        if !has_key {
            body = body.child(
                v_flex()
                    .p(space(10.))
                    .rounded(corner(10.))
                    .bg(palette.card)
                    .border_1()
                    .border_color(palette.border_subtle)
                    .gap(zpx(4.))
                    .child(div().text_xs().font_weight(gpui::FontWeight::SEMIBOLD).text_color(palette.text).child("free GIF search via KLIPY"))
                    .child(
                        div()
                            .text_size(text(11.))
                            .text_color(palette.text_secondary)
                            .child("get a free API key at partner.klipy.com and paste it in Settings → Emotes & Stickers (or set HORO_KLIPY_KEY)."),
                    ),
            );
        }

        if let Some(err) = &self.gif_error {
            body = body.child(div().text_xs().text_color(palette.danger).child(err.clone()));
        } else if self.gif_loading && items.is_empty() {
            body = body.child(div().py_6().flex().justify_center().text_xs().text_color(palette.text_tertiary).child("loading GIFs…"));
        } else if items.is_empty() && has_key {
            body = body.child(div().py_6().flex().justify_center().text_xs().text_color(palette.text_tertiary).child("no GIFs found~"));
        }

        for (row_ix, pair) in items.chunks(2).enumerate() {
            let mut row = h_flex().gap(space(8.)).w_full();
            for (col_ix, (gif, is_fav)) in pair.iter().enumerate() {
                let gif_pick = gif.clone();
                let gif_fav = gif.clone();
                let preview_img = Media::remote_image(&gif.preview_url, cx);
                let title = gif.title.clone();
                let fav_star = if *is_fav { "★" } else { "☆" };
                let fav_color = if *is_fav { palette.idle } else { palette.text_tertiary };
                row = row.child(
                    div()
                        .id(("gif-tile", row_ix * 2 + col_ix))
                        .relative()
                        .flex_1()
                        .h(zpx(96.))
                        .rounded(corner(10.))
                        .overflow_hidden()
                        .bg(palette.card)
                        .border_1()
                        .border_color(palette.border_subtle)
                        .cursor_pointer()
                        .hover(|d| d.border_color(palette.accent))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PickerEvent::Pick(Picked::Gif {
                                title: gif_pick.title.clone(),
                                url: gif_pick.url.clone(),
                            }));
                        }))
                        .when_some(preview_img, |d, image| {
                            d.child(gpui::img(image).id(("gif-img", row_ix * 2 + col_ix)).size_full().object_fit(gpui::ObjectFit::Cover))
                        })
                        .child(
                            div()
                                .id(("gif-fav", row_ix * 2 + col_ix))
                                .absolute()
                                .top(zpx(4.))
                                .right(zpx(4.))
                                .px(zpx(5.))
                                .py(zpx(1.))
                                .rounded(corner(6.))
                                .bg(Hsla { a: 0.72, ..palette.app })
                                .text_xs()
                                .text_color(fav_color)
                                .cursor_pointer()
                                .child(fav_star)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_favorite_gif(&gif_fav, cx);
                                })),
                        )
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .right_0()
                                .bottom_0()
                                .px(zpx(6.))
                                .py(zpx(2.))
                                .bg(Hsla { a: 0.65, ..palette.app })
                                .text_size(text(10.))
                                .text_color(palette.text)
                                .truncate()
                                .child(title),
                        ),
                );
            }
            if pair.len() == 1 {
                row = row.child(div().flex_1());
            }
            body = body.child(row);
        }

        body.into_any_element()
    }

    fn jump_to(&mut self, row: usize, cx: &mut Context<Self>) {
        self.list.scroll_to(ListOffset { item_ix: row, offset_in_item: zpx(0.) });
        cx.notify();
    }

    fn render_row(&mut self, ix: usize, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let rows = self.rows.clone();
        match rows.get(ix) {
            Some(Row::Title(title)) => div()
                .px(space(4.))
                .pt(space(6.))
                .pb(space(4.))
                .font_family(palette.mono_font.clone())
                .text_size(text(10.))
                .text_color(palette.text_tertiary)
                .child(title.to_uppercase())
                .into_any_element(),
            Some(Row::Nothing(words)) => {
                div().py(space(28.)).px(space(12.)).text_center().text_size(text(12.5)).text_color(palette.text_tertiary).child(words.clone()).into_any_element()
            }
            Some(Row::Cells(cells)) => {
                let mut row = h_flex().w_full().gap(space(1.));
                for (col, cell) in cells.iter().enumerate() {
                    let (pick, hover) = (cell.pick.clone(), cell.clone());
                    let shown = face(&cell.draw, CELL_IMAGE, cx);
                    row = row.child(
                        div()
                            .id(("emoji", ix * COLUMNS + col))
                            .flex_1()
                            .h(zpx(CELL))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(corner(8.))
                            .cursor_pointer()
                            .text_size(text(20.))
                            .hover(|d| d.bg(Hsla { a: 0.08, ..palette.text }))
                            .child(shown)
                            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                if *hovered {
                                    this.hovered = Some(hover.clone());
                                    cx.notify();
                                }
                            }))
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(PickerEvent::Pick(pick.clone())))),
                    );
                }
                // A short last row keeps its cells the grid's width.
                for _ in cells.len()..COLUMNS {
                    row = row.child(div().flex_1().h(zpx(CELL)));
                }
                row.into_any_element()
            }
            None => div().into_any_element(),
        }
    }

    fn footer(&self, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let tone = self.store.read(cx).prefs.skin_tone;
        let (shown, label) = match &self.hovered {
            Some(cell) => (face(&cell.draw, 19., cx), cell.name.clone()),
            None => (div().child("🫧").into_any_element(), "pick something~".into()),
        };
        let mut swatches = h_flex().gap(space(1.));
        for (i, sample) in TONE_SAMPLES.iter().enumerate() {
            let store = self.store.clone();
            swatches = swatches.child(
                div()
                    .id(("tone", i))
                    .size(zpx(20.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(corner(6.))
                    .cursor_pointer()
                    .text_size(text(12.))
                    .when(tone as usize == i, |d| d.bg(Hsla { a: 0.22, ..palette.accent }))
                    .tooltip(move |window, cx| {
                        let words = if i == 0 { "default skin tone".to_owned() } else { format!("skin tone {i}") };
                        gpui_component::tooltip::Tooltip::new(words).build(window, cx)
                    })
                    .child(*sample)
                    .on_click(move |_, _, cx| store.update(cx, |s, cx| s.update_prefs(|p| p.skin_tone = i as u8, cx))),
            );
        }
        h_flex()
            .gap(space(8.))
            .px(space(12.))
            .py(space(7.))
            .border_t_1()
            .border_color(palette.border_subtle)
            .bg(palette.card)
            .child(div().w(zpx(20.)).flex().justify_center().text_size(text(17.)).child(shown))
            .child(div().flex_1().min_w_0().truncate().text_size(text(11.5)).text_color(palette.text_secondary).child(label))
            .child(swatches)
            .into_any_element()
    }
}

impl Render for EmojiPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Rc::new(cx.global::<Palette>().clone());
        let searching = !self.search.read(cx).value().trim().is_empty();

        let mut rail = h_flex().gap(space(2.)).px(space(10.)).pb(space(6.)).border_b_1().border_color(palette.border_subtle);
        for (i, (path, title, row)) in self.sections.clone().into_iter().enumerate() {
            rail = rail.child(
                div()
                    .id(("rail", i))
                    .flex_1()
                    .h(zpx(26.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(corner(8.))
                    .cursor_pointer()
                    .hover(|d| d.bg(Hsla { a: 0.07, ..palette.text }))
                    .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(title.clone()).build(window, cx))
                    .child(icon(path).size(zpx(14.)).text_color(palette.text_tertiary))
                    .on_click(cx.listener(move |this, _, _, cx| this.jump_to(row, cx))),
            );
        }

        let this = cx.weak_entity();
        let palette_for_rows = palette.clone();
        let grid = list(self.list.clone(), move |ix, _, cx| {
            this.update(cx, |picker, cx| picker.render_row(ix, &palette_for_rows, cx)).unwrap_or_else(|_| div().into_any_element())
        })
        .flex_1()
        .min_h_0()
        .w_full()
        .px(space(8.))
        .pb(space(8.))
        .pt(space(4.));

        v_flex()
            .id("emoji-picker")
            // Clicks stop here rather than reaching the timeline under it.
            .occlude()
            .track_focus(&self.focus)
            .h(zpx(HEIGHT))
            .overflow_hidden()
            // On a phone it's in a sheet, which is its card.
            .map(|d| {
                if cfg!(desktop) {
                    d.w(zpx(WIDTH)).rounded(corner(20.)).border_1().border_color(palette.border).bg(palette.raised).shadow_lg()
                } else {
                    d.w_full()
                }
            })
            .text_color(palette.text)
            .font_family(palette.body_font.clone())
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(PickerEvent::Close)))
            .capture_key_down(cx.listener(|_, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cx.emit(PickerEvent::Close);
                }
            }))
            .when(self.stickers, |d| {
                let emoji_on = self.tab == PickerTab::Emoji;
                let gifs_on = self.tab == PickerTab::Gifs;
                d.child(
                    h_flex()
                        .gap(space(6.))
                        .px(space(12.))
                        .pt(space(8.))
                        .child(
                            div()
                                .id("tab-emoji")
                                .px(space(10.))
                                .py(zpx(4.))
                                .rounded(corner(8.))
                                .cursor_pointer()
                                .text_xs()
                                .font_weight(if emoji_on { gpui::FontWeight::SEMIBOLD } else { gpui::FontWeight::NORMAL })
                                .bg(if emoji_on { Hsla { a: 0.16, ..palette.accent } } else { palette.card })
                                .text_color(if emoji_on { palette.accent } else { palette.text_secondary })
                                .child("emoji & stickers")
                                .on_click(cx.listener(|this, _, window, cx| this.switch_tab(PickerTab::Emoji, window, cx))),
                        )
                        .child(
                            div()
                                .id("tab-gifs")
                                .px(space(10.))
                                .py(zpx(4.))
                                .rounded(corner(8.))
                                .cursor_pointer()
                                .text_xs()
                                .font_weight(if gifs_on { gpui::FontWeight::SEMIBOLD } else { gpui::FontWeight::NORMAL })
                                .bg(if gifs_on { Hsla { a: 0.16, ..palette.accent } } else { palette.card })
                                .text_color(if gifs_on { palette.accent } else { palette.text_secondary })
                                .child("GIFs")
                                .on_click(cx.listener(|this, _, window, cx| this.switch_tab(PickerTab::Gifs, window, cx))),
                        ),
                )
            })
            .child(
                div().px(space(12.)).pt(space(10.)).pb(space(8.)).child(
                    h_flex()
                        .gap(space(8.))
                        .px(space(11.))
                        .py(space(6.))
                        .rounded_full()
                        .bg(palette.card)
                        .border_1()
                        .border_color(palette.border_subtle)
                        .child(icon("icons/search.svg").size(zpx(13.)).text_color(palette.text_tertiary))
                        .child(div().flex_1().min_w_0().text_size(text(13.)).child(Input::new(&self.search).appearance(false))),
                ),
            )
            .when(self.tab == PickerTab::Emoji && !searching, |d| d.child(rail))
            .child(if self.tab == PickerTab::Emoji {
                grid.into_any_element()
            } else {
                self.render_gifs(&palette, cx)
            })
            .when(self.tab == PickerTab::Emoji, |d| d.child(self.footer(&palette, cx)))
    }
}
