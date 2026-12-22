//! What a message shows: formatted text as styled runs, and attachments
//! (pictures inline, sized from their metadata before they load so the
//! timeline doesn't jump; video, audio and files as cards that open or save
//! them).

use std::{path::PathBuf, rc::Rc, time::Duration};

use gpui::AppContext as _;

use gpui::{
    Animation, AnimationExt, AnyElement, App, ElementId, Entity, FontStyle, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, StrikethroughStyle, StyledImage, Styled, StyledText, TextRun, UnderlineStyle, Window, div, font, img, prelude::FluentBuilder, relative,
};
#[cfg(desktop)]
use gpui::InteractiveText;
use gpui_component::{h_flex, v_flex};
use horo_core::{dto::MediaInfoDto, matrix::media as core_media};

use crate::theme::zpx;
use crate::{
    backend::Backend,
    media::{Media, fit},
    rich::{Block, Inline, Marks},
    store::Store,
    theme::Palette,
};

/// The largest a picture is drawn in the timeline.
const PICTURE_MAX: (f32, f32) = (400., 320.);
const STICKER_MAX: (f32, f32) = (176., 176.);

/// Interaction hooks for formatted text: clicking a `@mention` opens their
/// profile card, and clicking a spoiler reveals it.
#[derive(Clone)]
pub struct RichContext {
    pub store: Entity<Store>,
    pub spoilers_revealed: bool,
    pub on_reveal_spoiler: Rc<dyn Fn(&mut App)>,
}

/// Formatted text, block by block.
pub fn rich(id: &str, blocks: &[Block], colour: Hsla, rich_ctx: &RichContext, palette: &Palette, cx: &mut App) -> AnyElement {
    // A message that's only emotes draws them big, as one emoji alone is.
    let jumbo = !blocks.is_empty() && blocks.iter().all(|b| matches!(b, Block::Paragraph(i) if i.only_images()));
    let size = if jumbo { EMOTE_JUMBO } else { EMOTE };
    rich_sized(id, blocks, colour, size, rich_ctx, palette, cx)
}

/// Plain text with bare URLs turned into clickable links.
pub fn linked_plain(id: &str, body: &str, colour: Hsla, rich_ctx: &RichContext, palette: &Palette) -> AnyElement {
    let inline = crate::rich::linkify(body);
    words(id, &inline, colour, rich_ctx, palette)
}

fn rich_sized(id: &str, blocks: &[Block], colour: Hsla, emote: f32, rich_ctx: &RichContext, palette: &Palette, cx: &mut App) -> AnyElement {
    let mut column = v_flex().w_full().gap_1();
    for (i, b) in blocks.iter().enumerate() {
        column = column.child(block(&format!("{id}/{i}"), b, colour, emote, rich_ctx, palette, cx));
    }
    column.into_any_element()
}

/// Emotes inline: 1.45 times the text, as the WebView build draws them.
const EMOTE: f32 = 21.;
const EMOTE_JUMBO: f32 = 48.;

fn block(id: &str, block: &Block, colour: Hsla, emote: f32, rich_ctx: &RichContext, palette: &Palette, cx: &mut App) -> AnyElement {
    match block {
        Block::Paragraph(inline) => text(id, inline, colour, emote, rich_ctx, palette, cx),
        Block::Heading(level, inline) => {
            let size = match level {
                1 => 22.,
                2 => 19.,
                3 => 17.,
                _ => 15.,
            };
            div().pt_1().text_size(zpx(size)).child(text(id, inline, colour, emote, rich_ctx, palette, cx)).into_any_element()
        }
        Block::Quote(inner) => div()
            .pl_3()
            .border_l_2()
            .border_color(palette.border_strong)
            .child(rich_sized(id, inner, palette.text_secondary, emote, rich_ctx, palette, cx))
            .into_any_element(),
        Block::Code(code) => {
            let copy_code = code.clone();
            div()
                .relative()
                .w_full()
                .p_2()
                .pr(zpx(56.))
                .rounded(palette.radius_md)
                .bg(palette.inset)
                .font_family(palette.mono_font.clone())
                .text_sm()
                .text_color(colour)
                .child(plain(format!("select/{id}"), code.clone(), palette))
                .child(
                    div()
                        .id(SharedString::from(format!("copy-code-{id}")))
                        .absolute()
                        .top(zpx(6.))
                        .right(zpx(6.))
                        .px(zpx(7.))
                        .py(zpx(2.))
                        .rounded(zpx(6.))
                        .bg(palette.card)
                        .border_1()
                        .border_color(palette.border)
                        .font_family(palette.body_font.clone())
                        .text_xs()
                        .text_color(palette.text_secondary)
                        .opacity(0.75)
                        .cursor_pointer()
                        .hover(|d| d.opacity(1.0).bg(palette.raised).text_color(palette.text))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_code.clone()));
                        })
                        .child("copy"),
                )
                .into_any_element()
        }
        Block::List { ordered, start, items } => {
            let mut list = v_flex().gap(zpx(2.));
            for (n, item) in items.iter().enumerate() {
                let marker = if *ordered { format!("{}.", start + n as u64) } else { "•".into() };
                list = list.child(
                    h_flex()
                        .items_start()
                        .gap_2()
                        .child(div().flex_none().min_w(zpx(14.)).text_color(palette.text_tertiary).child(marker))
                        .child(div().flex_1().min_w_0().child(rich_sized(&format!("{id}/{n}"), item, colour, emote, rich_ctx, palette, cx))),
                );
            }
            list.into_any_element()
        }
        Block::Rule => div().w_full().my_1().h(zpx(1.)).bg(palette.border).into_any_element(),
    }
}

