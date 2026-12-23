//! Emoji (SAS) verification: the dialog, the "new device wants in~" strip
//! for an incoming request, and the strip that says this device can't read
//! its history yet. As VerificationModal.tsx does it.
//!
//! The point is that both people compare the same seven pictures out of
//! band, so the copy is plain about what "they match" means: someone who
//! clicks through without looking has verified nothing.

use gpui::{
    AnyElement, App, Entity, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, SharedString, Styled, div, prelude::FluentBuilder,
};
use gpui_component::{
    IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex, v_flex,
};
use horo_core::verification::RequestState;

use crate::theme::zpx;
use crate::{
    store::{SettingsSection, Store, VerifyAction},
    theme::Palette,
    verify::Stage,
};

/// The dialog over the whole window, while there's a verification to show
/// (other than an incoming one the strip is asking about).
pub fn dialog(store: &Entity<Store>, palette: &Palette, cx: &App) -> Option<AnyElement> {
    let state = store.read(cx);
    let flow = state.verification.as_ref()?;
    if is_unanswered(flow) && strip_visible(state) {
        return None;
    }
    let stage = flow.stage();
    let who = flow.who();
    let other = flow.request.other_user_id.clone();

    let title = match stage {
        Stage::Done => "verified~".to_owned(),
        Stage::Cancelled => "verification stopped".to_owned(),
        _ => format!("verify {who}"),
    };

    let body: AnyElement = match stage {
        Stage::Done => outcome(
            palette,
            palette.online,
            "all good",
            if flow.request.is_self_verification {
                "your devices trust each other now, and your message history will follow you.".to_owned()
            } else {
                format!("you and {who} are verified. messages between you are now marked as trusted.")
            },
        ),
        Stage::Cancelled => outcome(palette, palette.danger, "not verified", flow.cancel_body()),
        Stage::Compare => {
            let emoji = flow.sas.as_ref().and_then(|s| s.emoji.clone()).unwrap_or_default();
            v_flex()
                .gap_4()
                .child(div().text_sm().text_color(palette.text_secondary).child(format!(
                    "compare these with {who}. they should be the same, in the same order, on both screens."
                )))
                .child(h_flex().flex_wrap().gap_2().justify_center().children(emoji.into_iter().map(|e| {
                    v_flex()
                        .w(zpx(84.))
                        .py_3()
                        .gap_1()
                        .items_center()
                        .rounded(zpx(14.))
                        .bg(palette.raised)
                        .border_1()
                        .border_color(palette.border_subtle)
                        .child(div().text_size(zpx(30.)).child(e.symbol))
                        .child(div().text_xs().text_color(palette.text_tertiary).child(e.description.to_lowercase()))
                })))
                .into_any_element()
        }
        Stage::Confirmed => waiting(palette, "waiting for them to confirm…"),
        Stage::Waiting if flow.request.state == RequestState::Requested => waiting(palette, "accept to see the emoji to compare"),
        // Both of these are past anything this side can press: the emoji
        // come up once their app answers, which some only do after the
        // person picks emoji on their screen.
        Stage::Waiting if flow.request.we_started && flow.request.state == RequestState::Created => {
            waiting(palette, &format!("waiting for {who} to accept…"))
        }
        Stage::Waiting => waiting(
            palette,
            &format!("waiting for {who}'s app to start the emoji. if it asks them how to verify, they should pick emoji."),
        ),
    };

    let act = |action: VerifyAction| {
        let store = store.clone();
        move |_: &gpui::ClickEvent, _: &mut gpui::Window, cx: &mut App| store.update(cx, |s, cx| s.act_on_verification(action, cx))
    };
    let close = {
        let store = store.clone();
        move |_: &gpui::ClickEvent, _: &mut gpui::Window, cx: &mut App| store.update(cx, |s, cx| s.close_verification(cx))
    };
    let buttons = h_flex().gap_2().justify_end().map(|row| match stage {
        Stage::Done | Stage::Cancelled => row.child(Button::new("verify-close").primary().label("close").on_click(close)),
        Stage::Compare => row
            .child(Button::new("verify-mismatch").ghost().label("they don't match").on_click(act(VerifyAction::Mismatch)))
            .child(Button::new("verify-confirm").primary().label("they match~").on_click(act(VerifyAction::Confirm))),
        _ => row
            .child(Button::new("verify-cancel").ghost().label("cancel").on_click(act(VerifyAction::Cancel)))
            .when(!flow.request.we_started && flow.request.state == RequestState::Requested, |row| {
                row.child(Button::new("verify-accept").primary().label("verify").on_click(act(VerifyAction::Accept)))
            }),
    });

    let card = v_flex()
        .w(zpx(440.))
        .max_w(gpui::relative(0.94))
        .p_6()
        .gap_5()
        .rounded(zpx(20.))
        .bg(palette.card)
        .border_1()
        .border_color(palette.border_strong)
        .shadow_lg()
        .child(
            v_flex()
                .child(div().font_family(palette.heading_font.clone()).text_size(zpx(26.)).font_weight(FontWeight::SEMIBOLD).child(title))
                .child(div().text_xs().text_color(palette.text_tertiary).child(other)),
        )
        .child(body)
        .children(state.verification_error.clone().map(|e| div().text_sm().text_color(palette.danger).child(e)))
        .child(buttons);

    Some(super::motion::fade("verification-in", scrim(palette).child(super::motion::rise("verification-card-in", card))).into_any_element())
}

