//! A slim custom title bar for Windows, and for Linux windows the compositor
//! won't decorate.
//!
//! horo opens its windows with `appears_transparent: true`. On macOS the OS
//! still draws the native traffic lights over the transparent top area, but on
//! Windows a transparent title bar removes the non-client caption completely,
//! leaving the window without a drag strip or minimize/maximize/close buttons.
//!
//! Marking the drag area and caption buttons with [`WindowControlArea`] routes
//! `WM_NCHITTEST` to `HTCAPTION`, `HTMINBUTTON`, `HTMAXBUTTON`, and `HTCLOSE`,
//! so native Windows behaviours — Aero Snap, double-click to maximize,
//! right-click system menu, and Windows 11 Snap Layouts — work automatically.
//!
//! On Linux gpui asks for server-side decorations, but a Wayland compositor
//! without `xdg-decoration` (GNOME's Mutter) leaves the window client-side
//! decorated: no title bar at all. Then this bar draws one, and its parts act
//! by hand (`start_window_move`, `minimize_window`, …), since
//! [`WindowControlArea`] only means something to Windows. Under server-side
//! decorations (KDE, Sway, Hyprland, X11) the window manager's bar is there and
//! this one stays away.

use gpui::{
    AnyElement, Decorations, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, WindowControlArea, div, prelude::FluentBuilder, px,
};
use gpui_component::{Icon, IconName, Sizable, h_flex};

use crate::theme::Palette;

/// Height of the title bar in logical pixels.
pub const HEIGHT: f32 = 32.;

/// Width of each caption button (minimize / maximize / close).
const BUTTON_WIDTH: f32 = 46.;

/// Whether this window gets the bar: on Windows, and on a client-side
/// decorated Linux window, and never in fullscreen.
pub fn shown(window: &Window) -> bool {
    let wanted = cfg!(target_os = "windows")
        || (cfg!(target_os = "linux") && matches!(window.window_decorations(), Decorations::Client { .. }));
    wanted && !window.is_fullscreen()
}

/// Renders the custom title bar where [`shown`] says the window needs one.
pub fn render(title: impl Into<SharedString>, palette: &Palette, window: &Window) -> Option<AnyElement> {
    if !shown(window) {
        return None;
    }
    let linux = cfg!(target_os = "linux");

    let active = window.is_window_active();
    let fg = if active { palette.text_secondary } else { palette.text_tertiary };
    let controls = window.window_controls();
    let maximized = window.is_maximized();
    let title = title.into();

    let hover_bg = palette.raised;
    let active_bg = palette.inset;
    let close_fg = Hsla { h: 0., s: 0., l: 1., a: 1. };

    Some(
        h_flex()
            .id("title-bar")
            .flex_none()
            .w_full()
            .h(px(HEIGHT))
            .bg(palette.card)
            .border_b_1()
            .border_color(palette.border_subtle)
            .items_center()
            .child(
                h_flex()
                    .id("title-bar-drag")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pl(px(12.))
                    .pr(px(8.))
                    .items_center()
                    .window_control_area(WindowControlArea::Drag)
                    .when(linux, |bar| {
                        bar.on_mouse_down(MouseButton::Left, |event: &gpui::MouseDownEvent, window, _| {
                            if event.click_count >= 2 {
                                window.zoom_window();
                            } else {
                                window.start_window_move();
                            }
                        })
                        .on_mouse_down(MouseButton::Right, |event: &gpui::MouseDownEvent, window, _| {
                            window.show_window_menu(event.position);
                        })
                    })
                    .child(
                        div()
                            .truncate()
                            .font_family(palette.heading_font.clone())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(12.))
                            .text_color(fg)
                            .child(title),
                    ),
            )
            .child(
                h_flex()
                    .id("window-controls")
                    .flex_none()
                    .h_full()
                    .items_center()
                    .when(controls.minimize, |row| {
                        row.child(caption_button(
                            "win-minimize",
                            IconName::WindowMinimize,
                            WindowControlArea::Min,
                            fg,
                            palette.text,
                            hover_bg,
                            active_bg,
                        ))
                    })
                    .when(controls.maximize, |row| {
                        row.child(caption_button(
                            "win-maximize",
                            if maximized { IconName::WindowRestore } else { IconName::WindowMaximize },
                            WindowControlArea::Max,
                            fg,
                            palette.text,
                            hover_bg,
                            active_bg,
                        ))
                    })
                    .child(caption_button(
                        "win-close",
                        IconName::WindowClose,
                        WindowControlArea::Close,
                        fg,
                        close_fg,
                        palette.danger,
                        Hsla { a: 0.85, ..palette.danger },
                    )),
            )
            .into_any_element(),
    )
}

fn caption_button(
    id: &'static str,
    icon: IconName,
    area: WindowControlArea,
    fg: Hsla,
    hover_fg: Hsla,
    hover_bg: Hsla,
    active_bg: Hsla,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .flex_none()
        .w(px(BUTTON_WIDTH))
        .h_full()
        .items_center()
        .justify_center()
        .text_color(fg)
        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        .active(move |s| s.bg(active_bg).text_color(hover_fg))
        .window_control_area(area)
        .when(cfg!(target_os = "linux"), |button| {
            button.on_click(move |_, window, cx| {
                cx.stop_propagation();
                match area {
                    WindowControlArea::Min => window.minimize_window(),
                    WindowControlArea::Max => window.zoom_window(),
                    WindowControlArea::Close => window.remove_window(),
                    WindowControlArea::Drag => {}
                }
            })
        })
        .child(Icon::new(icon).small())
}