/// One paragraph. With pictures in it, a wrapping row of words and
/// pictures (gpui's text can't hold an image), each word keeping its style
/// and link.
fn text(id: &str, inline: &Inline, colour: Hsla, emote: f32, rich_ctx: &RichContext, palette: &Palette, cx: &mut App) -> AnyElement {
    if inline.images.is_empty() {
        return words(id, inline, colour, rich_ctx, palette);
    }
    let mut row = h_flex().w_full().flex_wrap().items_center();
    let mut from = 0;
    let mut piece = 0;
    let add_words = |row: gpui::Div, range: std::ops::Range<usize>, piece: &mut usize| -> gpui::Div {
        let mut row = row;
        for token in tokens(&inline.text[range.clone()]) {
            let start = range.start + token.start;
            let slice = inline.slice(start..range.start + token.end);
            row = row.child(div().flex_none().child(words(&format!("{id}/w{piece}"), &slice, colour, rich_ctx, palette)));
            *piece += 1;
        }
        row
    };
    for image in &inline.images {
        row = add_words(row, from..image.at, &mut piece);
        from = image.at;
        row = row.child(match Media::image(&image.mxc, Some((64, 64)), cx) {
            Some(picture) => img(picture).flex_none().size(zpx(emote)).mx(zpx(1.)).object_fit(gpui::ObjectFit::Contain).into_any_element(),
            // Its shortcode while it loads, or if it can't be fetched.
            None => div().flex_none().text_color(palette.text_tertiary).child(image.alt.clone()).into_any_element(),
        });
    }
    row = add_words(row, from..inline.text.len(), &mut piece);
    row.into_any_element()
}

/// Each word with the whitespace after it, so a row of them wraps where
/// text would.
fn tokens(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_space = false;
    for (i, c) in text.char_indices() {
        let space = c.is_whitespace();
        if in_space && !space {
            out.push(start..i);
            start = i;
        }
        in_space = space;
    }
    if start < text.len() {
        out.push(start..text.len());
    }
    out
}

enum ClickTarget {
    Url(String),
    Mention(String),
    Spoiler,
}

/// Decorate inline mention spans with a Discord-style `@` prefix (when absent)
/// and thin-space horizontal padding so the highlight pill has breathing room,
/// remapping span and link byte ranges cleanly.
fn decorate_mentions(inline: &Inline) -> Inline {
    if !inline.spans.iter().any(|(_, m)| m.mention) {
        return inline.clone();
    }
    let mut text = String::with_capacity(inline.text.len() + 16);
    let mut spans = Vec::with_capacity(inline.spans.len());
    // Byte-offset mapping from old byte indices to new byte indices.
    let mut map: Vec<(usize, usize)> = vec![(0, 0)];
    let mut at = 0usize;
    for (range, marks) in &inline.spans {
        if range.start > at {
            text.push_str(&inline.text[at..range.start]);
            map.push((range.start, text.len()));
        }
        let new_start = text.len();
        let slice = &inline.text[range.clone()];
        if marks.mention {
            text.push('\u{2009}');
            if !slice.starts_with('@') {
                text.push('@');
            }
            text.push_str(slice);
            text.push('\u{2009}');
        } else {
            text.push_str(slice);
        }
        let new_end = text.len();
        spans.push((new_start..new_end, *marks));
        map.push((range.end, new_end));
        at = range.end;
    }
    if at < inline.text.len() {
        text.push_str(&inline.text[at..]);
        map.push((inline.text.len(), text.len()));
    }
    let remap = |old: usize, is_start: bool| -> usize {
        if is_start {
            map.iter().find(|&&(o, _)| o == old).map(|&(_, n)| n).unwrap_or_else(|| {
                let &(o0, n0) = map.iter().rev().find(|&&(o, _)| o <= old).unwrap_or(&(0, 0));
                (n0 + old.saturating_sub(o0)).min(text.len())
            })
        } else {
            map.iter().rev().find(|&&(o, _)| o == old).map(|&(_, n)| n).unwrap_or_else(|| {
                let &(o0, n0) = map.iter().rev().find(|&&(o, _)| o <= old).unwrap_or(&(0, 0));
                (n0 + old.saturating_sub(o0)).min(text.len())
            })
        }
    };
    let links = inline
        .links
        .iter()
        .map(|(r, href)| (remap(r.start, true)..remap(r.end, false), href.clone()))
        .collect();
    Inline { text, spans, links, images: inline.images.clone() }
}

