//! Emotes & stickers settings — used in both User Settings (personal packs +
//! packs shared by your spaces) and Space Settings (packs belonging to one
//! space, automatically available in every room inside that space).
//!
//! Every change is one edit horo-core applies to what the server has now
//! (read, change one thing, write back), then the list is read again, and
//! so are the picker's packs, so a new emote is usable straight away.

use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

use horo_core::matrix::MatrixCore;

/// One change to run against the account, off the UI thread.
type Job = Pin<Box<dyn Future<Output = horo_core::Result<()>> + Send>>;

use gpui::{
    AnyElement, App, AppContext as _, AsyncWindowContext, Context, Entity, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, StyledImage, WeakEntity, Window, div, img, prelude::FluentBuilder,
};
use gpui_component::{
    Disableable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    switch::Switch,
    v_flex,
};
use horo_core::matrix::{
    packs::{self as core_packs, ImagePackDto, PackEdit, PackImageDto, PackSource, PackTarget},
    profile,
};

use crate::theme::zpx;
use crate::{
    backend::Backend,
    media::Media,
    packs,
    store::{Store, Tone},
    theme::{Palette, corner, heading, space, text},
    views::{
        modal::{accent_button, label, well},
        voice::icon,
    },
};

#[derive(Clone)]
enum PackMode {
    /// Normal settings: personal packs + packs from your spaces (and any legacy room packs).
    Personal,
    /// Space settings: packs stored on this space room.
    Space { space_id: String, space_name: String },
}

pub struct PackSettings {
    store: Entity<Store>,
    mode: PackMode,
    /// `None` until first read.
    packs: Option<Vec<ImagePackDto>>,
    /// In `Space` mode, whether this account may create/edit packs in the space.
    can_edit_space: bool,
    /// How many changes are being saved, and how many there have been.
    busy: usize,
    changes: usize,
    error: Option<SharedString>,
    /// Each editable pack's name field, by pack id.
    names: HashMap<String, Entity<InputState>>,
    /// The image open for editing: (pack id, shortcode) and its field.
    editing: Option<(String, String, Entity<InputState>)>,
    /// What's typed in one of those fields, until it's saved: the pack's id
    /// and the change.
    unsaved: Option<(String, PackEdit)>,
    new_pack_name: Entity<InputState>,
}

fn target_of(pack: &ImagePackDto) -> PackTarget {
    PackTarget { room_id: pack.room_id.clone(), state_key: pack.state_key.clone() }
}

impl PackSettings {
    /// Normal settings view: personal packs + packs from your spaces.
    pub fn new(store: Entity<Store>, window: &mut Window, cx: &mut Context<Self>) -> PackSettings {
        Self::with_mode(store, PackMode::Personal, window, cx)
    }

    /// Space settings view: packs stored on a single space room.
    pub fn for_space(store: Entity<Store>, space_id: String, space_name: String, window: &mut Window, cx: &mut Context<Self>) -> PackSettings {
        Self::with_mode(store, PackMode::Space { space_id, space_name }, window, cx)
    }

    fn with_mode(store: Entity<Store>, mode: PackMode, window: &mut Window, cx: &mut Context<Self>) -> PackSettings {
        let new_pack_name = cx.new(|cx| InputState::new(window, cx).placeholder("pack name"));
        cx.subscribe(&new_pack_name, |_, _, _: &InputEvent, cx| cx.notify()).detach();
        // Closing settings drops the fields before they hear they lost focus.
        cx.on_release(|this: &mut PackSettings, cx| this.save_closing(cx)).detach();
        let settings = PackSettings {
            store,
            mode,
            packs: None,
            can_edit_space: false,
            busy: 0,
            changes: 0,
            error: None,
            names: HashMap::new(),
            editing: None,
            unsaved: None,
            new_pack_name,
        };
        settings.refresh(window, cx);
        settings
    }

