//! Hidden RTC diagnostics modal: shows hardware codec availability, active
//! outgoing encoders (codec, backend, HW/SW, resolution, FPS, bitrate),
//! incoming remote decoders, and audio/network telemetry.

use gpui::{AnyElement, App, ClipboardItem, FocusHandle, FontWeight, IntoElement, ParentElement, StatefulInteractiveElement, Styled, Window, div};
use gpui_component::{h_flex, v_flex};

use crate::{
    call::{ActiveCallDebug, CallStatus, RtcDebugSnapshot},
    theme::{MONO_FONT, Palette, corner, space, text},
    views::modal,
};

pub fn render(
    snapshot: &RtcDebugSnapshot,
    focus: &FocusHandle,
    palette: &Palette,
    on_close: impl Fn(&mut Window, &mut App) + Clone + 'static,
) -> AnyElement {
    let report_text = format_plain_report(snapshot);
    let body = v_flex()
        .gap(space(14.))
        .child(section_hardware(snapshot, palette))
        .child(match &snapshot.active_call {
            Some(call) => section_active_call(call, palette),
            None => card(palette)
                .child(div().text_size(text(13.)).text_color(palette.text_tertiary).child("Not currently in a call. Join a voice/video call to inspect live encoders, decoders, and jitter stats.")),
        })
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .pt(space(2.))
                .child(
                    div()
                        .text_size(text(11.5))
                        .text_color(palette.text_tertiary)
                        .child(if cfg!(target_os = "macos") {
                            "Toggle with ⌘⇧⌥D · updates live every 500 ms"
                        } else {
                            "Toggle with Ctrl+Shift+Alt+D · updates live every 500 ms"
                        }),
                )
                .child(
                    modal::accent_button("rtc-debug-copy", "Copy report", true, true, palette).on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(report_text.clone()));
                    }),
                ),
        )
        .into_any_element();

    modal::modal("rtc-debug-modal", "RTC Debug".into(), 620., focus, palette, on_close, body)
}

fn card(palette: &Palette) -> gpui::Div {
    v_flex()
        .gap(space(6.))
        .p(space(12.))
        .rounded(corner(14.))
        .bg(palette.inset)
        .border_1()
        .border_color(palette.border_subtle)
}

fn kv_row(label: &str, value: impl Into<gpui::SharedString>, palette: &Palette) -> gpui::Div {
    h_flex()
        .justify_between()
        .items_center()
        .gap(space(12.))
        .child(div().text_size(text(12.5)).text_color(palette.text_secondary).child(label.to_owned()))
        .child(
            div()
                .font_family(MONO_FONT)
                .text_size(text(12.))
                .text_color(palette.text)
                .child(value.into()),
        )
}

fn badge(words: &str, highlight: bool, palette: &Palette) -> gpui::Div {
    let d = div()
        .px(space(7.))
        .py(space(2.))
        .rounded_full()
        .font_family(MONO_FONT)
        .font_weight(FontWeight::BOLD)
        .text_size(text(10.5))
        .child(words.to_owned());
    if highlight {
        d.bg(palette.accent).text_color(palette.text_on_accent)
    } else {
        d.bg(palette.raised).border_1().border_color(palette.border).text_color(palette.text_secondary)
    }
}

fn section_hardware(snapshot: &RtcDebugSnapshot, palette: &Palette) -> gpui::Div {
    let hw_status = if snapshot.vp8_forced {
        "Disabled (HORO_FORCE_VP8=1)"
    } else if snapshot.hw_h264_available {
        "Available"
    } else {
        "Unavailable (software VP8 fallback)"
    };
    v_flex()
        .child(modal::label(palette, "PLATFORM & HARDWARE CODECS"))
        .child(
            card(palette)
                .child(kv_row("Native backend", snapshot.platform_backend, palette))
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .child(div().text_size(text(12.5)).text_color(palette.text_secondary).child("Hardware H.264"))
                        .child(badge(hw_status, snapshot.hw_h264_available && !snapshot.vp8_forced, palette)),
                )
                .child(kv_row("Preferred outgoing codec", snapshot.preferred_codec.as_str(), palette)),
        )
}