/// `inner` made selectable, but not on a phone: there a long press would
/// select a word rather than open the message's menu, which copies it all.
fn selectable(id: ElementId, text: impl Into<SharedString>, layout: gpui::TextLayout, inner: impl IntoElement, colour: gpui::Hsla) -> AnyElement {
    if cfg!(desktop) { super::selectable::selectable(id, text, layout, inner, colour).into_any_element() } else { inner.into_any_element() }
}

/// Styled runs, selectable, with links, mentions and spoilers clickable.
fn words(id: &str, inline: &Inline, colour: Hsla, rich_ctx: &RichContext, palette: &Palette) -> AnyElement {
    let decorated = decorate_mentions(inline);
    let inline = &decorated;
    let runs = runs(inline, colour, rich_ctx.spoilers_revealed, palette);
    let styled = StyledText::new(inline.text.clone()).with_runs(runs);
    let layout = styled.layout().clone();
    let select = |inner: AnyElement| {
        selectable(ElementId::Name(SharedString::from(format!("select/{id}"))), inline.text.clone(), layout.clone(), inner, selection(palette))
    };

    let mut ranges = Vec::new();
    let mut targets = Vec::new();
    // Unrevealed spoilers take precedence over links inside them so clicking a
    // hidden spoiler reveals it rather than opening an unseen URL.
    if !rich_ctx.spoilers_revealed {
        for (range, marks) in &inline.spans {
            if marks.spoiler {
                ranges.push(range.clone());
                targets.push(ClickTarget::Spoiler);
            }
        }
    }
    for (range, href) in &inline.links {
        if let Some(user_id) = crate::rich::mentioned_user_id(href) {
            ranges.push(range.clone());
            targets.push(ClickTarget::Mention(user_id));
        } else if href.starts_with("https://")
            || href.starts_with("http://")
            || href.starts_with("mailto:")
            || href.starts_with("horo://")
            || href.starts_with("matrix:")
        {
            ranges.push(range.clone());
            targets.push(ClickTarget::Url(href.clone()));
        }
    }
    if ranges.is_empty() {
        return div().child(select(styled.into_any_element())).into_any_element();
    }
    let store = rich_ctx.store.clone();
    let on_reveal = rich_ctx.on_reveal_spoiler.clone();
    let open = move |ix: usize, window: &mut Window, cx: &mut App| {
        match targets.get(ix) {
            Some(ClickTarget::Url(href)) => {
                if horo_core::matrix::rooms::parse_join_target(href).is_some() {
                    let link = href.clone();
                    store.update(cx, |s, cx| s.handle_deep_link(link, cx));
                } else {
                    cx.open_url(href);
                }
            }
            Some(ClickTarget::Mention(user_id)) => {
                let at = window.mouse_position();
                let user_id = user_id.clone();
                store.update(cx, |s, cx| s.open_profile(user_id, at, None, cx));
            }
            Some(ClickTarget::Spoiler) => on_reveal(cx),
            None => {}
        }
    };
    let id = ElementId::Name(SharedString::from(id.to_owned()));
    #[cfg(desktop)]
    let linked = InteractiveText::new(id, styled).on_click(ranges, open);
    // InteractiveText hears a release only once it's been drawn since the
    // press, and gpui sends a tap's two together: it would miss every other tap.
    #[cfg(not(desktop))]
    let linked = {
        let layout = layout.clone();
        div().id(id).child(styled).on_click(move |event, window, cx| {
            let Ok(at) = layout.index_for_position(event.position()) else { return };
            if let Some(ix) = ranges.iter().position(|range| range.contains(&at)) {
                open(ix, window, cx);
            }
        })
    };
    div().child(select(linked.into_any_element())).into_any_element()
}