    /// Read packs for the current mode.
    fn refresh(&self, window: &mut Window, cx: &mut Context<Self>) {
        let changes = self.changes;
        let backend = Backend::global(cx);
        let mode = self.mode.clone();
        let task = backend.run({
            let state = backend.state.clone();
            async move {
                let core = state.core().await?;
                match mode {
                    PackMode::Personal => {
                        let all = core_packs::all(&core).await?;
                        Ok::<_, horo_core::Error>((all, true))
                    }
                    PackMode::Space { space_id, .. } => {
                        let room_id = matrix_sdk::ruma::RoomId::parse(&space_id)?;
                        core_packs::for_room(&core, &room_id).await
                    }
                }
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                // A change has started since, and this would put the old name
                // back. Once that's saved, everything is read again.
                if this.changes != changes {
                    return;
                }
                match outcome {
                    Ok(Ok((all, can_edit_space))) => {
                        this.sync_names(&all, window, cx);
                        this.packs = Some(all);
                        this.can_edit_space = can_edit_space;
                    }
                    Ok(Err(e)) => this.fail(e.to_string(), cx),
                    Err(e) => this.fail(e.to_string(), cx),
                }
                if this.packs.is_none() {
                    this.packs = Some(Vec::new());
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn fail(&mut self, error: String, cx: &mut Context<Self>) {
        self.error = Some(error.into());
        cx.notify();
    }

    /// A name field for each pack this account may rename; renamed when it
    /// loses focus or on Enter.
    fn sync_names(&mut self, all: &[ImagePackDto], window: &mut Window, cx: &mut Context<Self>) {
        self.names.retain(|id, _| all.iter().any(|p| &p.id == id && p.can_edit));
        for pack in all.iter().filter(|p| p.can_edit) {
            match self.names.get(&pack.id) {
                Some(field) => {
                    let unsaved = matches!(&self.unsaved, Some((id, PackEdit::SetName { .. })) if *id == pack.id);
                    if field.read(cx).value() != pack.display_name.as_str()
                        && !unsaved
                        && !gpui::Focusable::focus_handle(field.read(cx), cx).is_focused(window)
                    {
                        let name = pack.display_name.clone();
                        field.update(cx, |f, cx| f.set_value(name, window, cx));
                    }
                }
                None => {
                    let name = pack.display_name.clone();
                    let field = cx.new(|cx| InputState::new(window, cx).placeholder("pack name").default_value(name));
                    let id = pack.id.clone();
                    cx.subscribe_in(&field, window, move |this, field, event: &InputEvent, window, cx| match event {
                        InputEvent::Change => {
                            let name = field.read(cx).value().trim().to_owned();
                            let current = this.packs.iter().flatten().find(|p| p.id == id).map(|p| p.display_name.as_str());
                            let changed = !name.is_empty() && current != Some(name.as_str());
                            this.unsaved = changed.then(|| (id.clone(), PackEdit::SetName { name }));
                        }
                        InputEvent::Blur | InputEvent::PressEnter { .. } => this.save(window, cx),
                        _ => {}
                    })
                    .detach();
                    self.names.insert(pack.id.clone(), field);
                }
            }
        }
    }

    /// Run one change, unless another is still running: the buttons go by
    /// what's on the page, and that's about to change.
    fn run(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        job: impl FnOnce(Arc<MatrixCore>) -> Job + Send + 'static,
    ) {
        if self.busy == 0 {
            self.start(window, cx, None, job);
        }
    }

    /// Run one change, then read everything again (here and the picker's).
    /// `typed` is the change itself if it came from a field.
    fn start(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        typed: Option<(String, PackEdit)>,
        job: impl FnOnce(Arc<MatrixCore>) -> Job + Send + 'static,
    ) {
        self.busy += 1;
        self.changes += 1;
        self.error = None;
        let backend = Backend::global(cx);
        let task = backend.run({
            let state = backend.state.clone();
            async move { job(state.core().await?).await }
        });
        let store = self.store.clone();
        cx.spawn_in(window, async move |this: WeakEntity<Self>, cx: &mut AsyncWindowContext| {
            let outcome = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy -= 1;
                let error = match outcome {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(e.to_string()),
                    Err(e) => Some(e.to_string()),
                };
                if let Some(error) = error {
                    this.error = Some(error.into());
                    // The pack's name is still in its field, so Enter can try
                    // again. An image's field has closed.
                    if this.unsaved.is_none() {
                        this.unsaved = typed.filter(|(_, edit)| matches!(edit, PackEdit::SetName { .. }));
                    }
                }
                if this.busy == 0 {
                    this.refresh(window, cx);
                }
                cx.notify();
            });
            // Settings may have closed by now; the picker is still there.
            store.update(cx, |s, cx| s.reload_packs(cx));
        })
        .detach();
        cx.notify();
    }

    fn run_edit(&mut self, target: PackTarget, edit: PackEdit, window: &mut Window, cx: &mut Context<Self>) {
        self.run(window, cx, move |core| Box::pin(async move { core_packs::edit(&core, target, edit).await }));
    }

    /// The name just typed, if its pack is still there.
    fn take_unsaved(&mut self) -> Option<(PackTarget, PackEdit)> {
        let (id, edit) = self.unsaved.take()?;
        let pack = self.packs.iter_mut().flatten().find(|p| p.id == id)?;
        // Its name from now on, or typing the old one again wouldn't count as
        // a change until the packs are read.
        if let PackEdit::SetName { name } = &edit {
            pack.display_name = name.clone();
        }
        Some((target_of(pack), edit))
    }

    /// Doesn't wait for other changes: images can take a while to upload.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.unsaved.clone();
        if let Some((target, edit)) = self.take_unsaved() {
            self.start(window, cx, typed, move |core| Box::pin(async move { core_packs::edit(&core, target, edit).await }));
        }
    }

    /// The same with this gone by the time it's saved.
    fn save_closing(&mut self, cx: &mut App) {
        let Some((target, edit)) = self.take_unsaved() else { return };
        let backend = Backend::global(cx);
        let task = backend.run({
            let state = backend.state.clone();
            async move { core_packs::edit(&*state.core().await?, target, edit).await }
        });
        let store = self.store.clone();
        cx.spawn(async move |cx| {
            let error = match task.await {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e.to_string()),
                Err(e) => Some(e.to_string()),
            };
            store.update(cx, |s, cx| {
                if let Some(error) = error {
                    s.show_banner(Tone::Error, format!("couldn't rename it: {error}"), cx);
                }
                s.reload_packs(cx);
            });
        })
        .detach();
    }

    fn put(image: &PackImageDto, is_emoticon: bool, is_sticker: bool) -> PackEdit {
        PackEdit::PutImage {
            shortcode: image.shortcode.clone(),
            url: image.url.clone(),
            body: Some(image.body.clone()),
            is_emoticon,
            is_sticker,
            width: image.width,
            height: image.height,
            size: image.size,
            mimetype: image.mimetype.clone(),
        }
    }

    /// Pick images, upload each, and add it under its filename.
    fn add_images(&mut self, target: PackTarget, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some("add".into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let paths: Vec<String> = paths.into_iter().map(|p| p.to_string_lossy().into_owned()).collect();
            let _ = this.update_in(cx, |this, window, cx| {
                this.run(window, cx, move |core| {
                    Box::pin(async move {
                        let core = &*core;
                        for path in paths {
                            let uploaded = profile::upload_media(core, &path).await?;
                            // Other clients size stickers by these; nobody wants
                            // to type them in.
                            let size = imagesize::size(&path).ok();
                            let edit = PackEdit::PutImage {
                                shortcode: packs::shortcode_from_path(&path),
                                url: uploaded.url,
                                body: None,
                                is_emoticon: true,
                                is_sticker: true,
                                width: size.as_ref().map(|s| s.width as u32),
                                height: size.as_ref().map(|s| s.height as u32),
                                size: Some(uploaded.size),
                                mimetype: packs::mime_from_path(&path),
                            };
                            core_packs::edit(core, target.clone(), edit).await?;
                        }
                        Ok(())
                    })
                });
            });
        })
        .detach();
    }