/// The strips at the top of the room pane: an incoming request to answer,
/// or, failing that, this device not being trusted yet.
pub fn banner(store: &Entity<Store>, palette: &Palette, cx: &App) -> Option<AnyElement> {
    let state = store.read(cx);
    if let Some(flow) = state.verification.as_ref().filter(|f| is_unanswered(f) && strip_visible(state)) {
        let who = if flow.request.is_self_verification { "another of your devices".to_owned() } else { flow.who() };
        let (accept, later) = (store.clone(), store.clone());
        return Some(strip(
            palette,
            None,
            "new device wants in~",
            format!("{who} asked to verify. verify it so your messages stay readable everywhere."),
            vec![
                Button::new("banner-verify")
                    .primary()
                    .small()
                    .label("verify")
                    .on_click(move |_, _, cx| accept.update(cx, |s, cx| s.act_on_verification(VerifyAction::Accept, cx)))
                    .into_any_element(),
                Button::new("banner-later")
                    .ghost()
                    .small()
                    .label("later")
                    // Declines it rather than only hiding it: a request left
                    // open makes the SDK cancel the next one from that user
                    // for ten minutes, which is every retry.
                    .on_click(move |_, _, cx| later.update(cx, |s, cx| s.act_on_verification(VerifyAction::Cancel, cx)))
                    .into_any_element(),
            ],
        ));
    }
    if state.device_trust.as_deref() == Some("unverified")
        && !state.device_trust_dismissed
        && state.verification.is_none()
        && state.settings.is_none()
    {
        let (open, dismiss) = (store.clone(), store.clone());
        return Some(strip(
            palette,
            Some(Box::new(move |_, _, cx| {
                dismiss.update(cx, |s, cx| {
                    s.device_trust_dismissed = true;
                    cx.notify();
                })
            })),
            "this device isn't verified yet",
            "older encrypted messages stay unreadable until you verify it from another device or enter your recovery key.".to_owned(),
            vec![
                Button::new("banner-security")
                    .primary()
                    .small()
                    .label("set it up")
                    .on_click(move |_, _, cx| open.update(cx, |s, cx| s.show_settings(Some(SettingsSection::Security), cx)))
                    .into_any_element(),
            ],
        ));
    }
    None
}

/// Whether the strip can be seen. It's part of the room pane, which settings
/// cover, and which a phone only shows with a room open. An incoming request
/// takes the dialog where it can't: one nobody sees is one they answer by
/// starting another.
fn strip_visible(state: &Store) -> bool {
    cfg!(desktop) && state.settings.is_none()
}