/// Selected text's background.
pub fn selection(palette: &Palette) -> Hsla {
    Hsla { a: 0.3, ..palette.accent }
}

/// Plain text, selectable.
pub fn plain(id: impl Into<SharedString>, text: impl Into<SharedString>, palette: &Palette) -> AnyElement {
    let text: SharedString = text.into();
    let styled = StyledText::new(text.clone());
    let layout = styled.layout().clone();
    selectable(ElementId::Name(id.into()), text, layout, styled, selection(palette)).into_any_element()
}

/// Runs covering all of `inline.text`, one per change of style.
fn runs(inline: &Inline, colour: Hsla, spoilers_revealed: bool, palette: &Palette) -> Vec<TextRun> {
    let plain = |len: usize, marks: Marks| {
        let mut f = font(if marks.code { palette.mono_font.clone() } else { palette.body_font.clone() });
        if marks.bold || marks.mention {
            f.weight = FontWeight::SEMIBOLD;
        }
        if marks.italic {
            f.style = FontStyle::Italic;
        }
        let ink = if marks.mention {
            palette.text
        } else if marks.link {
            palette.accent
        } else {
            colour
        };
        TextRun {
            len,
            font: f,
            // An unrevealed spoiler is a bar of its own colour; clicking reveals it.
            color: ink,
            background_color: if marks.spoiler {
                Some(if spoilers_revealed { Hsla { a: 0.14, ..palette.text_tertiary } } else { ink })
            } else if marks.code || marks.timestamp {
                Some(palette.inset)
            } else if marks.mention {
                Some(Hsla { a: 0.24, ..palette.accent })
            } else {
                None
            },
            underline: (marks.underline || marks.link).then(|| UnderlineStyle { thickness: zpx(1.), color: Some(ink), wavy: false }),
            strikethrough: marks.strike.then(|| StrikethroughStyle { thickness: zpx(1.), color: Some(ink) }),
        }
    };
    let mut out = Vec::new();
    let mut at = 0;
    for (range, marks) in &inline.spans {
        if range.start > at {
            out.push(plain(range.start - at, Marks::default()));
        }
        out.push(plain(range.end - range.start, *marks));
        at = range.end;
    }
    if inline.text.len() > at {
        out.push(plain(inline.text.len() - at, Marks::default()));
    }
    out
}

/// `frame` at `w`×`h`, or smaller at the same shape where there's less room
/// than that: a phone's screen, a narrow thread. The row around it is what
/// makes the message as tall as the frame came out; in a column on its own,
/// the message keeps the height the frame would have had.
pub fn fitted(w: f32, h: f32, frame: impl Styled + IntoElement) -> gpui::Div {
    div().flex().w_full().child(frame.w(zpx(w)).max_w_full().aspect_ratio(w / h))
}

/// A picture attachment (or sticker): the thumbnail at its own shape, the
/// full picture in the lightbox when clicked. Transparent cut-outs render
/// frameless, the way stickers do.
pub fn picture(
    id: &str,
    media: &MediaInfoDto,
    sticker: bool,
    palette: &Palette,
    cx: &mut App,
    on_open: impl Fn(&mut App) + 'static,
) -> AnyElement {
    let max = if sticker { STICKER_MAX } else { PICTURE_MAX };
    let (w, h) = fit(media.width, media.height, max, 48.);
    let fetch_original = media
        .mimetype
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case("image/gif") || m.eq_ignore_ascii_case("image/svg+xml"));
    let source = if fetch_original {
        media.mxc.clone().or_else(|| media.thumbnail_mxc.clone())
    } else {
        media.thumbnail_mxc.clone().or_else(|| media.mxc.clone())
    };
    // Twice the drawn size, for Retina screens — except GIFs (thumbnails
    // flatten animation) and SVGs (homeservers often don't thumbnail SVG).
    let size = if fetch_original { None } else { Some(((w * 2.) as u32, (h * 2.) as u32)) };
    let (image, cutout) = source
        .as_deref()
        .and_then(|mxc| Media::image_with_cutout(mxc, size, cx))
        .map(|(img, c)| (Some(img), c))
        .unwrap_or((None, false));
    // An event without its size (plenty of clients leave it out) is drawn
    // at a placeholder shape while loading, then at the picture's own shape,
    // read from its header, so the frame hugs it instead of letterboxing it.
    let (w, h) = match (&image, media.width.zip(media.height)) {
        (Some(image), None) => imagesize::blob_size(image.bytes())
            .ok()
            .map(|s| fit(Some(s.width as u64), Some(s.height as u64), max, 48.))
            .unwrap_or((w, h)),
        _ => (w, h),
    };
    let frameless = sticker || cutout;
    let frame = div()
        .id(ElementId::Name(SharedString::from(format!("{id}/picture"))))
        .when(!frameless, |d| d.rounded(zpx(10.)).overflow_hidden())
        // The placeholder only while it loads: once in, the picture fills
        // the frame exactly, as Discord draws it.
        .when(image.is_none() && !frameless, |d| d.bg(palette.inset))
        .cursor_pointer();
    let frame = match image {
        // Rounded itself: gpui clips children to a rectangle, whatever the
        // frame's corners.
        Some(image) => frame.child(
            img(image)
                .id(ElementId::Name(SharedString::from(format!("{id}/img"))))
                .size_full()
                .aspect_ratio(w / h)
                .when(!frameless, |i| i.rounded(zpx(10.)))
                .object_fit(gpui::ObjectFit::Contain),
        ),
        None => frame.flex().items_center().justify_center().child(div().text_xs().text_color(palette.text_tertiary).child("loading…")),
    };
    fitted(w, h, frame.on_click(move |_, _, cx| on_open(cx))).into_any_element()
}