    fn open_image(&mut self, pack: &ImagePackDto, image: &PackImageDto, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.as_ref().is_some_and(|(p, s, _)| *p == pack.id && *s == image.shortcode) {
            self.editing = None;
            cx.notify();
            return;
        }
        let (id, code) = (pack.id.clone(), image.shortcode.clone());
        let field = cx.new(|cx| InputState::new(window, cx).default_value(code.clone()));
        cx.subscribe_in(&field, window, move |this, field, event: &InputEvent, window, cx| match event {
            InputEvent::Change => {
                let to = field.read(cx).value().trim().to_owned();
                this.unsaved = (!to.is_empty() && to != code).then(|| (id.clone(), PackEdit::Rename { from: code.clone(), to }));
            }
            InputEvent::Blur | InputEvent::PressEnter { .. } if matches!(this.unsaved, Some((_, PackEdit::Rename { .. }))) => {
                this.editing = None;
                this.save(window, cx);
            }
            _ => {}
        })
        .detach();
        self.editing = Some((pack.id.clone(), image.shortcode.clone(), field));
        cx.notify();
    }

    fn thumb(image: &PackImageDto, size: f32, cx: &mut Context<Self>) -> AnyElement {
        match Media::image(&image.url, Some(((size * 2.) as u32, (size * 2.) as u32)), cx) {
            Some(picture) => img(picture).flex_none().size(zpx(size)).object_fit(gpui::ObjectFit::Contain).into_any_element(),
            None => div().flex_none().size(zpx(size)).into_any_element(),
        }
    }

