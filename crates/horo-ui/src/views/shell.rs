//! The signed-in window: the spaces rail, the room list, and the room.

use gpui::{
    AnyElement, Hsla, img, StyledImage, FocusHandle, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled,
    Window, div, prelude::FluentBuilder,
};
use gpui_component::{
    Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use std::{collections::{HashMap, HashSet}, future::Future, pin::Pin, sync::Arc};

use horo_core::{
    dto::{NotifyMode, RoomSummary, SyncState},
    matrix::{MatrixCore, categories::Edit, directory::{self, PublicRoom}, rooms as core_rooms},
};

use matrix_sdk::ruma::OwnedRoomId;

use crate::theme::zpx;
#[cfg(not(desktop))]
use crate::views::swipe;
use crate::{
    backend::Backend,
    FindInRoom, NextRoom, NextUnreadRoom, OpenQuickSwitcher, OpenSettings, PrevRoom, PrevUnreadRoom, SearchMessages,
    presence,
    media::Media,
    rooms::{self, Filter, View},
    store::{Phase, SettingsSection, Store, Tone},
    theme::{Palette, corner, heading, label, space, text},
    views::{menu, motion, avatar::{accent_for, avatar, initials, presence_dot, room_avatar, with_presence}, composer::Composer, profile::{ProfileCard, same_target}, quick_switcher::{self, QuickSwitcher}, message_search::MessageSearch, room_info::{OpenRoomSettings, RoomInfo}, room_settings::RoomSettings, space_settings::{self, SpaceSection, SpaceSettings}, invite_pane::InvitePane, invite_to_space::InviteToSpace, leave_space::LeaveSpace, category_dialog::CategoryDialog, explore::{Explore, Closed}, create_room::CreateRoom,
        settings::Settings, timeline::{Timeline, TimelineAction}, verification, lightbox, voice},
};

pub struct Shell {
    store: Entity<Store>,
    /// The open room: which, its timeline and its composer.
    timeline: Option<(String, Entity<Timeline>, Entity<Composer>)>,
    /// The open room's info panel, built while the room is open.
    info: Option<Entity<RoomInfo>>,
    /// Explore spaces, and make-or-join a room, while open.
    explore: Option<Entity<Explore>>,
    create: Option<Entity<CreateRoom>>,
    room_settings: Option<Entity<RoomSettings>>,
    /// An invite, shown where the room would be.
    invite: Option<Entity<InvitePane>>,
    /// A space's right-click menu: which space, its name, and where.
    space_menu: Option<(String, String, gpui::Point<gpui::Pixels>)>,
    /// A room's right-click menu: which, and where.
    room_menu: Option<(String, gpui::Point<gpui::Pixels>)>,
    /// Whether the room whose menu is open may be deleted by this account.
    room_menu_can_delete: Option<(String, bool)>,
    /// A category heading's right-click menu: its space, its id, and where.
    category_menu: Option<(String, String, gpui::Point<gpui::Pixels>)>,
    /// Naming a new category, or renaming one.
    category_dialog: Option<Entity<CategoryDialog>>,
    invite_to_space: Option<Entity<InviteToSpace>>,
    space_settings: Option<Entity<SpaceSettings>>,
    leave_space: Option<Entity<LeaveSpace>>,
    browse: Option<Entity<Explore>>,
    /// Settings, while they're open.
    settings: Option<Entity<Settings>>,
    /// The ⌘K quick switcher, while it's open.
    quick_switcher: Option<Entity<QuickSwitcher>>,
    message_search: Option<Entity<MessageSearch>>,
    /// The bottom-left status picker popover, when open.
    status_menu: Option<gpui::Point<gpui::Pixels>>,
    /// Inline custom status input inside `status_menu`.
    status_input: Entity<InputState>,
    /// The profile card, while one is open.
    profile: Option<Entity<ProfileCard>>,
    /// Holds the window's focus when nothing inside does, so ⌘, still
    /// reaches the shell.
    focus: FocusHandle,
    /// What has had the keyboard, the latest last, to go back to when that's
    /// gone.
    had_focus: Vec<gpui::WeakFocusHandle>,
    /// The room list's search box and filter.
    search: Entity<InputState>,
    filter: Filter,
    filters_open: bool,
    /// A phone's swipe back from the open room, while it's under way or
    /// gliding to rest after it.
    #[cfg(not(desktop))]
    swiping_back: Option<swipe::Swipe>,
    /// A phone's search field is a button until it's tapped.
    #[cfg(not(desktop))]
    searching: bool,
    /// Rooms in the open space's hierarchy (for listing unjoined channels),
    /// keyed by `(space_id, children_snapshot)`.
    space_hierarchy: Option<(String, Vec<String>, Vec<PublicRoom>)>,
    /// Unjoined rooms currently being joined.
    joining: HashSet<String>,
    /// Discord-style Inbox drawer (mentions, unreads & bookmarks across all rooms/spaces).
    inbox_open: bool,
    inbox_tab: InboxTab,
    /// Keyboard shortcuts cheat sheet modal (`⌘/` or `Ctrl+/`).
    shortcuts_open: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InboxTab {
    Unreads,
    Mentions,
    Bookmarks,
}

impl Shell {
    pub fn new(store: Entity<Store>, window: &mut Window, cx: &mut Context<Self>) -> Shell {
        cx.observe_in(&store, window, |this, _, window, cx| {
            this.follow_room(window, cx);
            this.follow_space(cx);
            this.follow_settings(window, cx);
            this.follow_search(window, cx);
            this.follow_profile(window, cx);
            cx.notify()
        })
        .detach();
        // Cameras move: draw again when one has a new picture.
        crate::frames::observe(cx, |this: &Shell, cx| voice::any_camera(&this.store, cx));
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        // A dialog closed with the caret in its field leaves the window's
        // focus there: gpui-component keeps the last field used alive, so
        // it's never "nothing focused" (see `render`), but keys reach no one.
        if cfg!(desktop) {
            cx.on_focus_lost(window, |_, window, cx| {
                let lost = window.focused(cx);
                // Once this frame is done, or nothing draws the next.
                cx.defer_in(window, move |this, window, cx| {
                    if window.focused(cx) == lost {
                        this.refocus(window, cx);
                    }
                });
            })
            .detach();
        }
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("find or start a conversation"));
        cx.subscribe(&search, |_, _, _: &InputEvent, cx| cx.notify()).detach();
        let initial_status = store.read(cx).prefs.custom_status.clone();
        let status_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("set a custom status…");
            if !initial_status.is_empty() {
                s.set_value(initial_status, window, cx);
            }
            s
        });
        cx.subscribe(&status_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                let text = input.read(cx).value().trim().to_owned();
                this.save_custom_status(text, cx);
                this.status_menu = None;
                cx.notify();
            }
        })
        .detach();
        let mut shell = Shell { store, timeline: None, info: None, explore: None, create: None, room_settings: None, invite: None, space_menu: None, room_menu: None, room_menu_can_delete: None, category_menu: None, category_dialog: None, invite_to_space: None, space_settings: None, leave_space: None, browse: None, settings: None, quick_switcher: None, message_search: None, status_menu: None, status_input, profile: None, focus, had_focus: Vec::new(), search, filter: Filter::All, filters_open: false, space_hierarchy: None, joining: HashSet::new(), inbox_open: false, inbox_tab: InboxTab::Unreads, shortcuts_open: false, #[cfg(not(desktop))] swiping_back: None, #[cfg(not(desktop))] searching: false };
        shell.follow_room(window, cx);
        shell.follow_space(cx);
        shell.follow_settings(window, cx);
        #[cfg(target_os = "android")]
        crate::back::listen(window, cx);
        shell
    }

    /// Remember what has the keyboard, for `refocus`.
    fn note_focus(&mut self, focused: FocusHandle) {
        if focused == self.focus {
            // Only held here: nothing to go back to.
            self.had_focus.clear();
        } else if self.had_focus.last().is_none_or(|last| *last != focused) {
            self.had_focus.retain(|h| *h != focused && h.upgrade().is_some());
            self.had_focus.push(focused.downgrade());
        }
    }

    /// Give the keyboard back to what had it before and is still there
    /// (settings, under a closed quick switcher), or the room's composer, so
    /// typing just works, or the shell itself.
    fn refocus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let drawn = |h: &FocusHandle| self.focus.contains(h, window);
        let before = self.had_focus.iter().rev().filter_map(|h| h.upgrade());
        let composer = self.timeline.as_ref().map(|(_, _, composer)| composer.read(cx).focus_handle(cx)).filter(drawn);
        // A message being edited isn't drawn while it's scrolled out of view,
        // until it has the keyboard again.
        let editor = composer.as_ref().and_then(|_| self.timeline.as_ref()?.1.read(cx).editor_focus(cx));
        let back = before.chain(composer).find(|h| drawn(h) || editor.as_ref() == Some(h));
        back.unwrap_or_else(|| self.focus.clone()).focus(window, cx);
    }

    /// Fetch the open space's hierarchy whenever the space or its children
    /// change, so joinable rooms we aren't in yet show up in the sidebar.
    fn follow_space(&mut self, cx: &mut Context<Self>) {
        let open = self.store.read(cx).current_space().cloned();
        let Some(space) = open else {
            self.space_hierarchy = None;
            return;
        };
        if self.space_hierarchy.as_ref().is_some_and(|(id, children, _)| id == &space.id && children == &space.children) {
            return;
        }
        let Ok(space_room) = OwnedRoomId::try_from(space.id.as_str()) else { return };
        let (sid, children) = (space.id.clone(), space.children.clone());
        // Record the key immediately so we don't re-fetch while in flight,
        // keeping any already-fetched rooms for this space until the refresh lands.
        let prev = self.space_hierarchy.as_ref().filter(|(id, _, _)| id == &sid).map(|(_, _, r)| r.clone()).unwrap_or_default();
        self.space_hierarchy = Some((sid.clone(), children.clone(), prev));
        let backend = Backend::global(cx);
        let task = backend.run({
            let state = backend.state.clone();
            async move { directory::space_rooms(&*state.core().await?, &space_room).await }
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(found)) = task.await {
                let _ = this.update(cx, |this, cx| {
                    if this.space_hierarchy.as_ref().is_some_and(|(id, c, _)| id == &sid && c == &children) {
                        this.space_hierarchy = Some((sid, children, found));
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn join_unjoined(&mut self, room: PublicRoom, cx: &mut Context<Self>) {
        if !self.joining.insert(room.id.clone()) {
            return;
        }
        let (id, via, voice) = (room.id.clone(), room.via.clone(), room.is_voice);
        let backend = Backend::global(cx);
        let task = backend.run({
            let (state, id, via) = (backend.state.clone(), id.clone(), via);
            async move { core_rooms::join(&*state.core().await?, &id, &via).await }
        });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |this, cx| {
                this.joining.remove(&id);
                match outcome {
                    Ok(Ok(joined_id)) => {
                        this.store.update(cx, |s, cx| {
                            s.open_room(joined_id.clone(), cx);
                            if voice {
                                s.join_call(joined_id, cx);
                            }
                        });
                    }
                    Ok(Err(e)) => this.store.update(cx, |s, cx| s.show_banner(Tone::Error, e.to_string(), cx)),
                    Err(e) => this.store.update(cx, |s, cx| s.show_banner(Tone::Error, e.to_string(), cx)),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Open the selected room's timeline and composer, closing the last.
    fn follow_room(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let selected = store.room.clone();
        let thread = store.thread.clone();
        // An invite has no timeline to read yet: the invite pane instead.
        let invited = selected.as_ref().is_some_and(|id| {
            store.rooms.iter().any(|r| r.id == *id && r.membership == horo_core::dto::RoomMembership::Invited)
        });
        if invited {
            let id = selected.clone().unwrap_or_default();
            if let Some((_, old, _)) = self.timeline.take() {
                old.read(cx).close(cx);
            }
            self.info = None;
            if self.invite.as_ref().is_none_or(|pane| pane.read(cx).room_id != id) {
                let store = self.store.clone();
                self.invite = Some(cx.new(|cx| InvitePane::new(store, id, cx)));
            }
            return;
        }
        self.invite = None;
        // The timeline is the room's, or one thread's of it.
        let wanted = selected.as_ref().map(|room| match &thread {
            Some(root) => format!("{room}|{root}"),
            None => room.clone(),
        });
        if self.timeline.as_ref().map(|(key, ..)| key) == wanted.as_ref() {
            return;
        }
        let (name, encrypted) = selected
            .as_ref()
            .and_then(|id| store.rooms.iter().find(|r| r.id == *id))
            .map(|r| (r.name.clone(), r.is_encrypted))
            .unwrap_or_default();
        if let Some((_, old, _)) = self.timeline.take() {
            old.read(cx).close(cx);
        }
        let Some(id) = selected else {
            self.info = None;
            return;
        };
        // The info panel is the room's, whichever thread is open.
        if self.info.as_ref().is_none_or(|info| info.read(cx).room_id != id) {
            let store = self.store.clone();
            let room_id = id.clone();
            let info = cx.new(|cx| RoomInfo::new(store, room_id, cx));
            cx.subscribe_in(&info, window, |this, info, _: &OpenRoomSettings, window, cx| {
                let room_id = info.read(cx).room_id.clone();
                this.open_room_settings(room_id, window, cx);
            })
            .detach();
            self.info = Some(info);
        }
        let Ok(room_id) = OwnedRoomId::try_from(id.as_str()) else { return };
        self.store.update(cx, |s, cx| {
            s.load_packs(&id, cx);
            if let Some(sid) = s.space_for_room(&id) {
                s.load_roles(&sid, false, cx);
            }
        });
        let store = self.store.clone();
        let timeline = cx.new(|cx| Timeline::new(room_id.clone(), thread.clone(), &store, cx));
        let weak = timeline.downgrade();
        let composer = cx.new(|cx| Composer::new((room_id, thread), &name, encrypted, store.clone(), weak, window, cx));
        // Reply and edit buttons on a message go to the composer under it.
        cx.subscribe_in(&timeline, window, |this, _, action: &TimelineAction, window, cx| {
            if let Some((_, _, composer)) = &this.timeline {
                composer.update(cx, |c, cx| c.take(action, window, cx));
            }
        })
        .detach();
        self.timeline = wanted.map(|key| (key, timeline, composer));
    }

    /// Build the profile card for whoever the store says, or drop it.
    fn follow_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.store.read(cx).profile_card.clone() {
            Some(target) => {
                if !self.profile.as_ref().is_some_and(|card| same_target(card, &target, cx)) {
                    let store = self.store.clone();
                    self.profile = Some(cx.new(|cx| ProfileCard::new(store, target, window, cx)));
                }
            }
            None => self.profile = None,
        }
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        // A phone's start at the list of them.
        #[cfg(not(desktop))]
        self.store.update(cx, |s, cx| s.list_settings(cx));
        #[cfg(desktop)]
        self.store.update(cx, |s, cx| s.show_settings(Some(SettingsSection::Account), cx));
    }

    /// Build settings when they open; drop them when they close.
    fn follow_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.store.read(cx).settings.is_some();
        if open && self.settings.is_none() {
            let store = self.store.clone();
            self.settings = Some(cx.new(|cx| Settings::new(store, window, cx)));
        } else if !open {
            self.settings = None;
        }
    }

    /// Build the message search when it opens; drop it, and what it read
    /// into memory, when it closes.
    fn follow_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.store.read(cx).message_search.clone() {
            Some(request) if self.message_search.is_none() => {
                let store = self.store.clone();
                self.message_search = Some(cx.new(|cx| MessageSearch::new(store, request, window, cx)));
            }
            Some(_) => {}
            None => self.message_search = None,
        }
    }

    fn open_explore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let explore = cx.new(|cx| Explore::new(store, window, cx));
        cx.subscribe(&explore, |this, _, _: &Closed, cx| {
            this.explore = None;
            cx.notify();
        })
        .detach();
        self.explore = Some(explore);
        cx.notify();
    }

    fn open_room_settings(&mut self, room_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let settings = cx.new(|cx| RoomSettings::new(store, room_id, window, cx));
        cx.subscribe(&settings, |this, _, _: &Closed, cx| {
            this.room_settings = None;
            cx.notify();
        })
        .detach();
        self.room_settings = Some(settings);
        cx.notify();
    }

    fn open_invite_to_space(&mut self, space_id: String, name: String, window: &mut Window, cx: &mut Context<Self>) {
        self.space_menu = None;
        let store = self.store.clone();
        let dialog = cx.new(|cx| InviteToSpace::new(store, space_id, name, window, cx));
        cx.subscribe(&dialog, |this, _, _: &Closed, cx| {
            this.invite_to_space = None;
            cx.notify();
        })
        .detach();
        self.invite_to_space = Some(dialog);
        cx.notify();
    }

    fn open_space_settings(&mut self, space_id: String, name: String, section: SpaceSection, window: &mut Window, cx: &mut Context<Self>) {
        self.space_menu = None;
        let store = self.store.clone();
        let dialog = cx.new(|cx| SpaceSettings::new(store, space_id, name, section, window, cx));
        cx.subscribe(&dialog, |this, _, _: &Closed, cx| {
            this.space_settings = None;
            cx.notify();
        })
        .detach();
        self.space_settings = Some(dialog);
        cx.notify();
    }

    fn open_leave_space(&mut self, space_id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.space_menu = None;
        let store = self.store.clone();
        let dialog = cx.new(|cx| LeaveSpace::new(store, space_id, window, cx));
        cx.subscribe(&dialog, |this, _, _: &Closed, cx| {
            this.leave_space = None;
            cx.notify();
        })
        .detach();
        self.leave_space = Some(dialog);
        cx.notify();
    }

    /// Name a new category (`rename: None`) or rename one, as (id, name).
    fn open_category_dialog(&mut self, space_id: String, rename: Option<(String, String)>, window: &mut Window, cx: &mut Context<Self>) {
        self.space_menu = None;
        self.category_menu = None;
        let store = self.store.clone();
        let dialog = cx.new(|cx| match rename {
            Some((id, name)) => CategoryDialog::rename(store, space_id, id, name, window, cx),
            None => CategoryDialog::create(store, space_id, window, cx),
        });
        cx.subscribe(&dialog, |this, _, _: &Closed, cx| {
            this.category_dialog = None;
            cx.notify();
        })
        .detach();
        self.category_dialog = Some(dialog);
        cx.notify();
    }

    /// Make a room straight into a category of the open space.
    fn open_create_in_category(&mut self, category: String, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let create = cx.new(|cx| CreateRoom::new_in_category(store, category, window, cx));
        cx.subscribe(&create, |this, _, _: &Closed, cx| {
            this.create = None;
            cx.notify();
        })
        .detach();
        self.create = Some(create);
        cx.notify();
    }

    /// A category heading's right-click menu: rename, move, delete.
    fn category_menu(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (space_id, id, at) = self.category_menu.clone()?;
        let (name, position, count) = {
            let cats = self.store.read(cx).categories_for(&space_id);
            let position = cats.iter().position(|c| c.id == id)?;
            (cats[position].name.clone(), position, cats.len())
        };
        let close = |this: &mut Shell, cx: &mut Context<Shell>| {
            this.category_menu = None;
            cx.notify();
        };
        let edit = move |this: &mut Shell, edit: Edit, cx: &mut Context<Shell>| {
            this.category_menu = None;
            let sid = space_id.clone();
            this.store.update(cx, |s, cx| s.edit_categories(&sid, edit, cx));
            cx.notify();
        };
        let mut list = menu::frame("category-menu", palette)
            .on_mouse_down_out(cx.listener(move |this, _, _, cx| close(this, cx)))
            .child(menu::caption(name.clone(), palette));
        let (sid, cid) = (self.category_menu.as_ref()?.0.clone(), id.clone());
        list = list.child(menu::item("cm-rename", "rename…", true, None, palette).on_click(cx.listener(move |this, _, window, cx| {
            this.open_category_dialog(sid.clone(), Some((cid.clone(), name.clone())), window, cx)
        })));
        for (key, words, by, enabled) in [("cm-up", "move up", -1isize, position > 0), ("cm-down", "move down", 1, position + 1 < count)] {
            let (edit, cid) = (edit.clone(), id.clone());
            list = list.child(menu::item(key, words, enabled, None, palette).on_click(cx.listener(move |this, _, _, cx| {
                if enabled {
                    edit(this, Edit::Shift { id: cid.clone(), by }, cx);
                }
            })));
        }
        list = list.child(menu::separator(palette));
        let cid = id.clone();
        list = list.child(
            v_flex()
                .child(menu::item("cm-delete", "delete category", true, None, palette).text_color(palette.danger).on_click(cx.listener(move |this, _, _, cx| {
                    edit(this, Edit::Delete { id: cid.clone() }, cx)
                })))
                .child(div().px(space(12.)).pb(space(4.)).text_size(text(11.)).text_color(palette.text_tertiary).child("its rooms stay, back on top of the list")),
        );
        Some(menu::place(at, list))
    }

    fn open_browse(&mut self, space_id: String, name: String, window: &mut Window, cx: &mut Context<Self>) {
        self.space_menu = None;
        let store = self.store.clone();
        let dialog = cx.new(|cx| Explore::browse(store, space_id, name, window, cx));
        cx.subscribe(&dialog, |this, _, _: &Closed, cx| {
            this.browse = None;
            cx.notify();
        })
        .detach();
        self.browse = Some(dialog);
        cx.notify();
    }

    /// Something done to each joined room of a space, one at a time (push
    /// rules are one account-wide ruleset), off the UI thread.
    fn on_space_rooms(
        &mut self,
        space_id: &str,
        cx: &mut Context<Self>,
        job: impl Fn(Arc<MatrixCore>, OwnedRoomId) -> Pin<Box<dyn Future<Output = horo_core::Result<()>> + Send>> + Send + 'static,
    ) {
        self.space_menu = None;
        let ids: Vec<String> = {
            let store = self.store.read(cx);
            rooms::in_space(&store.rooms, &store.spaces, space_id).into_iter().map(|r| r.id.clone()).collect()
        };
        self.on_rooms(ids, cx, job);
    }

    /// Something done to each of `ids`, one at a time, off the UI thread;
    /// each room is refreshed in the sidebar afterward, and the first failure
    /// is said in the banner.
    fn on_rooms(
        &mut self,
        ids: Vec<String>,
        cx: &mut Context<Self>,
        job: impl Fn(Arc<MatrixCore>, OwnedRoomId) -> Pin<Box<dyn Future<Output = horo_core::Result<()>> + Send>> + Send + 'static,
    ) {
        let ids: Vec<OwnedRoomId> = ids.iter().filter_map(|id| OwnedRoomId::try_from(id.as_str()).ok()).collect();
        let backend = Backend::global(cx);
        let task = backend.run({
            let (host, state) = (backend.host.clone(), backend.state.clone());
            async move {
                let core = state.core().await?;
                // One room that won't is reported, not a reason to stop.
                let mut failed = None;
                for id in ids {
                    if let Err(e) = job(core.clone(), id.clone()).await {
                        tracing::warn!("{id}: {e}");
                        failed.get_or_insert(e.to_string());
                    }
                    core_rooms::emit_room_refresh(&host, &core, &id).await;
                }
                Ok::<_, horo_core::Error>(failed)
            }
        });
        cx.spawn(async move |this, cx| {
            let failed = match task.await {
                Ok(Ok(failed)) => failed,
                Ok(Err(e)) => Some(e.to_string()),
                Err(e) => Some(e.to_string()),
            };
            if let Some(e) = failed {
                let _ = this.update(cx, |this, cx| this.store.update(cx, |s, cx| s.show_banner(Tone::Error, e, cx)));
            }
        })
        .detach();
        cx.notify();
    }

    /// A space's right-click menu, as SpacesRail.tsx's (after Discord's
    /// server menu).
    /// Discord-style status picker popover above the bottom-left user bar.
    fn save_custom_status(&self, text: String, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.update_prefs(|p| p.custom_status = text.clone(), cx);
            if let Phase::SignedIn(info) = &s.phase {
                let uid = info.user_id.clone();
                s.invalidate_profile_card(&uid);
            }
        });
        let backend = Backend::global(cx);
        let state = backend.state.clone();
        drop(backend.run(async move {
            if let Ok(core) = state.core().await {
                let update = horo_core::matrix::profile::ProfileUpdate { status: Some(text), bio: None, cover_url: None };
                let _ = horo_core::matrix::profile::set_profile(&core, update).await;
            }
        }));
    }

    fn inbox_popover(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        use horo_core::dto::RoomMembership;
        if !self.inbox_open {
            return None;
        }
        let active_tab = self.inbox_tab;
        let bookmarks = self.store.read(cx).prefs.bookmarks.clone();
        let me = self.store.read(cx).own_user_id().map(str::to_owned);
        let rooms: Vec<RoomSummary> = self
            .store
            .read(cx)
            .rooms
            .iter()
            .filter(|r| !r.is_space)
            .filter(|r| match active_tab {
                InboxTab::Mentions => r.highlight_count > 0 || r.membership == RoomMembership::Invited,
                InboxTab::Unreads => r.has_unread || r.notification_count > 0 || r.highlight_count > 0 || r.membership == RoomMembership::Invited,
                InboxTab::Bookmarks => false,
            })
            .cloned()
            .collect();
        let unread_ids: Vec<String> = rooms.iter().filter(|r| r.membership == RoomMembership::Joined).map(|r| r.id.clone()).collect();
        let tab = |id: &'static str, label: &'static str, active: bool| {
            div()
                .id(id)
                .px(space(10.))
                .py(zpx(4.))
                .rounded(corner(8.))
                .cursor_pointer()
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .bg(if active { palette.raised } else { gpui::transparent_black() })
                .text_color(if active { palette.text } else { palette.text_tertiary })
                .hover(|d| d.text_color(palette.text))
                .child(label)
        };

        let body: AnyElement = if active_tab == InboxTab::Bookmarks {
            if bookmarks.is_empty() {
                div()
                    .py(space(28.))
                    .text_center()
                    .text_xs()
                    .text_color(palette.text_tertiary)
                    .child("no bookmarked messages yet~")
                    .into_any_element()
            } else {
                v_flex()
                    .id("inbox-bookmarks-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(space(8.))
                    .gap(zpx(4.))
                    .children(bookmarks.into_iter().enumerate().map(|(ix, bm)| {
                        let (rid_open, rid_rm, eid_rm) = (bm.room_id.clone(), bm.room_id.clone(), bm.event_id.clone());
                        h_flex()
                            .id(("bm-row", ix))
                            .gap(space(8.))
                            .px(space(10.))
                            .py(space(8.))
                            .rounded(corner(12.))
                            .items_start()
                            .cursor_pointer()
                            .hover(|d| d.bg(palette.raised))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(zpx(2.))
                                    .child(
                                        h_flex()
                                            .gap(space(6.))
                                            .items_center()
                                            .child(div().truncate().text_xs().font_weight(FontWeight::BOLD).text_color(palette.text).child(bm.sender))
                                            .child(div().truncate().text_size(text(10.5)).text_color(palette.text_tertiary).child(format!("in {}", bm.room_name))),
                                    )
                                    .child(div().truncate().text_xs().text_color(palette.text_secondary).child(bm.body.replace('\n', " "))),
                            )
                            .child(
                                div()
                                    .id(("bm-rm", ix))
                                    .flex_none()
                                    .px(space(5.))
                                    .py(zpx(1.))
                                    .rounded(corner(5.))
                                    .text_xs()
                                    .text_color(palette.text_tertiary)
                                    .hover(|d| d.bg(palette.card).text_color(palette.danger))
                                    .child("✕")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.store.update(cx, |s, cx| s.remove_bookmark(&rid_rm, &eid_rm, cx));
                                    })),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.inbox_open = false;
                                let id = rid_open.clone();
                                this.store.update(cx, |s, cx| s.open_room(id, cx));
                                cx.notify();
                            }))
                    }))
                    .into_any_element()
            }
        } else if rooms.is_empty() {
            div()
                .py(space(28.))
                .text_center()
                .text_xs()
                .text_color(palette.text_tertiary)
                .child(if active_tab == InboxTab::Mentions { "no unread mentions~" } else { "all caught up~" })
                .into_any_element()
        } else {
            v_flex()
                .id("inbox-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p(space(8.))
                .gap(zpx(4.))
                .children(rooms.into_iter().enumerate().map(|(ix, r)| {
                    let rid = r.id.clone();
                    let face = room_avatar(&r, zpx(30.), cx);
                    let preview = if r.membership == RoomMembership::Invited {
                        "invited you to join".to_owned()
                    } else {
                        preview_for(&r, me.as_deref()).replace('\n', " ")
                    };
                    let badge = if r.membership == RoomMembership::Invited {
                        Some(("invite".to_owned(), palette.accent))
                    } else if r.highlight_count > 0 {
                        Some((format!("@{}", r.highlight_count), palette.danger))
                    } else if r.notification_count > 0 {
                        Some((r.notification_count.to_string(), palette.accent))
                    } else {
                        None
                    };
                    h_flex()
                        .id(("inbox-row", ix))
                        .gap(space(10.))
                        .px(space(10.))
                        .py(space(8.))
                        .rounded(corner(12.))
                        .items_center()
                        .cursor_pointer()
                        .hover(|d| d.bg(palette.raised))
                        .child(face)
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(zpx(2.))
                                .child(div().truncate().text_xs().font_weight(FontWeight::BOLD).text_color(palette.text).child(r.name))
                                .when(!preview.is_empty(), |col| {
                                    col.child(div().truncate().text_xs().text_color(palette.text_tertiary).child(preview))
                                }),
                        )
                        .children(badge.map(|(txt, col)| {
                            div()
                                .flex_none()
                                .px(space(7.))
                                .py(zpx(2.))
                                .rounded_full()
                                .bg(Hsla { a: 0.16, ..col })
                                .font_family(palette.mono_font.clone())
                                .text_size(text(10.))
                                .text_color(col)
                                .child(txt)
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.inbox_open = false;
                            let id = rid.clone();
                            this.store.update(cx, |s, cx| s.open_room(id, cx));
                            cx.notify();
                        }))
                }))
                .into_any_element()
        };

        Some(
            v_flex()
                .id("inbox-popover")
                .occlude()
                .absolute()
                .top(zpx(64.))
                .right(space(18.))
                .w(zpx(380.))
                .max_h(zpx(480.))
                .rounded(corner(16.))
                .bg(palette.card)
                .border_1()
                .border_color(palette.border)
                .shadow_lg()
                .overflow_hidden()
                // After the press: the inbox button has to find it still open.
                .on_mouse_down_out(cx.listener(|_, _, window, cx| {
                    cx.defer_in(window, |this, _, cx| {
                        this.inbox_open = false;
                        cx.notify();
                    });
                }))
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .px(space(14.))
                        .py(space(10.))
                        .border_b_1()
                        .border_color(palette.border_subtle)
                        .child(
                            h_flex()
                                .gap(zpx(4.))
                                .child(tab("inbox-tab-unreads", "unreads", active_tab == InboxTab::Unreads).on_click(cx.listener(|this, _, _, cx| {
                                    this.inbox_tab = InboxTab::Unreads;
                                    cx.notify();
                                })))
                                .child(tab("inbox-tab-mentions", "mentions", active_tab == InboxTab::Mentions).on_click(cx.listener(|this, _, _, cx| {
                                    this.inbox_tab = InboxTab::Mentions;
                                    cx.notify();
                                })))
                                .child(tab("inbox-tab-bookmarks", "saved", active_tab == InboxTab::Bookmarks).on_click(cx.listener(|this, _, _, cx| {
                                    this.inbox_tab = InboxTab::Bookmarks;
                                    cx.notify();
                                }))),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap(space(6.))
                                .when(!unread_ids.is_empty(), |row| {
                                    let ids = unread_ids.clone();
                                    row.child(
                                        div()
                                            .id("inbox-mark-all")
                                            .px(space(7.))
                                            .py(zpx(2.))
                                            .rounded(corner(6.))
                                            .cursor_pointer()
                                            .text_xs()
                                            .text_color(palette.accent)
                                            .hover(|d| d.bg(palette.raised))
                                            .child("mark all read")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.on_rooms(ids.clone(), cx, |core, id| Box::pin(async move { core_rooms::mark_read(&core, &id).await }));
                                            })),
                                    )
                                })
                                .child(
                                    div()
                                        .id("inbox-close")
                                        .px(space(6.))
                                        .py(zpx(2.))
                                        .rounded(corner(6.))
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(palette.text_tertiary)
                                        .hover(|d| d.bg(palette.raised).text_color(palette.text))
                                        .child("✕")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.inbox_open = false;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .child(body)
                .map(|card| motion::drop_absolute("inbox-in", card))
                .into_any_element(),
        )
    }

    /// Keyboard shortcuts cheat sheet modal (`⌘/` or `Ctrl+/`).
    fn shortcuts_modal(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.shortcuts_open {
            return None;
        }
        let mod_key = if cfg!(target_os = "macos") { "⌘" } else { "Ctrl+" };
        let rows: &[(&str, String)] = &[
            ("Quick switcher", format!("{mod_key}K")),
            ("Search in room", format!("{mod_key}F")),
            ("Search all messages", format!("{mod_key}Shift+F")),
            ("Settings", format!("{mod_key},")),
            ("Keyboard shortcuts", format!("{mod_key}/")),
            ("Previous / next room", "Alt+↑ / Alt+↓".into()),
            ("Previous / next unread", "Alt+Shift+↑ / ↓".into()),
            ("Toggle mute in call", format!("{mod_key}Shift+M")),
            ("Toggle deafen in call", format!("{mod_key}Shift+D")),
            ("Lightbox zoom / pan", "Click / Scroll / Drag".into()),
            ("Close modal or menu", "Esc".into()),
        ];
        Some(
            div()
                .id("shortcuts-backdrop")
                .occlude()
                .absolute()
                .inset_0()
                .bg(Hsla { a: 0.6, ..palette.app })
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.shortcuts_open = false;
                    cx.notify();
                }))
                .child(
                    v_flex()
                        .id("shortcuts-card")
                        .w(zpx(380.))
                        .rounded(corner(16.))
                        .bg(palette.card)
                        .border_1()
                        .border_color(palette.border)
                        .shadow_lg()
                        .overflow_hidden()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .px(space(16.))
                                .py(space(12.))
                                .border_b_1()
                                .border_color(palette.border_subtle)
                                .child(div().text_sm().font_weight(FontWeight::BOLD).text_color(palette.text).child("keyboard shortcuts"))
                                .child(
                                    div()
                                        .id("shortcuts-close")
                                        .px(space(6.))
                                        .py(zpx(2.))
                                        .rounded(corner(6.))
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(palette.text_tertiary)
                                        .hover(|d| d.bg(palette.raised).text_color(palette.text))
                                        .child("✕")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.shortcuts_open = false;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            v_flex()
                                .p(space(14.))
                                .gap(zpx(8.))
                                .children(rows.iter().map(|(label, keys)| {
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .child(div().text_xs().text_color(palette.text_secondary).child(*label))
                                        .child(
                                            div()
                                                .px(space(8.))
                                                .py(zpx(2.))
                                                .rounded(corner(6.))
                                                .bg(palette.raised)
                                                .border_1()
                                                .border_color(palette.border_subtle)
                                                .font_family(palette.mono_font.clone())
                                                .text_size(text(11.))
                                                .text_color(palette.text)
                                                .child(keys.clone()),
                                        )
                                })),
                        )
                        .map(|card| motion::rise("shortcuts-card-in", card)),
                )
                .map(|over| motion::fade("shortcuts-in", over))
                .into_any_element(),
        )
    }

    fn status_popover(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let at = self.status_menu?;
        let (info, current_shown) = {
            let store = self.store.read(cx);
            let Phase::SignedIn(info) = &store.phase else { return None };
            (info.clone(), store.shown_own_presence().0)
        };
        let close = |this: &mut Shell, cx: &mut Context<Shell>| {
            this.status_menu = None;
            cx.notify();
        };
        use crate::prefs::PresenceMode;
        let mut list = menu::frame("status-menu", palette)
            // After the press: its button has to find it still open.
            .on_mouse_down_out(cx.listener(move |_, _, window, cx| cx.defer_in(window, move |this, _, cx| close(this, cx))))
            .child(menu::caption("status", palette));

        for (id, label_text, target, shown_match) in [
            ("st-online", "online", PresenceMode::Online, presence::Shown::Online),
            ("st-away", "away", PresenceMode::Away, presence::Shown::Away),
            ("st-dnd", "do not disturb", PresenceMode::Dnd, presence::Shown::Dnd),
            ("st-offline", "invisible", PresenceMode::Invisible, presence::Shown::Offline),
        ] {
            list = list.child(menu::item(id, label_text, true, Some(current_shown == shown_match), palette).on_click(cx.listener(move |this, _, _, cx| {
                close(this, cx);
                this.store.update(cx, |s, cx| s.set_presence_mode(target, cx));
            })));
        }

        let (user_id, avatar_hint) = (info.user_id.clone(), info.avatar_url.clone());
        let has_status = !self.status_input.read(cx).value().trim().is_empty();
        list = list
            .child(menu::separator(palette))
            .child(menu::caption("custom status", palette))
            .child(
                h_flex()
                    .px(space(8.))
                    .pb(space(6.))
                    .gap(zpx(6.))
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .px(space(8.))
                            .py(zpx(4.))
                            .rounded(corner(8.))
                            .bg(palette.inset)
                            .border_1()
                            .border_color(palette.border_subtle)
                            .child(Input::new(&self.status_input).appearance(false)),
                    )
                    .when(has_status, |row| {
                        row.child(
                            div()
                                .id("st-clear-status")
                                .px(zpx(6.))
                                .py(zpx(4.))
                                .rounded(corner(6.))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(palette.text_tertiary)
                                .hover(|d| d.bg(palette.inset).text_color(palette.text))
                                .child("✕")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.status_input.update(cx, |s, cx| s.set_value("", window, cx));
                                    this.save_custom_status(String::new(), cx);
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(menu::separator(palette))
            .child(menu::item("st-profile", "view profile", true, None, palette).on_click(cx.listener(move |this, _, _, cx| {
                close(this, cx);
                this.store.update(cx, |s, cx| s.open_profile(user_id.clone(), at, avatar_hint.clone(), cx));
            })))
            .child(menu::item("st-edit", "edit status & profile…", true, None, palette).on_click(cx.listener(move |this, _, _, cx| {
                close(this, cx);
                this.store.update(cx, |s, cx| s.show_settings(Some(SettingsSection::Account), cx));
            })));

        Some(menu::place(at, list))
    }

    fn space_menu(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (id, name, at) = self.space_menu.clone()?;
        let (joined, hide_muted) = {
            let store = self.store.read(cx);
            let joined: Vec<RoomSummary> = rooms::in_space(&store.rooms, &store.spaces, &id).into_iter().cloned().collect();
            (joined, store.prefs.hide_muted_in_spaces.contains(&id))
        };
        let any_unread = joined.iter().any(|r| r.has_unread);
        let all_muted = !joined.is_empty() && joined.iter().all(|r| r.is_muted);
        // One mode for all of them, or none to show ("mixed").
        let first = joined.first().map(|r| r.notify_mode.unwrap_or(NotifyMode::All));
        let mode = first.filter(|m| joined.iter().all(|r| r.notify_mode.unwrap_or(NotifyMode::All) == *m));

        // `check`: a toggle or a choice, with its tick (or the space for
        // one) in a column of its own so the words line up.
        let item = |key: SharedString, words: String, enabled: bool, check: Option<bool>| menu::item(key, words, enabled, check, palette);
        let separator = || menu::separator(palette);

        let mut menu = menu::frame("space-menu", palette)
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.space_menu = None;
                cx.notify();
            }))
            .child(menu::caption(name.clone(), palette));

        let sid = id.clone();
        menu = menu.child(item("sm-read".into(), "mark as read".into(), any_unread, None).on_click(cx.listener(move |this, _, _, cx| {
            if any_unread {
                this.on_space_rooms(&sid, cx, |core, id| Box::pin(async move { core_rooms::mark_read(&core, &id).await }));
            }
        })));
        menu = menu.child(separator());
        let (sid, sname) = (id.clone(), name.clone());
        menu = menu.child(item("sm-invite".into(), "invite to space".into(), true, None).on_click(cx.listener(move |this, _, window, cx| {
            this.open_invite_to_space(sid.clone(), sname.clone(), window, cx)
        })));
        let (sid, sname) = (id.clone(), name.clone());
        menu = menu.child(item("sm-settings".into(), "space settings…".into(), true, None).on_click(cx.listener(move |this, _, window, cx| {
            this.open_space_settings(sid.clone(), sname.clone(), SpaceSection::Profile, window, cx)
        })));
        let (sid, sname) = (id.clone(), name.clone());
        menu = menu.child(item("sm-roles".into(), "roles…".into(), true, None).on_click(cx.listener(move |this, _, window, cx| {
            this.open_space_settings(sid.clone(), sname.clone(), SpaceSection::Roles, window, cx)
        })));
        // Shown until the permission is known not to be there: a space that
        // hasn't been opened yet hasn't been asked.
        let may_categorise = {
            let store = self.store.read(cx);
            store.categories.get(&id).is_none_or(|c| c.can_edit)
        };
        if may_categorise {
            let sid = id.clone();
            menu = menu.child(item("sm-category".into(), "create category…".into(), true, None).on_click(cx.listener(move |this, _, window, cx| {
                this.open_category_dialog(sid.clone(), None, window, cx)
            })));
        }
        let sid = id.clone();
        menu = menu.child(
            v_flex()
                .child(item("sm-open-rooms".into(), "let members into its rooms".into(), true, None).on_click(cx.listener(move |this, _, _, cx| {
                    this.space_menu = None;
                    let Ok(space_room) = OwnedRoomId::try_from(sid.as_str()) else { return };
                    let backend = Backend::global(cx);
                    let task = backend.run({
                        let state = backend.state.clone();
                        async move { core_rooms::open_space_rooms(&*state.core().await?, &space_room).await }
                    });
                    cx.spawn(async move |this, cx| {
                        let (tone, message) = match task.await {
                            Ok(Ok(r)) => (Tone::Info, opened_message(r.opened, r.not_allowed)),
                            Ok(Err(e)) => (Tone::Error, e.to_string()),
                            Err(e) => (Tone::Error, e.to_string()),
                        };
                        let _ = this.update(cx, |this, cx| this.store.update(cx, |s, cx| s.show_banner(tone, message, cx)));
                    })
                    .detach();
                    cx.notify();
                })))
                .child(div().px(space(12.)).pb(space(4.)).text_size(text(11.)).text_color(palette.text_tertiary).child("opens invite-only rooms to everyone in the space")),
        );
        menu = menu.child(separator());
        let sid = id.clone();
        menu = menu.child(item("sm-mute".into(), "mute space".into(), !joined.is_empty(), Some(all_muted)).on_click(cx.listener(move |this, _, _, cx| {
            let mute = !all_muted;
            this.on_space_rooms(&sid, cx, move |core, id| {
                Box::pin(async move { if mute { core_rooms::set_notify_mode(&core, &id, NotifyMode::Mute).await } else { core_rooms::set_muted(&core, &id, false).await } })
            });
        })));
        menu = menu.child(
            div()
                .px(space(12.))
                .pt(space(6.))
                .pb(space(2.))
                .text_size(text(11.))
                .text_color(palette.text_tertiary)
                .child(format!("notifications{}", if mode.is_none() && !joined.is_empty() { " · mixed" } else { "" })),
        );
        for (m, words) in [(NotifyMode::All, "all messages"), (NotifyMode::Mentions, "only @mentions"), (NotifyMode::Mute, "nothing")] {
            let sid = id.clone();
            menu = menu.child(
                item(SharedString::from(format!("sm-notify-{words}")), words.into(), !joined.is_empty(), Some(mode == Some(m)))
                    .on_click(cx.listener(move |this, _, _, cx| this.on_space_rooms(&sid, cx, move |core, id| Box::pin(async move { core_rooms::set_notify_mode(&core, &id, m).await })))),
            );
        }
        menu = menu.child(separator());
        let sid = id.clone();
        menu = menu.child(item("sm-hide-muted".into(), "hide muted rooms".into(), true, Some(hide_muted)).on_click(cx.listener(move |this, _, _, cx| {
            this.space_menu = None;
            let sid = sid.clone();
            this.store.update(cx, |s, cx| {
                s.update_prefs(
                    |p| {
                        if p.hide_muted_in_spaces.contains(&sid) {
                            p.hide_muted_in_spaces.retain(|x| *x != sid);
                        } else {
                            p.hide_muted_in_spaces.push(sid);
                        }
                    },
                    cx,
                )
            });
        })));
        let (sid, sname) = (id.clone(), name.clone());
        menu = menu.child(item("sm-browse".into(), "browse rooms".into(), true, None).on_click(cx.listener(move |this, _, window, cx| this.open_browse(sid.clone(), sname.clone(), window, cx))));
        menu = menu.child(separator());
        let sid = id.clone();
        menu = menu.child(item("sm-leave".into(), "leave space".into(), true, None).text_color(palette.danger).on_click(cx.listener(move |this, _, window, cx| this.open_leave_space(sid.clone(), window, cx))));
        menu = menu.child(separator());
        let sid = id.clone();
        menu = menu.child(item("sm-copy".into(), "copy space id".into(), true, None).on_click(cx.listener(move |this, _, _, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(sid.clone()));
            this.space_menu = None;
            this.store.update(cx, |s, cx| s.show_banner(Tone::Info, "space id copied", cx));
            cx.notify();
        })));

        Some(menu::place(at, menu))
    }

    /// A room's right-click menu, as RoomList.tsx's.
    fn room_menu(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (id, at) = self.room_menu.clone()?;
        let room = self.store.read(cx).rooms.iter().find(|r| r.id == id).cloned()?;
        let close = |this: &mut Shell, cx: &mut Context<Shell>| {
            this.room_menu = None;
            cx.notify();
        };
        let mut list = menu::frame("room-menu", palette)
            .on_mouse_down_out(cx.listener(move |this, _, _, cx| close(this, cx)))
            .child(menu::caption(room.name.clone(), palette));

        if room.membership == horo_core::dto::RoomMembership::Invited {
            let rid = id.clone();
            list = list.child(menu::item("rm-decline", "decline invite", true, None, palette).text_color(palette.danger).on_click(cx.listener(
                move |this, _, window, cx| {
                    close(this, cx);
                    this.open_room_settings(rid.clone(), window, cx);
                    this.ask_to_leave(cx);
                },
            )));
        } else {
            let (rid, unread) = (id.clone(), room.has_unread);
            if unread {
                list = list.child(menu::item("rm-read", "mark as read", true, None, palette).on_click(cx.listener(move |this, _, _, cx| {
                    close(this, cx);
                    this.on_rooms(vec![rid.clone()], cx, |core, id| Box::pin(async move { core_rooms::mark_read(&core, &id).await }));
                })));
            } else {
                list = list.child(menu::item("rm-unread", "mark as unread", true, None, palette).on_click(cx.listener(move |this, _, _, cx| {
                    close(this, cx);
                    this.on_rooms(vec![rid.clone()], cx, |core, id| Box::pin(async move { core_rooms::set_marked_unread(&core, &id, true).await }));
                })));
            }
            list = list.child(menu::separator(palette));
            let (rid, muted) = (id.clone(), room.is_muted);
            let mute_words = if room.is_direct { "mute chat" } else { "mute room" };
            list = list.child(menu::item("rm-mute", mute_words, true, Some(muted), palette).on_click(cx.listener(move |this, _, _, cx| {
                close(this, cx);
                this.on_rooms(vec![rid.clone()], cx, move |core, id| {
                    Box::pin(async move { if muted { core_rooms::set_muted(&core, &id, false).await } else { core_rooms::set_notify_mode(&core, &id, NotifyMode::Mute).await } })
                });
            })));
            list = list.child(menu::caption("notifications", palette));
            let mode = room.notify_mode.unwrap_or(NotifyMode::All);
            for (m, words) in [(NotifyMode::All, "all messages"), (NotifyMode::Mentions, "only @mentions"), (NotifyMode::Mute, "nothing")] {
                let rid = id.clone();
                list = list.child(menu::item(SharedString::from(format!("rm-notify-{words}")), words, true, Some(mode == m), palette).on_click(cx.listener(
                    move |this, _, _, cx| {
                        close(this, cx);
                        let rid_pref = rid.clone();
                        this.store.update(cx, |s, cx| s.update_prefs(|p| { p.room_notify_overrides.remove(&rid_pref); }, cx));
                        this.on_rooms(vec![rid.clone()], cx, move |core, id| Box::pin(async move { core_rooms::set_notify_mode(&core, &id, m).await }));
                    },
                )));
            }
            let now_secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let timed_muted = self.store.read(cx).prefs.room_notify_overrides.get(&id).is_some_and(|o| o.is_muted_now(now_secs));
            if timed_muted {
                let rid = id.clone();
                list = list.child(menu::item("rm-unmute-timed", "unmute timed silence", true, Some(true), palette).on_click(cx.listener(move |this, _, _, cx| {
                    close(this, cx);
                    this.store.update(cx, |s, cx| s.update_prefs(|p| { p.room_notify_overrides.remove(&rid); }, cx));
                })));
            } else {
                for (mins, label) in [(15u64, "mute for 15 min"), (60, "mute for 1 hour"), (480, "mute for 8 hours"), (1440, "mute for 24 hours")] {
                    let rid = id.clone();
                    list = list.child(menu::item(SharedString::from(format!("rm-mute-{mins}")), label, true, None, palette).on_click(cx.listener(
                        move |this, _, _, cx| {
                            close(this, cx);
                            let until = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs() + mins * 60)
                                .ok();
                            this.store.update(cx, |s, cx| {
                                s.update_prefs(
                                    |p| {
                                        p.room_notify_overrides.insert(rid.clone(), crate::prefs::RoomNotifyOverride::Muted { until });
                                    },
                                    cx,
                                );
                            });
                        },
                    )));
                }
            }
            // Filing it under a category of the open space, for those who may.
            let filing = {
                let store = self.store.read(cx);
                store
                    .current_space()
                    .filter(|sp| !room.is_direct && rooms::is_in_space(&room, sp) && store.can_edit_categories(&sp.id))
                    .map(|sp| (sp.id.clone(), store.categories_for(&sp.id).to_vec()))
                    .filter(|(_, cats)| !cats.is_empty())
            };
            if let Some((sid, cats)) = filing {
                list = list.child(menu::separator(palette));
                list = list.child(menu::caption("category", palette));
                let current = horo_core::matrix::categories::category_of(&cats, &id).map(|c| c.id.clone());
                let choices = cats.iter().map(|c| (Some(c.id.clone()), c.name.clone())).chain([(None, "none".to_owned())]);
                for (ix, (choice, words)) in choices.enumerate() {
                    let (sid, rid, on) = (sid.clone(), id.clone(), current == choice);
                    list = list.child(menu::item(SharedString::from(format!("rm-cat-{ix}")), words, true, Some(on), palette).on_click(cx.listener(
                        move |this, _, _, cx| {
                            close(this, cx);
                            if !on {
                                let edit = Edit::Assign { room: rid.clone(), category: choice.clone() };
                                this.store.update(cx, |s, cx| s.edit_categories(&sid, edit, cx));
                            }
                        },
                    )));
                }
            }
            list = list.child(menu::separator(palette));
            let rid = id.clone();
            let settings_words = if room.is_direct { "chat settings" } else { "edit room" };
            list = list.child(menu::item("rm-settings", settings_words, true, None, palette).on_click(cx.listener(move |this, _, window, cx| {
                close(this, cx);
                this.open_room_settings(rid.clone(), window, cx);
            })));
            let rid = id.clone();
            let leave_words = if room.is_direct { "leave chat" } else { "leave room" };
            list = list.child(menu::item("rm-leave", leave_words, true, None, palette).text_color(palette.danger).on_click(cx.listener(
                move |this, _, window, cx| {
                    close(this, cx);
                    this.open_room_settings(rid.clone(), window, cx);
                    this.ask_to_leave(cx);
                },
            )));
            if self.room_menu_can_delete.as_ref().is_some_and(|(for_id, can)| for_id == &id && *can) {
                let rid = id.clone();
                list = list.child(menu::item("rm-delete", "delete room", true, None, palette).text_color(palette.danger).on_click(cx.listener(
                    move |this, _, window, cx| {
                        close(this, cx);
                        this.open_room_settings(rid.clone(), window, cx);
                        this.ask_to_delete(cx);
                    },
                )));
            }
        }
        list = list.child(menu::separator(palette));
        let rid = id.clone();
        list = list.child(menu::item("rm-copy", "copy room id", true, None, palette).on_click(cx.listener(move |this, _, _, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(rid.clone()));
            close(this, cx);
            this.store.update(cx, |s, cx| s.show_banner(Tone::Info, "room id copied", cx));
        })));
        Some(menu::place(at, list))
    }

    /// Open a room's context menu and check whether this account may delete it.
    fn open_room_menu(&mut self, room: &RoomSummary, at: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) {
        self.space_menu = None;
        self.room_menu = Some((room.id.clone(), at));
        self.room_menu_can_delete = None;
        if !room.is_direct && room.membership == horo_core::dto::RoomMembership::Joined
            && let Ok(room_id) = OwnedRoomId::try_from(room.id.as_str())
        {
            let wanted = room.id.clone();
            let backend = Backend::global(cx);
            let task = backend.run({
                let state = backend.state.clone();
                async move { core_rooms::permissions(&*state.core().await?, &room_id).await }
            });
            cx.spawn(async move |this, cx| {
                if let Ok(Ok(perms)) = task.await {
                    let _ = this.update(cx, |this, cx| {
                        if this.room_menu.as_ref().is_some_and(|(id, _)| id == &wanted) {
                            this.room_menu_can_delete = Some((wanted, perms.can_delete));
                            cx.notify();
                        }
                    });
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// The room settings just opened, at "leave?" — leaving (and declining
    /// an invite) is confirmed there.
    fn ask_to_leave(&mut self, cx: &mut Context<Self>) {
        if let Some(settings) = &self.room_settings {
            settings.update(cx, |s, cx| s.ask_to_leave(cx));
        }
    }

    /// The room settings just opened, at "delete?".
    fn ask_to_delete(&mut self, cx: &mut Context<Self>) {
        if let Some(settings) = &self.room_settings {
            settings.update(cx, |s, cx| s.ask_to_delete(cx));
        }
    }

    fn open_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let create = cx.new(|cx| CreateRoom::new(store, window, cx));
        cx.subscribe(&create, |this, _, _: &Closed, cx| {
            this.create = None;
            cx.notify();
        })
        .detach();
        self.create = Some(create);
        cx.notify();
    }

    fn open_join(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let create = cx.new(|cx| CreateRoom::new_join(store, window, cx));
        cx.subscribe(&create, |this, _, _: &Closed, cx| {
            this.create = None;
            cx.notify();
        })
        .detach();
        self.create = Some(create);
        cx.notify();
    }

    fn open_quick_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quick_switcher.is_some() {
            self.quick_switcher = None;
            cx.notify();
            return;
        }
        let store = self.store.clone();
        let switcher = cx.new(|cx| QuickSwitcher::new(store, window, cx));
        cx.subscribe(&switcher, |this, _, _: &quick_switcher::Closed, cx| {
            this.quick_switcher = None;
            cx.notify();
        })
        .detach();
        self.quick_switcher = Some(switcher);
        cx.notify();
    }

    /// Discord-style channel hopping: `Alt+↑`/`↓` through the open sidebar, or
    /// `Alt+Shift+↑`/`↓` through unread rooms across all servers and DMs.
    fn step_room(&mut self, delta: isize, unread_only: bool, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let current = store.room.clone();
        let target: Option<(Option<String>, String)> = if unread_only {
            let unread: Vec<&RoomSummary> = store
                .rooms
                .iter()
                .filter(|r| !r.is_space && !r.is_utility && r.membership == horo_core::dto::RoomMembership::Joined && r.has_unread)
                .collect();
            if unread.is_empty() {
                None
            } else {
                let pos = current.as_deref().and_then(|id| unread.iter().position(|r| r.id == id));
                let next_ix = match pos {
                    Some(i) => (i as isize + delta).rem_euclid(unread.len() as isize) as usize,
                    None => if delta >= 0 { 0 } else { unread.len() - 1 },
                };
                let r = unread[next_ix];
                let space_id = if r.is_direct { None } else { store.spaces.iter().find(|s| rooms::is_in_space(r, s)).map(|s| s.id.clone()) };
                Some((space_id, r.id.clone()))
            }
        } else {
            let open_space = store.current_space().cloned();
            let order = open_space.as_ref().map(|s| s.children.clone()).unwrap_or_default();
            let search = self.search.read(cx).value().to_string();
            let hide_muted = open_space.as_ref().is_some_and(|s| store.prefs.hide_muted_in_spaces.contains(&s.id));
            let visible = rooms::filter(&store.rooms, &View { space: open_space.as_ref(), spaces: &store.spaces, filter: self.filter, search: &search, hide_muted });
            let layout = open_space.as_ref().map(|s| store.layout_for(&s.id).clone()).unwrap_or_default();
            let sections = rooms::group(visible, &order).into_iter().map(|(s, r)| (s, r, Vec::new())).collect();
            let flat: Vec<&RoomSummary> = rooms::arrange(sections, &layout, open_space.is_some(), false).into_iter().flat_map(|g| g.rooms).collect();
            if flat.is_empty() {
                None
            } else {
                let pos = current.as_deref().and_then(|id| flat.iter().position(|r| r.id == id));
                let next_ix = match pos {
                    Some(i) => (i as isize + delta).rem_euclid(flat.len() as isize) as usize,
                    None => if delta >= 0 { 0 } else { flat.len() - 1 },
                };
                Some((store.space.clone(), flat[next_ix].id.clone()))
            }
        };
        if let Some((space_id, room_id)) = target {
            self.store.update(cx, |s, cx| {
                if s.space != space_id {
                    s.open_space(space_id, cx);
                }
                s.open_room(room_id, cx);
            });
        }
    }

    /// Reorder a dragged server before `target_id` in `prefs.space_order`.
    fn reorder_space(&mut self, dragged_id: &str, target_id: &str, cx: &mut Context<Self>) {
        if dragged_id == target_id {
            return;
        }
        let mut order: Vec<String> = {
            let store = self.store.read(cx);
            let mut ids: Vec<String> = store.spaces.iter().map(|s| s.id.clone()).collect();
            let saved = &store.prefs.space_order;
            ids.sort_by_key(|id| saved.iter().position(|s| s == id).unwrap_or(usize::MAX));
            ids
        };
        if let Some(from) = order.iter().position(|id| id == dragged_id) {
            let moved = order.remove(from);
            if let Some(to) = order.iter().position(|id| id == target_id) {
                order.insert(to, moved);
                self.store.update(cx, |s, cx| s.update_prefs(|p| p.space_order = order, cx));
            }
        }
    }

    fn open_create_space(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let create = cx.new(|cx| CreateRoom::new_space(store, window, cx));
        cx.subscribe(&create, |this, _, _: &Closed, cx| {
            this.create = None;
            cx.notify();
        })
        .detach();
        self.create = Some(create);
        cx.notify();
    }

    /// The spaces rail, as Discord's server list: the horo logo (Direct
    /// Messages), the joined spaces (drag-to-reorder), and Explore.
    fn rail(&self, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let open = store.space.clone();
        let mut spaces = store.spaces.clone();
        let saved_order = store.prefs.space_order.clone();
        spaces.sort_by_key(|s| saved_order.iter().position(|id| id == &s.id).unwrap_or(usize::MAX));

        let home_rooms = rooms::filter(&store.rooms, &View { spaces: &spaces, ..Default::default() });
        let home_unread = rooms::unread(home_rooms.iter().copied());
        let home_call = home_rooms.iter().any(|r| r.has_active_call);
        // What's new in each space's rooms, and whether there's a call going in
        // one: people are talking there.
        let inside: HashMap<String, (rooms::Unread, bool)> = spaces
            .iter()
            .map(|s| {
                let rooms = rooms::in_space(&store.rooms, &store.spaces, &s.id);
                (s.id.clone(), (rooms::unread(rooms.iter().copied()), rooms.iter().any(|r| r.has_active_call)))
            })
            .collect();
        let home_active = open.is_none();
        let home = rail_pill(
            "pill-home".into(),
            home_active,
            home_unread.any,
            palette,
            div()
                .id("space-home")
                .relative()
                .flex_none()
                .cursor_pointer()
                .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("direct messages").build(window, cx))
                .child(
                    div()
                        .size(zpx(46.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(corner(14.))
                        .bg(palette.raised)
                        .map(|d| {
                            if home_active {
                                d.border_2().border_color(palette.accent)
                            } else {
                                d.border_1()
                                    .border_color(palette.border_subtle)
                                    .hover(|d| d.border_color(palette.accent))
                            }
                        })
                        .child(img(logo(palette)).size(zpx(28.)).flex_none()),
                )
                // What's here is written to you, mention or not.
                .when(home_unread.count > 0, |d| d.child(unread_badge(home_unread.count, true, palette)))
                .when(home_call, |d| d.child(call_badge(palette)))
                .on_click(cx.listener(|this, _, _, cx| this.store.update(cx, |s, cx| s.open_space(None, cx)))),
        );
        let mut tiles = Vec::new();
        for space in spaces {
            let id = space.id.clone();
            let active = open.as_deref() == Some(&space.id);
            let (unread, call) = inside.get(&space.id).copied().unwrap_or_default();
            let tile = rail_pill(
                SharedString::from(format!("pill-{}", space.id)),
                active,
                unread.any,
                palette,
                space_tile(
                    SharedString::from(format!("space-{}", space.id)),
                    &initials(&space.name),
                    space.avatar_url.as_deref(),
                    active,
                    accent_for(&space.id),
                    unread,
                    call,
                    palette,
                    cx,
                )
                // (On a phone it would take the long press that opens the
                // menu, which has the name at its head.)
                .when(cfg!(desktop), |d| {
                    let name = space.name.clone();
                    d.tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(name.clone()).build(window, cx))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let id = id.clone();
                    this.store.update(cx, |s, cx| s.open_space(Some(id), cx))
                }))
                .on_mouse_down(gpui::MouseButton::Right, {
                    let (id, name) = (space.id.clone(), space.name.clone());
                    cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                        this.space_menu = Some((id.clone(), name.clone(), event.position));
                        cx.stop_propagation();
                        cx.notify();
                    })
                })
                .on_drag(DraggedSpace(space.id.clone()), {
                    let name = space.name.clone();
                    let bg = palette.raised;
                    let border = palette.accent;
                    let fg = palette.text;
                    move |_, _, _, cx| {
                        let name = name.clone();
                        cx.new(move |_| DragPill { label: name, bg, border, fg })
                    }
                })
                .drag_over::<DraggedSpace>(|style, _, _, _| style.opacity(0.6))
                .on_drop(cx.listener({
                    let target_id = space.id.clone();
                    move |this, dragged: &DraggedSpace, _, cx| {
                        this.reorder_space(&dragged.0, &target_id, cx);
                    }
                })),
            );
            tiles.push(tile);
        }

        v_flex()
            .id("rail")
            .relative()
            .w(zpx(72.))
            .h_full()
            .flex_none()
            .items_center()
            .gap(space(12.))
            .pt(if cfg!(target_os = "macos") { zpx(44.) } else { space(14.) })
            .pb(zpx(16.))
            // A phone's rail is the darker ground the list's sheet sits on,
            // and has no window to drag.
            .map(|d| if cfg!(desktop) { d.bg(palette.card).border_r_1().border_color(palette.border_subtle) } else { d.bg(ground(palette)) })
            // The window's title bar is gone; its top is where you drag it.
            .when(cfg!(desktop), |d| d.child(drag_strip(zpx(40.))))
            .child(home)
            .child(div().w(zpx(32.)).h(zpx(2.)).rounded_full().bg(palette.border_subtle).flex_none())
            .child(
                v_flex()
                    .id("rail-spaces")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .items_center()
                    .gap(space(10.))
                    .overflow_y_scroll()
                    // Room for the first one's badge, which sticks out, and
                    // which scrolling would clip.
                    .mt(zpx(-5.))
                    .pt(zpx(5.))
                    .children(tiles)
                    .child(
                        div()
                            .id("rail-create-space")
                            .size(zpx(46.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .cursor_pointer()
                            .bg(palette.raised)
                            .border_1()
                            .border_color(palette.border_subtle)
                            .text_size(text(20.))
                            .text_color(palette.text_secondary)
                            .hover(|d| d.rounded(corner(14.)).border_color(palette.accent).text_color(palette.accent))
                            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("create a space").build(window, cx))
                            .child("+")
                            .on_click(cx.listener(|this, _, window, cx| this.open_create_space(window, cx))),
                    )
                    .child(
                        div()
                            .id("rail-explore")
                            .size(zpx(46.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .cursor_pointer()
                            .border_1()
                            .border_dashed()
                            .border_color(palette.border)
                            .hover(|d| d.rounded(corner(14.)).bg(palette.raised))
                            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("explore spaces").build(window, cx))
                            .child(voice::icon("icons/compass.svg").size(zpx(20.)).text_color(palette.text_tertiary))
                            .on_click(cx.listener(|this, _, window, cx| this.open_explore(window, cx))),
                    ),
            )
    }

    /// Discord-style bottom-left user control bar: your avatar + status, audio
    /// settings shortcut, and settings gear.
    fn user_bar(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (info, shown, status_label) = {
            let store = self.store.read(cx);
            let Phase::SignedIn(info) = &store.phase else { return None };
            let (shown, label) = store.shown_own_presence();
            (info.clone(), shown, label)
        };
        let name = info.display_name.clone().unwrap_or_else(|| info.user_id.clone());
        // A phone's floats over the bottom of the list, a pill with room for
        // a thumb; the desktop's is a strip under it.
        let (face_size, button, glyph, ground) = if cfg!(desktop) { (32., 28., 16., palette.inset) } else { (40., 40., 20., palette.raised) };
        let face = avatar(&info.user_id, &name, info.avatar_url.as_deref(), zpx(face_size), cx);

        Some(
            h_flex()
                .flex_none()
                .items_center()
                .gap(space(6.))
                .map(|d| {
                    if cfg!(desktop) {
                        d.px(space(10.)).py(space(8.)).bg(ground).border_t_1().border_color(palette.border_subtle)
                    } else {
                        d.absolute().left(zpx(10.)).right(zpx(10.)).bottom(zpx(6.)).p(zpx(6.)).rounded(zpx(30.)).bg(ground).border_1().border_color(palette.border_subtle).shadow_lg()
                    }
                })
                .child(
                    h_flex()
                        .id("user-bar-me")
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap(space(8.))
                        .px(space(6.))
                        .py(space(4.))
                        .rounded(corner(10.))
                        .cursor_pointer()
                        .hover(|d| d.bg(palette.raised))
                        // On press, as the pins button.
                        .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, press: &gpui::MouseDownEvent, _, cx| {
                            this.status_menu = if this.status_menu.is_some() { None } else { Some(press.position) };
                            cx.notify();
                        }))
                        .child(with_presence(face, Some(shown), ground, palette))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().truncate().text_size(text(if cfg!(desktop) { 12.5 } else { 15. })).font_weight(FontWeight::BOLD).text_color(palette.text).child(name))
                                .child(div().truncate().text_size(text(if cfg!(desktop) { 12. } else { 13. })).text_color(palette.text_tertiary).child(status_label)),
                        ),
                )
                .child(
                    div()
                        .id("user-bar-audio")
                        .size(zpx(button))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(corner(8.))
                        .cursor_pointer()
                        .text_color(palette.text_tertiary)
                        .hover(|d| d.bg(palette.raised).text_color(palette.text))
                        .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("voice & media settings").build(window, cx))
                        .child(voice::icon("icons/headphones.svg").size(zpx(glyph)).text_color(palette.text_tertiary))
                        .on_click(cx.listener(|this, _, _, cx| this.store.update(cx, |s, cx| s.show_settings(Some(SettingsSection::Voice), cx)))),
                )
                .child(
                    div()
                        .id("rail-settings")
                        .size(zpx(button))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(corner(8.))
                        .cursor_pointer()
                        .hover(|d| d.bg(palette.raised))
                        .tooltip(|window, cx| {
                            gpui_component::tooltip::Tooltip::new(if cfg!(target_os = "macos") { "settings (⌘,)" } else { "settings (ctrl+,)" }).build(window, cx)
                        })
                        .child(Icon::new(IconName::Settings).size(zpx(glyph)).text_color(palette.text_tertiary))
                        .on_click(cx.listener(|this, _, _, cx| this.open_settings(cx))),
                )
                .into_any_element(),
        )
    }

    /// A room in the list, as RoomRow in RoomList.tsx.
    fn room_row(&self, room: &RoomSummary, selected: bool, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let id = room.id.clone();
        let voice = room.is_video_room && room.membership == horo_core::dto::RoomMembership::Joined;
        let accent = accent_for(&room.id);
        let me = self.store.read(cx).own_user_id().map(str::to_owned);
        let preview = Some(preview_for(room, me.as_deref()));
        let when = room.latest.as_ref().map_or(0, |l| l.timestamp);
        #[cfg(desktop)]
        let stamp = rooms::stamp(when, chrono::Local::now());
        // A phone's says how long ago, and a room with nothing to show says
        // what it is (a voice room, its topic) or nothing, rather than "no
        // messages yet" down the list: often there are some, but encrypted
        // ones this device can't read yet.
        #[cfg(not(desktop))]
        let stamp = rooms::ago(when, chrono::Utc::now().timestamp_millis().max(0) as u64);
        #[cfg(not(desktop))]
        let preview = match &room.latest {
            None if room.membership != horo_core::dto::RoomMembership::Invited => {
                if room.is_video_room {
                    Some(match room.call_participants.len() {
                        0 => "voice room".to_owned(),
                        n => format!("{n} in the call"),
                    })
                } else {
                    room.topic.clone()
                }
            }
            _ => preview,
        };

        // The face, with what kind of room it is in one corner and the
        // person's dot (or a live call, the more urgent) in the other.
        let shown = room.dm_user_id.as_ref().filter(|_| !room.has_active_call).and_then(|user| {
            let store = self.store.read(cx);
            presence::shown(store.presence.get(user), store.presence_supported)
        });
        let picture = room_avatar(room, zpx(36.), cx);
        let face = div()
            .relative()
            .flex_none()
            .child(picture)
            .when(!room.is_direct && !room.is_space, |d| d.child(channel_badge(room.is_video_room, 16., palette.card, palette)))
            .children(shown.map(|s| presence_dot(s, zpx(12.), palette.app, palette)))
            .when(room.has_active_call, |d| {
                d.child(
                    div()
                        .absolute()
                        .right(zpx(-3.))
                        .bottom(zpx(-3.))
                        .size(zpx(14.))
                        .rounded_full()
                        .bg(palette.online)
                        .border_2()
                        .border_color(palette.card)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(voice::icon("icons/phone-call.svg").size(zpx(7.)).text_color(palette.app)),
                )
            });

        let call_hover_preview: Option<String> = room.has_active_call.then(|| {
            let store = self.store.read(cx);
            if let Some(call) = store.call.as_ref().filter(|c| c.room_id == room.id && c.is_live()) {
                let names: Vec<String> = call
                    .participants
                    .iter()
                    .map(|p| {
                        let base = if p.name.is_empty() { crate::call::user_of(&p.identity).to_owned() } else { p.name.clone() };
                        if p.screen { format!("{base} (LIVE)") } else { base }
                    })
                    .collect();
                if names.is_empty() {
                    "active call".to_owned()
                } else {
                    format!("in call: {}", names.join(", "))
                }
            } else {
                "active call — click to view or join".to_owned()
            }
        });
        let has_live_stream = self.store.read(cx).call.as_ref().is_some_and(|c| {
            c.room_id == room.id && c.is_live() && (c.sharing || c.participants.iter().any(|p| p.screen))
        });

        let name = h_flex()
            .gap(space(5.))
            .min_w_0()
            .child(
                div()
                    .truncate()
                    .font_weight(FontWeight::BOLD)
                    .text_size(text(14.5))
                    .text_color(if room.has_unread { palette.text } else { palette.text_secondary })
                    .child(room.name.clone()),
            )
            .when(has_live_stream, |d| {
                d.child(
                    div()
                        .flex_none()
                        .px(space(5.))
                        .py(zpx(1.))
                        .rounded_full()
                        .bg(palette.danger)
                        .text_size(text(9.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(palette.app)
                        .child("LIVE"),
                )
            })
            .when(room.is_encrypted, |d| d.child(voice::icon("icons/shield-check.svg").size(zpx(12.)).text_color(palette.accent).flex_none()))
            .when(room.is_muted, |d| d.child(voice::icon("icons/bell-off.svg").size(zpx(12.)).text_color(palette.text_tertiary).flex_none()));

        let badge = room.has_unread.then(|| {
            let count = room.notification_count;
            div()
                .min_w(zpx(19.))
                .h(zpx(19.))
                .px(space(6.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(text(9.5))
                .font_weight(FontWeight::EXTRA_BOLD)
                .text_color(palette.text_on_accent)
                .bg(if room.highlight_count > 0 { palette.accent_secondary } else { palette.accent })
                .child(match count {
                    0 => "·".to_owned(),
                    n if n > 99 => "99+".to_owned(),
                    n => n.to_string(),
                })
        });

        let open_chat_btn = voice.then(|| {
            let chat_id = id.clone();
            div()
                .id(SharedString::from(format!("room-chat-{}", room.id)))
                .flex_none()
                .size(zpx(26.))
                .rounded(corner(8.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .invisible()
                .group_hover("room-row", |s| s.visible())
                .text_color(palette.text_tertiary)
                .hover(|d| d.bg(palette.raised).text_color(palette.text))
                .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("Open Chat").build(window, cx))
                .child(voice::icon("icons/messages-square.svg").size(zpx(15.)))
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    let chat_id = chat_id.clone();
                    this.store.update(cx, |s, cx| s.open_room(chat_id, cx));
                }))
        });

        h_flex()
            .id(SharedString::from(format!("room-{}", room.id)))
            .group("room-row")
            .gap(space(10.))
            .px(space(10.))
            .py(space(9.))
            .mb(zpx(2.))
            .rounded(corner(16.))
            .cursor_pointer()
            .when(selected, |row| {
                row.bg(Hsla { a: 0.07, ..palette.text }).shadow(vec![gpui::BoxShadow {
                    color: accent,
                    offset: gpui::point(zpx(3.), zpx(0.)),
                    blur_radius: zpx(0.),
                    spread_radius: zpx(0.),
                    inset: true,
                }])
            })
            .when(!selected, |row| row.hover(|row| row.bg(Hsla { a: 0.05, ..palette.text })))
            .when_some(call_hover_preview, |row, tip| {
                row.tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
            })
            .when(cfg!(not(desktop)), |row| row.active(|row| row.bg(Hsla { a: 0.1, ..palette.text })))
            .child(face)
            .map(|row| {
                let preview = preview.map(|p| div().mt(zpx(1.)).flex_1().min_w_0().truncate().text_size(text(if cfg!(desktop) { 12. } else { 13. })).text_color(palette.text_tertiary).child(p.replace('\n', " ")));
                if cfg!(desktop) {
                    row.child(v_flex().flex_1().min_w_0().child(name).children(preview)).children(open_chat_btn).child(
                        v_flex()
                            .flex_none()
                            .items_end()
                            .gap(space(4.))
                            .child(div().font_family(palette.mono_font.clone()).text_size(text(10.)).text_color(palette.text_tertiary).child(stamp))
                            .children(badge),
                    )
                } else {
                    // A phone's: when it was on the name's line, the badge on
                    // the preview's, as Discord's.
                    row.child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(h_flex().gap(space(8.)).child(name.flex_1()).child(div().flex_none().text_size(text(12.)).text_color(palette.text_tertiary).child(stamp)))
                            .when(preview.is_some() || badge.is_some(), |col| col.child(h_flex().gap(space(8.)).children(preview).when(badge.is_some(), |l| l.child(div().flex_1())).children(badge))),
                    )
                }
            })
            .on_mouse_down(gpui::MouseButton::Right, {
                let room = room.clone();
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    this.open_room_menu(&room, event.position, cx);
                    cx.stop_propagation();
                })
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                let id = id.clone();
                this.store.update(cx, |s, cx| {
                    s.open_room(id.clone(), cx);
                    // A voice room is a call you walk into, as in Discord:
                    // clicking it joins (already in it, nothing changes).
                    if voice {
                        s.join_call(id, cx);
                    }
                })
            }))
    }

    /// A room in the space we haven't joined yet, as UnjoinedRow in RoomList.tsx.
    fn unjoined_row(&self, room: &PublicRoom, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let name = room.name.clone().or_else(|| room.alias.clone()).unwrap_or_else(|| "a room".into());
        let busy = self.joining.contains(&room.id);
        let picture = avatar(&room.id, &name, room.avatar_url.as_deref(), zpx(36.), cx);
        let face = div()
            .relative()
            .flex_none()
            .opacity(0.55)
            .child(picture)
            .child(channel_badge(room.is_voice, 16., palette.card, palette));
        let subtitle = if busy {
            "joining…"
        } else if room.is_voice {
            "click to join and hop in"
        } else {
            "click to join"
        };
        let target = room.clone();
        h_flex()
            .id(SharedString::from(format!("unjoined-{}", room.id)))
            .gap(space(10.))
            .px(space(10.))
            .py(space(9.))
            .mb(zpx(2.))
            .rounded(corner(16.))
            .cursor_pointer()
            .hover(|row| row.bg(Hsla { a: 0.05, ..palette.text }))
            .when(cfg!(not(desktop)), |row| row.active(|row| row.bg(Hsla { a: 0.1, ..palette.text })))
            .child(face)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().truncate().font_weight(FontWeight::BOLD).text_size(text(14.5)).text_color(palette.text_tertiary).child(name))
                    .child(div().mt(zpx(1.)).truncate().text_size(text(12.)).text_color(palette.text_tertiary).child(subtitle)),
            )
            .child(voice::icon("icons/circle-plus.svg").size(zpx(16.)).text_color(palette.text_tertiary).flex_none())
            .on_click(cx.listener(move |this, _, _, cx| this.join_unjoined(target.clone(), cx)))
    }

    /// The room list, as RoomList.tsx: the space's name, how much is
    /// unread, search and filters, then the sections.
    fn room_list(&self, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let open_space = store.current_space().cloned();
        let spaces = store.spaces.clone();
        let selected = store.room.clone();
        // (A phone's home holds group chats too, in the one list.)
        let title = open_space.as_ref().map_or_else(|| if cfg!(desktop) { "direct messages" } else { "messages" }.to_owned(), |s| s.name.clone());
        let order = open_space.as_ref().map(|s| s.children.clone()).unwrap_or_default();
        let rooms = store.rooms.clone();
        let sync = store.sync;

        let search = self.search.read(cx).value().to_string();
        let hide_muted = open_space.as_ref().is_some_and(|s| store.prefs.hide_muted_in_spaces.contains(&s.id));
        let visible = rooms::filter(&rooms, &View { space: open_space.as_ref(), spaces: &spaces, filter: self.filter, search: &search, hide_muted });
        #[cfg(desktop)]
        let unread_total: u64 = visible.iter().map(|r| r.notification_count).sum();
        let joined_groups = rooms::group(visible, &order);
        let hierarchy = open_space
            .as_ref()
            .and_then(|s| self.space_hierarchy.as_ref().filter(|(id, _, _)| id == &s.id).map(|(_, _, h)| h.as_slice()))
            .unwrap_or(&[]);
        let unjoined = match &open_space {
            Some(space) => rooms::unjoined_in_space(space, hierarchy, &rooms, self.filter, &search),
            None => Vec::new(),
        };

        // Fold unjoined channels into the rooms section, as `withUnjoined`
        // in src/store/index.ts.
        let mut sections: Vec<(rooms::Section, Vec<&RoomSummary>, Vec<&PublicRoom>)> =
            joined_groups.into_iter().map(|(s, r)| (s, r, Vec::new())).collect();
        if !unjoined.is_empty() {
            match sections.iter_mut().find(|(s, _, _)| *s == rooms::Section::Rooms) {
                Some(existing) => existing.2 = unjoined,
                None => sections.push((rooms::Section::Rooms, Vec::new(), unjoined)),
            }
        }

        let (layout, can_categorise, collapsed) = {
            let store = self.store.read(cx);
            match &open_space {
                Some(sp) => (store.layout_for(&sp.id).clone(), store.can_edit_categories(&sp.id), store.prefs.collapsed_categories.clone()),
                None => (Default::default(), false, Vec::new()),
            }
        };
        let browsing = search.trim().is_empty() && self.filter == Filter::All;
        // A phone's home is one list, newest first, as Discord's; a space
        // keeps its rooms where they're put.
        let groups = if cfg!(desktop) || open_space.is_some() { rooms::arrange(sections, &layout, open_space.is_some(), browsing) } else { rooms::recent(sections) };
        let space_id = open_space.as_ref().map(|s| s.id.clone()).unwrap_or_default();
        // Rooms move by dragging only while the whole list is showing: a
        // drop into a filtered list would have to guess where hidden rooms go.
        let can_drag = can_categorise && browsing;

        let mut list = v_flex().id("room-list").flex_1().min_h_0().overflow_y_scroll().px(space(10.)).pb(space(16.));
        // A phone's home starts with the calls going on, wherever they are;
        // a space's show in its own list.
        #[cfg(not(desktop))]
        if open_space.is_none() && browsing {
            // (Each scrolls its own way: a drag up from the cards is the list's.)
            list = list.restrict_scroll_to_axis().children(self.active_now(&rooms, &spaces, palette, cx));
        }
        for group in &groups {
            let category = group.category().map(str::to_owned);
            let fold_key = category.as_ref().map(|c| format!("{space_id}/{c}"));
            // Searching opens every category: a match hidden in a fold isn't found.
            let folded = browsing && fold_key.as_ref().is_some_and(|k| collapsed.contains(k));
            let droppable = can_drag && group.kind != rooms::GroupKind::Fixed;
            let order = group.ids();
            // The whole run is a drop target too, for a drop that lands
            // between rows, on the "empty" line, or below the last room: the
            // room goes to the end. Rows and headings take theirs first.
            let mut section = v_flex().id(SharedString::from(format!("room-group-{}", category.as_deref().unwrap_or(group.title.as_deref().unwrap_or("loose")))));
            if droppable {
                let (sid, cat, order) = (space_id.clone(), category.clone(), order.clone());
                section = section
                    .rounded(corner(12.))
                    .drag_over::<DraggedRoom>(|style, _, _, cx| style.bg(Hsla { a: 0.04, ..cx.global::<Palette>().text }))
                    .on_drop(cx.listener(move |this, dragged: &DraggedRoom, _, cx| {
                        let mut order: Vec<String> = order.iter().filter(|id| **id != dragged.id).cloned().collect();
                        order.push(dragged.id.clone());
                        let edit = Edit::Place { room: dragged.id.clone(), category: cat.clone(), order };
                        this.store.update(cx, |s, cx| s.edit_categories(&sid, edit, cx));
                    }));
            }
            if let Some(title) = &group.title {
                let heading = h_flex()
                    .gap(space(8.))
                    .px(space(8.))
                    .pt(space(14.))
                    .pb(space(6.))
                    .border_t_2()
                    .border_color(gpui::transparent_black())
                    .font_family(palette.heading_font.clone())
                    .text_size(label(9.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text_tertiary);
                let count = (group.rooms.len() + group.unjoined.len()).to_string();
                let heading = match (&category, fold_key.clone()) {
                    (Some(category), Some(key)) => {
                        let (sid, cid) = (space_id.clone(), category.clone());
                        heading
                            .id(SharedString::from(format!("category-{category}")))
                            .cursor_pointer()
                            .hover(|d| d.text_color(palette.text_secondary))
                            .child(div().w(zpx(8.)).child(if folded { "›" } else { "⌄" }))
                            .child(title.clone())
                            .child(div().flex_1().h(zpx(1.)).bg(palette.border_subtle))
                            .child(count)
                            .when(can_categorise, |h| {
                                let cid = category.clone();
                                h.child(
                                    div()
                                        .id(SharedString::from(format!("category-add-{category}")))
                                        .px(space(2.))
                                        .text_size(text(13.))
                                        .hover(|d| d.text_color(palette.accent))
                                        .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("make a room here").build(window, cx))
                                        .child("+")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.open_create_in_category(cid.clone(), window, cx)
                                        })),
                                )
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let key = key.clone();
                                this.store.update(cx, |s, cx| {
                                    s.update_prefs(
                                        |p| {
                                            if p.collapsed_categories.contains(&key) {
                                                p.collapsed_categories.retain(|k| *k != key);
                                            } else {
                                                p.collapsed_categories.push(key);
                                            }
                                        },
                                        cx,
                                    )
                                });
                            }))
                            .when(can_categorise, |h| {
                                let (sid, cid) = (sid.clone(), cid.clone());
                                h.on_mouse_down(
                                    gpui::MouseButton::Right,
                                    cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                                        this.space_menu = None;
                                        this.room_menu = None;
                                        this.category_menu = Some((sid.clone(), cid.clone(), event.position));
                                        cx.stop_propagation();
                                        cx.notify();
                                    }),
                                )
                            })
                            // Drag a heading onto another to move the category
                            // above it; drop a room on one to put it first there.
                            .when(can_drag, |h| {
                                let (sid, cid, before) = (sid.clone(), cid.clone(), category.clone());
                                let (sid2, cid2) = (sid.clone(), cid.clone());
                                let order = order.clone();
                                h.on_drag(DraggedCategory(category.clone()), drag_pill(title.clone(), palette))
                                    // A category lands above this one: the line on top.
                                    .drag_over::<DraggedCategory>(|style, _, _, cx| style.border_color(cx.global::<Palette>().accent))
                                    // A room lands first inside it: the line under the
                                    // heading, where it will go, not above it, where it
                                    // reads as "after the room before".
                                    .drag_over::<DraggedRoom>(|style, _, _, cx| style.border_t_0().border_b_2().border_color(cx.global::<Palette>().accent))
                                    .on_drop(cx.listener(move |this, dragged: &DraggedCategory, _, cx| {
                                        let edit = Edit::MoveCategory { id: dragged.0.clone(), before: Some(before.clone()) };
                                        this.store.update(cx, |s, cx| s.edit_categories(&sid, edit, cx));
                                    }))
                                    .on_drop(cx.listener(move |this, dragged: &DraggedRoom, _, cx| {
                                        let mut order: Vec<String> = order.iter().filter(|id| **id != dragged.id).cloned().collect();
                                        order.insert(0, dragged.id.clone());
                                        let edit = Edit::Place { room: dragged.id.clone(), category: Some(cid2.clone()), order };
                                        this.store.update(cx, |s, cx| s.edit_categories(&sid2, edit, cx));
                                    }))
                            })
                            .into_any_element()
                    }
                    _ => heading.child(title.clone()).child(div().flex_1().h(zpx(1.)).bg(palette.border_subtle)).child(count).into_any_element(),
                };
                section = section.child(heading);
            }
            // Every row of a space's room list can be dragged, and dropping
            // a room on a row puts it just above that one, in its category.
            let row = |list: gpui::Stateful<gpui::Div>, ix: usize, id: &str, name: &str, element: AnyElement, cx: &mut Context<Self>| {
                if !droppable {
                    return list.child(element);
                }
                let (sid, cat, target) = (space_id.clone(), category.clone(), id.to_owned());
                let order = order.clone();
                list.child(
                    div()
                        .id(SharedString::from(format!("room-slot-{}-{ix}", category.as_deref().unwrap_or("loose"))))
                        .border_t_2()
                        .border_color(gpui::transparent_black())
                        .on_drag(DraggedRoom { id: id.to_owned() }, drag_pill(name.to_owned(), palette))
                        .drag_over::<DraggedRoom>(|style, _, _, cx| style.border_color(cx.global::<Palette>().accent))
                        .on_drop(cx.listener(move |this, dragged: &DraggedRoom, _, cx| {
                            if dragged.id == target {
                                return;
                            }
                            let mut order: Vec<String> = order.iter().filter(|id| **id != dragged.id).cloned().collect();
                            let at = order.iter().position(|id| *id == target).unwrap_or(order.len());
                            order.insert(at, dragged.id.clone());
                            let edit = Edit::Place { room: dragged.id.clone(), category: cat.clone(), order };
                            this.store.update(cx, |s, cx| s.edit_categories(&sid, edit, cx));
                        }))
                        .child(element),
                )
            };
            for (ix, room) in group.rooms.iter().enumerate() {
                let is_selected = selected.as_deref() == Some(room.id.as_str());
                // A folded category still shows the open room, unread ones,
                // and any with someone in its call, as Discord does.
                if folded && !is_selected && !room.has_unread && !(room.is_video_room && room.has_active_call) {
                    continue;
                }
                let mut element = v_flex().child(self.room_row(room, is_selected, palette, cx));
                if room.is_video_room {
                    element = element.children(voice::roster(room, &self.store, palette, cx));
                }
                section = row(section, ix, &room.id, &room.name, element.into_any_element(), cx);
            }
            if !folded {
                for (ix, room) in group.unjoined.iter().enumerate() {
                    let name = room.name.clone().or_else(|| room.alias.clone()).unwrap_or_else(|| "a room".into());
                    let element = self.unjoined_row(room, palette, cx).into_any_element();
                    section = row(section, group.rooms.len() + ix, &room.id, &name, element, cx);
                }
            }
            // The end of the run: dropping here puts a room last in it. For the
            // rooms in no category this is the gap above the first heading.
            if droppable && (!group.rooms.is_empty() || !group.unjoined.is_empty()) {
                let (sid, cat, order) = (space_id.clone(), category.clone(), order.clone());
                section = section.child(
                    div()
                        .id(SharedString::from(format!("room-group-end-{}", category.as_deref().unwrap_or("loose"))))
                        .h(zpx(10.))
                        .border_t_2()
                        .border_color(gpui::transparent_black())
                        .drag_over::<DraggedRoom>(|style, _, _, cx| style.border_color(cx.global::<Palette>().accent))
                        .on_drop(cx.listener(move |this, dragged: &DraggedRoom, _, cx| {
                            let mut order: Vec<String> = order.iter().filter(|id| **id != dragged.id).cloned().collect();
                            order.push(dragged.id.clone());
                            let edit = Edit::Place { room: dragged.id.clone(), category: cat.clone(), order };
                            this.store.update(cx, |s, cx| s.edit_categories(&sid, edit, cx));
                        })),
                );
            }
            if !folded && category.is_some() && group.rooms.is_empty() && group.unjoined.is_empty() {
                section = section.child(div().px(space(10.)).py(space(10.)).text_size(text(11.5)).text_color(palette.text_tertiary).child(if can_categorise {
                    "empty — drag rooms here, or use +"
                } else {
                    "nothing here yet"
                }));
            }
            list = list.child(section);
        }
        // Below the last room: a drop here takes a room out of its category,
        // to the bottom of the uncategorised ones.
        if can_drag && !layout.categories.is_empty() {
            let sid = space_id.clone();
            let order = groups.iter().find(|g| g.kind == rooms::GroupKind::Loose).map(|g| g.ids()).unwrap_or_default();
            list = list.child(
                div()
                    .id("room-list-uncategorise")
                    .mt(space(8.))
                    .py(space(10.))
                    .rounded(corner(10.))
                    .border_1()
                    .border_dashed()
                    .border_color(gpui::transparent_black())
                    .text_center()
                    .text_size(text(11.))
                    .text_color(gpui::transparent_black())
                    .child("drop here to take it out of its category")
                    .drag_over::<DraggedRoom>(|style, _, _, cx| {
                        let palette = cx.global::<Palette>();
                        style.border_color(palette.accent).text_color(palette.text_tertiary)
                    })
                    .on_drop(cx.listener(move |this, dragged: &DraggedRoom, _, cx| {
                        let mut order: Vec<String> = order.iter().filter(|id| **id != dragged.id).cloned().collect();
                        order.push(dragged.id.clone());
                        let edit = Edit::Place { room: dragged.id.clone(), category: None, order };
                        this.store.update(cx, |s, cx| s.edit_categories(&sid, edit, cx));
                    })),
            );
        }
        if groups.is_empty() {
            let synced = matches!(self.store.read(cx).sync, Some(SyncState::Running));
            let show_create = search.trim().is_empty() && self.filter == Filter::All && (!rooms.is_empty() || synced);
            let empty = if !search.trim().is_empty() {
                "nothing matches that~".to_owned()
            } else if self.filter != Filter::All {
                format!("no {} rooms right now", filter_name(self.filter))
            } else if rooms.is_empty() && !synced {
                "loading rooms…".to_owned()
            } else if rooms.is_empty() {
                "no rooms yet~".to_owned()
            } else if open_space.is_some() {
                "nothing here yet — this space has no rooms you've joined".to_owned()
            } else {
                "no direct messages yet~".to_owned()
            };
            list = list.child(
                v_flex()
                    .items_center()
                    .gap(space(14.))
                    .px(space(16.))
                    .py(space(40.))
                    .text_center()
                    .text_size(text(13.))
                    .text_color(palette.text_tertiary)
                    .child(empty)
                    .when(show_create, |d| {
                        d.child(Button::new("empty-create-room").small().primary().label("make or join a room").on_click(cx.listener(|this, _, window, cx| this.open_create(window, cx))))
                    }),
            );
        }

        let status = match sync {
            Some(SyncState::Running) | None => None,
            Some(SyncState::Offline) => Some("offline"),
            Some(SyncState::Error) => Some("connection trouble"),
            Some(SyncState::Idle | SyncState::Terminated) => Some("connecting…"),
        };
        #[cfg(desktop)]
        let caught_up = match status {
            Some(status) => status.to_owned(),
            None if unread_total > 0 => format!("{unread_total} unread"),
            None => "all caught up".to_owned(),
        };

        let filtered = self.filter != Filter::All;
        let search_box = h_flex()
            .when(cfg!(desktop), |d| d.mt(zpx(12.)))
            .gap(space(8.))
            .px(space(14.))
            .py(space(if cfg!(desktop) { 6. } else { 9. }))
            .rounded_full()
            .bg(palette.inset)
            .border_1()
            .border_color(palette.border_subtle)
            .child(Icon::new(IconName::Search).size(zpx(14.)).text_color(palette.text_tertiary))
            .child(div().flex_1().text_size(text(13.)).child(Input::new(&self.search).appearance(false)))
            .child(
                div()
                    .id("room-filters")
                    .relative()
                    .cursor_pointer()
                    .child(voice::icon("icons/funnel.svg").size(zpx(15.)).text_color(if filtered || self.filters_open { palette.accent } else { palette.text_tertiary }))
                    .when(filtered && !self.filters_open, |d| {
                        d.child(div().absolute().top(zpx(-2.)).right(zpx(-2.)).size(zpx(6.)).rounded_full().bg(palette.accent))
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.filters_open = !this.filters_open;
                        cx.notify();
                    })),
            );
        let chips = self.filters_open.then(|| {
            h_flex().gap(space(6.)).mt(zpx(12.)).children([Filter::All, Filter::Unread, Filter::Dms, Filter::Muted].into_iter().map(|f| {
                let on = self.filter == f;
                div()
                    .id(SharedString::from(format!("filter-{}", filter_name(f))))
                    .px(space(11.))
                    .py(space(6.))
                    .rounded(corner(12.))
                    .cursor_pointer()
                    .text_size(text(9.5))
                    .font_weight(FontWeight::EXTRA_BOLD)
                    .border_1()
                    .map(|d| if on { d.bg(palette.accent).text_color(palette.text_on_accent).border_color(palette.app) } else { d.bg(palette.raised).text_color(palette.text_tertiary).border_color(palette.border_subtle) })
                    .child(filter_name(f).to_uppercase())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.filter = f;
                        cx.notify();
                    }))
            }))
        });

        // Clipping is square, so on a phone each layer of the banner takes the
        // sheet's corner itself (its 20, less the border).
        let banner_corner = zpx(if cfg!(desktop) { 0. } else { 19. });
        let space_banner: Option<AnyElement> = open_space.as_ref().and_then(|sp| {
            let profile = self.store.read(cx).space_profile(&sp.id).cloned()?;
            let bg = if let Some(image) = profile.banner_url.as_deref().and_then(|mxc| crate::media::Media::image(mxc, Some((640, 280)), cx)) {
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top_0()
                    .h(zpx(128.))
                    .overflow_hidden()
                    .child(gpui::StyledImage::object_fit(gpui::img(image).size_full().rounded_tl(banner_corner), gpui::ObjectFit::Cover))
            } else if let Some((a, b)) = profile.banner.as_deref().and_then(space_settings::banner_gradient) {
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top_0()
                    .h(zpx(128.))
                    .rounded_tl(banner_corner)
                    .bg(gpui::linear_gradient(135., gpui::linear_color_stop(gpui::rgb(a), 0.), gpui::linear_color_stop(gpui::rgb(b), 1.)))
            } else {
                return None;
            };
            Some(
                bg.child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded_tl(banner_corner)
                        .bg(gpui::linear_gradient(
                            180.,
                            gpui::linear_color_stop(Hsla { a: 0.12, ..gpui::black() }, 0.),
                            gpui::linear_color_stop(palette.card, 1.),
                        )),
                )
                .into_any_element(),
            )
        });
        let has_banner = space_banner.is_some();

        // The desktop's header: title, how things stand, its buttons, and
        // the search field under them.
        #[cfg(desktop)]
        let top = v_flex()
                    .relative()
                    .px(space(18.))
                    .pt(if has_banner { zpx(76.) } else { space(18.) })
                    .pb(space(12.))
                    .child(
                        h_flex()
                            .justify_between()
                            .items_end()
                            .gap(space(8.))
                            .child(
                                div()
                                    .truncate()
                                    .font_family(palette.heading_font.clone())
                                    .font_weight(FontWeight::EXTRA_BOLD)
                                    .text_size(heading(20.))
                                    .text_color(palette.text)
                                    .child(title),
                            )
                            .child(
                                h_flex()
                                    .flex_none()
                                    .gap(space(10.))
                                    .pb(zpx(2.))
                                    .child(
                                        div()
                                            .font_family(palette.mono_font.clone())
                                            .text_size(text(11.))
                                            .text_color(if status.is_some() { palette.idle } else { palette.text_tertiary })
                                            .child(caught_up),
                                    )
                                    .when_some(open_space.clone(), |row, sp| {
                                        row.child(
                                            div()
                                                .id("space-settings-btn")
                                                .size(zpx(26.))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .rounded_full()
                                                .cursor_pointer()
                                                .bg(palette.card)
                                                .border_1()
                                                .border_color(palette.border)
                                                .hover(|d| d.bg(palette.raised))
                                                .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("space settings").build(window, cx))
                                                .child(Icon::new(IconName::Settings).size(zpx(13.)).text_color(palette.text_secondary))
                                                .on_click(cx.listener(move |this, _, window, cx| this.open_space_settings(sp.id.clone(), sp.name.clone(), SpaceSection::Profile, window, cx))),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id("create-room")
                                            .size(zpx(26.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded_full()
                                            .cursor_pointer()
                                            .bg(palette.card)
                                            .border_1()
                                            .border_color(palette.border)
                                            .hover(|d| d.bg(palette.raised))
                                            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("make or join a room").build(window, cx))
                                            .child(voice::icon("icons/plus.svg").size(zpx(13.)).text_color(palette.text_secondary))
                                            .on_click(cx.listener(|this, _, window, cx| this.open_create(window, cx))),
                                    ),
                            ),
                    )
                    .child(search_box)
                    .children(chips);
        // A phone's: the title beside round buttons, and search behind one of
        // them until it's wanted, so the rooms start near the top.
        #[cfg(not(desktop))]
        let top = {
            let searching = self.searching || !search.is_empty() || self.filters_open || filtered;
            let round = |id: &'static str| {
                div().id(id).size(zpx(38.)).flex().flex_none().items_center().justify_center().rounded_full().cursor_pointer().bg(palette.raised).active(|d| d.bg(palette.inset))
            };
            v_flex()
                .px(space(16.))
                .pt(if has_banner { zpx(76.) } else { zpx(14.) })
                .pb(space(10.))
                .gap(zpx(12.))
                .child(
                    h_flex()
                        .gap(zpx(8.))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().truncate().font_weight(FontWeight::BOLD).text_size(zpx(22.)).text_color(palette.text).child(title))
                                .children(status.map(|s| div().text_size(zpx(12.)).text_color(palette.idle).child(s))),
                        )
                        .when_some(open_space.clone(), |row, sp| {
                            row.child(
                                round("space-settings-btn")
                                    .child(Icon::new(IconName::Settings).size(zpx(18.)).text_color(palette.text_secondary))
                                    .on_click(cx.listener(move |this, _, window, cx| this.open_space_settings(sp.id.clone(), sp.name.clone(), SpaceSection::Profile, window, cx))),
                            )
                        })
                        .when(!searching, |row| {
                            row.child(round("open-search").child(Icon::new(IconName::Search).size(zpx(18.)).text_color(palette.text_secondary)).on_click(cx.listener(|this, _, window, cx| {
                                this.searching = true;
                                this.search.update(cx, |s, cx| s.focus(window, cx));
                                cx.notify();
                            })))
                        })
                        .child(
                            // Like search beside it, with the plus in the accent:
                            // a solid accent disc outshouted the whole screen.
                            round("create-room").child(voice::icon("icons/plus.svg").size(zpx(20.)).text_color(palette.accent))
                                .on_click(cx.listener(|this, _, window, cx| this.open_create(window, cx))),
                        ),
                )
                .when(searching, |d| {
                    d.child(
                        h_flex().gap(zpx(12.)).child(search_box.flex_1()).child(
                            div().id("search-cancel").py(zpx(8.)).text_size(zpx(15.)).text_color(palette.accent).cursor_pointer().child("cancel").on_click(cx.listener(|this, _, window, cx| this.stop_searching(window, cx))),
                        ),
                    )
                })
                .children(chips)
        };

        // The desktop's is a column of the user's width; a phone's is the
        // screen beside the rail, a sheet with its corner rounded over the
        // rail's ground.
        #[cfg(desktop)]
        let column = v_flex()
            .relative()
            .w(zpx(store_width(&self.store, Pane::RoomList, cx)))
            .flex_none()
            .child(resize_handle(Pane::RoomList, palette))
            .border_r_1()
            .border_color(palette.border_subtle);
        #[cfg(not(desktop))]
        let column = v_flex().relative().flex_1().min_w_0().rounded_tl(zpx(20.)).border_t_1().border_l_1().border_color(palette.border_subtle);
        let column = column
            .h_full()
            .bg(palette.card)
            .children(space_banner)
            .when(cfg!(desktop), |d| d.child(drag_strip(zpx(18.))))
            .child(top);
        // A phone's own bar floats over the bottom of the list, which runs on
        // under it far enough for the last room to clear it.
        #[cfg(desktop)]
        let column = column.child(list).children(voice::panel(&self.store, palette, cx)).children(self.user_bar(palette, cx));
        #[cfg(not(desktop))]
        let column = column
            .child(div().relative().flex_1().min_h_0().flex().flex_col().child(list.pb(zpx(84.))).children(self.user_bar(palette, cx)))
            .children(voice::panel(&self.store, palette, cx));
        column
    }

    /// The calls other people are having in your rooms, side by side; nothing
    /// when there are none.
    #[cfg(not(desktop))]
    fn active_now(&self, rooms: &[RoomSummary], spaces: &[horo_core::dto::SpaceSummary], palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let mine = self.store.read(cx).call.as_ref().map(|c| c.room_id.clone());
        let calls = rooms::calls(rooms, mine.as_deref());
        if calls.is_empty() {
            return None;
        }
        let alone = calls.len() == 1;
        let cards: Vec<AnyElement> = calls
            .into_iter()
            .map(|room| {
                let place = spaces.iter().find(|s| rooms::is_in_space(room, s)).map(|s| s.name.clone());
                voice::active_card(room, place, alone, &self.store, palette, cx)
            })
            .collect();
        Some(
            v_flex()
                .flex_none()
                .gap(zpx(8.))
                .pt(zpx(4.))
                .pb(zpx(14.))
                .child(div().px(space(8.)).text_size(zpx(13.)).text_color(palette.text_tertiary).child("active now"))
                .child(h_flex().id("active-now").items_stretch().gap(zpx(10.)).overflow_x_scroll().restrict_scroll_to_axis().children(cards))
                .into_any_element(),
        )
    }

    /// The top of a room, as ChatPane.tsx: its face, name and lock, the
    /// person's presence (a DM) or the topic and alias, then the member
    /// count and the call button.
    fn room_header(&self, room: &RoomSummary, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let shown = room.dm_user_id.as_ref().and_then(|user| {
            let store = self.store.read(cx);
            presence::shown(store.presence.get(user), store.presence_supported).zip(store.presence.get(user).cloned())
        });
        let info_open = self.store.read(cx).prefs.show_info_panel;
        let face_room = room.id.clone();
        let picture = room_avatar(room, zpx(42.), cx);
        let face = div()
            .id("header-face")
            .relative()
            .flex_none()
            .cursor_pointer()
            .hover(|d| d.opacity(0.85))
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(if info_open { "hide room info" } else { "show room info" }).build(window, cx)
            })
            // A phone has no room for the panel; the room's settings it is.
            .on_click(cx.listener(move |this, _, window, cx| {
                if cfg!(desktop) {
                    this.store.update(cx, |s, cx| s.update_prefs(|p| p.show_info_panel = !p.show_info_panel, cx));
                } else {
                    this.open_room_settings(face_room.clone(), window, cx);
                }
            }))
            .child(picture)
            .when(!room.is_direct, |d| d.child(channel_badge(room.is_video_room, 18., palette.app, palette)))
            .children(shown.as_ref().map(|(s, _)| presence_dot(*s, zpx(13.), palette.app, palette)));

        let small = if cfg!(desktop) { palette.mono_font.clone() } else { palette.body_font.clone() };
        let subtitle: Option<AnyElement> = if room.dm_user_id.is_some() {
            shown.map(|(state, dto)| {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or_default();
                h_flex()
                    .mt(zpx(3.))
                    .gap(space(6.))
                    .font_family(small)
                    .text_size(text(11.5))
                    .text_color(palette.text_tertiary)
                    .child(div().size(zpx(7.)).rounded_full().flex_none().bg(match state {
                        presence::Shown::Online => palette.online,
                        presence::Shown::Away => palette.idle,
                        presence::Shown::Dnd => palette.danger,
                        presence::Shown::Offline => palette.offline,
                    }))
                    .child(presence::line(&dto, state, now))
                    .into_any_element()
            })
        } else {
            (room.topic.is_some() || room.canonical_alias.is_some()).then(|| {
                h_flex()
                    .gap(space(6.))
                    .max_w(zpx(520.))
                    .min_w_0()
                    .children(room.topic.clone().map(|t| div().truncate().text_size(text(12.5)).text_color(palette.text_secondary).child(t.replace('\n', " "))))
                    .children(room.canonical_alias.clone().map(|a| {
                        div().flex_none().font_family(small).text_size(text(11.5)).text_color(palette.text_tertiary).child(a)
                    }))
                    .into_any_element()
            })
        };

        let in_this_call = self.store.read(cx).call.as_ref().is_some_and(|c| c.room_id == room.id && c.is_live());
        let highlight = in_this_call || room.has_active_call;
        let (store, room_id) = (self.store.clone(), room.id.clone());
        let call_button = div()
            .id("header-call")
            .p(space(9.))
            .rounded(corner(12.))
            .cursor_pointer()
            .bg(if in_this_call { palette.danger } else { palette.raised })
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(if in_this_call { "leave the call" } else { "start a voice call" }).build(window, cx)
            })
            .child(voice::icon(if in_this_call { "icons/phone-off.svg" } else { "icons/phone-call.svg" }).size(zpx(17.)).text_color(
                if in_this_call {
                    palette.app
                } else if highlight {
                    palette.accent
                } else {
                    palette.text_secondary
                },
            ))
            .on_click(move |_, _, cx| {
                let room_id = room_id.clone();
                store.update(cx, |s, cx| if in_this_call { s.leave_call(cx) } else { s.join_call(room_id, cx) })
            });

        let muted = room.is_muted;
        let mute_room_id = room.id.clone();
        let mute_button = div()
            .id("header-mute")
            .p(space(9.))
            .rounded(corner(12.))
            .cursor_pointer()
            .bg(palette.raised)
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(if muted { "unmute notifications" } else { "mute notifications" }).build(window, cx)
            })
            .child(voice::icon(if muted { "icons/bell-off.svg" } else { "icons/bell.svg" }).size(zpx(17.)).text_color(if muted {
                palette.idle
            } else {
                palette.text_secondary
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.on_rooms(vec![mute_room_id.clone()], cx, move |core, id| {
                    Box::pin(async move {
                        if muted {
                            core_rooms::set_muted(&core, &id, false).await
                        } else {
                            core_rooms::set_notify_mode(&core, &id, NotifyMode::Mute).await
                        }
                    })
                });
            }));

        let pins_button = div()
            .id("header-pins")
            .p(space(9.))
            .rounded(corner(12.))
            .cursor_pointer()
            .bg(palette.raised)
            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("pinned messages").build(window, cx))
            .child(voice::icon("icons/flag.svg").size(zpx(17.)).text_color(palette.text_secondary))
            // On press, before the popover's own "pressed outside" closes it
            // and a click would open it again.
            .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| {
                if let Some((_, timeline, _)) = &this.timeline {
                    timeline.update(cx, |t, cx| t.toggle_pins(cx));
                }
            }));

        let search_button = div()
            .id("header-search")
            .p(space(9.))
            .rounded(corner(12.))
            .cursor_pointer()
            .bg(palette.raised)
            .tooltip(|window, cx| {
                gpui_component::tooltip::Tooltip::new(if cfg!(target_os = "macos") { "search messages (⌘F)" } else { "search messages (ctrl+f)" }).build(window, cx)
            })
            .child(voice::icon("icons/search.svg").size(zpx(17.)).text_color(palette.text_secondary))
            .on_click(cx.listener(|this, _, window, cx| {
                if let Some((_, timeline, _)) = &this.timeline {
                    timeline.update(cx, |t, cx| t.open_search(window, cx));
                }
            }));

        let inbox_open = self.inbox_open;
        let inbox_highlights: u64 = self
            .store
            .read(cx)
            .rooms
            .iter()
            .filter(|r| !r.is_space && !r.is_muted)
            .map(|r| r.highlight_count + u64::from(r.membership == horo_core::dto::RoomMembership::Invited))
            .sum();
        let inbox_button = div()
            .id("header-inbox")
            .relative()
            .p(space(9.))
            .rounded(corner(12.))
            .cursor_pointer()
            .bg(palette.raised)
            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("inbox (unreads & mentions)").build(window, cx))
            .child(voice::icon("icons/mail.svg").size(zpx(17.)).text_color(if inbox_open { palette.accent } else { palette.text_secondary }))
            .when(inbox_highlights > 0, |d| {
                d.child(div().absolute().top(zpx(5.)).right(zpx(5.)).size(zpx(7.)).rounded_full().bg(palette.danger))
            })
            // On press, as the pins button.
            .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.inbox_open = !this.inbox_open;
                cx.notify();
            }));

        let info_open = self.store.read(cx).prefs.show_info_panel;
        let store = self.store.clone();
        let info_button = div()
            .id("header-info")
            .p(space(9.))
            .rounded(corner(12.))
            .cursor_pointer()
            .bg(palette.raised)
            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("room info").build(window, cx))
            .child(voice::icon("icons/info.svg").size(zpx(17.)).text_color(if info_open { palette.accent } else { palette.text_secondary }))
            .on_click(move |_, _, cx| store.update(cx, |s, cx| s.update_prefs(|p| p.show_info_panel = !p.show_info_panel, cx)));

        // A phone: the way back to the list first, and of the buttons only
        // the call; the rest wait for the room's own info screen.
        #[cfg(not(desktop))]
        let _ = (mute_button, pins_button, search_button, inbox_button, info_button);
        #[cfg(not(desktop))]
        let (back, buttons) = (
            Some(back_button("room-back", palette).on_click(cx.listener(|this, _, _, cx| this.store.update(cx, |s, cx| s.back_to_rooms(cx))))),
            h_flex().ml_auto().child(call_button),
        );
        #[cfg(desktop)]
        let (back, buttons) = (
            None::<gpui::Stateful<gpui::Div>>,
            h_flex()
                .ml_auto()
                .gap(space(8.))
                .child(div().mr(zpx(4.)).font_family(palette.mono_font.clone()).text_size(text(11.)).text_color(palette.text_tertiary).child(room.member_count.to_string()))
                .child(mute_button)
                .child(pins_button)
                .child(search_button)
                .child(call_button)
                .child(inbox_button)
                .child(info_button),
        );

        h_flex()
            .relative()
            .flex_none()
            .gap(space(if cfg!(desktop) { 14. } else { 10. }))
            .pl(space(if cfg!(desktop) { 22. } else { 6. }))
            .pr(space(if cfg!(desktop) { 22. } else { 14. }))
            .py(space(if cfg!(desktop) { 14. } else { 10. }))
            .border_b_1()
            .border_color(palette.border_subtle)
            .bg(Hsla { a: 0.6, ..palette.card })
            .child(drag_strip(zpx(12.)))
            .children(back)
            .child(face)
            .child(
                v_flex()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap(space(8.))
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .font_family(palette.heading_font.clone())
                                    .font_weight(FontWeight::EXTRA_BOLD)
                                    .text_size(heading(19.))
                                    .child(room.name.clone()),
                            )
                            .when(room.is_encrypted, |d| d.child(voice::icon("icons/lock.svg").size(zpx(14.)).text_color(palette.accent).flex_none())),
                    )
                    .children(subtitle),
            )
            .child(buttons)
            .into_any_element()
    }

    fn room_pane(&self, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let room = store.room.as_ref().and_then(|id| store.rooms.iter().find(|r| r.id == *id)).cloned();
        let (thread, thread_preview) = (
            // Around an old message isn't in a thread.
            store.thread.clone().filter(|t| horo_core::matrix::timeline::around_what(t).is_none()),
            store.thread_preview.clone(),
        );

        let header = room.as_ref().map(|r| self.room_header(r, palette, cx));
        // A thread replaces the room's timeline, said in a bar above it
        // with the way back, as ChatPane.tsx's ThreadHeader.
        let thread_bar = thread.as_ref().map(|_| {
            let preview = thread_preview.clone();
            h_flex()
                .flex_none()
                .mx(space(22.))
                .mt(space(14.))
                .gap(space(10.))
                .px(space(14.))
                .py(space(10.))
                .rounded(corner(16.))
                .bg(palette.card)
                .relative()
                .overflow_hidden()
                .border_1()
                .border_color(palette.border_subtle)
                // The coloured left edge: gpui borders take one colour.
                .child(div().absolute().left_0().top_0().bottom_0().w(zpx(2.)).bg(palette.accent_quaternary))
                .child(voice::icon("icons/messages-square.svg").size(zpx(15.)).text_color(palette.accent_quaternary))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(text(13.))
                        .text_color(palette.text_secondary)
                        .child(match preview {
                            Some(p) => format!("thread · {p}"),
                            None => "thread".to_owned(),
                        }),
                )
                .child(
                    div()
                        .id("thread-close")
                        .px_1()
                        .cursor_pointer()
                        .text_color(palette.text_tertiary)
                        .hover(|d| d.text_color(palette.text))
                        .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("back to the room").build(window, cx))
                        .child("✕")
                        .on_click(cx.listener(|this, _, _, cx| this.store.update(cx, |s, cx| s.open_thread(None, cx)))),
                )
        });
        let in_thread = thread.is_some();
        let (waiting, empty_account) = {
            let s = self.store.read(cx);
            let synced = matches!(s.sync, Some(SyncState::Running));
            if s.rooms.is_empty() && !synced {
                ("still syncing your rooms…".to_owned(), false)
            } else if s.rooms.is_empty() {
                ("you haven't joined any rooms or spaces yet".to_owned(), true)
            } else {
                let count = s.rooms.iter().filter(|r| !r.is_space && !r.is_utility).count();
                (format!("{count} rooms waiting for you"), false)
            }
        };
        let body = match (&room, &self.timeline) {
            (Some(room), Some((_, timeline, composer))) => v_flex()
                .relative()
                .flex_1()
                .min_h_0()
                .children(thread_bar)
                .child(div().flex_1().min_h_0().child(timeline.clone()))
                .child(composer.clone())
                .child(drop_zone(&room.name, in_thread, composer.clone(), palette)),
            _ => v_flex()
                .m_auto()
                .items_center()
                .gap(space(14.))
                .text_color(palette.text_tertiary)
                .child(
                    div()
                        .size(zpx(84.))
                        .rounded(corner(28.))
                        .bg(palette.card)
                        .border_2()
                        .border_dashed()
                        .border_color(palette.border_strong)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(voice::icon("icons/messages-square.svg").size(zpx(34.)).text_color(palette.text_tertiary)),
                )
                .child(
                    div()
                        .font_family(palette.heading_font.clone())
                        .font_weight(FontWeight::EXTRA_BOLD)
                        .text_size(heading(19.))
                        .text_color(palette.text_secondary)
                        .child(if empty_account { "welcome to horo~" } else { "pick a room~" }),
                )
                .child(div().text_size(text(13.)).child(waiting))
                .when(empty_account, |col| {
                    col.child(
                        h_flex()
                            .mt(space(6.))
                            .gap(space(8.))
                            .child(
                                Button::new("empty-join-link")
                                    .primary()
                                    .small()
                                    .label("join by invite link")
                                    .on_click(cx.listener(|this, _, window, cx| this.open_join(window, cx))),
                            )
                            .child(
                                Button::new("empty-explore-spaces")
                                    .ghost()
                                    .small()
                                    .label("explore spaces")
                                    .on_click(cx.listener(|this, _, window, cx| this.open_explore(window, cx))),
                            ),
                    )
                }),
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(palette.app)
            .children(header)
            .children(verification::banner(&self.store, palette, cx))
            .child(body)
    }
}