/// A remote `https://` GIF (e.g. from KLIPY's CDN), fetched directly from the
/// CDN without uploading or proxying through the Matrix homeserver.
pub fn remote_gif(id: &str, url: &str, palette: &Palette, cx: &mut App) -> AnyElement {
    let image = Media::remote_image(url, cx);
    let (w, h) = image
        .as_ref()
        .and_then(|img| imagesize::blob_size(img.bytes()).ok())
        .map(|s| fit(Some(s.width as u64), Some(s.height as u64), PICTURE_MAX, 48.))
        .unwrap_or_else(|| fit(None, None, PICTURE_MAX, 48.));
    let open_url = url.to_owned();
    let frame = div()
        .id(ElementId::Name(SharedString::from(format!("{id}/remote-gif"))))
        .rounded(zpx(10.))
        .overflow_hidden()
        .when(image.is_none(), |d| d.bg(palette.inset))
        .cursor_pointer();
    let frame = match image {
        Some(image) => frame.child(
            img(image)
                .id(ElementId::Name(SharedString::from(format!("{id}/remote-gif-img"))))
                .size_full()
                .aspect_ratio(w / h)
                .rounded(zpx(10.))
                .object_fit(gpui::ObjectFit::Contain),
        ),
        None => frame.flex().items_center().justify_center().child(div().text_xs().text_color(palette.text_tertiary).child("loading…")),
    };
    fitted(w, h, frame.on_click(move |_, _, cx| cx.open_url(&open_url))).into_any_element()
}

/// Stands in for a remote GIF until the reader asks for it: fetching one shows
/// their address to its host, so this names the host and fetches nothing.
pub fn unloaded_gif(id: &str, url: &str, palette: &Palette) -> gpui::Stateful<gpui::Div> {
    let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default();
    v_flex()
        .id(ElementId::Name(SharedString::from(format!("{id}/unloaded-gif"))))
        .w(zpx(280.))
        .max_w_full()
        .gap_1()
        .px_3()
        .py_2()
        .rounded(zpx(10.))
        .bg(palette.card)
        .border_1()
        .border_color(palette.border_subtle)
        .cursor_pointer()
        .hover(|d| d.border_color(palette.border_strong))
        .child(div().text_sm().text_color(palette.accent).child("click to load GIF"))
        .child(div().w_full().truncate().text_xs().text_color(palette.text_tertiary).child(format!("from {host}")))
}

/// What a card's click does.
#[derive(Clone)]
pub enum Open {
    /// Open it in another app, with "save" beside it; the store says so when
    /// it can't be fetched, and how saving went.
    Elsewhere(Entity<Store>),
    /// Ask where, then save it; the store says so when it can't be.
    Save(Entity<Store>),
}

