//! Right-click menus: one look for all of them (spaces, rooms, messages),
//! after the WebView build's ContextMenu. On a phone a long press is the
//! right click, and the menu a sheet at the foot of the screen.

use gpui::{AnyElement, Div, ElementId, InteractiveElement, IntoElement, ParentElement, Pixels, Point, Stateful, StatefulInteractiveElement, Styled, div, prelude::FluentBuilder};
use gpui_component::{h_flex, v_flex};

use crate::theme::zpx;
use crate::theme::{Palette, corner, space, text};
use crate::views::motion;

/// The menu's card; the caller adds its rows and how it closes.
pub fn frame(id: impl Into<ElementId>, palette: &Palette) -> Stateful<Div> {
    if cfg!(not(desktop)) {
        // The sheet is the card; this is what scrolls in it.
        return v_flex().id(id).w_full().min_h_0().overflow_y_scroll().px(zpx(8.)).text_color(palette.text);
    }
    v_flex()
        .id(id)
        .occlude()
        .min_w(zpx(220.))
        .p(space(4.))
        .rounded(corner(14.))
        .bg(palette.raised)
        .border_1()
        .border_color(palette.border)
        .shadow_lg()
        .text_color(palette.text)
}

/// One row. `check` is a toggle or a choice: its tick (or room for one)
/// in a column of its own, so the words line up.
pub fn item(id: impl Into<ElementId>, words: impl Into<gpui::SharedString>, enabled: bool, check: Option<bool>, palette: &Palette) -> Stateful<Div> {
    h_flex()
        .id(id)
        .flex_none()
        .map(|d| {
            if cfg!(desktop) {
                d.px(space(12.)).py(space(7.)).rounded(corner(10.)).text_size(text(13.))
            } else {
                let pressed = gpui::Hsla { a: 0.1, ..palette.text };
                d.px(zpx(14.)).h(zpx(46.)).rounded(zpx(12.)).text_size(zpx(16.)).when(enabled, |d| d.active(|d| d.bg(pressed)))
            }
        })
        .when(enabled, |d| d.cursor_pointer().hover(|d| d.bg(palette.inset)))
        .when(!enabled, |d| d.text_color(palette.text_tertiary))
        .children(check.map(|on| div().flex_none().w(zpx(18.)).text_color(palette.accent).child(if on { "✓" } else { "" })))
        .child(words.into())
}

/// A quiet line naming what the menu is for, or a group in it.
pub fn caption(words: impl Into<gpui::SharedString>, palette: &Palette) -> Div {
    div()
        .flex_none()
        .map(|d| if cfg!(desktop) { d.px(space(12.)).pt(space(6.)).pb(space(4.)).text_size(text(11.)) } else { d.px(zpx(14.)).pt(zpx(8.)).pb(zpx(4.)).text_size(zpx(13.)) })
        .text_color(palette.text_tertiary)
        .truncate()
        .child(words.into())
}

pub fn separator(palette: &Palette) -> Div {
    div().flex_none().my(space(4.)).mx(space(8.)).h(zpx(1.)).bg(palette.border_subtle)
}

/// The menu where the pointer was, kept inside the window, over
/// everything; on a phone, wherever the finger was, at the foot of the
/// screen.
pub fn place(at: Point<Pixels>, menu: impl IntoElement) -> AnyElement {
    #[cfg(not(desktop))]
    return {
        let _ = at;
        Sheet(menu.into_any_element()).into_any_element()
    };
    #[cfg(desktop)]
    gpui::deferred(gpui::anchored().position(at).snap_to_window_with_margin(zpx(8.)).child(motion::drop(opened_at(at), div().child(menu)))).with_priority(2).into_any_element()
}

/// The emoji picker, its `anchor` corner where the button was; on a phone, a
/// sheet as the menus are.
pub fn place_picker(at: Point<Pixels>, anchor: gpui::Anchor, picker: impl IntoElement) -> AnyElement {
    #[cfg(not(desktop))]
    return {
        let _ = (at, anchor);
        Sheet(picker.into_any_element()).into_any_element()
    };
    #[cfg(desktop)]
    {
        let picker = div().child(picker);
        // Out of the button, whichever side of it this is on.
        let picker = match anchor {
            gpui::Anchor::BottomLeft | gpui::Anchor::BottomCenter | gpui::Anchor::BottomRight => motion::rise(opened_at(at), picker),
            _ => motion::drop(opened_at(at), picker),
        };
        gpui::deferred(gpui::anchored().position(at).anchor(anchor).snap_to_window_with_margin(zpx(10.)).child(picker)).with_priority(1).into_any_element()
    }
}

/// One menu opened right after another, elsewhere, is a new one, and comes in
/// as one.
#[cfg(desktop)]
fn opened_at(at: Point<Pixels>) -> ElementId {
    ElementId::Name(format!("opened-at/{},{}", f32::from(at.x), f32::from(at.y)).into())
}

/// A menu on a phone: across the foot of the screen, as tall as it needs to
/// be up to most of it, with the app dimmed behind. A tap there is outside the
/// menu, which is how its owner hears to close it.
#[cfg(not(desktop))]
#[derive(gpui::IntoElement)]
struct Sheet(AnyElement);

#[cfg(not(desktop))]
impl gpui::RenderOnce for Sheet {
    fn render(self, window: &mut gpui::Window, cx: &mut gpui::App) -> impl IntoElement {
        let palette = cx.global::<Palette>().clone();
        let (insets, screen) = (window.insets(), window.viewport_size());
        let below = insets.safe_area.bottom.max(insets.ime.bottom);
        let grip = div().flex_none().mx_auto().my(zpx(8.)).w(zpx(36.)).h(zpx(4.)).rounded_full().bg(palette.border_strong);
        let sheet = v_flex()
            .w_full()
            .max_h((screen.height - insets.ime.bottom) * 0.8 + insets.ime.bottom)
            .pb(below + zpx(4.))
            .rounded_t(zpx(20.))
            .bg(palette.raised)
            .border_t_1()
            .border_color(palette.border)
            .child(grip)
            .child(self.0);
        let sheet = motion::enter("sheet-in", sheet, 40., |sheet, by| sheet.relative().top(by));
        // Holding outside the menu closes it too, and no more: not stopped,
        // lifting the finger would tap what's behind.
        let over = v_flex().occlude().on_mouse_down(gpui::MouseButton::Right, |_, _, cx| cx.stop_propagation()).w(screen.width).h(screen.height).justify_end().bg(gpui::Hsla { a: 0.5, ..gpui::black() }).child(sheet);
        gpui::deferred(gpui::anchored().position(Point::default()).child(motion::fade("sheet-over-in", over))).with_priority(2)
    }
}
