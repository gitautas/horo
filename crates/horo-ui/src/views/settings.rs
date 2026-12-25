//! Settings in a floating modal window over the app: sections with icons down
//! the left sidebar, one section at a time in the scrollable right pane, and
//! Escape / backdrop click / close button to dismiss.
//!
//! Account (who you are, your profile, signing out), security (devices and
//! key backup), notifications (banners, sounds, volume) and about. Voice,
//! emotes and appearance join as the app gains the things they set.

use gpui::{
    AnyElement, AppContext, Context, Entity, FocusHandle, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, PathPromptOptions, Render, SharedString, StatefulInteractiveElement, Styled, StyledImage, Window, div, img,
    prelude::FluentBuilder,
};
use gpui_component::{
    Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    slider::{Slider, SliderEvent, SliderState},
    switch::Switch,
    v_flex,
};
use horo_rtc::devices::DeviceInfo;
use horo_core::{
    dto::SessionInfo,
    matrix::profile::{self, ProfileDto, ProfileUpdate},
};

use crate::theme::{corner, space, zpx};
use crate::{
    backend::Backend,
    media::Media,
    prefs::Prefs,
    sounds::{self, CALL_SOUNDS, Kind, MESSAGE_SOUNDS, NONE},
    store::{Phase, SettingsSection, Store},
    theme::Palette,
    views::{avatar::avatar, pack_settings::PackSettings, security::Security, voice},
};

pub struct Settings {
    store: Entity<Store>,
    focus: FocusHandle,
    search: Entity<InputState>,
    security: Option<Entity<Security>>,
    packs: Option<Entity<PackSettings>>,
    /// Your profile as the server last said; `None` while it loads.
    profile: Option<ProfileDto>,
    status: Entity<InputState>,
    bio: Entity<TextareaState>,
    /// The cover photo being edited (an mxc URI, or empty for none).
    cover: String,
    busy: bool,
    saved: bool,
    error: Option<SharedString>,
    /// "sign out and erase keys" has been pressed once.
    confirm_wipe: bool,
    volume: Entity<SliderState>,
    /// The noise gate's threshold, in dBFS.
    sensitivity: Entity<SliderState>,
    /// Appearance: message text size, zoom, font, and free KLIPY GIF key.
    text_size: Entity<SliderState>,
    zoom: Entity<SliderState>,
    font: Entity<InputState>,
    klipy_key: Entity<InputState>,
    /// Voice attenuation (ducking) and soundboard volume sliders.
    attenuation: Entity<SliderState>,
    soundboard_volume: Entity<SliderState>,
    /// Microphones and speakers, once listed.
    devices: Option<(Vec<DeviceInfo>, Vec<DeviceInfo>)>,
    /// The chosen microphone, listened to while the voice section is open.
    meter: Option<Preview<horo_rtc::voice::Meter>>,
    /// Live mic-to-speaker loopback ("let's check" test), while active.
    loopback: Option<horo_rtc::voice::Loopback>,
    /// True while listening for the next keypress to bind as Push-to-Talk.
    recording_ptt: bool,
    /// The chosen camera, likewise; and the cameras there are.
    #[cfg(camera)]
    camera: Option<Preview<crate::camera::Camera>>,
    #[cfg(camera)]
    cameras: Option<Vec<DeviceInfo>>,
    /// We've asked for the camera (the system asks the user once).
    #[cfg(camera)]
    camera_asked: bool,
    #[cfg(not(desktop))]
    pages: super::pages::Pages,
}

/// A device opened for a preview: which, and how it went.
struct Preview<T> {
    device: Option<String>,
    state: PreviewState<T>,
}

enum PreviewState<T> {
    Opening,
    Live(T),
    Failed(String),
}