impl Shell {
    /// The rail, the room list and the open room side by side, with the
    /// room's info beside them when it's open.
    #[cfg(desktop)]
    fn screens(&self, shell: gpui::Stateful<gpui::Div>, palette: &Palette, _: &Window, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        shell.child(self.rail(palette, cx)).child(self.room_list(palette, cx)).map(|d| match self.invite.clone() {
            Some(invite) => d.child(invite),
            None => d.child(self.room_pane(palette, cx)).when(self.store.read(cx).prefs.show_info_panel, |d| d.children(self.info.clone())),
        })
    }

    /// A phone shows one screen at a time: the rooms (with the spaces
    /// rail), or the open room, or the invite to it, each with the way back.
    ///
    /// The app keeps clear of the status bar and the home indicator; a
    /// screen reaches back under them, each column filling the strips above
    /// and below it with its own colours, so the screen runs edge to edge as
    /// a native one does.
    #[cfg(not(desktop))]
    fn screens(&self, shell: gpui::Stateful<gpui::Div>, palette: &Palette, window: &Window, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let safe = window.insets().safe_area;
        let (top, bottom) = (safe.top, safe.bottom);
        // One column with its strips: what's above it, it, what's below it.
        let column = |content: AnyElement, above: gpui::Div, below: gpui::Div| {
            v_flex()
                .child(above.flex_none().h(top))
                .child(div().flex_1().min_h_0().flex().child(content))
                .child(below.flex_none().h(bottom))
        };
        // The room header's colour is see-through, over the room's.
        let header_strip = || div().bg(palette.app).child(div().size_full().bg(Hsla { a: 0.6, ..palette.card }));
        let room_open = self.store.read(cx).room.is_some();
        // (Stretched, not centred as h_flex has it: the columns run top to bottom.)
        let screen = h_flex().id("phone-screen").relative().items_stretch().flex_1().min_w_0().mt(-top).mb(-bottom);
        let rooms = |this: &Self, screen: gpui::Stateful<gpui::Div>, cx: &mut Context<Self>| {
            screen
                .child(column(this.rail(palette, cx).into_any_element(), div().bg(ground(palette)), div().bg(ground(palette))).flex_none().bg(ground(palette)))
                .child(column(this.room_list(palette, cx).into_any_element(), div().bg(ground(palette)), div().bg(palette.card).border_l_1().border_color(palette.border_subtle)).flex_1().min_w_0().bg(ground(palette)))
        };
        let open = match (self.invite.clone(), room_open) {
            (Some(invite), true) => Some(column(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .bg(palette.app)
                    .child(
                        h_flex()
                            .flex_none()
                            .px(space(6.))
                            .py(space(10.))
                            .border_b_1()
                            .border_color(palette.border_subtle)
                            .child(back_button("invite-back", palette).on_click(cx.listener(|this, _, _, cx| this.store.update(cx, |s, cx| s.back_to_rooms(cx))))),
                    )
                    .child(div().flex_1().min_h_0().flex().child(invite))
                    .into_any_element(),
                div().bg(palette.app),
                div().bg(palette.app),
            )),
            (None, true) => Some(column(self.room_pane(palette, cx).into_any_element(), header_strip(), div().bg(palette.app))),
            _ => None,
        };
        let Some(open) = open else { return shell.items_stretch().child(rooms(self, screen, cx)) };
        // The swipe back to the rooms (crate::back is Android's). Every step
        // of it comes to where the finger started, so the screen (which stays
        // put) takes it, not the room (which moves with the finger).
        let screen = screen.on_back_gesture(cx.listener(|this, event: &gpui::BackGestureEvent, _, cx| {
            swipe::follow(this, event, |this| &mut this.swiping_back, |this, cx| this.store.update(cx, |s, cx| s.back_to_rooms(cx)), cx)
        }));
        let progress = swipe::progress(self.swiping_back, window);
        let screen = match progress {
            // Mid-swipe, the rooms are underneath, a little dimmed, and the
            // room is pulled across them with its shadow on their side.
            Some(progress) => {
                let width = window.viewport_size().width;
                rooms(self, screen, cx)
                    .child(div().absolute().inset_0().bg(Hsla { a: 0.25 * (1. - progress), ..gpui::black() }))
                    .child(div().absolute().top_0().bottom_0().left(width * progress).w_full().flex().shadow_lg().child(open.flex_1().min_w_0()))
            }
            None => screen.child(open.flex_1().min_w_0()),
        };
        shell.items_stretch().child(screen)
    }
}