/// An incoming request nobody has said yes to.
fn is_unanswered(flow: &crate::verify::Flow) -> bool {
    !flow.request.we_started && flow.request.state == RequestState::Requested && flow.sas.is_none()
}

/// The dimmed layer under a dialog. It swallows clicks, so nothing behind
/// it can be pressed while the dialog is up.
pub fn scrim(palette: &Palette) -> gpui::Div {
    div().occlude().absolute().inset_0().flex().items_center().justify_center().bg(Hsla { a: 0.7, ..palette.app })
}

type OnClick = Box<dyn Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static>;

/// A compact notice: title (with an optional close button), a line of text,
/// and its buttons underneath so a narrow pane doesn't squeeze the text.
#[cfg(desktop)]
fn strip(palette: &Palette, on_close: Option<OnClick>, title: &str, text: String, buttons: Vec<AnyElement>) -> AnyElement {
    v_flex()
        .mx_3()
        .mt_2()
        .gap_1()
        .px_3()
        .py_2()
        .rounded(zpx(12.))
        .bg(palette.raised)
        .border_1()
        .border_color(Hsla { a: 0.35, ..palette.accent })
        .child(
            h_flex()
                .gap_2()
                .child(div().flex_1().min_w_0().text_sm().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(title.to_owned())))
                .when_some(on_close, |row, on_close| {
                    row.child(Button::new("banner-close").ghost().xsmall().icon(IconName::Close).tooltip("dismiss").on_click(on_close))
                }),
        )
        .child(div().text_xs().text_color(palette.text_secondary).child(text))
        .child(h_flex().mt_1().gap_2().flex_wrap().children(buttons))
        .into_any_element()
}

/// A phone's notice: part of the screen rather than a card over it, the
/// width of the screen under the room's header, as iOS's own "finish setting
/// up" notices are, with a close button a finger can hit.
#[cfg(not(desktop))]
fn strip(palette: &Palette, on_close: Option<OnClick>, title: &str, text: String, buttons: Vec<AnyElement>) -> AnyElement {
    use gpui::StatefulInteractiveElement;
    h_flex()
        .flex_none()
        .items_start()
        .gap(zpx(12.))
        .pl(zpx(16.))
        .pr(zpx(if on_close.is_some() { 6. } else { 16. }))
        .py(zpx(12.))
        .bg(palette.raised)
        .border_b_1()
        .border_color(palette.border_subtle)
        .child(crate::views::voice::icon("icons/shield-alert.svg").mt(zpx(2.)).size(zpx(20.)).flex_none().text_color(palette.accent))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(zpx(2.))
                .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(title.to_owned())))
                .child(div().text_xs().line_height(gpui::relative(1.4)).text_color(palette.text_secondary).child(text))
                .child(h_flex().mt(zpx(8.)).gap_2().flex_wrap().children(buttons)),
        )
        .when_some(on_close, |row, on_close| {
            row.child(
                div()
                    .id("banner-close")
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(zpx(36.))
                    .mt(zpx(-8.))
                    .rounded_full()
                    .cursor_pointer()
                    .text_color(palette.text_tertiary)
                    .active(|d| d.bg(palette.border_subtle))
                    .child(gpui_component::Icon::new(IconName::Close).size(zpx(16.)))
                    .on_click(on_close),
            )
        })
        .into_any_element()
}

fn outcome(palette: &Palette, colour: Hsla, title: &str, body: String) -> AnyElement {
    v_flex()
        .gap_1()
        .child(div().font_weight(FontWeight::SEMIBOLD).text_color(colour).child(SharedString::from(title.to_owned())))
        .child(div().text_sm().text_color(palette.text_secondary).child(body))
        .into_any_element()
}

fn waiting(palette: &Palette, text: &str) -> AnyElement {
    div().py_5().text_sm().text_color(palette.text_secondary).child(SharedString::from(text.to_owned())).into_any_element()
}