/// Video, audio or a file: a card with its name and size. Video shows its
/// poster frame when it has one.
pub fn card(id: &str, glyph: &str, body: &str, media: &MediaInfoDto, open: Open, palette: &Palette, cx: &mut App) -> AnyElement {
    let poster = media
        .thumbnail_mxc
        .as_deref()
        .and_then(|mxc| {
            let (w, h) = fit(media.width, media.height, (320., 180.), 48.);
            Media::image(mxc, Some(((w * 2.) as u32, (h * 2.) as u32)), cx).map(|image| (image, w, h))
        });
    let details = [media.duration_ms.map(duration), media.size.map(bytes)].into_iter().flatten().collect::<Vec<_>>().join(" · ");
    let (Open::Elsewhere(store) | Open::Save(store)) = &open;
    let on_its_way = media.mxc.as_ref().is_some_and(|mxc| store.read(cx).fetching.contains(mxc));
    let action = match open {
        _ if on_its_way => "downloading…",
        Open::Elsewhere(_) => "open",
        Open::Save(_) => "save",
    };
    let (mxc, name, mime) = (media.mxc.clone(), body.to_owned(), media.mimetype.clone());
    let also_save = match &open {
        Open::Elsewhere(store) => mxc.clone().map(|mxc| {
            let (name, store) = (name.clone(), store.clone());
            div()
                .id(ElementId::Name(SharedString::from(format!("{id}/save"))))
                .flex_none()
                // Room for a finger, without making the card any taller.
                .p(zpx(12.))
                .m(zpx(-12.))
                .text_xs()
                .text_color(palette.accent)
                .child("save")
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    save_media(mxc.clone(), name.clone(), Some(store.clone()), cx);
                })
        }),
        Open::Save(_) => None,
    };
    v_flex()
        .id(ElementId::Name(SharedString::from(format!("{id}/card"))))
        .max_w(zpx(360.))
        .rounded(zpx(12.))
        .overflow_hidden()
        .bg(palette.raised)
        .border_1()
        .border_color(palette.border_subtle)
        .cursor_pointer()
        .hover(|d| d.border_color(palette.border_strong))
        .children(poster.map(|(image, w, h)| {
            // The card's top corners, inside its border.
            let frame = div().relative().child(img(image).size_full().aspect_ratio(w / h).rounded_t(zpx(11.)).object_fit(gpui::ObjectFit::Cover)).child(
                div().absolute().inset_0().flex().items_center().justify_center().child(
                    div().size(zpx(44.)).rounded_full().bg(Hsla { a: 0.7, ..palette.app }).flex().items_center().justify_center().child("▶"),
                ),
            );
            fitted(w, h, frame)
        }))
        .child(
            h_flex()
                .gap_3()
                .px_3()
                .py_2()
                .child(div().flex_none().text_size(zpx(20.)).child(glyph.to_owned()))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().truncate().text_sm().text_color(palette.text).child(body.to_owned()))
                        .when(!details.is_empty(), |c| c.child(div().text_xs().text_color(palette.text_tertiary).child(details))),
                )
                .children(also_save.filter(|_| !on_its_way))
                .child(div().flex_none().text_xs().text_color(if on_its_way { palette.text_tertiary } else { palette.accent }).child(action)),
        )
        .when(on_its_way, |card| card.relative().child(underway(id, palette)))
        .on_click(move |_, _, cx| {
            let Some(mxc) = mxc.clone() else { return };
            match &open {
                Open::Elsewhere(store) => open_externally(mxc, name.clone(), mime.clone(), store.clone(), cx),
                Open::Save(store) => save_media(mxc, name.clone(), Some(store.clone()), cx),
            }
        })
        .into_any_element()
}

/// A line along a card's or a video's foot while its file is on the way. The
/// SDK doesn't say how much of it has arrived, only that it all has.
pub(crate) fn underway(id: &str, palette: &Palette) -> AnyElement {
    const LIT: f32 = 0.3;
    // Over the card, within its rounded corners: it moves nothing.
    div()
        .absolute()
        .bottom_0()
        .left(zpx(12.))
        .right(zpx(12.))
        .h(zpx(2.))
        .overflow_hidden()
        .child(div().absolute().top_0().h_full().w(relative(LIT)).bg(palette.accent).with_animation(
            ElementId::Name(SharedString::from(format!("{id}/underway"))),
            Animation::new(Duration::from_millis(1200)).repeat(),
            |line, t| line.left(relative(t * (1. + LIT) - LIT)),
        ))
        .into_any_element()
}

/// Fetch it (decrypted, for an encrypted room) into a temporary file, in a
/// directory of its own: another app may still be reading an earlier one with
/// the same name.
pub fn download_temp(mxc: String, name: &str, mime: Option<&str>, cx: &mut App) -> gpui::Task<Result<PathBuf, String>> {
    let dir = std::env::temp_dir().join("horo-media").join(safe_name(&mxc, None));
    let path = dir.join(safe_name(name, mime));
    let backend = Backend::global(cx);
    let task = backend.run({
        let (state, path) = (backend.state.clone(), path.clone());
        async move {
            std::fs::create_dir_all(&dir).map_err(|e| horo_core::Error::Other(e.to_string()))?;
            let core = state.core().await?;
            core_media::save_to(&core.client, &mxc, &path.to_string_lossy()).await
        }
    });
    cx.background_spawn(async move {
        match task.await {
            Ok(Ok(())) => Ok(path),
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(e.to_string()),
        }
    })
}