#[cfg(not(desktop))]
impl Shell {
    /// A phone's room list, without its search and filters again.
    fn stop_searching(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.searching = false;
        self.filters_open = false;
        self.filter = Filter::All;
        self.search.update(cx, |s, cx| s.set_value("", window, cx));
        self.focus.focus(window, cx);
        cx.notify();
    }
}

/// Closes one thing.
#[cfg(target_os = "android")]
pub type Close = fn(&mut Shell, &mut Window, &mut Context<Shell>);

/// Where Android's Back leads (crate::back).
#[cfg(target_os = "android")]
impl Shell {
    /// A settings screen covers the app.
    fn on_pages(&self) -> bool {
        self.settings.is_some() || self.room_settings.is_some() || self.space_settings.is_some()
    }

    /// Closes what's open over the screens, the topmost of it (as `render`
    /// stacks them).
    pub fn topmost(&self, cx: &gpui::App) -> Option<Close> {
        use crate::{store::VerifyAction, verify::Stage};
        let store = self.store.read(cx);
        let call = store.call.as_ref();
        let in_room = store.room.is_some() && !self.on_pages();
        let room = self.timeline.as_ref().filter(|_| in_room);
        let open: [(bool, Close); 26] = [
            (store.verification.is_some(), |this, _, cx| {
                this.store.update(cx, |s, cx| match s.verification.as_ref().map(|flow| flow.stage()) {
                    Some(Stage::Done | Stage::Cancelled) => s.close_verification(cx),
                    _ => s.act_on_verification(VerifyAction::Cancel, cx),
                })
            }),
            (self.profile.is_some(), |this, _, cx| this.store.update(cx, |s, cx| s.close_profile(cx))),
            (self.status_menu.is_some(), |this, _, cx| this.drop_open(|this| this.status_menu = None, cx)),
            (self.inbox_open, |this, _, cx| this.drop_open(|this| this.inbox_open = false, cx)),
            (self.category_menu.is_some(), |this, _, cx| this.drop_open(|this| this.category_menu = None, cx)),
            (self.room_menu.is_some(), |this, _, cx| this.drop_open(|this| this.room_menu = None, cx)),
            (self.space_menu.is_some(), |this, _, cx| this.drop_open(|this| this.space_menu = None, cx)),
            (self.browse.is_some(), |this, _, cx| this.drop_open(|this| this.browse = None, cx)),
            (self.category_dialog.is_some(), |this, _, cx| this.drop_open(|this| this.category_dialog = None, cx)),
            (self.leave_space.is_some(), |this, _, cx| this.drop_open(|this| this.leave_space = None, cx)),
            (self.invite_to_space.is_some(), |this, _, cx| this.drop_open(|this| this.invite_to_space = None, cx)),
            (self.create.is_some(), |this, _, cx| this.drop_open(|this| this.create = None, cx)),
            (self.explore.is_some(), |this, _, cx| this.drop_open(|this| this.explore = None, cx)),
            (store.lightbox.is_some(), |this, _, cx| this.store.update(cx, |s, cx| s.close_lightbox(cx))),
            (self.message_search.is_some(), |this, _, cx| {
                if let Some(search) = this.message_search.clone() {
                    search.update(cx, |search, cx| search.close(cx));
                }
            }),
            (self.quick_switcher.is_some(), |this, _, cx| this.drop_open(|this| this.quick_switcher = None, cx)),
            (self.shortcuts_open, |this, _, cx| this.drop_open(|this| this.shortcuts_open = false, cx)),
            (store.call_participant_menu.is_some(), |this, _, cx| this.store.update(cx, |s, cx| s.close_participant_menu(cx))),
            (call.is_some_and(|c| c.stats_open), |this, _, cx| this.store.update(cx, |s, cx| s.close_call_stats(cx))),
            (call.is_some_and(|c| c.soundboard_open), |this, _, cx| this.store.update(cx, |s, cx| s.close_call_soundboard(cx))),
            (call.is_some_and(|c| c.mixer_open), |this, _, cx| this.store.update(cx, |s, cx| s.close_call_mixer(cx))),
            (call.is_some_and(|c| c.fullscreen), |this, _, cx| this.store.update(cx, |s, cx| s.set_call_fullscreen(false, cx))),
            (room.is_some_and(|(_, _, composer)| composer.read(cx).has_open()), |this, _, cx| {
                if let Some((_, _, composer)) = &this.timeline {
                    composer.update(cx, |c, cx| c.close_open(cx));
                }
            }),
            (room.is_some_and(|(_, timeline, _)| timeline.read(cx).has_open()), |this, _, cx| {
                if let Some((_, timeline, _)) = &this.timeline {
                    timeline.update(cx, |t, cx| t.close_open(cx));
                }
            }),
            // A thread, or what's around an old message, is over its room.
            (in_room && store.thread.is_some(), |this, _, cx| this.store.update(cx, |s, cx| s.open_thread(None, cx))),
            (!in_room && !self.on_pages() && (self.searching || self.filters_open || self.filter != Filter::All), |this, window, cx| this.stop_searching(window, cx)),
        ];
        open.into_iter().find(|(open, _)| *open).map(|(_, close)| close)
    }