impl<T: Send + 'static> Preview<T> {
    /// Open `device` off the main thread (it can take a moment); the
    /// result lands in `slot` if it still wants that device.
    fn open(
        device: Option<String>,
        start: impl FnOnce(Option<&str>) -> Result<T, String> + Send + 'static,
        slot: fn(&mut Settings) -> &mut Option<Preview<T>>,
        cx: &mut Context<Settings>,
    ) -> Preview<T> {
        let wanted = device.clone();
        let task = cx.background_spawn(async move { start(wanted.as_deref()) });
        let wanted = device.clone();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(preview) = slot(this)
                    && preview.device == wanted
                    && matches!(preview.state, PreviewState::Opening)
                {
                    preview.state = match result {
                        Ok(live) => PreviewState::Live(live),
                        Err(e) => PreviewState::Failed(e),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
        Preview { device, state: PreviewState::Opening }
    }
}

impl Settings {
    pub fn new(store: Entity<Store>, window: &mut Window, cx: &mut Context<Self>) -> Settings {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("search settings…"));
        cx.subscribe(&search, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let q = input.read(cx).value().trim().to_lowercase();
                // (A phone has the list on its own: it'd vanish mid-word.)
                if !q.is_empty() && cfg!(desktop) {
                    let matched: Vec<SettingsSection> = SettingsSection::ALL.into_iter().filter(|s| section_matches(*s, &q)).collect();
                    if matched.len() == 1 {
                        let only = matched[0];
                        this.store.update(cx, |s, cx| s.show_settings(Some(only), cx));
                    }
                }
                cx.notify();
            }
        })
        .detach();
        let status = cx.new(|cx| InputState::new(window, cx).placeholder("vibing~"));
        let bio = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx);
            state.set_auto_grow(3, 10, cx);
            state.set_placeholder("say something about yourself~", window, cx);
            state
        });
        // Typing changes whether there's anything to save.
        cx.subscribe(&status, |this, _, _: &InputEvent, cx| this.edited(cx)).detach();
        cx.subscribe(&bio, |this, _, _: &InputEvent, cx| this.edited(cx)).detach();
        cx.observe(&store, |_, _, cx| cx.notify()).detach();

        let start = store.read(cx).prefs.notification_volume;
        let volume = cx.new(|_| SliderState::new().min(0.0).max(1.0).step(0.05).default_value(start));
        // Saved, and played so you hear it, when the slider is let go.
        cx.subscribe(&volume, |this, _, event: &SliderEvent, cx| {
            if let SliderEvent::Release(value) = event {
                let level = value.start();
                this.store.update(cx, |s, cx| s.update_prefs(|p| p.notification_volume = level, cx));
                let id = this.store.read(cx).prefs.message_sound.clone();
                sounds::play(Kind::Message, &id, level);
            }
        })
        .detach();

        // The gate moves as it's dragged (the meter shows the difference
        // at once, and so does a call), and is saved when it's let go.
        let gate_off = horo_rtc::audio::gate::GATE_OFF_DB;
        let start = store.read(cx).prefs.input_sensitivity.max(gate_off);
        let sensitivity = cx.new(|_| SliderState::new().min(gate_off).max(0.0).step(1.0).default_value(start));
        cx.subscribe(&sensitivity, |this, _, event: &SliderEvent, cx| {
            let (db, save) = match event {
                SliderEvent::Change(value) => (value.start(), false),
                SliderEvent::Release(value) => (value.start(), true),
            };
            let ptt = this.store.read(cx).prefs.push_to_talk;
            if !ptt {
                if let Some(Preview { state: PreviewState::Live(meter), .. }) = &this.meter {
                    meter.set_threshold(db);
                }
                if let Some(lb) = &this.loopback {
                    lb.set_threshold(db);
                }
            }
            this.store.update(cx, |s, cx| s.set_input_sensitivity(db, save, cx));
        })
        .detach();

        // Sizes apply when the slider is let go: each relays the window out.
        let prefs = store.read(cx).prefs.clone();
        let text_size = cx.new(|_| {
            SliderState::new()
                .min(crate::theme::MESSAGE_SIZE_MIN)
                .max(crate::theme::MESSAGE_SIZE_MAX)
                .step(0.5)
                .default_value(prefs.message_font_size)
        });
        cx.subscribe(&text_size, |this, _, event: &SliderEvent, cx| {
            if let SliderEvent::Release(value) = event {
                let size = value.start();
                this.store.update(cx, |s, cx| s.set_appearance(|p| p.message_font_size = size, cx));
            }
        })
        .detach();
        let zoom = cx.new(|_| SliderState::new().min(crate::theme::ZOOM_MIN).max(crate::theme::ZOOM_MAX).step(crate::theme::ZOOM_STEP).default_value(prefs.zoom));
        cx.subscribe(&zoom, |this, _, event: &SliderEvent, cx| {
            if let SliderEvent::Release(value) = event {
                let zoom = value.start();
                this.store.update(cx, |s, cx| {
                    let step = (zoom - s.prefs.zoom).abs() > f32::EPSILON;
                    if step {
                        s.set_appearance(|p| p.zoom = zoom, cx);
                    }
                });
            }
        })
        .detach();
        let font = cx.new(|cx| {
            let typed = if crate::theme::FONT_PRESETS.iter().any(|(_, f)| *f == prefs.font_family) { String::new() } else { prefs.font_family.clone() };
            InputState::new(window, cx).placeholder("or any installed font, by name").default_value(typed)
        });
        cx.subscribe(&font, |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } | InputEvent::Blur = event {
                this.save_font(cx);
            }
        })
        .detach();
        // Closing settings drops the field before it hears it lost focus.
        cx.on_release(|this: &mut Settings, cx| this.save_font(cx)).detach();
        let klipy_key = cx.new(|cx| InputState::new(window, cx).placeholder("paste free key from partner.klipy.com").default_value(prefs.klipy_api_key.clone()));
        cx.subscribe(&klipy_key, |this, input, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } | InputEvent::Blur | InputEvent::Change = event {
                let key = input.read(cx).value().trim().to_owned();
                if key != this.store.read(cx).prefs.klipy_api_key {
                    this.store.update(cx, |s, cx| s.update_prefs(|p| p.klipy_api_key = key, cx));
                }
            }
        })
        .detach();
        let attenuation = cx.new(|_| SliderState::new().min(0.0).max(1.0).step(0.05).default_value(prefs.audio_attenuation));
        cx.subscribe(&attenuation, |this, _, event: &SliderEvent, cx| {
            let v = match event {
                SliderEvent::Change(r) | SliderEvent::Release(r) => r.start(),
            };
            let save = matches!(event, SliderEvent::Release(_));
            this.store.update(cx, |s, cx| s.set_audio_attenuation(v, save, cx));
        })
        .detach();
        let soundboard_volume = cx.new(|_| SliderState::new().min(0.0).max(1.0).step(0.05).default_value(prefs.soundboard_volume));
        cx.subscribe(&soundboard_volume, |this, _, event: &SliderEvent, cx| {
            if let SliderEvent::Release(r) = event {
                let v = r.start();
                this.store.update(cx, |s, cx| s.update_prefs(|p| p.soundboard_volume = v, cx));
            }
        })
        .detach();

        let focus = cx.focus_handle();
        focus.focus(window, cx);
        #[cfg(not(desktop))]
        let from_list = store.read(cx).settings_list;
        let mut settings = Settings {
            #[cfg(not(desktop))]
            pages: super::pages::Pages::new(from_list),
            store,
            focus,
            search,
            security: None,
            packs: None,
            profile: None,
            status,
            bio,
            cover: String::new(),
            busy: false,
            saved: false,
            error: None,
            confirm_wipe: false,
            volume,
            text_size,
            zoom,
            font,
            klipy_key,
            attenuation,
            soundboard_volume,
            devices: None,
            meter: None,
            loopback: None,
            recording_ptt: false,
            sensitivity,
            #[cfg(camera)]
            camera: None,
            #[cfg(camera)]
            cameras: None,
            #[cfg(camera)]
            camera_asked: false,
        };
        settings.list_devices(cx);
        settings.load_profile(window, cx);
        settings
    }

    fn edited(&mut self, cx: &mut Context<Self>) {
        self.saved = false;
        cx.notify();
    }

    /// Use the font typed by name, if there's one.
    fn save_font(&mut self, cx: &mut gpui::App) {
        let family = self.font.read(cx).value().trim().to_owned();
        if !family.is_empty() && family != self.store.read(cx).prefs.font_family {
            self.store.update(cx, |s, cx| s.set_appearance(|p| p.font_family = family, cx));
        }
    }

    fn load_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let backend = Backend::global(cx);
        let task = backend.run({
            let state = backend.state.clone();
            async move { profile::get_profile(&*state.core().await?, None).await }
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match outcome {
                    Ok(Ok(profile)) => {
                        let (status, bio) = (profile.status.clone().unwrap_or_default(), profile.bio.clone().unwrap_or_default());
                        this.status.update(cx, |s, cx| s.set_value(status, window, cx));
                        this.bio.update(cx, |s, cx| s.set_value(bio, window, cx));
                        this.cover = profile.cover_url.clone().unwrap_or_default();
                        this.profile = Some(profile);
                    }
                    Ok(Err(e)) => this.error = Some(format!("couldn't load your profile: {e}").into()),
                    Err(e) => this.error = Some(format!("couldn't load your profile: {e}").into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// What's changed from the profile the server has: only that is sent,
    /// so a field left alone stays alone server-side.
    fn changes(&self, cx: &gpui::App) -> Option<ProfileUpdate> {
        let profile = self.profile.as_ref()?;
        let status = self.status.read(cx).value().to_string();
        let bio = self.bio.read(cx).value().to_string();
        let differs = |now: &str, then: &Option<String>| (now != then.as_deref().unwrap_or_default()).then(|| now.to_owned());
        let update = ProfileUpdate {
            status: differs(&status, &profile.status),
            bio: differs(&bio, &profile.bio),
            cover_url: differs(&self.cover, &profile.cover_url),
        };
        (update.status.is_some() || update.bio.is_some() || update.cover_url.is_some()).then_some(update)
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(update) = self.changes(cx) else { return };
        self.busy = true;
        self.error = None;
        let backend = Backend::global(cx);
        let task = backend.run({
            let state = backend.state.clone();
            async move {
                let core = state.core().await?;
                profile::set_profile(&core, update).await?;
                profile::get_profile(&core, None).await
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = task.await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.busy = false;
                match outcome {
                    Ok(Ok(profile)) => {
                        let uid = profile.user_id.clone();
                        this.cover = profile.cover_url.clone().unwrap_or_default();
                        this.profile = Some(profile);
                        this.saved = true;
                        this.store.update(cx, |s, _| s.invalidate_profile_card(&uid));
                    }
                    Ok(Err(e)) => this.error = Some(format!("couldn't save: {e}").into()),
                    Err(e) => this.error = Some(format!("couldn't save: {e}").into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Pick a picture and upload it; it becomes the cover once saved.
    fn choose_cover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("choose a cover photo".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let Ok(task) = this.update(cx, |this, cx| {
                this.busy = true;
                this.error = None;
                cx.notify();
                let backend = Backend::global(cx);
                backend.run({
                    let state = backend.state.clone();
                    async move { profile::upload_media(&*state.core().await?, &path.to_string_lossy()).await }
                })
            }) else {
                return;
            };
            let outcome = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match outcome {
                    Ok(Ok(uploaded)) => {
                        this.cover = uploaded.url;
                        this.saved = false;
                    }
                    Ok(Err(e)) => this.error = Some(format!("couldn't upload that: {e}").into()),
                    Err(e) => this.error = Some(format!("couldn't upload that: {e}").into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.show_settings(None, cx));
    }

    fn account(&mut self, session: &SessionInfo, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let name = session.display_name.clone().unwrap_or_else(|| session.user_id.clone());
        let face = avatar(&session.user_id, &name, session.avatar_url.as_deref(), zpx(64.), cx);

        let identity = card(palette).child(
            h_flex()
                .gap_4()
                .child(face)
                .child(
                    v_flex()
                        .min_w_0()
                        .child(div().font_family(palette.heading_font.clone()).text_size(zpx(24.)).font_weight(FontWeight::SEMIBOLD).child(name))
                        .child(div().text_xs().text_color(palette.text_tertiary).child(session.user_id.clone())),
                ),
        );
        let where_ = card(palette)
            .child(row(palette, "homeserver", session.homeserver.clone()))
            .child(row(palette, "this device", session.device_id.clone()));

        let insecure = session.insecure_storage.then(|| {
            card(palette).border_color(Hsla { a: 0.4, ..palette.idle }).child(div().text_sm().text_color(palette.text_secondary).child(
                "no system keychain was available, so your access token and encryption keys are in a file readable only by your user account. anyone who can read your home directory can read them.",
            ))
        });

        let sign_out = card(palette)
            .child(div().text_sm().text_color(palette.text_secondary).child(
                "signing out keeps your local encryption keys, so you can sign back in and still read your history.",
            ))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(Button::new("sign-out").ghost().label("sign out").on_click(cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |s, cx| s.sign_out(false, cx))
                    })))
                    .child({
                        let button = Button::new("sign-out-wipe").label(if self.confirm_wipe { "yes — erase everything" } else { "sign out and erase keys" });
                        let button = if self.confirm_wipe { button.danger() } else { button.ghost() };
                        button.on_click(cx.listener(|this, _, _, cx| {
                            if this.confirm_wipe {
                                this.store.update(cx, |s, cx| s.sign_out(true, cx));
                            } else {
                                this.confirm_wipe = true;
                                cx.notify();
                            }
                        }))
                    }),
            )
            .when(self.confirm_wipe, |c| {
                c.child(div().text_sm().text_color(palette.danger).child(
                    "this deletes the encrypted store on this machine. any messages whose keys aren't in your key backup become permanently unreadable — including for you.",
                ))
            });

        v_flex()
            .gap_4()
            .child(heading(palette, "account"))
            .child(identity)
            .child(where_)
            .child(heading(palette, "profile"))
            .child(self.profile_editor(palette, cx))
            .children(insecure)
            .child(heading(palette, "sign out"))
            .child(sign_out)
            .into_any_element()
    }

    fn profile_editor(&mut self, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        if self.profile.is_none() {
            return card(palette).child(div().text_sm().text_color(palette.text_tertiary).child("loading…")).into_any_element();
        }
        let preview = (!self.cover.is_empty()).then(|| Media::image(&self.cover, Some((1120, 280)), cx)).flatten();
        let cover = div()
            .h(zpx(96.))
            .w_full()
            .rounded(zpx(14.))
            .overflow_hidden()
            .border_1()
            .border_color(palette.border_subtle)
            .bg(palette.inset)
            .flex()
            .items_center()
            .justify_center()
            .map(|d| match preview {
                // Rounded itself: gpui clips children to a rectangle.
                Some(image) => d.child(img(image).size_full().rounded(zpx(13.)).object_fit(gpui::ObjectFit::Cover)),
                None => d.child(div().text_xs().text_color(palette.text_tertiary).child(if self.cover.is_empty() { "no cover yet" } else { "loading…" })),
            });
        let dirty = self.changes(cx).is_some();

        card(palette)
            .child(field(palette, "cover photo", Some("shown behind your avatar on your profile card.")))
            .child(cover)
            .child(
                h_flex()
                    .gap_2()
                    .child(Button::new("cover-choose").ghost().label("choose an image").disabled(self.busy).on_click(cx.listener(|this, _, window, cx| this.choose_cover(window, cx))))
                    .when(!self.cover.is_empty(), |row| {
                        row.child(Button::new("cover-remove").ghost().label("remove").disabled(self.busy).on_click(cx.listener(|this, _, _, cx| {
                            this.cover.clear();
                            this.saved = false;
                            cx.notify();
                        })))
                    }),
            )
            .child(field(palette, "status", Some("a short line — what you're up to.")))
            .child(Input::new(&self.status))
            .child(field(palette, "bio", None))
            .child(Textarea::new(&self.bio))
            .children(self.error.clone().map(|e| div().text_sm().text_color(palette.danger).child(e)))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_3()
                    .child(Button::new("profile-save").primary().label("save").loading(self.busy).disabled(!dirty || self.busy).on_click(cx.listener(|this, _, window, cx| this.save(window, cx))))
                    .when(self.saved && !dirty, |row| row.child(div().text_sm().text_color(palette.accent).child("saved~")))
                    .when(cfg!(desktop), |row| row.child(div().flex_1()))
                    .child(div().min_w_0().text_xs().text_color(palette.text_tertiary).child("public and federated — anyone who can see you can read this")),
            )
            .into_any_element()
    }

    fn notifications(&mut self, prefs: &Prefs, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let toggle = |id: &'static str, title: &'static str, detail: &'static str, on: bool, set: fn(&mut Prefs, bool), cx: &mut Context<Self>| {
            h_flex()
                .gap_3()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().child(title))
                        .child(div().text_xs().text_color(palette.text_tertiary).child(detail)),
                )
                .child(Switch::new(id).checked(on).on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    let checked = *checked;
                    this.store.update(cx, |s, cx| s.update_prefs(|p| set(p, checked), cx));
                })))
        };
        let banners = card(palette)
            .child(toggle("notify-messages", "messages", "uses your account's push rules, so muted rooms stay quiet", prefs.notify_messages, |p, on| p.notify_messages = on, cx))
            .child(toggle("notify-calls", "calls", "when a call starts in one of your rooms", prefs.notify_calls, |p, on| p.notify_calls = on, cx))
            .child(toggle(
                "notify-focused",
                "notify while i'm here",
                "off: no banner for the room you're already reading",
                prefs.notify_when_focused,
                |p, on| p.notify_when_focused = on,
                cx,
            ));

        let picker = |kind: Kind, current: &str, cx: &mut Context<Self>| {
            let list = match kind {
                Kind::Message => MESSAGE_SOUNDS,
                Kind::Call => CALL_SOUNDS,
            };
            let ids = list.iter().map(|s| s.id).chain([NONE]);
            h_flex().flex_wrap().gap_2().children(ids.map(|id| {
                let selected = id == current;
                div()
                    .id(SharedString::from(format!("sound-{kind:?}-{id}")))
                    .px_3()
                    .py_1()
                    .rounded_full()
                    .border_1()
                    .border_color(if selected { palette.accent } else { palette.border })
                    .bg(if selected { Hsla { a: 0.15, ..palette.accent } } else { palette.raised })
                    .text_sm()
                    .cursor_pointer()
                    .child(id)
                    // Choosing one plays it, so you know what you picked.
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.store.update(cx, |s, cx| {
                            s.update_prefs(
                                |p| match kind {
                                    Kind::Message => p.message_sound = id.to_owned(),
                                    Kind::Call => p.call_sound = id.to_owned(),
                                },
                                cx,
                            )
                        });
                        let volume = this.store.read(cx).prefs.notification_volume;
                        sounds::play(kind, id, volume);
                    }))
            }))
        };
        let sounds = card(palette)
            .child(field(palette, "message sound", Some("played when a message arrives you'd be pinged for.")))
            .child(picker(Kind::Message, &prefs.message_sound, cx))
            .child(field(palette, "call sound", Some("played when someone starts a call.")))
            .child(picker(Kind::Call, &prefs.call_sound, cx))
            .child(field(palette, "volume", None))
            .child(
                h_flex()
                    .gap_3()
                    .child(div().flex_1().child(Slider::new(&self.volume)))
                    .child(div().w(zpx(40.)).text_sm().text_color(palette.text_secondary).child(format!("{:.0}%", prefs.notification_volume * 100.0))),
            );

        v_flex()
            .gap_4()
            .child(heading(palette, "notifications"))
            .child(banners)
            .child(heading(palette, "sounds"))
            .child(sounds)
            .into_any_element()
    }

    /// Ask the system for microphones and speakers, off the UI thread.
    /// Keep the microphone meter and the camera preview running on the
    /// devices chosen now.
    fn run_previews(&mut self, cx: &mut Context<Self>) {
        let prefs = self.store.read(cx).prefs.clone();
        if self.meter.as_ref().is_none_or(|m| m.device != prefs.audio_input) {
            self.meter = Some(Preview::open(
                prefs.audio_input.clone(),
                {
                    let threshold = if prefs.push_to_talk { horo_rtc::audio::gate::GATE_OFF_DB } else { prefs.input_sensitivity };
                    move |device| horo_rtc::voice::Meter::start(device, threshold).map_err(|e| e.to_string())
                },
                |this| &mut this.meter,
                cx,
            ));
        }
        #[cfg(camera)]
        {
            if self.cameras.is_none() {
                self.cameras = Some(Vec::new());
                let task = cx.background_spawn(async move { crate::camera::cameras() });
                cx.spawn(async move |this, cx| {
                    let found = task.await;
                    let _ = this.update(cx, |this, cx| {
                        this.cameras = Some(found.into_iter().map(|c| DeviceInfo { id: c.id, name: c.name, is_default: c.is_default }).collect());
                        cx.notify();
                    });
                })
                .detach();
            }
            match crate::camera::allowed() {
                Some(true) => {
                    if self.camera.as_ref().is_none_or(|c| c.device != prefs.video_input) {
                        self.camera = Some(Preview::open(prefs.video_input.clone(), crate::camera::Camera::start, |this| &mut this.camera, cx));
                    }
                }
                // The system asks; the next frame sees the answer.
                None if !self.camera_asked => {
                    self.camera_asked = true;
                    crate::camera::ask(|_| {});
                }
                _ => {}
            }
        }
    }

    fn stop_previews(&mut self) {
        self.meter = None;
        self.loopback = None;
        #[cfg(camera)]
        {
            self.camera = None;
        }
    }

    fn list_devices(&mut self, cx: &mut Context<Self>) {
        let task = cx.background_spawn(async move { (horo_rtc::devices::inputs().unwrap_or_default(), horo_rtc::devices::outputs().unwrap_or_default()) });
        cx.spawn(async move |this, cx| {
            let devices = task.await;
            let _ = this.update(cx, |this, cx| {
                this.devices = Some(devices);
                cx.notify();
            });
        })
        .detach();
    }

    fn voice(&mut self, prefs: &Prefs, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let Some((inputs, outputs)) = self.devices.clone() else {
            return v_flex()
                .gap_4()
                .child(heading(palette, "media"))
                .child(card(palette).child(div().text_sm().text_color(palette.text_tertiary).child("looking for devices…")))
                .into_any_element();
        };
        // "system default" first, chosen when nothing is saved or the saved
        // device isn't plugged in: that's what a call falls back to.
        let picker = |key: &'static str, list: &[DeviceInfo], saved: &Option<String>, set: fn(&mut Prefs, Option<String>), cx: &mut Context<Self>| {
            let saved_present = saved.as_ref().filter(|id| list.iter().any(|d| &d.id == *id));
            let default_name = list.iter().find(|d| d.is_default).map(|d| d.name.clone());
            let mut rows = vec![(None, match default_name {
                Some(name) => format!("system default ({name})"),
                None => "system default".to_owned(),
            })];
            rows.extend(list.iter().map(|d| (Some(d.id.clone()), d.name.clone())));
            v_flex().gap(zpx(2.)).children(rows.into_iter().enumerate().map(|(i, (id, name))| {
                let selected = id.as_ref() == saved_present;
                h_flex()
                    .id(SharedString::from(format!("{key}-{i}")))
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(zpx(10.))
                    .cursor_pointer()
                    .when(selected, |d| d.bg(palette.raised))
                    .hover(|d| d.bg(palette.raised))
                    .child(div().flex_none().size(zpx(10.)).rounded_full().border_2().border_color(if selected { palette.accent } else { palette.border_strong }).when(selected, |d| d.bg(palette.accent)))
                    .child(div().truncate().text_sm().child(name))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let id = id.clone();
                        this.store.update(cx, |s, cx| s.update_prefs(|p| set(p, id), cx));
                    }))
            }))
        };
        let in_call = self.store.read(cx).call.is_some();
        v_flex()
            .gap_4()
            .child(heading(palette, "media"))
            .child(
                card(palette)
                    .child(field(palette, "output device", Some("where you hear everyone else.")))
                    .child(picker("output", &outputs, &prefs.audio_output, |p, id| p.audio_output = id, cx))
                    .child(field(palette, "input device", Some("the microphone other people hear.")))
                    .child(picker("input", &inputs, &prefs.audio_input, |p, id| p.audio_input = id, cx))
                    .child(self.meter_bar(palette, cx))
                    .when(inputs.is_empty(), |c| {
                        c.child(div().text_sm().text_color(palette.idle).child("no microphones found — check that horo has permission in system settings."))
                    })
                    .when(in_call, |c| c.child(div().text_xs().text_color(palette.text_tertiary).child("changes apply to the call you're in straight away.")))
                    .child(
                        h_flex()
                            .child(Button::new("devices-refresh").ghost().label("look again").on_click(cx.listener(|this, _, _, cx| {
                                this.devices = None;
                                this.list_devices(cx);
                                cx.notify();
                            }))),
                    ),
            )
            .children(self.camera_card(prefs, palette, cx))
            // A phone sends its camera, never its screen.
            .when(cfg!(desktop), |d| d.child(
                card(palette)
                    .child(field(palette, "screen sharing", Some("resolution and frame rate when you share your screen.")))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_2()
                            .children(crate::prefs::ScreenQuality::ALL.into_iter().enumerate().map(|(i, q)| {
                                let on = prefs.screen_quality == q;
                                div()
                                    .id(("screen-quality", i))
                                    .px_3()
                                    .py(zpx(6.))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(if on { palette.accent } else { palette.border })
                                    .when(on, |d| d.bg(gpui::Hsla { a: 0.12, ..palette.accent }))
                                    .text_xs()
                                    .text_color(if on { palette.text } else { palette.text_secondary })
                                    .cursor_pointer()
                                    .hover(|d| d.text_color(palette.text))
                                    .child(q.label())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.update(cx, |s, cx| s.update_prefs(|p| p.screen_quality = q, cx));
                                    }))
                            })),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .pt_1()
                            .child(div().text_xs().text_color(palette.text_secondary).child("share system audio with screen"))
                            .child(
                                Switch::new("share-screen-audio")
                                    .checked(prefs.share_screen_audio)
                                    .on_click(cx.listener(|this, on, _, cx| {
                                        let on = *on;
                                        this.store.update(cx, |s, cx| s.update_prefs(|p| p.share_screen_audio = on, cx));
                                    })),
                            ),
                    ),
            ))
            .child(self.encoding_card(prefs, palette, in_call, cx))
            // Nor a key to hold.
            .when(cfg!(desktop), |d| d.child(
                card(palette)
                    .child(field(palette, "input mode", Some("voice activity sends whenever you speak; push-to-talk sends while holding the key.")))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_2()
                            .children([(false, "voice activity"), (true, "push-to-talk")].into_iter().enumerate().map(|(i, (ptt, label))| {
                                let on = prefs.push_to_talk == ptt;
                                div()
                                    .id(("input-mode", i))
                                    .px_3()
                                    .py(zpx(6.))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(if on { palette.accent } else { palette.border })
                                    .when(on, |d| d.bg(gpui::Hsla { a: 0.12, ..palette.accent }))
                                    .text_xs()
                                    .text_color(if on { palette.text } else { palette.text_secondary })
                                    .cursor_pointer()
                                    .hover(|d| d.text_color(palette.text))
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !ptt {
                                            this.recording_ptt = false;
                                        }
                                        let threshold = if ptt {
                                            horo_rtc::audio::gate::GATE_OFF_DB
                                        } else {
                                            this.store.read(cx).prefs.input_sensitivity
                                        };
                                        if let Some(Preview { state: PreviewState::Live(meter), .. }) = &this.meter {
                                            meter.set_threshold(threshold);
                                        }
                                        if let Some(lb) = &this.loopback {
                                            lb.set_threshold(threshold);
                                        }
                                        this.store.update(cx, |s, cx| s.update_prefs(|p| p.push_to_talk = ptt, cx));
                                    }))
                            })),
                    )
                    .when(prefs.push_to_talk, |c| {
                        let recording = self.recording_ptt;
                        let key_label = format_ptt_key(&prefs.ptt_key);
                        let delay_choices = [(0u32, "0 ms"), (200u32, "200 ms"), (500u32, "500 ms")];
                        c.child(
                            v_flex()
                                .gap(zpx(6.))
                                .child(div().text_xs().text_color(palette.text_tertiary).child("shortcut"))
                                .child(
                                    h_flex()
                                        .id("ptt-keybind-box")
                                        .items_center()
                                        .justify_between()
                                        .gap_3()
                                        .max_w(zpx(340.))
                                        .px(space(12.))
                                        .py(zpx(8.))
                                        .rounded(corner(10.))
                                        .bg(if recording { gpui::Hsla { a: 0.10, ..palette.danger } } else { palette.inset })
                                        .border_1()
                                        .border_color(if recording { palette.danger } else { palette.border })
                                        .cursor_pointer()
                                        .hover(|d| {
                                            d.border_color(if recording { palette.danger } else { palette.accent })
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.recording_ptt = !this.recording_ptt;
                                            if this.recording_ptt {
                                                this.focus.focus(window, cx);
                                            }
                                            cx.notify();
                                        }))
                                        .child(if recording {
                                            h_flex()
                                                .items_center()
                                                .gap_2()
                                                .child(div().size(zpx(8.)).rounded_full().bg(palette.danger))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(palette.text)
                                                        .child("press any key…"),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(palette.text_tertiary)
                                                        .child("esc to cancel"),
                                                )
                                                .into_any_element()
                                        } else {
                                            h_flex()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .px(space(8.))
                                                        .py(zpx(3.))
                                                        .rounded(corner(6.))
                                                        .bg(palette.raised)
                                                        .border_1()
                                                        .border_color(palette.border)
                                                        .text_xs()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(palette.text)
                                                        .child(key_label),
                                                )
                                                .into_any_element()
                                        })
                                        .child(
                                            div()
                                                .px(space(8.))
                                                .py(zpx(4.))
                                                .rounded(corner(6.))
                                                .bg(if recording { palette.danger } else { palette.raised })
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if recording { gpui::white() } else { palette.text_secondary })
                                                .child(if recording { "stop" } else { "edit keybind" }),
                                        ),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(div().text_xs().text_color(palette.text_tertiary).child("release delay:"))
                                .children(delay_choices.into_iter().enumerate().map(|(i, (ms, label))| {
                                    let on = prefs.ptt_release_ms == ms;
                                    div()
                                        .id(("ptt-delay", i))
                                        .px_2p5()
                                        .py(zpx(4.))
                                        .rounded_full()
                                        .border_1()
                                        .border_color(if on { palette.accent } else { palette.border })
                                        .when(on, |d| d.bg(gpui::Hsla { a: 0.12, ..palette.accent }))
                                        .text_xs()
                                        .text_color(if on { palette.text } else { palette.text_secondary })
                                        .cursor_pointer()
                                        .child(label)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.store.update(cx, |s, cx| s.update_prefs(|p| p.ptt_release_ms = ms, cx));
                                        }))
                                })),
                        )
                    }),
            ))
            .child(
                card(palette)
                    .child(field(palette, "mic test", Some("hear your microphone through your speaker with the noise gate applied.")))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("mic-loopback-toggle")
                                    .when(self.loopback.is_some(), |b| b.danger())
                                    .when(self.loopback.is_none(), |b| b.ghost())
                                    .label(if self.loopback.is_some() { "stop testing" } else { "let's check" })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if this.loopback.take().is_some() {
                                            cx.notify();
                                            return;
                                        }
                                        let prefs = this.store.read(cx).prefs.clone();
                                        let threshold = if prefs.push_to_talk { horo_rtc::audio::gate::GATE_OFF_DB } else { prefs.input_sensitivity };
                                        match horo_rtc::voice::Loopback::start(
                                            prefs.audio_input.as_deref(),
                                            prefs.audio_output.as_deref(),
                                            threshold,
                                        ) {
                                            Ok(lb) => {
                                                this.loopback = Some(lb);
                                                this.error = None;
                                            }
                                            Err(e) => {
                                                this.error = Some(format!("couldn't start mic test: {e}").into());
                                            }
                                        }
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                card(palette)
                    .child(field(
                        palette,
                        "attenuation",
                        Some("how much screen-share audio ducks while someone is speaking in a call."),
                    ))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_3()
                            .child(div().flex_1().child(Slider::new(&self.attenuation)))
                            .child(
                                div()
                                    .w(zpx(40.))
                                    .font_family(palette.mono_font.clone())
                                    .text_xs()
                                    .text_color(palette.text_secondary)
                                    .child(format!("{:.0}%", prefs.audio_attenuation * 100.)),
                            ),
                    )
                    .child(field(
                        palette,
                        "soundboard volume",
                        Some("loudness of soundboard clips played in calls."),
                    ))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_3()
                            .child(div().flex_1().child(Slider::new(&self.soundboard_volume)))
                            .child(
                                div()
                                    .w(zpx(40.))
                                    .font_family(palette.mono_font.clone())
                                    .text_xs()
                                    .text_color(palette.text_secondary)
                                    .child(format!("{:.0}%", prefs.soundboard_volume * 100.)),
                            ),
                    ),
            )
            .child(div().text_xs().text_color(palette.text_tertiary).child(
                "echo cancellation and noise suppression are always on: horo's own, the same on every platform.",
            ))
            .into_any_element()
    }

    /// How loud the chosen microphone is, live, against the noise gate's
    /// threshold: a marker on the meter, dragged with the slider under it,
    /// the bar lit when you'd be heard (as Discord lays out input
    /// sensitivity, the one layout where setting it isn't guesswork).
    /// Mid-call it's the call's own microphone, showing what's sent.
    fn meter_bar(&self, palette: &Palette, cx: &gpui::App) -> AnyElement {
        use horo_rtc::audio::gate::GATE_OFF_DB;
        let state = self.store.read(cx);
        let ptt = state.prefs.push_to_talk;
        let threshold = state.prefs.input_sensitivity;
        let gated = !ptt && threshold > GATE_OFF_DB;
        let from_call = state.call.as_ref().and_then(|c| c.mic);
        let (reading, problem) = match (from_call, self.meter.as_ref().map(|m| &m.state)) {
            (Some(reading), _) => (Some(reading), None),
            (None, Some(PreviewState::Live(meter))) => (Some(meter.reading()), None),
            (None, Some(PreviewState::Failed(why))) => (None, Some(format!("couldn't open the microphone: {why}"))),
            _ => (None, Some("opening the microphone…".to_owned())),
        };
        let muted = state.call.as_ref().is_some_and(|c| c.muted);
        // Where a level lands on the meter, 0 to 1.
        let at = |db: f32| (db.clamp(GATE_OFF_DB, 0.) - GATE_OFF_DB) / -GATE_OFF_DB;
        let level = reading.map_or(0., |r| at(r.level));
        let open = reading.is_some_and(|r| r.open) || !gated;
        let hint = problem.unwrap_or_else(|| {
            if ptt {
                if muted {
                    "push-to-talk is on — hold your key to send all microphone audio without a noise gate.".to_owned()
                } else {
                    "push-to-talk is on — all microphone audio is sent while holding the key, without a noise gate.".to_owned()
                }
            } else if muted {
                "you're muted in the call, so nothing is sent whatever the meter says.".to_owned()
            } else if gated {
                "anything quieter than the marker is cut. talk normally: the bar lights up when you'd be heard. drag it all the way left to let everything through.".to_owned()
            } else {
                "everything gets through. to cut out background noise, stay quiet and drag the marker just past where the bar stops.".to_owned()
            }
        });
        let label = if ptt {
            "input level".to_owned()
        } else if gated {
            format!("input sensitivity — {threshold:.0} db")
        } else {
            "input sensitivity — −∞ db".to_owned()
        };
        v_flex()
            .gap_1()
            .pt_1()
            .child(div().text_sm().font_weight(gpui::FontWeight::MEDIUM).child(label))
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_1()
                            .child(
                                div()
                                    .relative()
                                    .h(zpx(14.))
                                    .w_full()
                                    .rounded_full()
                                    .bg(palette.inset)
                                    .border_1()
                                    .border_color(palette.border_subtle)
                                    .overflow_hidden()
                                    .child(div().h_full().w(gpui::relative(level)).rounded_full().bg(if open { palette.accent } else { palette.idle }).when(!open, |d| d.opacity(0.7)))
                                    .when(gated, |d| d.child(div().absolute().top_0().bottom_0().left(gpui::relative(at(threshold))).w(zpx(2.)).bg(palette.text))),
                            )
                            .when(!ptt, |d| d.child(Slider::new(&self.sensitivity))),
                    )
                    .when(gated, |d| {
                        d.child(
                            div()
                                .w(zpx(58.))
                                .flex_none()
                                .text_right()
                                .font_family(crate::theme::MONO_FONT)
                                .text_xs()
                                .text_color(if open { palette.accent } else { palette.text_tertiary })
                                .child(if open { "sending" } else { "gated" }),
                        )
                    }),
            )
            .child(div().text_xs().text_color(palette.text_tertiary).child(hint))
            .into_any_element()
    }

    /// The camera picker, with what the chosen camera sees.
    #[cfg(camera)]
    fn camera_card(&mut self, prefs: &Prefs, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let cameras = self.cameras.clone().unwrap_or_default();
        let picture: AnyElement = match crate::camera::allowed() {
            Some(false) if cfg!(target_os = "android") => message(palette, "horo isn't allowed to use the camera — allow it for horo in the phone's settings."),
            Some(false) => message(palette, "horo isn't allowed to use the camera — allow it in system settings › privacy & security › camera."),
            None => message(palette, "asking for the camera…"),
            Some(true) => match self.camera.as_mut().map(|c| &mut c.state) {
                Some(PreviewState::Live(camera)) => match preview_picture(camera, cx) {
                    Some(picture) => picture,
                    None => message(palette, "waiting for the camera…"),
                },
                Some(PreviewState::Failed(why)) => message(palette, &format!("couldn't open the camera: {why}")),
                _ => message(palette, "opening the camera…"),
            },
        };
        let saved_present = prefs.video_input.as_ref().filter(|id| cameras.iter().any(|d| &d.id == *id));
        let default_name = cameras.iter().find(|d| d.is_default).map(|d| d.name.clone());
        let mut rows = vec![(None, match default_name {
            Some(name) => format!("system default ({name})"),
            None => "system default".to_owned(),
        })];
        rows.extend(cameras.iter().map(|d| (Some(d.id.clone()), d.name.clone())));
        let list = v_flex().gap(zpx(2.)).children(rows.into_iter().enumerate().map(|(i, (id, name))| {
            let selected = id.as_ref() == saved_present;
            h_flex()
                .id(SharedString::from(format!("camera-{i}")))
                .gap_2()
                .px_3()
                .py_2()
                .rounded(zpx(10.))
                .cursor_pointer()
                .when(selected, |d| d.bg(palette.raised))
                .hover(|d| d.bg(palette.raised))
                .child(div().flex_none().size(zpx(10.)).rounded_full().border_2().border_color(if selected { palette.accent } else { palette.border_strong }).when(selected, |d| d.bg(palette.accent)))
                .child(div().truncate().text_sm().child(name))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let id = id.clone();
                    this.store.update(cx, |s, cx| s.update_prefs(|p| p.video_input = id, cx));
                }))
        }));
        Some(
            card(palette)
                .child(field(palette, "camera", Some("what people see in video calls.")))
                .child(
                    div()
                        .w(zpx(PREVIEW_W))
                        .h(zpx(PREVIEW_H))
                        .rounded(zpx(14.))
                        .overflow_hidden()
                        .bg(palette.inset)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(picture),
                )
                .when(cameras.is_empty() && self.cameras.is_some(), |c| c.child(div().text_sm().text_color(palette.idle).child("no cameras found.")))
                .child(list)
                .into_any_element(),
        )
    }

    #[cfg(not(camera))]
    fn camera_card(&mut self, _prefs: &Prefs, _palette: &Palette, _cx: &mut Context<Self>) -> Option<AnyElement> {
        None
    }

    /// Hardware H.264 for outgoing video, where the GPU can encode it.
    fn encoding_card(&self, prefs: &Prefs, palette: &Palette, in_call: bool, cx: &mut Context<Self>) -> AnyElement {
        let available = horo_rtc::video::hardware_h264_available();
        card(palette)
            .child(field(
                palette,
                "hardware video encoding",
                Some("send your camera and screen as H.264 on the GPU instead of VP8 on the CPU. much lighter. anyone watching who can't decode H.264 gets a VP8 copy, made only while they watch."),
            ))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .pt_1()
                    .child(div().text_xs().text_color(palette.text_secondary).child(if available {
                        format!("use {}", horo_rtc::video::platform_hardware_backend())
                    } else {
                        "no hardware encoder found on this machine".to_owned()
                    }))
                    .when(available, |row| {
                        row.child(Switch::new("hardware-video-encoding").checked(prefs.hardware_video_encoding).on_click(cx.listener(|this, on, _, cx| {
                            let on = *on;
                            this.store.update(cx, |s, cx| s.update_prefs(|p| p.hardware_video_encoding = on, cx));
                        })))
                    }),
            )
            .when(in_call && available, |c| c.child(div().text_xs().text_color(palette.text_tertiary).child("takes effect from your next call.")))
            .into_any_element()
    }

    /// The same news as the update banner, and a way to ask.
    fn updates(&self, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        use crate::store::UpdateState;
        let state = self.store.read(cx).update.clone();
        let offer = crate::views::shell::update_offer(&state, &self.store, "update-settings");
        let (line, warn) = match (&state, &offer) {
            (_, Some((line, _))) => (line.clone(), false),
            (UpdateState::Checking, _) => ("looking for a new version…".to_owned(), false),
            (UpdateState::UpToDate, _) => ("you're on the latest version~".to_owned(), false),
            (UpdateState::Failed(e), _) => (format!("couldn't look for a new version: {e}"), true),
            _ => ("checked automatically every hour".to_owned(), false),
        };
        let action = match offer.and_then(|(_, button)| button) {
            Some(button) => button,
            None => {
                let checking = state == UpdateState::Checking;
                Button::new("update-check")
                    .small()
                    .ghost()
                    .label(if checking { "checking…" } else { "check now" })
                    .disabled(checking)
                    .on_click(cx.listener(|this, _, _, cx| this.store.update(cx, |s, cx| s.check_for_update(true, cx))))
            }
        };
        card(palette)
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_size(zpx(13.5)).text_color(palette.text).child("updates"))
                            .child(div().mt_1().text_xs().line_height(gpui::relative(1.5)).text_color(if warn { palette.idle } else { palette.text_tertiary }).child(line)),
                    )
                    .child(action),
            )
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .pt_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .line_height(gpui::relative(1.5))
                            .text_color(palette.text_secondary)
                            .child("install updates by themselves and restart into them while you're away (never mid-call), right back where you were"),
                    )
                    .child(Switch::new("auto-update").checked(self.store.read(cx).prefs.auto_update).on_click(cx.listener(|this, on, _, cx| {
                        let on = *on;
                        this.store.update(cx, |s, cx| s.update_prefs(|p| p.auto_update = on, cx));
                    }))),
            )
            .into_any_element()
    }

    /// Theme, accent, shade and contrast; the font; message text; zoom.
    fn appearance(&mut self, prefs: &crate::prefs::Prefs, palette: &Palette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        use crate::theme::{Accent, Contrast, FONT_PRESETS, Shade, ThemeName, corner, space, text};
        // A shortcut's zoom moves the slider too.
        if (self.zoom.read(cx).value().start() - prefs.zoom).abs() > f32::EPSILON {
            let zoom = prefs.zoom;
            self.zoom.update(cx, |s, cx| s.set_value(zoom, window, cx));
        }

        let set = |change: fn(&mut crate::prefs::Prefs, u8), value: u8| {
            move |this: &mut Settings, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Settings>| {
                this.store.update(cx, |s, cx| s.set_appearance(|p| change(p, value), cx));
            }
        };
        let chip = |id: SharedString, words: String, on: bool| {
            div()
                .id(id)
                .px(space(12.))
                .py(space(6.))
                .rounded_full()
                .border_1()
                .border_color(if on { palette.accent } else { palette.border })
                .when(on, |d| d.bg(gpui::Hsla { a: 0.12, ..palette.accent }))
                .text_size(text(12.5))
                .text_color(if on { palette.text } else { palette.text_secondary })
                .cursor_pointer()
                .hover(|d| d.text_color(palette.text))
                .child(words)
        };

        let themes = h_flex().flex_wrap().items_stretch().gap_2().children(ThemeName::ALL.into_iter().enumerate().map(|(i, t)| {
            let on = prefs.custom_theme.is_none() && prefs.theme == t;
            v_flex()
                .id(("theme", i))
                .flex_1()
                .min_w(zpx(150.))
                .gap_1()
                .p(space(12.))
                .rounded(corner(14.))
                .border_1()
                .border_color(if on { palette.accent } else { palette.border })
                .bg(if on { palette.raised } else { palette.inset })
                .cursor_pointer()
                .child(div().font_family(palette.heading_font.clone()).text_size(crate::theme::heading(15.)).child(t.label()))
                .child(div().text_size(text(11.5)).text_color(palette.text_tertiary).child(t.hint()))
                .on_click(cx.listener(set(
                    |p, v| {
                        p.theme = ThemeName::ALL[v as usize];
                        p.custom_theme = None;
                    },
                    i as u8,
                )))
        }));

        let data_dir = Backend::global(cx).data_dir.clone();
        let custom_themes = crate::theme::list_custom_themes(&data_dir);
        let custom_theme_cards = (!custom_themes.is_empty()).then(|| {
            h_flex().flex_wrap().gap_2().children(custom_themes.into_iter().enumerate().map(|(i, ct)| {
                let on = prefs.custom_theme.as_deref() == Some(ct.id.as_str());
                let mut preview = crate::theme::Palette::build(&crate::theme::Appearance {
                    theme: ct.file.base.unwrap_or(prefs.theme),
                    ..prefs.appearance()
                });
                preview.apply_custom(&ct.file);
                let ct_id = ct.id.clone();
                let dots = h_flex()
                    .gap(zpx(4.))
                    .children([preview.app, preview.card, preview.accent, preview.text].into_iter().map(|c| {
                        div().size(zpx(10.)).rounded_full().bg(c).border_1().border_color(palette.border_subtle)
                    }));
                v_flex()
                    .id(("custom-theme", i))
                    .min_w(zpx(150.))
                    .flex_1()
                    .gap_1()
                    .p(space(10.))
                    .rounded(corner(12.))
                    .border_1()
                    .border_color(if on { palette.accent } else { palette.border })
                    .bg(if on { palette.raised } else { palette.inset })
                    .cursor_pointer()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(div().truncate().font_family(palette.heading_font.clone()).text_size(crate::theme::heading(14.)).child(ct.name))
                            .child(dots),
                    )
                    .children(ct.description.map(|d| div().truncate().text_size(text(11.)).text_color(palette.text_tertiary).child(d)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let id = ct_id.clone();
                        this.store.update(cx, |s, cx| s.set_appearance(|p| p.custom_theme = Some(id), cx));
                    }))
            }))
        });
        let (dir_open, dir_template) = (data_dir.clone(), data_dir);
        let custom_theme_actions = h_flex()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new("custom-theme-open-dir")
                    .ghost()
                    .label("open themes folder")
                    .on_click(cx.listener(move |_, _, _, _| {
                        let dir = crate::theme::themes_dir(&dir_open);
                        let _ = std::fs::create_dir_all(&dir);
                        #[cfg(target_os = "macos")]
                        let _ = std::process::Command::new("open").arg(&dir).spawn();
                        #[cfg(target_os = "windows")]
                        let _ = std::process::Command::new("explorer").arg(&dir).spawn();
                        #[cfg(target_os = "linux")]
                        let _ = std::process::Command::new("xdg-open").arg(&dir).spawn();
                    })),
            )
            .child(
                Button::new("custom-theme-example")
                    .ghost()
                    .label("create example.toml")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match crate::theme::write_example_theme(&dir_template) {
                            Ok(_) => {
                                this.store.update(cx, |s, cx| {
                                    s.set_appearance(|p| p.custom_theme = Some("catppuccin-mocha".to_owned()), cx);
                                });
                            }
                            Err(e) => {
                                this.error = Some(format!("couldn't write example theme: {e}").into());
                                cx.notify();
                            }
                        }
                    })),
            )
            .child(
                Button::new("custom-theme-reload")
                    .ghost()
                    .label("reload")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |s, cx| s.set_appearance(|_| {}, cx));
                        cx.notify();
                    })),
            );

        let swatches = h_flex().gap_3().children(Accent::ALL.into_iter().enumerate().map(|(i, a)| {
            let on = prefs.accent == a;
            let colour = crate::theme::Palette::build(&crate::theme::Appearance { accent: a, ..prefs.appearance() }).accent;
            v_flex()
                .id(("accent", i))
                .items_center()
                .gap_1()
                .cursor_pointer()
                .child(div().size(zpx(26.)).rounded_full().bg(colour).border_2().border_color(if on { palette.text } else { gpui::transparent_black() }))
                .child(div().text_size(text(11.)).text_color(if on { palette.text } else { palette.text_tertiary }).child(a.label(prefs.theme)))
                .on_click(cx.listener(set(|p, v| p.accent = Accent::ALL[v as usize], i as u8)))
        }));

        let shades = h_flex().gap_2().flex_wrap().children(Shade::ALL.into_iter().enumerate().map(|(i, v)| {
            chip(SharedString::from(format!("shade-{i}")), v.label().into(), prefs.shade == v)
                .on_click(cx.listener(set(|p, v| p.shade = Shade::ALL[v as usize], i as u8)))
        }));
        let contrasts = h_flex().gap_2().children(Contrast::ALL.into_iter().enumerate().map(|(i, v)| {
            chip(SharedString::from(format!("contrast-{i}")), v.label().into(), prefs.contrast == v)
                .on_click(cx.listener(set(|p, v| p.contrast = Contrast::ALL[v as usize], i as u8)))
        }));
        let fonts = h_flex().gap_2().flex_wrap().children(FONT_PRESETS.iter().enumerate().map(|(i, (label, family))| {
            let family = (*family).to_owned();
            chip(SharedString::from(format!("font-{i}")), (*label).into(), prefs.font_family == family).on_click(cx.listener(move |this, _, window, cx| {
                let family = family.clone();
                this.font.update(cx, |s, cx| s.set_value("", window, cx));
                this.store.update(cx, |s, cx| s.set_appearance(|p| p.font_family = family, cx));
            }))
        }));

        let slider_row = |slider: &Entity<SliderState>, value: String| {
            h_flex()
                .gap_3()
                .child(div().flex_1().child(Slider::new(slider)))
                .child(div().w(zpx(52.)).text_sm().text_color(palette.text_secondary).child(value))
        };
        let zoom_changed = (prefs.zoom - 1.).abs() > f32::EPSILON;
        v_flex()
            .gap_4()
            .child(heading(palette, "appearance"))
            .child(
                card(palette)
                    .child(field(palette, "theme", None))
                    .child(themes)
                    // (A phone has no folder to drop one into.)
                    .when(cfg!(desktop), |d| {
                        d.child(field(palette, "custom themes (toml)", Some("drop .toml theme files into the themes folder to customize colors and fonts.")))
                            .children(custom_theme_cards)
                            .child(custom_theme_actions)
                    })
                    .child(field(palette, "accent", None))
                    .child(swatches)
                    .child(field(palette, "shade", Some("how far the surfaces lean toward black.")))
                    .child(shades)
                    .child(field(palette, "contrast", Some("how strongly quiet text and hairlines stand out.")))
                    .child(contrasts),
            )
            .child(
                card(palette)
                    .child(field(palette, "font", Some("what you read in; a name that isn't installed falls back to the theme's.")))
                    .child(fonts)
                    .child(Input::new(&self.font))
                    .child(field(palette, "message text", None))
                    .child(slider_row(&self.text_size, format!("{}px", prefs.message_font_size)))
                    .child(field(palette, "message density", Some("cozy shows avatars and breathing room; compact fits more messages on screen.")))
                    .child(
                        h_flex().gap_2().children([
                            (crate::prefs::TimelineDensity::Cozy, "cozy"),
                            (crate::prefs::TimelineDensity::Compact, "compact"),
                        ].into_iter().map(|(density, label)| {
                            let on = prefs.timeline_density == density;
                            div()
                                .id(SharedString::from(format!("density-{label}")))
                                .px(space(12.))
                                .py(zpx(6.))
                                .rounded(corner(8.))
                                .cursor_pointer()
                                .text_xs()
                                .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                                .bg(if on { gpui::Hsla { a: 0.16, ..palette.accent } } else { palette.inset })
                                .border_1()
                                .border_color(if on { palette.accent } else { palette.border })
                                .text_color(if on { palette.accent } else { palette.text_secondary })
                                .child(label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| {
                                        s.set_appearance(|p| p.timeline_density = density, cx);
                                    });
                                }))
                        })),
                    )
                    .child(
                        div()
                            .p(space(12.))
                            .rounded(corner(12.))
                            .bg(palette.inset)
                            .text_size(crate::theme::message_text())
                            .line_height(gpui::relative(1.55))
                            .child("the quick brown fox jumps over the lazy dog~ ąčęėįšųūž"),
                    )
                    .child(field(palette, "zoom", Some(if cfg!(desktop) { "the whole window: ⌘= and ⌘- step it, ⌘0 puts it back." } else { "everything on screen, text and all." })))
                    .child(
                        h_flex()
                            .gap_3()
                            .child(div().flex_1().child(slider_row(&self.zoom, format!("{:.0}%", prefs.zoom * 100.))))
                            .when(zoom_changed, |row| {
                                row.child(Button::new("zoom-reset").small().ghost().label("reset").on_click(cx.listener(|this, _, _, cx| {
                                    this.store.update(cx, |s, cx| s.zoom(None, cx));
                                })))
                            }),
                    )
                    .child(
                        h_flex()
                            .pt_2()
                            .gap_3()
                            .justify_between()
                            .items_center()
                            .child(field(palette, "link previews", Some("show title and summary cards under pasted URLs, and load KLIPY GIFs by themselves.")).flex_1().min_w_0())
                            .child(Switch::new("link-previews").checked(prefs.link_previews).on_click(cx.listener(|this, checked: &bool, _, cx| {
                                let on = *checked;
                                this.store.update(cx, |s, cx| s.update_prefs(|p| p.link_previews = on, cx));
                            }))),
                    )
                    .when(prefs.link_previews, |c| {
                        c.child(
                            h_flex()
                                .gap_3()
                                .justify_between()
                                .items_center()
                                .child(field(palette, "preview every link in encrypted rooms", Some("when off, only YouTube, SoundCloud, Spotify, Vimeo, TikTok and Reddit links get a card there. the linked site sees your address, and that someone shared the link.")).flex_1().min_w_0())
                                .child(Switch::new("link-previews-encrypted").checked(prefs.link_previews_encrypted).on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    let on = *checked;
                                    this.store.update(cx, |s, cx| s.update_prefs(|p| p.link_previews_encrypted = on, cx));
                                }))),
                        )
                    }),
            )
            .into_any_element()
    }

    fn about(&self, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_4()
            .child(heading(palette, "about"))
            .child(
                card(palette)
                    .child(div().font_family(palette.wordmark_font.clone()).text_size(zpx(36.)).text_color(palette.accent).child("horo"))
                    .child(div().text_sm().text_color(palette.text_secondary).child("a cute matrix client~"))
                    .child(
                        v_flex()
                            .pt_2()
                            .gap_1()
                            .font_family(palette.mono_font.clone())
                            .text_xs()
                            .text_color(palette.text_tertiary)
                            .child(format!("version {} (gpui)", env!("CARGO_PKG_VERSION")))
                            .child("matrix-rust-sdk 0.18 · e2ee via megolm")
                            .child("voice over matrixrtc + livekit, with horo's own media engine"),
                    ),
            )
            // A phone's apps come from its store.
            .when(cfg!(desktop), |d| d.child(self.updates(palette, cx)))
            .into_any_element()
    }
}