/// Have a file's card say it's on its way, or that it no longer is. False
/// when it said so already: tapped again meanwhile, it isn't fetched twice.
fn fetching(store: &Entity<Store>, mxc: &str, on: bool, cx: &mut App) -> bool {
    store.update(cx, |s, cx| {
        cx.notify();
        if on { s.fetching.insert(mxc.to_owned()) } else { s.fetching.remove(mxc) }
    })
}

/// Fetch it into a temporary file and hand it to the app the system opens it
/// with.
pub fn open_externally(mxc: String, name: String, mime: Option<String>, store: Entity<Store>, cx: &mut App) {
    if !fetching(&store, &mxc, true, cx) {
        return;
    }
    let download = download_temp(mxc.clone(), &name, mime.as_deref(), cx);
    cx.spawn(async move |cx| {
        let fetched = download.await;
        cx.update(|cx| {
            fetching(&store, &mxc, false, cx);
            match fetched {
                Ok(path) => cx.open_with_system(&path),
                Err(e) => {
                    tracing::warn!("couldn't open {name}: {e}");
                    store.update(cx, |s, cx| s.show_banner(crate::store::Tone::Error, format!("couldn't open {name}: {e}"), cx));
                }
            }
        })
    })
    .detach();
}

/// Fetch it, then ask where to put it. Android's dialog makes a document
/// rather than a path to download to, and names it by what's inside: a
/// sticker's or a room's picture comes without an extension.
#[cfg(target_os = "android")]
pub(crate) fn save_media(mxc: String, name: String, store: Option<Entity<Store>>, cx: &mut App) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join("horo-saving");
    let (file, offered) = (dir.join(id.to_string()), safe_name(&name, None));
    if store.as_ref().is_some_and(|store| !fetching(store, &mxc, true, cx)) {
        return;
    }
    // Dropped once it's here, or won't be.
    let (on_its_way, arrived) = tokio::sync::oneshot::channel::<()>();
    let backend = Backend::global(cx);
    let task = backend.run({
        let (state, mxc) = (backend.state.clone(), mxc.clone());
        async move {
            let media = {
                let _on_its_way = on_its_way;
                core_media::fetch(&state.core().await.map_err(|e| e.to_string())?.client, &mxc, None, None).await.map_err(|e| e.to_string())?
            };
            tokio::fs::create_dir_all(&dir).await.map_err(|e| e.to_string())?;
            let saved = match tokio::fs::write(&file, media.bytes).await {
                Ok(()) => horo_rtc::android::save_file(&file, &offered, &media.mime).await,
                Err(e) => Err(e.to_string()),
            };
            let _ = tokio::fs::remove_file(&file).await;
            saved
        }
    });
    cx.spawn(async move |cx| {
        let _ = arrived.await;
        if let Some(store) = &store {
            cx.update(|cx| fetching(store, &mxc, false, cx));
        }
        let (tone, message) = match task.await.map_err(|e| e.to_string()).flatten() {
            Ok(true) => (crate::store::Tone::Info, format!("saved {name}")),
            Ok(false) => return,
            Err(e) => {
                tracing::warn!("couldn't save {name}: {e}");
                (crate::store::Tone::Error, format!("couldn't save {name}: {e}"))
            }
        };
        if let Some(store) = store {
            cx.update(|cx| store.update(cx, |s, cx| s.show_banner(tone, message, cx)));
        }
    })
    .detach();
}

/// Fetch it, then offer it in iOS's share sheet, which saves a picture to
/// Photos and anything to Files. The sheet goes by the file's name, so it
/// gets an extension by what's inside, as Android's does.
#[cfg(target_os = "ios")]
pub(crate) fn save_media(mxc: String, name: String, store: Option<Entity<Store>>, cx: &mut App) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join("horo-saving").join(id.to_string());
    if store.as_ref().is_some_and(|store| !fetching(store, &mxc, true, cx)) {
        return;
    }
    let backend = Backend::global(cx);
    let task = backend.run({
        let (state, mxc, name, dir) = (backend.state.clone(), mxc.clone(), name.clone(), dir.clone());
        async move {
            let media = core_media::fetch(&state.core().await.map_err(|e| e.to_string())?.client, &mxc, None, None).await.map_err(|e| e.to_string())?;
            let file = dir.join(safe_name(&name, Some(&media.mime)));
            tokio::fs::create_dir_all(&dir).await.map_err(|e| e.to_string())?;
            tokio::fs::write(&file, media.bytes).await.map_err(|e| e.to_string())?;
            Ok::<_, String>(file)
        }
    });
    cx.spawn(async move |cx| {
        let fetched = task.await.map_err(|e| e.to_string()).flatten();
        if let Some(store) = &store {
            cx.update(|cx| fetching(store, &mxc, false, cx));
        }
        let saved = match fetched {
            Ok(file) => crate::share::save_file(&file).await,
            Err(e) => Err(e),
        };
        let _ = std::fs::remove_dir_all(&dir);
        let (tone, message) = match saved {
            Ok(true) => (crate::store::Tone::Info, format!("saved {name}")),
            Ok(false) => return,
            Err(e) => {
                tracing::warn!("couldn't save {name}: {e}");
                (crate::store::Tone::Error, format!("couldn't save {name}: {e}"))
            }
        };
        if let Some(store) = store {
            cx.update(|cx| store.update(cx, |s, cx| s.show_banner(tone, message, cx)));
        }
    })
    .detach();
}