    fn drop_open(&mut self, close: fn(&mut Self), cx: &mut Context<Self>) {
        close(self);
        cx.notify();
    }

    /// From the screen on top to the one before; whether there was one.
    pub fn leave_screen(&mut self, cx: &mut Context<Self>) -> bool {
        use super::pages::Paged;
        if let Some(settings) = self.space_settings.clone() {
            settings.update(cx, |s, cx| s.back(cx));
        } else if let Some(settings) = self.room_settings.clone() {
            settings.update(cx, |s, cx| s.back(cx));
        } else if let Some(settings) = self.settings.clone() {
            settings.update(cx, |s, cx| s.back(cx));
        } else if self.store.read(cx).room.is_some() {
            self.store.update(cx, |s, cx| s.back_to_rooms(cx));
        } else {
            return false;
        }
        true
    }
}

/// A phone's way back to the screen before, as a chevron sized for a thumb.
#[cfg(not(desktop))]
pub fn back_button(id: &'static str, palette: &Palette) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(zpx(40.))
        .rounded_full()
        .cursor_pointer()
        .text_color(palette.accent)
        .active(|d| d.bg(palette.raised))
        .child(voice::icon("icons/chevron-left.svg").size(zpx(24.)))
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = cx.global::<Palette>().clone();
        // Closing settings or a dialog drops the element that had the
        // keyboard, and with nothing focused ⌘, (or any action) has no path
        // to the shell's handlers. Take it back.
        // (Not for the composer on a phone: focusing it brings the keyboard up.)
        match window.focused(cx) {
            Some(focused) if cfg!(desktop) => self.note_focus(focused),
            None if cfg!(desktop) => self.refocus(window, cx),
            None => self.focus.focus(window, cx),
            Some(_) => {}
        }
        h_flex()
            .id("shell")
            .track_focus(&self.focus)
            // ⌘, from anywhere in the window, the menu included. Already
            // open, it stays where it is.
            // Escape closes the picture open over everything before
            // anything under it (the composer's reply, say) hears it.
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if this.store.read(cx).lightbox.is_some() {
                    match event.keystroke.key.as_str() {
                        "escape" => {
                            this.store.update(cx, |s, cx| s.close_lightbox(cx));
                            cx.stop_propagation();
                        }
                        "left" => {
                            this.store.update(cx, |s, cx| s.step_lightbox(-1, cx));
                            cx.stop_propagation();
                        }
                        "right" => {
                            this.store.update(cx, |s, cx| s.step_lightbox(1, cx));
                            cx.stop_propagation();
                        }
                        "c" if gpui::Modifiers::secondary(&event.keystroke.modifiers, cx) => {
                            lightbox::copy_image(&this.store, cx);
                            cx.stop_propagation();
                        }
                        _ => {}
                    }
                }
                // Then the call filling the window.
                else if event.keystroke.key == "escape" && this.store.read(cx).call.as_ref().is_some_and(|c| c.fullscreen) {
                    this.store.update(cx, |s, cx| s.set_call_fullscreen(false, cx));
                    cx.stop_propagation();
                }
                // And a message's menu before the composer's reply.
                else if event.keystroke.key == "escape"
                    && let Some((_, timeline, _)) = &this.timeline
                    && timeline.update(cx, |t, cx| t.close_menu(cx))
                {
                    cx.stop_propagation();
                }
            }))
            // Escape closes open menus / call mixer / stats; handle PTT & call hotkeys.
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    let closed_local = this.space_menu.take().is_some()
                        | this.room_menu.take().is_some()
                        | this.category_menu.take().is_some()
                        | this.status_menu.take().is_some()
                        | this.timeline.as_ref().is_some_and(|(_, timeline, _)| timeline.update(cx, |t, cx| t.close_pins(cx)))
                        | std::mem::take(&mut this.inbox_open)
                        | std::mem::take(&mut this.shortcuts_open);
                    let closed_call = this.store.read(cx).call_participant_menu.is_some()
                        || this.store.read(cx).call.as_ref().is_some_and(|c| c.mixer_open || c.soundboard_open || c.stats_open);
                    if closed_call {
                        this.store.update(cx, |s, cx| {
                            s.close_participant_menu(cx);
                            s.close_call_mixer(cx);
                            s.close_call_soundboard(cx);
                            s.close_call_stats(cx);
                        });
                    }
                    if closed_local || closed_call {
                        cx.stop_propagation();
                        cx.notify();
                    }
                    return;
                }
                let mods = event.keystroke.modifiers;
                let cmd = if cfg!(target_os = "macos") { mods.platform } else { mods.control };
                if cmd && !mods.alt && event.keystroke.key == "/" {
                    this.shortcuts_open = !this.shortcuts_open;
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if cmd && mods.shift && !mods.alt {
                    if event.keystroke.key.eq_ignore_ascii_case("m") {
                        let muted = this.store.read(cx).call.as_ref().map(|c| c.muted);
                        if let Some(m) = muted {
                            this.store.update(cx, |s, cx| s.set_call_muted(!m, cx));
                            cx.stop_propagation();
                            return;
                        }
                    } else if event.keystroke.key.eq_ignore_ascii_case("d") {
                        let deafened = this.store.read(cx).call.as_ref().map(|c| c.deafened);
                        if let Some(d) = deafened {
                            this.store.update(cx, |s, cx| s.set_call_deafened(!d, cx));
                            cx.stop_propagation();
                            return;
                        }
                    }
                }
                if !event.is_held {
                    let (ptt, key) = {
                        let p = &this.store.read(cx).prefs;
                        (p.push_to_talk, p.ptt_key.clone())
                    };
                    if ptt && event.keystroke.key.eq_ignore_ascii_case(&key) {
                        this.store.update(cx, |s, cx| s.set_ptt_active(true, cx));
                    }
                }
            }))
            .on_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _, cx| {
                let (ptt, key) = {
                    let p = &this.store.read(cx).prefs;
                    (p.push_to_talk, p.ptt_key.clone())
                };
                if ptt && event.keystroke.key.eq_ignore_ascii_case(&key) {
                    this.store.update(cx, |s, cx| s.set_ptt_active(false, cx));
                }
            }))
            .on_modifiers_changed(cx.listener(|this, event: &gpui::ModifiersChangedEvent, _, cx| {
                let (ptt, key, settings_open) = {
                    let s = this.store.read(cx);
                    (s.prefs.push_to_talk, s.prefs.ptt_key.clone(), s.settings.is_some())
                };
                if !ptt || settings_open {
                    return;
                }
                let active = match key.to_ascii_lowercase().as_str() {
                    "alt" => Some(event.modifiers.alt),
                    "control" => Some(event.modifiers.control),
                    "shift" => Some(event.modifiers.shift),
                    _ => None,
                };
                if let Some(active) = active {
                    this.store.update(cx, |s, cx| s.set_ptt_active(active, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
                if this.store.read(cx).settings.is_none() {
                    this.open_settings(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenQuickSwitcher, window, cx| {
                this.open_quick_switcher(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FindInRoom, window, cx| {
                if let Some((_, timeline, _)) = &this.timeline {
                    timeline.update(cx, |t, cx| t.open_search(window, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &SearchMessages, _, cx| {
                this.store.update(cx, |s, cx| {
                    let last = s.last_message_search.clone();
                    let (room, query) = last.map_or((None, String::new()), |l| (l.room, l.query));
                    s.search_messages(room, query, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &PrevRoom, _, cx| this.step_room(-1, false, cx)))
            .on_action(cx.listener(|this, _: &NextRoom, _, cx| this.step_room(1, false, cx)))
            .on_action(cx.listener(|this, _: &PrevUnreadRoom, _, cx| this.step_room(-1, true, cx)))
            .on_action(cx.listener(|this, _: &NextUnreadRoom, _, cx| this.step_room(1, true, cx)))
            .size_full()
            .bg(palette.app)
            .text_color(palette.text)
            .font_family(palette.body_font.clone())
            // A column's edge being dragged: follow the pointer, save the
            // width when it's let go.
            .on_drag_move(cx.listener(|this, event: &gpui::DragMoveEvent<Pane>, window, cx| {
                let pane = *event.drag(cx);
                // The pointer is in screen pixels; widths are kept in the
                // design's, before zoom.
                let (x, zoom) = (f32::from(event.event.position.x), crate::theme::zoom());
                let width = match pane {
                    Pane::RoomList => x / zoom - RAIL_WIDTH,
                    Pane::InfoPanel => (f32::from(window.viewport_size().width) - x) / zoom,
                };
                this.store.update(cx, |s, cx| s.preview_prefs(|p| pane.set(p, clamp_pane(width)), cx));
            }))
            .on_drop(cx.listener(|this, _: &Pane, _, cx| this.store.update(cx, |s, cx| s.update_prefs(|_| {}, cx))))
            .on_drag_move(cx.listener(|this, event: &gpui::DragMoveEvent<voice::DraggedCallPip>, window, cx| {
                let zoom = crate::theme::zoom();
                let pos = (f32::from(event.event.position.x) / zoom, f32::from(event.event.position.y) / zoom);
                let viewport = voice::room_for_call(window);
                this.store.update(cx, |s, cx| s.move_call_pip_drag(pos, viewport, cx));
            }))
            .on_drop(cx.listener(|this, _: &voice::DraggedCallPip, window, cx| {
                let viewport = voice::room_for_call(window);
                this.store.update(cx, |s, cx| s.end_call_pip_drag(viewport, cx));
            }))
            .on_drag_move(cx.listener(|this, event: &gpui::DragMoveEvent<voice::ResizedCallPip>, window, cx| {
                let edge = event.drag(cx).0;
                let zoom = crate::theme::zoom();
                let pos = (f32::from(event.event.position.x) / zoom, f32::from(event.event.position.y) / zoom);
                let viewport = voice::room_for_call(window);
                this.store.update(cx, |s, cx| s.move_call_pip_resize(edge, pos, viewport, cx));
            }))
            .on_drop(cx.listener(|this, _: &voice::ResizedCallPip, _, cx| {
                this.store.update(cx, |s, cx| s.end_call_pip_resize(cx));
            }))
            .map(|d| self.screens(d, &palette, window, cx))
            .relative()
            .children(voice::floating(&self.store, &palette, window, cx))
            .children(voice::fullscreen(&self.store, &palette, window, cx))
            .children(voice::mixer(&self.store, &palette, window, cx))
            .children(voice::soundboard_popover(&self.store, &palette, cx))
            .children(voice::stats_popover(&self.store, &palette, cx))
            .children(voice::participant_menu(&self.store, &palette, window, cx))
            .children(self.settings.clone())
            .children(self.shortcuts_modal(&palette, cx))
            .children(self.quick_switcher.clone())
            .children(self.message_search.clone())
            .children(lightbox::lightbox(&self.store, &palette, window, cx))
            .children(voice::ringing(&self.store, &palette, cx))
            .children(self.explore.clone())
            .children(self.create.clone())
            .children(self.room_settings.clone())
            .children(self.invite_to_space.clone())
            .children(self.space_settings.clone())
            .children(self.leave_space.clone())
            .children(self.category_dialog.clone())
            .children(self.browse.clone())
            .children(self.space_menu(&palette, cx))
            .children(self.room_menu(&palette, cx))
            .children(self.category_menu(&palette, cx))
            .children(self.inbox_popover(&palette, cx))
            .children(self.status_popover(&palette, cx))
            .children(self.profile.clone())
            .children(banner(&self.store, &palette, cx))
            .children(update_banner(&self.store, &palette, cx))
            // Above everything, the security panel included: the other
            // device's timeout is running, and a dialog hidden behind
            // another one is a verification that fails.
            .children(verification::dialog(&self.store, &palette, cx))
    }
}

/// An empty strip at the top of a column that drags the window, since the
/// title bar is hidden; a double click zooms, as a title bar's would.
/// What "let members into its rooms" did, as SpacesRail.tsx says it.
fn opened_message(opened: u32, not_allowed: u32) -> String {
    let rooms = |n: u32| if n == 1 { "1 room".to_owned() } else { format!("{n} rooms") };
    match (opened, not_allowed) {
        (0, 0) => "everyone in the space can already get into its rooms".into(),
        (0, 1) => "you can't change who gets into its invite-only room".into(),
        (0, n) => format!("you can't change who gets into its {n} invite-only rooms"),
        (o, 0) => format!("opened {} to the space", rooms(o)),
        (o, n) => format!("opened {} to the space; {} need someone with more power", rooms(o), rooms(n)),
    }
}

/// The line at the foot of the window, as App.tsx draws it.
fn banner(store: &Entity<Store>, palette: &Palette, cx: &mut Context<Shell>) -> Option<AnyElement> {
    let banner = store.read(cx).banner.clone()?;
    let error = banner.tone == Tone::Error;
    let store = store.clone();
    Some(
        div()
            .absolute()
            .bottom(zpx(22.))
            .left_0()
            .right_0()
            .px(space(12.))
            .flex()
            .justify_center()
            .child(
                h_flex()
                    .occlude()
                    .min_w_0()
                    .max_w(zpx(520.))
                    .gap(space(12.))
                    .px(space(18.))
                    .py(space(12.))
                    .rounded(corner(18.))
                    .bg(palette.raised)
                    .border_1()
                    .border_color(if error { Hsla { a: 0.4, ..palette.danger } } else { palette.border })
                    .shadow_lg()
                    .child(
                        voice::icon(if error { "icons/circle-alert.svg" } else { "icons/info.svg" })
                            .flex_none()
                            .size(zpx(16.))
                            .text_color(if error { palette.danger } else { palette.accent_quaternary }),
                    )
                    // Shrinks and wraps, so a long message can't push the ✕
                    // into the padding.
                    .child(div().flex_1().min_w_0().text_size(text(13.)).line_height(gpui::relative(1.45)).text_color(palette.text_secondary).child(banner.message))
                    .child(
                        div()
                            .id("banner-dismiss")
                            .flex_none()
                            .size(zpx(22.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .cursor_pointer()
                            .text_color(palette.text_tertiary)
                            .hover(|d| d.text_color(palette.text).bg(palette.inset))
                            .child("✕")
                            .on_click(move |_, _, cx| store.update(cx, |s, cx| s.dismiss_banner(cx))),
                    )
                    .map(|pill| motion::rise("banner-in", pill)),
            )
            .into_any_element(),
    )
}

fn drag_strip(height: gpui::Pixels) -> impl IntoElement {
    if cfg!(target_os = "windows") {
        // Windows renders its own top title bar (views::title_bar) which owns
        // dragging and double-clicking via WindowControlArea::Drag.
        return div();
    }
    div()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .h(height)
        .on_mouse_down(gpui::MouseButton::Left, |event: &gpui::MouseDownEvent, window, _| {
            if event.click_count >= 2 {
                window.titlebar_double_click();
            } else {
                window.start_window_move();
            }
        })
}

/// A new version is out: at the top, in the middle (the bottom is the
/// app's own banner's), until it's waved away for that version.
fn update_banner(store: &Entity<Store>, palette: &Palette, cx: &mut gpui::App) -> Option<AnyElement> {
    let state = store.read(cx);
    let release = state.update.release()?;
    if state.prefs.dismissed_update.as_deref() == Some(release.version.as_str()) {
        return None;
    }
    let (line, action) = update_offer(&state.update.clone(), store, "update-banner")?;
    let dismiss = store.clone();
    Some(
        div()
            .absolute()
            .top(zpx(14.))
            .left_0()
            .right_0()
            // Room at the sides, so on a phone the pill is the screen's
            // width less a margin rather than wider than it.
            .px(space(12.))
            .flex()
            .justify_center()
            .child(
                h_flex()
                    .id("update-banner")
                    .occlude()
                    .w_full()
                    .max_w(zpx(640.))
                    .gap(space(10.))
                    .pl(space(16.))
                    .pr(space(6.))
                    .py(space(8.))
                    .rounded(corner(18.))
                    .bg(palette.raised)
                    .border_1()
                    .border_color(palette.accent)
                    .shadow_lg()
                    .child(voice::icon("icons/sparkles.svg").flex_none().size(zpx(15.)).text_color(palette.accent))
                    // Shrinks and wraps, so the button and ✕ stay inside the pill.
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(text(13.))
                            .line_height(gpui::relative(1.45))
                            .text_color(palette.text)
                            .child(line),
                    )
                    .children(action.map(|action| div().flex_none().child(action)))
                    // A finger-sized target, not just the glyph.
                    .child(
                        div()
                            .id("update-dismiss")
                            .flex_none()
                            .size(zpx(32.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .cursor_pointer()
                            .text_size(text(14.))
                            .text_color(palette.text_secondary)
                            .hover(|d| d.text_color(palette.text))
                            .child("✕")
                            .on_click(move |_, _, cx| dismiss.update(cx, |s, cx| s.dismiss_update(cx))),
                    )
                    .map(|pill| motion::drop("update-banner-in", pill)),
            )
            .into_any_element(),
    )
}

/// What to say about a release on offer, and the button that moves it
/// along: install → installing… → restart where this install can update
/// itself ([`crate::updater::installable`]), the release page on a desktop
/// install that can't, and no button on a phone, whose build only a new
/// install from the machine that made it can replace.
pub fn update_offer(state: &crate::store::UpdateState, store: &Entity<Store>, id: &'static str) -> Option<(String, Option<Button>)> {
    use crate::store::UpdateState;
    let release = state.release()?;
    let button = Button::new(SharedString::from(format!("{id}-action"))).small().primary();
    Some(match state {
        UpdateState::Available(_) if crate::updater::installable() => {
            let store = store.clone();
            (format!("horo {} is ready to install", release.version), Some(button.label("install").on_click(move |_, _, cx| store.update(cx, |s, cx| s.install_update(cx)))))
        }
        UpdateState::Available(_) if !cfg!(desktop) => (format!("horo {} is out — install the new version to update this phone", release.version), None),
        UpdateState::Available(_) => {
            let url = release.url.clone();
            (
                format!("horo {} is out — this build updates from where you installed it", release.version),
                Some(button.label("open release").on_click(move |_, _, cx| cx.open_url(&url))),
            )
        }
        UpdateState::Installing(_) => (format!("installing horo {}…", release.version), Some(gpui_component::Disableable::disabled(button.label("installing…"), true))),
        UpdateState::Installed(_) => {
            let store = store.clone();
            (
                format!("horo {} is installed — restart to finish", release.version),
                Some(button.label("restart").on_click(move |_, _, cx| store.update(cx, |s, cx| s.restart_into_update(cx)))),
            )
        }
        _ => return None,
    })
}

/// The rail's width: where the room list starts.
const RAIL_WIDTH: f32 = 76.;

/// A column whose width can be dragged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pane {
    RoomList,
    InfoPanel,
}

impl Pane {
    fn set(self, prefs: &mut crate::prefs::Prefs, width: f32) {
        match self {
            Pane::RoomList => prefs.room_list_width = width,
            Pane::InfoPanel => prefs.info_panel_width = width,
        }
    }
}

fn clamp_pane(width: f32) -> f32 {
    width.clamp(crate::prefs::PANE_MIN, crate::prefs::PANE_MAX).round()
}

/// A column's width as saved, kept in range (an old or hand-edited
/// prefs file can say anything).
pub fn store_width(store: &Entity<Store>, pane: Pane, cx: &gpui::App) -> f32 {
    let prefs = &store.read(cx).prefs;
    clamp_pane(match pane {
        Pane::RoomList => prefs.room_list_width,
        Pane::InfoPanel => prefs.info_panel_width,
    })
}

/// The grabbable strip on a column's inner edge.
pub fn resize_handle(pane: Pane, palette: &Palette) -> impl IntoElement {
    let strip = div()
        .id(match pane {
            Pane::RoomList => "resize-room-list",
            Pane::InfoPanel => "resize-info-panel",
        })
        .absolute()
        .top_0()
        .bottom_0()
        .w(zpx(8.))
        .cursor_col_resize()
        .hover(|d| d.bg(Hsla { a: 0.35, ..palette.accent }))
        .on_drag(pane, |_, _, _, cx| cx.new(|_| gpui::EmptyView))
        // Not a click on whatever is under it.
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation());
    match pane {
        Pane::RoomList => strip.right(zpx(-4.)),
        Pane::InfoPanel => strip.left(zpx(-4.)),
    }
}

pub(crate) fn logo(palette: &Palette) -> std::sync::Arc<gpui::Image> {
    static LOGO: [std::sync::OnceLock<std::sync::Arc<gpui::Image>>; 2] = [std::sync::OnceLock::new(), std::sync::OnceLock::new()];
    let light = palette.text.l < palette.app.l;
    LOGO[light as usize].get_or_init(|| std::sync::Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Svg, if light { String::from_utf8_lossy(crate::LOGO).replace("#f7efe3", "#2b302e").replace("#e6b450", "#d49626").into_bytes() } else { crate::LOGO.to_vec() }))).clone()
}

/// A tile in the rail: a space's picture, or its initials on its accent
/// when it's the open one (on the raised surface otherwise).
#[allow(clippy::too_many_arguments)]
struct DraggedSpace(String);

/// A room being dragged within its space's list.
struct DraggedRoom {
    id: String,
}

/// A category heading being dragged, by id.
struct DraggedCategory(String);

/// The pill that follows the pointer while a room or category is dragged.
fn drag_pill<T: 'static>(label: String, palette: &Palette) -> impl Fn(&T, gpui::Point<gpui::Pixels>, &mut Window, &mut gpui::App) -> Entity<DragPill> + 'static {
    let (bg, border, fg) = (palette.raised, palette.accent, palette.text);
    move |_, _, _, cx| {
        let label = label.clone();
        cx.new(move |_| DragPill { label, bg, border, fg })
    }
}

struct DragPill {
    label: String,
    bg: Hsla,
    border: Hsla,
    fg: Hsla,
}

impl Render for DragPill {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(space(10.))
            .py(space(6.))
            .rounded(corner(10.))
            .bg(self.bg)
            .border_1()
            .border_color(self.border)
            .text_size(text(12.))
            .font_weight(FontWeight::BOLD)
            .text_color(self.fg)
            .shadow_md()
            .child(self.label.clone())
    }
}

/// A rail entry wrapped with Discord's left-edge active/unread pill indicator,
/// which grows and shrinks from one to the other.
fn rail_pill(id: SharedString, active: bool, unread: bool, palette: &Palette, child: impl IntoElement) -> impl IntoElement {
    let height = match (active, unread) {
        (true, _) => 34.,
        (false, true) => 8.,
        (false, false) => 0.,
    };
    div()
        .relative()
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .child(motion::glide_height(
            id,
            // Shrinking to nothing it's the accent's: mostly it was the open one.
            div().absolute().left_0().w(zpx(4.)).rounded_r_full().bg(if unread && !active { palette.text } else { palette.accent }),
            height,
        ))
        .child(child)
}

/// How many messages, in a mention's colour or a plain one, as on a room's
/// row.
fn unread_badge(count: u64, mentioned: bool, palette: &Palette) -> impl IntoElement {
    div()
        .absolute()
        .top(zpx(-4.))
        .right(zpx(-4.))
        .min_w(zpx(18.))
        .h(zpx(18.))
        .px(space(5.))
        .rounded_full()
        .bg(if mentioned { palette.accent_secondary } else { palette.accent })
        .text_color(palette.text_on_accent)
        .border_2()
        .border_color(rail_colour(palette))
        .flex()
        .items_center()
        .justify_center()
        .text_size(text(9.))
        .font_weight(FontWeight::EXTRA_BOLD)
        .child(if count > 99 { "99+".to_owned() } else { count.to_string() })
}

// A rail tile's whole look comes from its caller; bundling the flags into a
// struct would only move the list.
#[allow(clippy::too_many_arguments)]
fn space_tile(
    id: impl Into<gpui::ElementId>,
    label_text: &str,
    mxc: Option<&str>,
    active: bool,
    accent: Hsla,
    unread: rooms::Unread,
    call: bool,
    palette: &Palette,
    cx: &mut gpui::App,
) -> gpui::Stateful<gpui::Div> {
    let picture = mxc.and_then(|mxc| Media::image(mxc, Some((92, 92)), cx));
    let tile = div()
        .size(zpx(46.))
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_center()
        .text_size(text(13.))
        .font_weight(FontWeight::EXTRA_BOLD)
        .map(|d| {
            if active {
                d.rounded(corner(14.))
                    .bg(if picture.is_some() { gpui::transparent_black() } else { accent })
                    .text_color(palette.text_on_accent)
                    .border_2()
                    .border_color(palette.app)
                    .shadow(vec![gpui::BoxShadow {
                        color: Hsla { h: 0., s: 0., l: 0., a: 0.28 },
                        offset: gpui::point(zpx(0.), zpx(2.)),
                        blur_radius: zpx(0.),
                        spread_radius: zpx(0.),
                        inset: false,
                    }])
            } else {
                d.rounded_full()
                    .bg(palette.raised)
                    .text_color(palette.text_secondary)
                    .border_1()
                    .border_color(palette.border_subtle)
                    .hover(|d| d.rounded(corner(14.)))
            }
        })
        .map(|d| match picture {
            // Rounded itself, inside the border (2 px open, 1 otherwise):
            // gpui clips children to a rectangle.
            Some(image) => {
                let border = zpx(if active { 2. } else { 1. });
                let r = if active { corner(14.) - border } else { zpx(23.) };
                // Square, so a portrait photo can't grow: see `avatar`.
                d.child(img(image).size(zpx(46.) - border * 2.).aspect_square().rounded(r).object_fit(gpui::ObjectFit::Cover))
            }
            None => d.child(label_text.to_uppercase()),
        });
    div()
        .id(id)
        .relative()
        .flex_none()
        .cursor_pointer()
        .child(tile)
        .when(unread.count > 0, |d| d.child(unread_badge(unread.count, unread.mentioned, palette)))
        .when(call, |d| d.child(call_badge(palette)))
}

/// A rail tile's "people are talking here" mark: some room in it has a
/// call going, so the corner gets the room list's green call dot, larger.
fn call_badge(palette: &Palette) -> impl IntoElement {
    div()
        .absolute()
        .right(zpx(-4.))
        .bottom(zpx(-4.))
        .size(zpx(20.))
        .rounded_full()
        .bg(palette.online)
        .border_2()
        .border_color(rail_colour(palette))
        .flex()
        .items_center()
        .justify_center()
        .child(voice::icon("icons/volume-2.svg").size(zpx(11.)).text_color(palette.app))
}

/// What kind of room this is, in the avatar's corner: `#` for text, a
/// camera for a video (voice) room. DMs get none.
fn channel_badge(video: bool, size: f32, ring: Hsla, palette: &Palette) -> impl IntoElement {
    div()
        .absolute()
        .left(zpx(-4.))
        .bottom(zpx(-4.))
        .size(zpx(size))
        .rounded_full()
        .bg(if video { palette.accent_tertiary } else { palette.inset })
        .border_2()
        .border_color(ring)
        .flex()
        .items_center()
        .justify_center()
        .map(|d| {
            if video {
                d.child(voice::icon("icons/video.svg").size(zpx(size * 0.5)).text_color(palette.app))
            } else {
                d.child(div().text_size(zpx(size * 0.62)).font_weight(FontWeight::EXTRA_BOLD).text_color(palette.text_secondary).child("#"))
            }
        })
}

/// The preview line, as `previewFor`.
fn preview_for(room: &RoomSummary, me: Option<&str>) -> String {
    if room.membership == horo_core::dto::RoomMembership::Invited {
        return "invited you~".into();
    }
    match &room.latest {
        None => room.topic.clone().unwrap_or_else(|| "no messages yet".into()),
        Some(latest) => {
            // Your own last word says so, as Discord's "You:".
            if me == Some(latest.sender.as_str()) {
                format!("you: {}", latest.body)
            } else if room.is_direct {
                latest.body.clone()
            } else {
                let who = latest.sender_name.clone().unwrap_or_else(|| latest.sender.trim_start_matches('@').split(':').next().unwrap_or_default().to_owned());
                format!("{who}: {}", latest.body)
            }
        }
    }
}

fn filter_name(filter: Filter) -> &'static str {
    match filter {
        Filter::All => "all",
        Filter::Unread => "unread",
        Filter::Dms => "dms",
        Filter::Muted => "muted",
    }
}

/// Files dragged over the room: a card saying where they'll go, shown
/// only while a drag from outside the app hovers; dropping puts them in
/// the message box, to go with the next message.
/// Unseen and click-through the rest of the time.
fn drop_zone(room: &str, in_thread: bool, composer: Entity<Composer>, palette: &Palette) -> impl IntoElement {
    let where_to = if in_thread {
        format!("it'll wait in the box, to go to the thread you have open in {room}")
    } else {
        format!("it'll wait in the box, to go to {room}")
    };
    div()
        .id("drop-zone")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .opacity(0.)
        .drag_over::<gpui::ExternalPaths>(|style, _, _, _| style.opacity(1.))
        .bg(gpui::Hsla { a: 0.78, ..palette.app })
        .on_drop(move |paths: &gpui::ExternalPaths, _, cx| {
            let paths = paths.paths().to_vec();
            composer.update(cx, |c, cx| c.stage_paths(paths, cx));
        })
        .child(
            v_flex()
                .items_center()
                .gap(zpx(14.))
                .px(zpx(64.))
                .py(zpx(44.))
                .rounded(zpx(28.))
                .border_2()
                .border_dashed()
                .border_color(palette.accent)
                .bg(palette.raised)
                .shadow_lg()
                .child(div().font_family(palette.heading_font.clone()).font_weight(gpui::FontWeight::EXTRA_BOLD).text_size(zpx(22.)).child("drop it here~"))
                .child(div().max_w(zpx(320.)).text_center().text_size(zpx(13.)).text_color(palette.text_secondary).child(where_to)),
        )
}

#[cfg(test)]
mod tests {
    use super::opened_message;

    #[test]
    fn opening_a_spaces_rooms_says_what_happened() {
        assert_eq!(opened_message(0, 0), "everyone in the space can already get into its rooms");
        assert_eq!(opened_message(0, 1), "you can't change who gets into its invite-only room");
        assert_eq!(opened_message(2, 0), "opened 2 rooms to the space");
        assert_eq!(opened_message(1, 3), "opened 1 room to the space; 3 rooms need someone with more power");
    }
}

/// What the rail's badges sit on, which rings them.
fn rail_colour(palette: &Palette) -> Hsla {
    if cfg!(desktop) { palette.card } else { ground(palette) }
}

/// What a phone's rail and the room list's sheet sit on: a shade darker than
/// the app's own, so the sheet's edge and corner show against it.
fn ground(palette: &Palette) -> Hsla {
    Hsla { l: (palette.app.l - 0.04).max(0.), ..palette.app }
}