fn section_active_call(call: &ActiveCallDebug, palette: &Palette) -> gpui::Div {
    let status_str = match &call.status {
        CallStatus::Connecting => "Connecting".to_owned(),
        CallStatus::Connected => "Connected".to_owned(),
        CallStatus::Reconnecting => "Reconnecting".to_owned(),
        CallStatus::Failed(e) => format!("Failed ({e})"),
    };
    let loss_pct = if call.packets_received + call.packets_lost > 0 {
        (call.packets_lost as f64 / (call.packets_received + call.packets_lost) as f64) * 100.0
    } else {
        0.0
    };
    let aec_str = if !call.echo_cancelling {
        "Off".to_owned()
    } else if let Some(ms) = call.echo_delay_ms {
        format!("On (AEC3 · {ms} ms delay)")
    } else {
        "On (AEC3)".to_owned()
    };

    v_flex()
        .gap(space(14.))
        .child(
            v_flex()
                .child(modal::label(palette, "CALL SESSION"))
                .child(
                    card(palette)
                        .child(kv_row("Room", call.room_name.clone(), palette))
                        .child(kv_row("Status", status_str, palette))
                        .child(kv_row("Participants", format!("{} remote", call.participants), palette))
                        .child(kv_row("Identity", if call.identity.is_empty() { "—".to_owned() } else { call.identity.clone() }, palette)),
                ),
        )
        .child(section_encoders(call, palette))
        .child(section_decoders(call, palette))
        .child(
            v_flex()
                .child(modal::label(palette, "AUDIO & NETWORK"))
                .child(
                    card(palette)
                        .child(kv_row("Audio codec", format!("Opus · {} kbps", call.audio_bitrate_kbps), palette))
                        .child(kv_row("Remote audio tracks", call.audio_tracks.to_string(), palette))
                        .child(kv_row("Jitter buffer", format!("{} ms", call.jitter_ms), palette))
                        .child(kv_row(
                            "Packets rx / lost",
                            format!("{} / {} ({loss_pct:.2}%)", call.packets_received, call.packets_lost),
                            palette,
                        ))
                        .child(kv_row("Echo cancellation", aec_str, palette)),
                ),
        )
}