/// The camera preview's size: 16:9.
#[cfg(camera)]
const PREVIEW_W: f32 = 320.;
#[cfg(camera)]
const PREVIEW_H: f32 = 180.;

/// What the camera sees, as a mirror shows it, filling the preview.
#[cfg(apple)]
fn preview_picture(camera: &mut crate::camera::Camera, _cx: &mut gpui::App) -> Option<AnyElement> {
    let frame = camera.mirrored_frame()?;
    Some(gpui::surface(frame).w(zpx(PREVIEW_W)).h(zpx(PREVIEW_H)).object_fit(gpui::ObjectFit::Cover).into_any_element())
}

/// What the camera sees, as a mirror shows it, filling the preview.
#[cfg(all(camera, not(apple)))]
fn preview_picture(camera: &mut crate::camera::Camera, cx: &mut gpui::App) -> Option<AnyElement> {
    use gpui::StyledImage as _;
    let image = camera.mirrored_image("settings-camera", cx)?;
    Some(gpui::img(image).w(zpx(PREVIEW_W)).h(zpx(PREVIEW_H)).object_fit(gpui::ObjectFit::Cover).into_any_element())
}

/// A quiet line in the preview's place.
#[cfg(camera)]
fn message(palette: &Palette, text: &str) -> AnyElement {
    div().p_4().text_xs().text_center().text_color(palette.text_tertiary).child(text.to_owned()).into_any_element()
}

