//! The window's root: login or the shell, by where sign-in stands.

use std::time::Duration;

use gpui::{AppContext, Context, Entity, FocusHandle, InteractiveElement, IntoElement, ParentElement, Render, Styled, Task, Window, div};
use gpui_component::v_flex;

use crate::theme::zpx;
use crate::{
    store::{Phase, Store},
    theme::Palette,
    views::{login::Login, motion, rtc_debug, shell::Shell, title_bar},
};

pub struct AppView {
    store: Entity<Store>,
    login: Option<Entity<Login>>,
    shell: Option<Entity<Shell>>,
    rtc_debug_open: bool,
    rtc_debug_focus: FocusHandle,
    rtc_debug_refresh: Option<Task<()>>,
    /// Whether the on-screen keyboard covered part of the last frame.
    #[cfg(target_os = "android")]
    keyboard_up: bool,
}

impl AppView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> AppView {
        let store = cx.new(Store::new);
        let rtc_debug_focus = cx.focus_handle();
        cx.observe_in(&store, window, |this, _, window, cx| this.sync_views(window, cx)).detach();
        motion::refresh();
        // "Don't notify for the room I'm reading" needs to know whether
        // anyone is reading.
        cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();
            motion::refresh();
            this.store.update(cx, |s, _| s.set_window_active(active));
        })
        .detach();
        // A clicked banner opens its room, with the window brought forward.
        let mut clicks = crate::alerts::clicks();
        cx.spawn_in(window, async move |this, cx| {
            while let Some(room) = clicks.recv().await {
                let opened = this.update_in(cx, |this, window, cx| {
                    cx.activate(true);
                    window.activate_window();
                    this.store.update(cx, |s, cx| {
                        s.settings = None;
                        s.lightbox = None;
                        s.open_room(room, cx);
                    });
                });
                if opened.is_err() {
                    break;
                }
            }
        })
        .detach();
        AppView {
            store,
            login: None,
            shell: None,
            rtc_debug_open: false,
            rtc_debug_focus,
            rtc_debug_refresh: None,
            #[cfg(target_os = "android")]
            keyboard_up: false,
        }
    }

    fn set_rtc_debug(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.rtc_debug_open = open;
        if open {
            window.focus(&self.rtc_debug_focus, cx);
            self.rtc_debug_refresh = Some(cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_millis(500)).await;
                    let ok = this.update(cx, |this, cx| {
                        if this.rtc_debug_open {
                            cx.notify();
                        }
                        this.rtc_debug_open
                    });
                    if !matches!(ok, Ok(true)) {
                        break;
                    }
                }
            }));
        } else {
            self.rtc_debug_refresh = None;
        }
        cx.notify();
    }

    /// Build the view the phase needs, drop the one it doesn't.
    fn sync_views(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let signed_in = matches!(self.store.read(cx).phase, Phase::SignedIn(_));
        if signed_in {
            self.login = None;
            if self.shell.is_none() {
                let store = self.store.clone();
                self.shell = Some(cx.new(|cx| Shell::new(store, window, cx)));
            }
        } else if !matches!(self.store.read(cx).phase, Phase::Restoring) {
            self.shell = None;
            if self.login.is_none() {
                let store = self.store.clone();
                self.login = Some(cx.new(|cx| Login::new(store, window, cx)));
            }
        }
        cx.notify();
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = cx.global::<Palette>().clone();
        // gpui-component sizes its widgets in rems: they zoom with the rest.
        window.set_rem_size(crate::theme::rem());
        // Android's Back puts the keyboard away but leaves the field focused,
        // and gpui only brings the keyboard up for a field that gains focus:
        // tapping it again would do nothing. So the field loses it here.
        #[cfg(target_os = "android")]
        {
            let keyboard_up = window.insets().ime.bottom > gpui::px(0.);
            if std::mem::replace(&mut self.keyboard_up, keyboard_up) && !keyboard_up {
                window.blur(cx);
            }
        }
        // Any touch of the window counts as being here, for presence.
        let root = v_flex()
            .size_full()
            .bg(palette.app);
        // A phone draws under the notch, the home indicator and the keyboard:
        // keep the app inside what's left. (The keyboard covers the home
        // indicator, so only the larger of the two counts.)
        #[cfg(not(desktop))]
        let root = {
            let insets = window.insets();
            let safe = insets.safe_area;
            root.pt(safe.top).pb(safe.bottom.max(insets.ime.bottom)).pl(safe.left).pr(safe.right)
        };
        let root = root
            .text_color(palette.text)
            .font_family(palette.body_font.clone())
            .on_mouse_move(cx.listener(|this, _: &gpui::MouseMoveEvent, _, cx| this.store.update(cx, |s, cx| s.activity(cx))))
            .capture_any_mouse_down(cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| this.store.update(cx, |s, cx| s.activity(cx))))
            .capture_key_down(cx.listener(|this, _: &gpui::KeyDownEvent, _, cx| this.store.update(cx, |s, cx| s.activity(cx))))
            .on_scroll(cx.listener(|this, _: &gpui::ScrollEvent, _, cx| this.store.update(cx, |s, cx| s.activity(cx))))
            // The View and Window menus' window-wide actions.
            .on_action(cx.listener(|this, _: &crate::ZoomIn, _, cx| this.store.update(cx, |s, cx| s.zoom(Some(true), cx))))
            .on_action(cx.listener(|this, _: &crate::ZoomOut, _, cx| this.store.update(cx, |s, cx| s.zoom(Some(false), cx))))
            .on_action(cx.listener(|this, _: &crate::ZoomReset, _, cx| this.store.update(cx, |s, cx| s.zoom(None, cx))))
            .on_action(|_: &crate::Minimize, window, _| window.minimize_window())
            .on_action(|_: &crate::ZoomWindow, window, _| window.zoom_window())
            .on_action(|_: &crate::ToggleFullScreen, window, _| window.toggle_fullscreen())
            .on_action(cx.listener(|this, _: &crate::About, _, cx| {
                this.store.update(cx, |s, cx| s.show_settings(Some(crate::store::SettingsSection::About), cx))
            }))
            .on_action(cx.listener(|this, _: &crate::RestartInPlace, _, cx| this.store.update(cx, |s, cx| s.restart_into_update(cx))))
            .on_action(cx.listener(|this, _: &crate::ToggleRtcDebug, window, cx| {
                let next = !this.rtc_debug_open;
                this.set_rtc_debug(next, window, cx);
            }))
            .children(title_bar::render("horo", &palette, window));
        let root = if let Some(shell) = &self.shell {
            root.child(div().flex_1().min_h_0().w_full().child(shell.clone()))
        } else if let Some(login) = &self.login {
            root.child(div().flex_1().min_h_0().w_full().child(login.clone()))
        } else {
            root.child(
                div().flex_1().min_h_0().w_full().flex().items_center().justify_center().child(
                    div().font_family(palette.wordmark_font.clone()).text_size(zpx(40.)).text_color(palette.text_tertiary).child("horo"),
                ),
            )
        };
        if self.rtc_debug_open {
            let snapshot = self.store.read(cx).rtc_debug_snapshot();
            let view = cx.entity().downgrade();
            root.child(rtc_debug::render(&snapshot, &self.rtc_debug_focus, &palette, move |window, cx| {
                let _ = view.update(cx, |this, cx| this.set_rtc_debug(false, window, cx));
            }))
        } else {
            root
        }
    }
}