    fn pill(id: SharedString, words: &'static str, on: bool, palette: &Palette) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .px(space(12.))
            .py(space(5.))
            .rounded_full()
            .cursor_pointer()
            .font_family(palette.mono_font.clone())
            .text_size(text(11.5))
            .border_1()
            .map(|d| {
                if on {
                    d.text_color(palette.accent).bg(Hsla { a: 0.14, ..palette.accent }).border_color(palette.accent)
                } else {
                    d.text_color(palette.text_tertiary).border_color(palette.border_subtle)
                }
            })
            .child(words)
    }

    fn image_editor(&mut self, pack: &ImagePackDto, image: &PackImageDto, field: &Entity<InputState>, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let target = target_of(pack);
        let (emote, sticker) = (image.is_emoticon, image.is_sticker);
        let (t1, t2, t3) = (target.clone(), target.clone(), target);
        let (i1, i2) = (image.clone(), image.clone());
        let code = image.shortcode.clone();
        h_flex()
            .flex_wrap()
            .gap(space(10.))
            .p(space(12.))
            .mb(zpx(12.))
            .rounded(corner(16.))
            .bg(palette.inset)
            .border_1()
            .border_color(palette.border_subtle)
            .child(Self::thumb(image, 34., cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_w(zpx(160.))
                    .gap(space(4.))
                    .font_family(palette.mono_font.clone())
                    .child(div().text_color(palette.text_tertiary).child(":"))
                    .child(well(palette).flex_1().child(div().flex_1().child(Input::new(field).appearance(false))))
                    .child(div().text_color(palette.text_tertiary).child(":")),
            )
            .child(Self::pill("usage-emote".into(), "emote", emote, palette).on_click(cx.listener(move |this, _, window, cx| {
                this.run_edit(t1.clone(), Self::put(&i1, !emote, sticker), window, cx)
            })))
            .child(Self::pill("usage-sticker".into(), "sticker", sticker, palette).on_click(cx.listener(move |this, _, window, cx| {
                this.run_edit(t2.clone(), Self::put(&i2, emote, !sticker), window, cx)
            })))
            .child(
                div()
                    .id("image-remove")
                    .p(space(6.))
                    .cursor_pointer()
                    .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(format!("remove :{code}:")).build(window, cx))
                    .child(icon("icons/trash.svg").size(zpx(15.)).text_color(palette.danger))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let shortcode = this.editing.take().map(|(_, s, _)| s).unwrap_or_default();
                        this.run_edit(t3.clone(), PackEdit::RemoveImage { shortcode }, window, cx)
                    })),
            )
            .into_any_element()
    }

    fn pack_card(&mut self, pack: &ImagePackDto, show_origin: bool, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let locked = !pack.can_edit;
        let is_personal = matches!(pack.source, PackSource::User | PackSource::Personal);
        let title: AnyElement = match self.names.get(&pack.id).filter(|_| !locked) {
            Some(field) => well(palette)
                .flex_1()
                .py(space(6.))
                .font_weight(FontWeight::BOLD)
                .child(div().flex_1().child(Input::new(field).appearance(false)))
                .into_any_element(),
            None => div()
                .flex_1()
                .font_family(palette.heading_font.clone())
                .font_weight(FontWeight::BOLD)
                .text_size(heading(15.))
                .child(pack.display_name.clone())
                .into_any_element(),
        };

        let everywhere = (!is_personal).then(|| {
            let (room, key, on) = (pack.room_id.clone().unwrap_or_default(), pack.state_key.clone().unwrap_or_default(), pack.everywhere);
            h_flex()
                .gap(space(8.))
                .child(div().text_size(text(12.)).text_color(palette.text_tertiary).child("use everywhere"))
                .child(
                    Switch::new(SharedString::from(format!("everywhere-{}", pack.id)))
                        .checked(on)
                        .on_click(cx.listener(move |this, checked: &bool, window, cx| {
                            let (room, key, on) = (room.clone(), key.clone(), *checked);
                            this.run(window, cx, move |core| {
                                Box::pin(async move {
                                    let room = matrix_sdk::ruma::RoomId::parse(&room)?;
                                    core_packs::set_everywhere(&core, &room, &key, on).await
                                })
                            });
                        })),
                )
        });

        let note_text: Option<String> = match pack.source {
            PackSource::User | PackSource::Personal => Some("yours — available in every room and space.".to_owned()),
            PackSource::Space => {
                let origin = if show_origin {
                    pack.room_name.as_deref().map(|n| format!("from {n}. ")).unwrap_or_default()
                } else {
                    String::new()
                };
                let reach = if pack.everywhere {
                    "on in every room and space."
                } else {
                    "available in all rooms in this space; turn on \"use everywhere\" to carry it elsewhere."
                };
                Some(format!("{origin}{reach}"))
            }
            PackSource::Room => {
                let origin = pack.room_name.as_deref().map(|n| format!("in {n}. ")).unwrap_or_default();
                let reach = if pack.everywhere {
                    "on in every room."
                } else {
                    "on in that room only, until you turn it on everywhere."
                };
                Some(format!("{origin}{reach}"))
            }
        };
        let note = note_text.map(|msg| {
            div()
                .mt(zpx(-8.))
                .mb(zpx(12.))
                .text_size(text(12.))
                .line_height(gpui::relative(1.5))
                .text_color(palette.text_tertiary)
                .child(msg)
        });

        let editing = self.editing.clone().filter(|(p, _, _)| *p == pack.id);
        let mut grid = h_flex().flex_wrap().gap(space(6.)).mb(zpx(12.));
        for image in &pack.images {
            let on = editing.as_ref().is_some_and(|(_, s, _)| *s == image.shortcode);
            let face = Self::thumb(image, 38., cx);
            let (p, i) = (pack.clone(), image.clone());
            let code = image.shortcode.clone();
            grid = grid.child(
                div()
                    .id(SharedString::from(format!("img-{}-{}", pack.id, image.shortcode)))
                    .size(zpx(56.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(corner(14.))
                    .border_1()
                    .map(|d| {
                        if on {
                            d.bg(Hsla { a: 0.16, ..palette.accent }).border_color(palette.accent)
                        } else {
                            d.bg(palette.inset).border_color(palette.border_subtle)
                        }
                    })
                    .when(!locked, |d| d.cursor_pointer())
                    .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(format!(":{code}:")).build(window, cx))
                    .child(face)
                    .when(!locked, |d| d.on_click(cx.listener(move |this, _, window, cx| this.open_image(&p, &i, window, cx)))),
            );
        }
        let editor = editing.and_then(|(_, code, field)| {
            let image = pack.images.iter().find(|i| i.shortcode == code)?.clone();
            Some(self.image_editor(pack, &image, &field, palette, cx))
        });
        let target = target_of(pack);
        let busy = self.busy > 0;
        let can_delete = !locked && pack.room_id.is_some() && pack.state_key.is_some();
        let delete_btn = can_delete.then(|| {
            let (room, key) = (pack.room_id.clone().unwrap_or_default(), pack.state_key.clone().unwrap_or_default());
            let pack_name = pack.display_name.clone();
            div()
                .id(SharedString::from(format!("del-pack-{}", pack.id)))
                .p(space(6.))
                .rounded(corner(8.))
                .cursor_pointer()
                .hover(|d| d.bg(Hsla { a: 0.12, ..palette.danger }))
                .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(format!("delete pack \"{pack_name}\"")).build(window, cx))
                .child(icon("icons/trash.svg").size(zpx(15.)).text_color(palette.danger))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let (room, key) = (room.clone(), key.clone());
                    this.run(window, cx, move |core| {
                        Box::pin(async move {
                            let room = matrix_sdk::ruma::RoomId::parse(&room)?;
                            core_packs::delete_pack(&core, &room, &key).await
                        })
                    });
                }))
        });

        v_flex()
            .p(space(16.))
            .rounded(corner(20.))
            .bg(palette.card)
            .border_1()
            .border_color(palette.border_subtle)
            .child(
                h_flex()
                    .gap(space(10.))
                    .mb(zpx(14.))
                    .child(
                        icon(if is_personal { "icons/circle-user.svg" } else { "icons/users.svg" })
                            .size(zpx(17.))
                            .text_color(palette.accent),
                    )
                    .child(title)
                    .children(everywhere),
            )
            .children(note)
            .map(|d| {
                if pack.images.is_empty() {
                    d.child(
                        div()
                            .pb(space(12.))
                            .pt(space(4.))
                            .text_size(text(13.))
                            .text_color(palette.text_tertiary)
                            .child("nothing in here yet~"),
                    )
                } else {
                    d.child(grid)
                }
            })
            .children(editor)
            .when(!locked, |d| {
                d.child(
                    h_flex()
                        .child(
                            Button::new(SharedString::from(format!("add-{}", pack.id)))
                                .ghost()
                                .small()
                                .label("+ add images")
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| this.add_images(target.clone(), window, cx))),
                        )
                        .child(div().flex_1())
                        .children(delete_btn),
                )
            })
            .into_any_element()
    }

    fn new_pack_card(&mut self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ready = !self.new_pack_name.read(cx).value().trim().is_empty() && self.busy == 0;
        let card = || {
            v_flex()
                .p(space(16.))
                .rounded(corner(20.))
                .bg(palette.card)
                .border_1()
                .border_color(palette.border_subtle)
        };
        let hint = |words: String| {
            div()
                .mt(zpx(10.))
                .text_size(text(12.))
                .line_height(gpui::relative(1.5))
                .text_color(palette.text_tertiary)
                .child(words)
        };

        match &self.mode {
            PackMode::Personal => Some(
                card()
                    .child(label(palette, "NEW PERSONAL PACK"))
                    .child(
                        h_flex()
                            .gap(space(8.))
                            .child(well(palette).flex_1().child(div().flex_1().child(Input::new(&self.new_pack_name).appearance(false))))
                            .child(accent_button("new-personal-pack", "make it~", ready, false, palette).on_click(cx.listener(
                                move |this, _, window, cx| {
                                    let name = this.new_pack_name.read(cx).value().trim().to_owned();
                                    if name.is_empty() || this.busy > 0 {
                                        return;
                                    }
                                    this.new_pack_name.update(cx, |f, cx| f.set_value("", window, cx));
                                    this.run(window, cx, move |core| {
                                        Box::pin(async move { core_packs::create_personal_pack(&core, &name).await.map(|_| ()) })
                                    });
                                },
                            ))),
                    )
                    .child(hint(
                        "make as many personal packs as you like — they're available everywhere you chat.".to_owned(),
                    ))
                    .into_any_element(),
            ),
            PackMode::Space { space_id, space_name } => {
                if !self.can_edit_space {
                    return None;
                }
                let space_id = space_id.clone();
                let space_name = space_name.clone();
                Some(
                    card()
                        .child(label(palette, "NEW PACK IN THIS SPACE"))
                        .child(
                            h_flex()
                                .gap(space(8.))
                                .child(well(palette).flex_1().child(div().flex_1().child(Input::new(&self.new_pack_name).appearance(false))))
                                .child(accent_button("new-space-pack", "make it~", ready, false, palette).on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        let name = this.new_pack_name.read(cx).value().trim().to_owned();
                                        if name.is_empty() || this.busy > 0 {
                                            return;
                                        }
                                        this.new_pack_name.update(cx, |f, cx| f.set_value("", window, cx));
                                        let target = PackTarget {
                                            room_id: Some(space_id.clone()),
                                            state_key: Some(packs::state_key_for(&name)),
                                        };
                                        this.run_edit(target, PackEdit::SetName { name }, window, cx);
                                    },
                                ))),
                        )
                        .child(hint(format!(
                            "everyone in {space_name} gets these in every room inside the space, and can also carry them everywhere."
                        )))
                        .into_any_element(),
                )
            }
        }
    }
}