impl Render for Settings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = cx.global::<Palette>().clone();
        let store = self.store.read(cx);
        let section = store.settings.unwrap_or(SettingsSection::Account);
        let session = match &store.phase {
            Phase::SignedIn(info) => Some(info.clone()),
            _ => None,
        };

        #[cfg(not(desktop))]
        let showing = !store.settings_list;
        #[cfg(desktop)]
        let showing = true;
        if section == SettingsSection::Voice && showing {
            self.run_previews(cx);
            // The meter and the picture move.
            window.request_animation_frame();
        } else {
            self.stop_previews();
        }
        if section == SettingsSection::Security && self.security.is_none() {
            let store = self.store.clone();
            self.security = Some(cx.new(|cx| Security::new(store, window, cx)));
        }
        if section == SettingsSection::Packs && self.packs.is_none() {
            let store = self.store.clone();
            self.packs = Some(cx.new(|cx| PackSettings::new(store, window, cx)));
        }

        let body: AnyElement = match (section, &session) {
            (SettingsSection::Account, Some(session)) => self.account(session, &palette, cx),
            (SettingsSection::Security, _) => self.security.clone().map(|s| s.into_any_element()).unwrap_or_else(|| div().into_any_element()),
            (SettingsSection::Voice, _) => {
                let prefs = self.store.read(cx).prefs.clone();
                self.voice(&prefs, &palette, cx)
            }
            (SettingsSection::Notifications, _) => {
                let prefs = self.store.read(cx).prefs.clone();
                self.notifications(&prefs, &palette, cx)
            }
            (SettingsSection::Packs, _) => v_flex()
                .gap(space(16.))
                .child(
                    card(&palette)
                        .child(field(
                            &palette,
                            "KLIPY GIF API key",
                            Some("optional free key from partner.klipy.com for GIF search in the emoji & GIF picker."),
                        ))
                        .child(Input::new(&self.klipy_key)),
                )
                .children(self.packs.clone())
                .into_any_element(),
            (SettingsSection::Appearance, _) => {
                let prefs = self.store.read(cx).prefs.clone();
                self.appearance(&prefs, &palette, window, cx)
            }
            (SettingsSection::About, _) => self.about(&palette, cx),
            _ => div().into_any_element(),
        };

        self.frame(section, body, session, &palette, window, cx)
    }
}