/// Ask where to put it, then download it there and show it.
#[cfg(desktop)]
pub(crate) fn save_media(mxc: String, name: String, store: Option<Entity<Store>>, cx: &mut App) {
    let downloads = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Downloads")).unwrap_or_else(std::env::temp_dir);
    let chosen = cx.prompt_for_new_path(&downloads, Some(&safe_name(&name, None)));
    let state = Backend::global(cx).state.clone();
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(path))) = chosen.await else { return };
        let task = cx.update(|cx| {
            Backend::global(cx).run({
                let (state, path, mxc) = (state.clone(), path.clone(), mxc.clone());
                async move { core_media::save_to(&state.core().await?.client, &mxc, &path.to_string_lossy()).await }
            })
        });
        let err = match task.await {
            Ok(Ok(())) => {
                cx.update(|cx| cx.reveal_path(&path));
                None
            }
            Ok(Err(e)) => Some(e.to_string()),
            Err(e) => Some(e.to_string()),
        };
        if let Some(e) = err {
            tracing::warn!("couldn't save {name}: {e}");
            if let Some(store) = store {
                cx.update(|cx| store.update(cx, |s, cx| s.show_banner(crate::store::Tone::Error, format!("couldn't save {name}: {e}"), cx)));
            }
        }
    })
    .detach();
}

/// A file name that can't climb out of its directory, with an extension
/// the player will recognise.
fn safe_name(name: &str, mime: Option<&str>) -> String {
    let base: String = name.chars().map(|c| if matches!(c, '/' | '\\' | ':' | '\0') { '_' } else { c }).collect();
    let base = base.trim_start_matches('.').trim();
    let base = if base.is_empty() { "attachment" } else { base };
    if base.contains('.') {
        return base.to_owned();
    }
    let extension = match mime {
        Some("video/mp4") => ".mp4",
        Some("video/webm") => ".webm",
        Some("video/quicktime") => ".mov",
        Some("audio/ogg") => ".ogg",
        Some("audio/mpeg") => ".mp3",
        Some("audio/mp4") => ".m4a",
        Some("image/png") => ".png",
        Some("image/jpeg") => ".jpg",
        Some("image/gif") => ".gif",
        Some("image/webp") => ".webp",
        _ => "",
    };
    format!("{base}{extension}")
}

pub fn duration(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}

fn bytes(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} GB", n as f64 / (1u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / (1u64 << 20) as f64),
        n if n >= 1 << 10 => format!("{} KB", n >> 10),
        n => format!("{n} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_keep_the_space_after_them() {
        let text = "hi  there friend";
        let parts: Vec<&str> = tokens(text).into_iter().map(|r| &text[r]).collect();
        assert_eq!(parts, ["hi  ", "there ", "friend"]);
        assert!(tokens("").is_empty());
        assert_eq!(tokens(" lead").into_iter().map(|r| &" lead"[r]).collect::<Vec<_>>(), [" ", "lead"]);
    }

    #[test]
    fn saved_names_stay_in_their_directory() {
        assert_eq!(safe_name("../../etc/passwd", None), "_.._etc_passwd");
        assert_eq!(safe_name(".hidden", None), "hidden");
        assert_eq!(safe_name("clip", Some("video/mp4")), "clip.mp4");
        assert_eq!(safe_name("sticker", Some("image/png")), "sticker.png");
        assert_eq!(safe_name("photo.jpg", Some("image/png")), "photo.jpg");
        assert_eq!(safe_name("", None), "attachment");
    }

    #[test]
    fn sizes_and_durations_read_naturally() {
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(2048), "2 KB");
        assert_eq!(bytes(5 * 1024 * 1024 + 300_000), "5.3 MB");
        assert_eq!(duration(65_000), "1:05");
    }
}
