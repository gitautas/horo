//! Phase 0, spike 1: horo's chat screen in gpui on a phone.
//!
//! A header that reports the window's insets live, a long scrolling message
//! list, and the gpui-component composer pinned to the bottom. What it is for:
//! - touch scrolling (does it track the finger, does it coast);
//! - the soft keyboard (does it open on tap, does the composer ride above it);
//! - text input through UIKit (autocorrect, IME, dictation, emoji keyboard);
//! - safe areas (notch/Dynamic Island, home indicator) and rotation.

#[cfg(target_os = "ios")]
mod echo;

#[cfg(target_os = "ios")]
mod app {
    use gpui::{
        App, AppContext, Context, Entity, ScrollHandle, Subscription, Window, WindowOptions, div,
        prelude::*, px, rgb,
    };
    use gpui_component::{
        Root,
        input::{InputEvent, Textarea, TextareaState},
    };

    struct Chat {
        /// The echo test's state, shown in the header.
        echo: String,
        messages: Vec<String>,
        input: Entity<TextareaState>,
        scroll: ScrollHandle,
        _subscription: Subscription,
    }

    impl Chat {
        fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
            let input = cx.new(|cx| {
                // Chat is prose: gpui-base leaves both of these off by default.
                let mut state = TextareaState::new(window, cx)
                    .autocorrect(true)
                    .autocapitalize(gpui::Autocapitalize::Sentences);
                state.set_auto_grow(1, 5, cx);
                state.set_submit_on_enter(true, cx);
                state.set_placeholder("message #tea-party", window, cx);
                state
            });
            let subscription = cx.subscribe_in(&input, window, |this, input, event, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    let body = input.read(cx).value().trim().to_owned();
                    if !body.is_empty() {
                        this.messages.push(body);
                        input.update(cx, |s, cx| s.set_value("", window, cx));
                        this.scroll.scroll_to_bottom();
                        cx.notify();
                    }
                }
            });
            let messages = (1..=300)
                .map(|n| match n % 4 {
                    0 => format!("message {n}: a longer one, so some rows wrap onto a second line and the list isn't uniform"),
                    1 => format!("message {n} ✨"),
                    2 => format!("message {n}: 日本語もちゃんと表示される？"),
                    _ => format!("message {n}"),
                })
                .collect();
            let scroll = ScrollHandle::new();
            scroll.scroll_to_bottom();
            Chat { echo: "echo test ▸".into(), messages, input, scroll, _subscription: subscription }
        }
    }

    impl Render for Chat {
        fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let insets = window.insets();
            let safe = insets.safe_area;
            // The keyboard covers the home indicator, so only one of the two counts.
            let bottom = safe.bottom.max(insets.ime.bottom);
            let viewport = window.viewport_size();

            div()
                .size_full()
                .flex()
                .flex_col()
                .bg(rgb(0x14161c))
                .text_color(rgb(0xeef0f6))
                .pt(safe.top)
                .pb(bottom)
                .pl(safe.left)
                .pr(safe.right)
                .child(
                    div()
                        .px_4()
                        .py_2()
                        .border_b_1()
                        .border_color(rgb(0x2a2e38))
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .items_center()
                                .child(div().text_lg().child("#tea-party"))
                                .child(
                                    div()
                                        .id("echo")
                                        .px_2()
                                        .py_1()
                                        .rounded_md()
                                        .bg(rgb(0x246bfd))
                                        .text_xs()
                                        .child(self.echo.clone())
                                        .on_click(_cx.listener(|this, _, _, cx| {
                                            this.echo = "echo test running… (11 s, keep quiet)".into();
                                            cx.notify();
                                            cx.spawn(async move |this, cx| {
                                                let report = cx.background_executor().spawn(async { crate::echo::run() }).await;
                                                let text = match report {
                                                    Ok(r) => format!(
                                                        "quiet {:.1} · raw {:.1} · vpio {:.1} dBFS → −{:.1} dB @{:.0} Hz",
                                                        r.quiet, r.raw, r.vpio, r.raw - r.vpio, r.sample_rate
                                                    ),
                                                    Err(e) => format!("echo test: {e}"),
                                                };
                                                let _ = this.update(cx, |this, cx| {
                                                    this.echo = text;
                                                    cx.notify();
                                                });
                                            })
                                            .detach();
                                        })),
                                ),
                        )
                        .child(div().text_xs().text_color(rgb(0x8a90a0)).child(format!(
                            "{:.0}×{:.0}  safe t{:.0} b{:.0} l{:.0} r{:.0}  kb {:.0}",
                            f32::from(viewport.width),
                            f32::from(viewport.height),
                            f32::from(safe.top),
                            f32::from(safe.bottom),
                            f32::from(safe.left),
                            f32::from(safe.right),
                            f32::from(insets.ime.bottom),
                        ))),
                )
                .child(
                    div()
                        .id("messages")
                        .flex_1()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .px_3()
                        .py_2()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .children(self.messages.iter().enumerate().map(|(i, m)| {
                            div()
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .bg(if i % 2 == 0 { rgb(0x222631) } else { rgb(0x1b1e27) })
                                .child(m.clone())
                        })),
                )
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .border_t_1()
                        .border_color(rgb(0x2a2e38))
                        .child(Textarea::new(&self.input)),
                )
                .min_h(px(0.))
        }
    }

    pub fn run() {
        gpui_platform::application().run(|cx: &mut App| {
            gpui_component::init(cx);
            gpui_component::Theme::change(gpui_component::ThemeMode::Dark, None, cx);
            gpui_ios::ios::set_status_bar_style(gpui_ios::StatusBarContentStyle::Light);
            cx.open_window(WindowOptions::default(), |window, cx| {
                let chat = cx.new(|cx| Chat::new(window, cx));
                cx.new(|cx| Root::new(chat, window, cx))
            })
            .expect("a window");
            cx.activate(true);
        });
    }
}

fn main() {
    #[cfg(target_os = "ios")]
    app::run();
    #[cfg(not(target_os = "ios"))]
    eprintln!("Build for an iOS target and package with spikes/gpui-mobile/ios/build.sh.");
}