impl Settings {
    /// The sections down the left, the open one beside them, in a window over
    /// the app.
    #[cfg(desktop)]
    fn frame(&mut self, section: SettingsSection, body: AnyElement, session: Option<SessionInfo>, palette: &Palette, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        use super::verification::scrim;
        use crate::theme::text;
        use gpui::{KeyDownEvent, MouseDownEvent};
        use gpui_component::tooltip::Tooltip;

        let query = self.search.read(cx).value().trim().to_lowercase();
        let nav_sections: Vec<SettingsSection> = SettingsSection::ALL
            .into_iter()
            .filter(|entry| query.is_empty() || section_matches(*entry, &query))
            .collect();
        let nav_items = v_flex().px(space(10.)).gap(zpx(2.)).children(nav_sections.into_iter().map(|entry| {
            let selected = entry == section;
            h_flex()
                .id(SharedString::from(format!("settings-{}", entry.label())))
                .items_center()
                .gap(space(10.))
                .px(space(10.))
                .py(space(7.))
                .rounded(corner(10.))
                .cursor_pointer()
                .text_size(text(13.5))
                .font_weight(if selected { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                .text_color(if selected { palette.text } else { palette.text_secondary })
                .when(selected, |d| d.bg(palette.raised))
                .hover(|d| d.bg(if selected { palette.raised } else { Hsla { a: 0.55, ..palette.raised } }).text_color(palette.text))
                .child(section_icon(entry).size(zpx(15.)).flex_none().text_color(if selected { palette.accent } else { palette.text_tertiary }))
                .child(div().truncate().child(entry.label()))
                .on_click(cx.listener(move |this, _, _, cx| this.store.update(cx, |s, cx| s.show_settings(Some(entry), cx))))
        }));

        let footer = session.as_ref().map(|info| {
            let name = info.display_name.clone().unwrap_or_else(|| info.user_id.clone());
            let face = avatar(&info.user_id, &name, info.avatar_url.as_deref(), zpx(28.), cx);
            div().p(space(10.)).border_t_1().border_color(palette.border_subtle).child(
                h_flex()
                    .id("settings-account-footer")
                    .items_center()
                    .gap(space(10.))
                    .px(space(8.))
                    .py(space(6.))
                    .rounded(corner(10.))
                    .cursor_pointer()
                    .hover(|d| d.bg(Hsla { a: 0.55, ..palette.raised }))
                    .on_click(cx.listener(|this, _, _, cx| this.store.update(cx, |s, cx| s.show_settings(Some(SettingsSection::Account), cx))))
                    .child(face)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().text_size(text(12.5)).font_weight(FontWeight::MEDIUM).text_color(palette.text).child(name))
                            .child(div().truncate().text_xs().text_color(palette.text_tertiary).child(info.user_id.clone())),
                    ),
            )
        });

        let nav = v_flex()
            .w(zpx(220.))
            .flex_none()
            .h_full()
            .bg(palette.card)
            .border_r_1()
            .border_color(palette.border_subtle)
            .justify_between()
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .px(space(16.))
                            .pt(space(18.))
                            .pb(space(8.))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text_tertiary)
                            .child("settings"),
                    )
                    .child(
                        h_flex()
                            .mx(space(10.))
                            .mb(space(8.))
                            .px(space(10.))
                            .py(space(4.))
                            .gap(space(6.))
                            .rounded(corner(10.))
                            .bg(palette.inset)
                            .border_1()
                            .border_color(palette.border_subtle)
                            .child(Icon::new(IconName::Search).size(zpx(13.)).text_color(palette.text_tertiary))
                            .child(div().flex_1().min_w_0().text_size(text(12.5)).child(Input::new(&self.search).appearance(false))),
                    )
                    .child(nav_items),
            )
            .children(footer);

        let close_button = div()
            .id("settings-close")
            .absolute()
            .top(space(16.))
            .right(space(16.))
            .size(zpx(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(palette.card)
            .border_1()
            .border_color(palette.border_subtle)
            .cursor_pointer()
            .text_size(text(12.))
            .text_color(palette.text_tertiary)
            .hover(|d| d.bg(palette.raised).border_color(palette.border).text_color(palette.text))
            .tooltip(|window, cx| Tooltip::new("close (esc)").build(window, cx))
            .child("✕")
            .on_click(cx.listener(|this, _, _, cx| this.close(cx)));

        scrim(palette).p(space(28.)).child(
            h_flex()
                .id("settings")
                .track_focus(&self.focus)
                .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if this.recording_ptt {
                        let key = event.keystroke.key.as_str();
                        if key == "escape" {
                            this.recording_ptt = false;
                        } else if !key.is_empty() {
                            let m = event.keystroke.modifiers;
                            let mut parts: Vec<String> = Vec::new();
                            if m.control {
                                parts.push("control".into());
                            }
                            if m.alt {
                                parts.push("alt".into());
                            }
                            if m.shift {
                                parts.push("shift".into());
                            }
                            if m.platform {
                                parts.push("super".into());
                            }
                            parts.push(key.to_lowercase());
                            let normalized = parts.join("+");
                            this.recording_ptt = false;
                            this.store.update(cx, |s, cx| s.update_prefs(|p| p.ptt_key = normalized, cx));
                        }
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    if event.keystroke.key == "escape" {
                        this.close(cx);
                        cx.stop_propagation();
                    }
                }))
                .on_modifiers_changed(cx.listener(|this, event: &gpui::ModifiersChangedEvent, _, cx| {
                    if !this.recording_ptt {
                        return;
                    }
                    let m = event.modifiers;
                    let picked = if m.alt && !m.control && !m.shift && !m.platform {
                        Some("alt")
                    } else if m.control && !m.alt && !m.shift && !m.platform {
                        Some("control")
                    } else if m.shift && !m.alt && !m.control && !m.platform {
                        Some("shift")
                    } else {
                        None
                    };
                    if let Some(key) = picked {
                        this.recording_ptt = false;
                        this.store.update(cx, |s, cx| s.update_prefs(|p| p.ptt_key = key.to_owned(), cx));
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| this.close(cx)))
                .w(zpx(880.))
                .max_w_full()
                .h(zpx(660.))
                .max_h(gpui::relative(0.86))
                .rounded(corner(20.))
                .bg(palette.app)
                .border_1()
                .border_color(palette.border)
                .shadow_lg()
                .overflow_hidden()
                .text_color(palette.text)
                .child(nav)
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(
                            div()
                                .id("settings-content")
                                .size_full()
                                .overflow_y_scroll()
                                .px(space(28.))
                                .pt(space(24.))
                                .pb(space(28.))
                                .child(div().max_w(zpx(580.)).mx_auto().child(body)),
                        )
                        .child(close_button),
                )
                .map(|card| super::motion::rise("settings-card-in", card)),
        )
        .map(|over| super::motion::fade("settings-in", over))
        .into_any_element()
    }

    /// The whole screen: the list of sections, or one of them.
    #[cfg(not(desktop))]
    fn frame(&mut self, section: SettingsSection, body: AnyElement, session: Option<SessionInfo>, palette: &Palette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        use super::pages::{self, Page};
        let listing = self.store.read(cx).settings_list;
        let list = self.pages.shows_list(listing).then(|| self.list(session, palette, cx));
        let page = (!listing).then(|| Page { name: section.label().into(), up: self.pages.from_list.then(|| "settings".into()), body });
        let focus = self.focus.clone();
        pages::frame(self, "settings", &focus, page, list, palette, window, cx).into_any_element()
    }

    /// A phone's list of sections: you, then the rest, with a search over
    /// what's in them.
    #[cfg(not(desktop))]
    fn list(&self, session: Option<SessionInfo>, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let query = self.search.read(cx).value().trim().to_lowercase();
        use super::pages::{chevron, group, pressed, row};
        let you = session.filter(|_| query.is_empty()).map(|info| {
            let name = info.display_name.clone().unwrap_or_else(|| info.user_id.clone());
            let face = avatar(&info.user_id, &name, info.avatar_url.as_deref(), zpx(52.), cx);
            group(palette).child(
                h_flex()
                    .id("settings-you")
                    .gap(zpx(12.))
                    .p(zpx(12.))
                    .rounded(zpx(15.))
                    .active(|d| d.bg(pressed(palette)))
                    .on_click(cx.listener(|this, _, _, cx| this.store.update(cx, |s, cx| s.show_settings(Some(SettingsSection::Account), cx))))
                    .child(face)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().text_size(zpx(17.)).child(name))
                            .child(div().truncate().text_size(zpx(13.)).text_color(palette.text_tertiary).child(info.user_id.clone())),
                    )
                    .child(chevron(palette)),
            )
        });
        let sections: Vec<SettingsSection> = SettingsSection::ALL
            .into_iter()
            .filter(|s| if query.is_empty() { *s != SettingsSection::Account } else { section_matches(*s, &query) })
            .collect();
        let count = sections.len();
        let rows = if sections.is_empty() {
            div().py(zpx(12.)).text_center().text_size(zpx(14.)).text_color(palette.text_tertiary).child("nothing by that name").into_any_element()
        } else {
            group(palette)
                .children(sections.into_iter().enumerate().map(|(i, entry)| {
                    row(entry.label(), section_icon(entry), i, count, palette)
                        .on_click(cx.listener(move |this, _, _, cx| this.store.update(cx, |s, cx| s.show_settings(Some(entry), cx))))
                }))
                .into_any_element()
        };
        v_flex()
            .gap(zpx(16.))
            .child(heading(palette, "settings"))
            .child(
                h_flex()
                    .h(zpx(40.))
                    .px(zpx(12.))
                    .gap(zpx(8.))
                    .rounded_full()
                    .bg(palette.card)
                    .child(Icon::new(IconName::Search).size(zpx(16.)).flex_none().text_color(palette.text_tertiary))
                    .child(div().flex_1().min_w_0().child(Input::new(&self.search).appearance(false))),
            )
            .children(you)
            .child(rows)
            .into_any_element()
    }
}