fn section_encoders(call: &ActiveCallDebug, palette: &Palette) -> gpui::Div {
    let mut box_el = card(palette);
    let mut any = false;
    for (name, feed_opt) in [("Camera", &call.camera_feed), ("Screen share", &call.screen_feed)] {
        let Some(feed) = feed_opt else { continue };
        any = true;
        let state = if feed.active { "Active" } else { "Off" };
        box_el = box_el.child(
            h_flex()
                .justify_between()
                .items_center()
                .child(
                    div()
                        .text_size(text(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text)
                        .child(format!("{name} ({state})")),
                )
                .child(
                    div()
                        .font_family(MONO_FONT)
                        .text_size(text(11.5))
                        .text_color(palette.text_secondary)
                        .child(format!(
                            "negotiated {} · target {} kbps · ≤{} fps · upload ~{}",
                            feed.negotiated_codec,
                            feed.profile.target_bitrate_kbps,
                            feed.profile.max_fps,
                            feed.upload_kbps.map_or("unknown".to_owned(), |kbps| format!("{kbps} kbps"))
                        )),
                ),
        );
        if feed.layers.is_empty() {
            box_el = box_el.child(
                div()
                    .pl(space(10.))
                    .text_size(text(11.5))
                    .text_color(palette.text_tertiary)
                    .child(if feed.active { "Waiting for first captured frame…" } else { "No encoder initialized" }),
            );
        } else {
            for layer in &feed.layers {
                let tag = layer.rid.unwrap_or("main");
                box_el = box_el.child(
                    h_flex()
                        .pl(space(10.))
                        .justify_between()
                        .items_center()
                        .gap(space(8.))
                        .child(
                            h_flex()
                                .gap(space(6.))
                                .items_center()
                                .child(badge(if layer.hardware { "HW" } else { "SW" }, layer.hardware, palette))
                                .child(
                                    div()
                                        .font_family(MONO_FONT)
                                        .text_size(text(11.5))
                                        .text_color(palette.text)
                                        .child(format!("[{tag}] {} · {}", layer.codec, layer.backend)),
                                ),
                        )
                        .child(
                            div()
                                .font_family(MONO_FONT)
                                .text_size(text(11.5))
                                .text_color(palette.text_secondary)
                                .child(format!(
                                    "{}×{} · {:.1} fps · {}/{} kbps · {} kf",
                                    layer.width,
                                    layer.height,
                                    layer.fps,
                                    layer.actual_bitrate_kbps,
                                    layer.target_bitrate_kbps,
                                    layer.keyframes
                                )),
                        ),
                );
            }
        }
    }
    if !any {
        box_el = box_el.child(div().text_size(text(12.)).text_color(palette.text_tertiary).child("No outgoing video feeds"));
    }
    v_flex().child(modal::label(palette, "OUTGOING VIDEO ENCODERS")).child(box_el)
}

fn section_decoders(call: &ActiveCallDebug, palette: &Palette) -> gpui::Div {
    let mut box_el = card(palette);
    if call.decoders.is_empty() {
        box_el = box_el.child(div().text_size(text(12.)).text_color(palette.text_tertiary).child("No active remote video streams"));
    } else {
        for dec in &call.decoders {
            box_el = box_el.child(
                v_flex()
                    .gap(space(2.))
                    .child(
                        div()
                            .text_size(text(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text)
                            .truncate()
                            .child(dec.identity.clone()),
                    )
                    .child(
                        h_flex()
                            .pl(space(10.))
                            .justify_between()
                            .items_center()
                            .gap(space(8.))
                            .child(
                                h_flex()
                                    .gap(space(6.))
                                    .items_center()
                                    .child(badge(if dec.hardware { "HW" } else { "SW" }, dec.hardware, palette))
                                    .child(
                                        div()
                                            .font_family(MONO_FONT)
                                            .text_size(text(11.5))
                                            .text_color(palette.text)
                                            .child(format!("{} · {}", dec.codec, dec.backend)),
                                    ),
                            )
                            .child(
                                div()
                                    .font_family(MONO_FONT)
                                    .text_size(text(11.5))
                                    .text_color(palette.text_secondary)
                                    .child(format!(
                                        "{}×{} · {:.1} fps · {} frames ({} err)",
                                        dec.width, dec.height, dec.fps, dec.frames_decoded, dec.decode_errors
                                    )),
                            ),
                    ),
            );
        }
    }
    v_flex().child(modal::label(palette, "INCOMING VIDEO DECODERS")).child(box_el)
}

fn format_plain_report(s: &RtcDebugSnapshot) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Platform backend: {}\nHW H.264 available: {} (HORO_FORCE_VP8={})\nPreferred codec: {}\n",
        s.platform_backend, s.hw_h264_available, s.vp8_forced, s.preferred_codec
    ));
    if let Some(call) = &s.active_call {
        out.push_str(&format!(
            "\nCall: {} ({:?}, {} remote participants)\nAudio: Opus {} kbps, {} tracks, jitter {} ms, rx {} / lost {}, AEC={}\n",
            call.room_name,
            call.status,
            call.participants,
            call.audio_bitrate_kbps,
            call.audio_tracks,
            call.jitter_ms,
            call.packets_received,
            call.packets_lost,
            call.echo_cancelling
        ));
        for (name, feed) in [("Camera", &call.camera_feed), ("Screen", &call.screen_feed)] {
            if let Some(f) = feed {
                out.push_str(&format!("\nOutgoing {name} (active={}, negotiated={}):\n", f.active, f.negotiated_codec));
                for l in &f.layers {
                    out.push_str(&format!(
                        "  [{}] {} ({}, {}) {}x{} {:.1}fps {}/{}kbps frames={} kf={}\n",
                        l.rid.unwrap_or("main"),
                        l.codec,
                        l.backend,
                        if l.hardware { "HW" } else { "SW" },
                        l.width,
                        l.height,
                        l.fps,
                        l.actual_bitrate_kbps,
                        l.target_bitrate_kbps,
                        l.frames_encoded,
                        l.keyframes
                    ));
                }
            }
        }
        if !call.decoders.is_empty() {
            out.push_str("\nIncoming decoders:\n");
            for d in &call.decoders {
                out.push_str(&format!(
                    "  {} -> {} ({}, {}) {}x{} {:.1}fps frames={} err={}\n",
                    d.identity,
                    d.codec,
                    d.backend,
                    if d.hardware { "HW" } else { "SW" },
                    d.width,
                    d.height,
                    d.fps,
                    d.frames_decoded,
                    d.decode_errors
                ));
            }
        }
    }
    out
}
