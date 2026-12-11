//! A phone's settings, whoever's they are (the app's, a space's, a room's):
//! full screens over the app, a list of sections and the section opened from
//! it, each with a way back and the swipe from the left edge.

use gpui::{
    AnyElement, Context, FocusHandle, Hsla, InteractiveElement, ParentElement, Pixels, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px,
};
use gpui_component::{Icon, IconName, h_flex, v_flex};

use super::{shell::back_button, swipe};
use crate::theme::{Palette, zpx};

/// What the screens remember between draws.
pub struct Pages {
    /// The screens opened at the list, so that's where a section's way back
    /// leads. Opened at a section, it leads out.
    pub from_list: bool,
    swiping_back: Option<swipe::Swipe>,
    /// Which section is open, and how far down its page it is.
    scroll: (Option<SharedString>, ScrollHandle),
    /// How high up the screen the keyboard reached at the last look, and
    /// where the page was last tapped: a field that was there would end up
    /// behind the keyboard it brings up.
    keyboard: Pixels,
    tapped: Pixels,
}

impl Pages {
    pub fn new(from_list: bool) -> Pages {
        Pages { from_list, swiping_back: None, scroll: (None, ScrollHandle::new()), keyboard: px(0.), tapped: px(0.) }
    }

    /// Whether the list shows: on its own, or under the section being swiped
    /// off it.
    pub fn shows_list(&self, listing: bool) -> bool {
        listing || (self.swiping_back.is_some() && self.from_list)
    }
}

pub trait Paged: Sized + 'static {
    fn pages(&mut self) -> &mut Pages;
    /// From a section to the list if it was opened there, or else out.
    fn back(&mut self, cx: &mut Context<Self>);
}

/// An open section: its name (each opens at its top), what its way back
/// says, and what's in it.
pub struct Page {
    pub name: SharedString,
    pub up: Option<SharedString>,
    pub body: AnyElement,
}

/// The whole screen: `page`, or else `list`. A swipe pulls either away from
/// what's under it, a section from the list and the list from the app.
pub fn frame<V: Paged>(
    this: &mut V,
    id: &'static str,
    focus: &FocusHandle,
    page: Option<Page>,
    list: Option<AnyElement>,
    palette: &Palette,
    window: &mut Window,
    cx: &mut Context<V>,
) -> gpui::Stateful<gpui::Div> {
    let insets = window.insets();
    let safe = insets.safe_area;
    // The app keeps clear of the notch, and of the home indicator or the
    // keyboard. This reaches back under them all (the keyboard's corners are
    // round, and the rooms would show in them); what's in it scrolls under
    // the home indicator, but stops at the keyboard.
    let keyboard = if insets.ime.bottom > safe.bottom { insets.ime.bottom } else { px(0.) };
    let under = if keyboard > px(0.) { px(0.) } else { safe.bottom };

    let pages = this.pages();
    let progress = swipe::progress(pages.swiping_back, window);
    let open = page.as_ref().map(|p| p.name.clone());
    if pages.scroll.0 != open {
        pages.scroll = (open, ScrollHandle::new());
    }
    if keyboard > pages.keyboard && page.is_some() {
        // Scroll what was tapped clear of it, with a little to spare.
        let hidden = pages.tapped - (window.viewport_size().height - keyboard - zpx(72.));
        if hidden > px(0.) {
            let scroll = &pages.scroll.1;
            scroll.set_offset(scroll.offset() - gpui::point(px(0.), hidden));
            pages.tapped -= hidden;
        }
    }
    pages.keyboard = keyboard;
    let scroll = pages.scroll.1.clone();

    let screen = |bar: gpui::Div, content: gpui::Stateful<gpui::Div>| {
        v_flex()
            .size_full()
            .pt(safe.top)
            .pb(keyboard)
            .bg(palette.app)
            .text_color(palette.text)
            .child(bar)
            .child(content.flex_1().min_h_0().w_full().overflow_y_scroll().px(zpx(16.)).pb(under + zpx(24.)))
    };
    let bar = |id: &'static str, label: Option<SharedString>, cx: &mut Context<V>| {
        h_flex()
            .flex_none()
            .h(zpx(48.))
            .px(zpx(6.))
            .child(back_button(id, palette).on_click(cx.listener(|this, _, _, cx| this.back(cx))))
            .children(label.map(|l| div().min_w_0().truncate().text_size(zpx(16.)).text_color(palette.accent).child(l)))
    };
    let list = list.map(|content| screen(bar("pages-out", None, cx), div().id("pages-list").child(content)));
    let page = page.map(|page| {
        let content = div()
            .id("pages-page")
            .track_scroll(&scroll)
            .child(page.body)
            .capture_any_mouse_down(cx.listener(|this, event: &gpui::MouseDownEvent, _, _| this.pages().tapped = event.position.y));
        screen(bar("pages-back", page.up, cx), content)
    });
    let (below, top) = match page {
        Some(page) => (list, Some(page)),
        None => (None, list),
    };

    div()
        .id(id)
        .track_focus(focus)
        .occlude()
        .absolute()
        .left_0()
        .right_0()
        .top(-safe.top)
        .bottom(-safe.bottom.max(keyboard))
        .on_back_gesture(cx.listener(|this, event: &gpui::BackGestureEvent, _, cx| {
            swipe::follow(this, event, |this| &mut this.pages().swiping_back, V::back, cx)
        }))
        .children(progress.and(below).map(|s| div().absolute().inset_0().child(s)))
        .children(progress.map(|p| div().absolute().inset_0().bg(Hsla { a: 0.25 * (1. - p), ..gpui::black() })))
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(window.viewport_size().width * progress.unwrap_or(0.))
                .w_full()
                .when(progress.is_some(), |d| d.shadow_lg())
                .children(top),
        )
}

/// What a row is drawn over while it's pressed.
pub fn pressed(palette: &Palette) -> Hsla {
    Hsla { a: 0.1, ..palette.text }
}

/// The card a list's rows sit on.
pub fn group(palette: &Palette) -> gpui::Div {
    v_flex().rounded(zpx(16.)).bg(palette.card).border_1().border_color(palette.border_subtle).overflow_hidden()
}

pub fn chevron(palette: &Palette) -> Icon {
    Icon::new(IconName::ChevronRight).size(zpx(16.)).flex_none().text_color(palette.text_tertiary)
}

/// A section's row, the `at`th of `of` in its group.
pub fn row(name: &'static str, icon: Icon, at: usize, of: usize, palette: &Palette) -> gpui::Stateful<gpui::Div> {
    let pressed = pressed(palette);
    h_flex()
        .id(SharedString::from(format!("pages-{name}")))
        .gap(zpx(14.))
        .h(zpx(52.))
        .px(zpx(16.))
        // Rounded itself: gpui clips children to a rectangle.
        .when(at == 0, |d| d.rounded_t(zpx(15.)))
        .when(at + 1 == of, |d| d.rounded_b(zpx(15.)))
        .active(|d| d.bg(pressed))
        .child(icon.size(zpx(20.)).flex_none().text_color(palette.accent))
        .child(div().flex_1().truncate().text_size(zpx(16.)).child(name))
        .child(chevron(palette))
}