#[cfg(not(desktop))]
impl super::pages::Paged for Settings {
    fn pages(&mut self) -> &mut super::pages::Pages {
        &mut self.pages
    }

    fn back(&mut self, cx: &mut Context<Self>) {
        if self.pages.from_list && !self.store.read(cx).settings_list {
            self.store.update(cx, |s, cx| s.list_settings(cx));
        } else {
            self.close(cx);
        }
    }
}

fn section_icon(section: SettingsSection) -> Icon {
    match section {
        SettingsSection::Account => Icon::new(IconName::User),
        SettingsSection::Security => voice::icon("icons/shield-check.svg"),
        SettingsSection::Voice => voice::icon("icons/headphones.svg"),
        SettingsSection::Notifications => Icon::new(IconName::Bell),
        SettingsSection::Packs => voice::icon("icons/smile.svg"),
        SettingsSection::Appearance => voice::icon("icons/sparkles.svg"),
        SettingsSection::About => Icon::new(IconName::Info),
    }
}

fn section_matches(section: SettingsSection, needle: &str) -> bool {
    if section.label().contains(needle) {
        return true;
    }
    let keywords: &[&str] = match section {
        SettingsSection::Account => &["profile", "bio", "status", "avatar", "cover", "sign out", "logout", "user", "homeserver"],
        SettingsSection::Security => &["device", "verify", "backup", "recovery", "key", "encryption", "cross-signing"],
        SettingsSection::Voice => &["mic", "microphone", "speaker", "audio", "camera", "video", "noise", "gate", "sensitivity", "call", "push", "ptt", "keybind", "shortcut"],
        SettingsSection::Notifications => &["banner", "sound", "volume", "ring", "alert", "ping", "mute"],
        SettingsSection::Packs => &["emoji", "emote", "sticker", "pack", "shortcode", "gif", "klipy"],
        SettingsSection::Appearance => &["theme", "accent", "color", "colour", "shade", "contrast", "font", "text", "size", "zoom", "link", "preview"],
        SettingsSection::About => &["version", "update", "changelog", "gpui", "matrix"],
    };
    keywords.iter().any(|k| k.contains(needle))
}