impl Render for PackSettings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = cx.global::<Palette>().clone();
        let heading_el = div()
            .pt_2()
            .font_family(palette.heading_font.clone())
            .text_size(zpx(22.))
            .font_weight(FontWeight::SEMIBOLD)
            .child("emotes & stickers");

        let Some(all) = self.packs.clone() else {
            return v_flex()
                .gap(space(12.))
                .child(heading_el)
                .child(div().py(space(40.)).text_center().text_color(palette.text_tertiary).child("loading…"))
                .into_any_element();
        };

        let error_el = self.error.clone().map(|e| div().text_size(text(12.5)).text_color(palette.danger).child(e));

        match &self.mode {
            PackMode::Space { space_name, .. } => {
                let subtitle = div()
                    .mt(zpx(-4.))
                    .text_size(text(12.5))
                    .line_height(gpui::relative(1.5))
                    .text_color(palette.text_secondary)
                    .child(format!(
                        "custom emotes & stickers for {space_name}. automatically available in every room in this space."
                    ));

                let mut cards: Vec<AnyElement> = Vec::new();
                for pack in &all {
                    cards.push(self.pack_card(pack, false, &palette, cx));
                }

                let empty = cards.is_empty().then(|| {
                    let msg = if self.can_edit_space {
                        "no packs in this space yet. make one below and drop in some images~"
                    } else {
                        "no packs in this space yet. ask a space moderator to add some~"
                    };
                    v_flex()
                        .p(space(16.))
                        .rounded(corner(20.))
                        .bg(palette.card)
                        .border_1()
                        .border_color(palette.border_subtle)
                        .child(div().text_size(text(13.)).line_height(gpui::relative(1.55)).text_color(palette.text_secondary).child(msg))
                });

                let new_pack = self.new_pack_card(&palette, cx);
                v_flex()
                    .gap(space(12.))
                    .child(heading_el)
                    .child(subtitle)
                    .children(error_el)
                    .children(empty)
                    .children(cards)
                    .children(new_pack)
                    .into_any_element()
            }

            PackMode::Personal => {
                let personal: Vec<ImagePackDto> = all
                    .iter()
                    .filter(|p| matches!(p.source, PackSource::Personal | PackSource::User))
                    .cloned()
                    .collect();
                let space_packs: Vec<ImagePackDto> = all.iter().filter(|p| p.source == PackSource::Space).cloned().collect();
                let room_packs: Vec<ImagePackDto> = all.iter().filter(|p| p.source == PackSource::Room).cloned().collect();

                let mut personal_cards: Vec<AnyElement> = Vec::new();
                for pack in &personal {
                    personal_cards.push(self.pack_card(pack, false, &palette, cx));
                }

                let mut space_cards: Vec<AnyElement> = Vec::new();
                for pack in &space_packs {
                    space_cards.push(self.pack_card(pack, true, &palette, cx));
                }

                let mut room_cards: Vec<AnyElement> = Vec::new();
                for pack in &room_packs {
                    room_cards.push(self.pack_card(pack, true, &palette, cx));
                }

                let personal_empty = personal_cards.is_empty().then(|| {
                    v_flex()
                        .p(space(16.))
                        .rounded(corner(20.))
                        .bg(palette.card)
                        .border_1()
                        .border_color(palette.border_subtle)
                        .child(
                            div()
                                .text_size(text(13.))
                                .line_height(gpui::relative(1.55))
                                .text_color(palette.text_secondary)
                                .child("no personal packs yet. make one below to use your own custom emojis everywhere~"),
                        )
                });

                let new_pack = self.new_pack_card(&palette, cx);

                let spaces_section = v_flex()
                    .gap(space(10.))
                    .mt(space(12.))
                    .child(label(&palette, "FROM YOUR SPACES"))
                    .map(|d| {
                        if space_cards.is_empty() {
                            d.child(
                                v_flex()
                                    .p(space(16.))
                                    .rounded(corner(20.))
                                    .bg(palette.card)
                                    .border_1()
                                    .border_color(palette.border_subtle)
                                    .child(
                                        div()
                                            .text_size(text(13.))
                                            .line_height(gpui::relative(1.55))
                                            .text_color(palette.text_secondary)
                                            .child("no space packs yet. add packs in any space's settings → emotes & stickers to share them with everyone in that space."),
                                    ),
                            )
                        } else {
                            d.children(space_cards)
                        }
                    });

                let rooms_section = (!room_cards.is_empty()).then(|| {
                    v_flex()
                        .gap(space(10.))
                        .mt(space(12.))
                        .child(label(&palette, "FROM ROOMS"))
                        .children(room_cards)
                });

                v_flex()
                    .gap(space(12.))
                    .child(heading_el)
                    .children(error_el)
                    .child(label(&palette, "YOUR PACKS"))
                    .children(personal_empty)
                    .children(personal_cards)
                    .children(new_pack)
                    .child(spaces_section)
                    .children(rooms_section)
                    .into_any_element()
            }
        }
    }
}