fn heading(palette: &Palette, text: &str) -> gpui::Div {
    div().pt_2().font_family(palette.heading_font.clone()).text_size(zpx(22.)).font_weight(FontWeight::SEMIBOLD).child(SharedString::from(text.to_owned()))
}

fn card(palette: &Palette) -> gpui::Div {
    v_flex().gap_3().p_4().rounded(zpx(16.)).bg(palette.card).border_1().border_color(palette.border_subtle)
}

fn row(palette: &Palette, title: &str, value: String) -> gpui::Div {
    v_flex()
        .child(div().text_sm().child(SharedString::from(title.to_owned())))
        .child(div().text_xs().text_color(palette.text_tertiary).child(value))
}

fn field(palette: &Palette, label: &str, hint: Option<&str>) -> gpui::Div {
    v_flex()
        .pt_1()
        .child(div().text_sm().text_color(palette.text_secondary).child(SharedString::from(label.to_owned())))
        .children(hint.map(|h| div().text_xs().text_color(palette.text_tertiary).child(SharedString::from(h.to_owned()))))
}

/// Human-friendly label for a saved Push-to-Talk key or chord name.
fn format_ptt_key(key: &str) -> String {
    if key.contains('+') && key != "+" {
        return key
            .split('+')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(format_single_key)
            .collect::<Vec<_>>()
            .join(" + ");
    }
    format_single_key(key)
}

fn format_single_key(key: &str) -> String {
    match key.to_ascii_lowercase().as_str() {
        "`" => "` (Backtick)".into(),
        " " | "space" => "Space".into(),
        "tab" => "Tab".into(),
        "enter" | "return" => "Enter".into(),
        "backspace" => "Backspace".into(),
        "delete" => "Delete".into(),
        "capslock" => "Caps Lock".into(),
        "alt" | "option" => if cfg!(target_os = "macos") { "Option".into() } else { "Alt".into() },
        "control" | "ctrl" => "Ctrl".into(),
        "shift" => "Shift".into(),
        "super" | "meta" | "platform" | "cmd" => if cfg!(target_os = "macos") { "Cmd".into() } else { "Super".into() },
        "up" => "↑".into(),
        "down" => "↓".into(),
        "left" => "←".into(),
        "right" => "→".into(),
        "" => "Not set".into(),
        other if other.starts_with('f') && other[1..].chars().all(|c| c.is_ascii_digit()) => other.to_ascii_uppercase(),
        other if other.chars().count() == 1 => other.to_uppercase(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => "Not set".into(),
            }
        }
    }
}
