//! horo's interface in gpui: the views, the theme, and the bridge between
//! horo-core (async, on tokio) and gpui's own executor.
//!
//! An app calls [`init`] with a [`Backend`], then [`open_window`].

use gpui::{App, AppContext, WindowOptions};
#[cfg(desktop)]
use gpui::{Bounds, TitlebarOptions, WindowBounds, px, size};

pub mod alerts;
#[cfg(target_os = "android")]
pub mod android;
pub mod awake;
#[cfg(target_os = "android")]
pub mod back;
pub mod backend;
#[cfg(apple)]
pub mod camera;
#[cfg(target_os = "linux")]
#[path = "camera_linux.rs"]
pub mod camera;
#[cfg(target_os = "windows")]
#[path = "camera_windows.rs"]
pub mod camera;
#[cfg(target_os = "android")]
#[path = "camera_android.rs"]
pub mod camera;
pub mod call;
pub mod emoji;
pub mod frames;
pub mod media;
pub mod mentions;
pub mod packs;
pub mod prefs;
pub mod ptt;
pub mod registration;
pub mod resume;
pub mod presence;
pub mod rich;
pub mod rooms;
#[cfg(target_os = "ios")]
pub mod share;
#[cfg(not(apple))]
pub mod picture;
#[cfg(any(test, target_os = "android"))]
mod planes;
#[cfg(target_os = "linux")]
pub mod pw_video;
#[cfg(target_os = "macos")]
pub mod screen;
#[cfg(target_os = "linux")]
#[path = "screen_linux.rs"]
pub mod screen;
#[cfg(target_os = "windows")]
#[path = "screen_windows.rs"]
pub mod screen;
pub mod sounds;
pub mod shown;
#[cfg(target_os = "ios")]
pub mod sso;
pub mod store;
pub mod theme;
#[cfg(desktop)]
pub mod updater;
#[cfg(not(desktop))]
#[path = "updater_mobile.rs"]
pub mod updater;
pub mod verify;
#[cfg(apple)]
pub mod video;
#[cfg(target_os = "android")]
#[path = "video_android.rs"]
pub mod video;
pub mod views;

pub use backend::Backend;

type DeepLinkSlot = std::sync::Mutex<(Vec<String>, Option<tokio::sync::mpsc::UnboundedSender<String>>)>;
static DEEP_LINKS: std::sync::OnceLock<DeepLinkSlot> = std::sync::OnceLock::new();

fn deep_link_slot() -> &'static DeepLinkSlot {
    DEEP_LINKS.get_or_init(|| std::sync::Mutex::new((Vec::new(), None)))
}

/// Queue OS deep-link URLs (`horo://…`, `matrix:…`) delivered via
/// `Application::on_open_urls` or CLI args.
pub fn queue_deep_links(urls: Vec<String>) {
    if let Ok(mut guard) = deep_link_slot().lock() {
        for url in urls {
            if let Some(tx) = &guard.1 {
                let _ = tx.send(url);
            } else {
                guard.0.push(url);
            }
        }
    }
}

/// Subscribe to OS deep-link URLs (returning any queued before startup + live stream).
pub(crate) fn take_deep_link_receiver() -> (Vec<String>, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let queued = if let Ok(mut guard) = deep_link_slot().lock() {
        guard.1 = Some(tx);
        std::mem::take(&mut guard.0)
    } else {
        Vec::new()
    };
    (queued, rx)
}

gpui::actions!(
    horo,
    [
        /// Open settings (⌘, on macOS, Ctrl+, elsewhere).
        OpenSettings,
        /// Open the quick switcher (⌘K on macOS, Ctrl+K elsewhere).
        OpenQuickSwitcher,
        /// Search messages in the open room (⌘F on macOS, Ctrl+F elsewhere).
        FindInRoom,
        /// Search messages everywhere (⌘⇧F on macOS, Ctrl+Shift+F elsewhere).
        SearchMessages,
        /// Step to the previous / next channel in the sidebar (Alt+↑ / Alt+↓).
        PrevRoom,
        NextRoom,
        /// Jump to the previous / next unread room (Alt+Shift+↑ / Alt+Shift+↓).
        PrevUnreadRoom,
        NextUnreadRoom,
        Quit,
        /// Settings, at "about".
        About,
        Hide,
        HideOthers,
        ShowAll,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        Minimize,
        ZoomWindow,
        ToggleFullScreen,
        /// Open/close the hidden RTC media debug overlay (⌘⇧⌥D / Ctrl+Shift+Alt+D).
        ToggleRtcDebug,
        /// Restart the way an update does, coming back where it was: dev
        /// builds only, which never update, to try that out.
        RestartInPlace,
    ]
);

/// What the app embeds for gpui to load: gpui-component's icon set, and
/// the few Lucide icons horo uses beyond it (assets/icons, ISC licence).
pub fn assets() -> Assets {
    Assets
}

pub struct Assets;

/// horo's own icons, by the path an `Icon` asks for.
macro_rules! own_icons {
    ($($name:literal),* $(,)?) => {
        &[$((concat!("icons/", $name, ".svg"), include_bytes!(concat!("../assets/icons/", $name, ".svg")))),*]
    };
}
const OWN_ICONS: &[(&str, &[u8])] = own_icons![
    "phone", "phone-off", "phone-incoming", "phone-call", "mic-off", "headphones", "compass", "shield-check", "bell-off",
    "video", "lock", "funnel", "circle-plus", "smile", "send", "shield-alert", "badge-check", "badge-question-mark", "lock-open",
    "hand", "cat", "hamburger", "plane", "trophy", "lightbulb", "flag", "search", "orbit", "users", "sticker", "messages-square", "pencil", "reply", "trash", "music", "video-off", "mail", "sparkles", "ticket", "screen-share", "screen-share-off", "headphone-off", "maximize-2", "minimize-2", "volume-2", "switch-camera",
];

/// The horo wordmark, drawn in the rail.
pub const LOGO: &[u8] = include_bytes!("../assets/logo.svg");

impl gpui::AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        match OWN_ICONS.iter().find(|(p, _)| *p == path) {
            Some((_, bytes)) => Ok(Some(std::borrow::Cow::Borrowed(bytes))),
            None => gpui_kit_assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<gpui::SharedString>> {
        let mut all = gpui_kit_assets::Assets.list(path)?;
        all.extend(OWN_ICONS.iter().filter(|(p, _)| p.starts_with(path)).map(|(p, _)| gpui::SharedString::from(*p)));
        Ok(all)
    }
}

/// gpui-component, the theme and the core's backend, once per app.
pub fn init(backend: Backend, cx: &mut App) {
    gpui_component::init(cx);
    theme::install(cx);
    alerts::init();
    frames::init(cx);
    // What a restart into an update left, for the window and the store.
    cx.set_global(resume::Pending(resume::take(&backend.data_dir)));
    cx.set_global(backend);
    // ⌘ on macOS, Ctrl elsewhere. (This gpui has no `secondary-`: it
    // panics on it at startup.)
    #[cfg(target_os = "macos")]
    let (settings, switcher, find, quit) = ("cmd-,", "cmd-k", "cmd-f", "cmd-q");
    #[cfg(not(target_os = "macos"))]
    let (settings, switcher, find, quit) = ("ctrl-,", "ctrl-k", "ctrl-f", "ctrl-q");
    cx.bind_keys([
        gpui::KeyBinding::new(settings, OpenSettings, None),
        gpui::KeyBinding::new(switcher, OpenQuickSwitcher, None),
        gpui::KeyBinding::new(find, FindInRoom, None),
        gpui::KeyBinding::new(quit, Quit, None),
    ]);
    cx.bind_keys(shortcuts());
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.set_menus(menus());
}

/// The rest of the shortcuts the menus show (⌘ on macOS, Ctrl elsewhere).
fn shortcuts() -> Vec<gpui::KeyBinding> {
    use gpui::KeyBinding;
    // ⌘+ too, on keyboards where + is its own key (or shift-=).
    #[cfg(target_os = "macos")]
    let zoom = ["cmd-=", "cmd-+", "cmd--", "cmd-0"];
    #[cfg(not(target_os = "macos"))]
    let zoom = ["ctrl-=", "ctrl-+", "ctrl--", "ctrl-0"];
    #[cfg(target_os = "macos")]
    let rtc_debug = "alt-cmd-shift-d";
    #[cfg(not(target_os = "macos"))]
    let rtc_debug = "ctrl-alt-shift-d";
    #[cfg(target_os = "macos")]
    let search = "cmd-shift-f";
    #[cfg(not(target_os = "macos"))]
    let search = "ctrl-shift-f";
    #[allow(unused_mut)]
    let mut keys = vec![
        KeyBinding::new(search, SearchMessages, None),
        KeyBinding::new(zoom[0], ZoomIn, None),
        KeyBinding::new(zoom[1], ZoomIn, None),
        KeyBinding::new(zoom[2], ZoomOut, None),
        KeyBinding::new(zoom[3], ZoomReset, None),
        KeyBinding::new(rtc_debug, ToggleRtcDebug, None),
        KeyBinding::new("alt-up", PrevRoom, None),
        KeyBinding::new("alt-down", NextRoom, None),
        KeyBinding::new("alt-shift-up", PrevUnreadRoom, None),
        KeyBinding::new("alt-shift-down", NextUnreadRoom, None),
    ];
    #[cfg(target_os = "macos")]
    keys.extend([
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
    ]);
    keys
}

/// The menu bar: horo, Edit, View, Window. Edit's items drive whichever text
/// field has focus (gpui-component's own actions), and are the system's own on
/// macOS.
fn menus() -> Vec<gpui::Menu> {
    use gpui::{Menu, MenuItem, OsAction};
    use gpui_component::input;
    let menu = |name: &str, items: Vec<MenuItem>| Menu { name: name.to_owned().into(), items, disabled: false };
    vec![
        menu(
            "horo",
            vec![
                MenuItem::action("About horo", About),
                MenuItem::separator(),
                MenuItem::action("Settings…", OpenSettings),
                MenuItem::separator(),
                MenuItem::action("Hide horo", Hide),
                MenuItem::action("Hide Others", HideOthers),
                MenuItem::action("Show All", ShowAll),
                MenuItem::separator(),
                MenuItem::action("Quit horo", Quit),
            ],
        ),
        menu(
            "Edit",
            vec![
                MenuItem::os_action("Undo", input::Undo, OsAction::Undo),
                MenuItem::os_action("Redo", input::Redo, OsAction::Redo),
                MenuItem::separator(),
                MenuItem::os_action("Cut", input::Cut, OsAction::Cut),
                MenuItem::os_action("Copy", input::Copy, OsAction::Copy),
                MenuItem::os_action("Paste", input::Paste, OsAction::Paste),
                MenuItem::os_action("Select All", input::SelectAll, OsAction::SelectAll),
            ],
        ),
        menu(
            "View",
            vec![
                MenuItem::action("Quick Switcher…", OpenQuickSwitcher),
                MenuItem::action("Find in Room…", FindInRoom),
                MenuItem::action("Search Messages…", SearchMessages),
                MenuItem::separator(),
                MenuItem::action("Zoom In", ZoomIn),
                MenuItem::action("Zoom Out", ZoomOut),
                MenuItem::action("Actual Size", ZoomReset),
                MenuItem::separator(),
                MenuItem::action("RTC Debug…", ToggleRtcDebug),
                // macOS adds Enter Full Screen to a menu named View itself.
            ]
            .into_iter()
            .chain((!updater::installable()).then(|| MenuItem::action("Restart in Place (dev)", RestartInPlace)))
            .collect(),
        ),
        menu("Window", vec![MenuItem::action("Minimize", Minimize), MenuItem::action("Zoom", ZoomWindow)]),
    ]
}

/// The main window.
#[cfg(desktop)]
pub fn open_window(cx: &mut App) -> anyhow::Result<()> {
    // Where it was before a restart into an update, if that's still on a screen.
    let saved = cx.try_global::<resume::Pending>().and_then(|p| p.0.as_ref()?.window).filter(|w| resume::on_a_display(w, cx));
    let window_bounds = saved.map_or_else(|| WindowBounds::Windowed(Bounds::centered(None, size(px(1180.), px(780.)), cx)), |w| w.window_bounds());
    let options = WindowOptions {
        window_bounds: Some(window_bounds),
        // Overlay title bar: the traffic lights sit over the spaces rail, and
        // the columns' tops drag the window.
        titlebar: Some(TitlebarOptions {
            title: Some("horo".into()),
            appears_transparent: true,
            traffic_light_position: Some(gpui::point(px(14.), px(14.))),
        }),
        window_min_size: Some(size(px(720.), px(480.))),
        // The Wayland app id / X11 WM_CLASS: what compositors match window
        // rules and the .desktop entry (its icon, its taskbar group) against:
        // the packages install it as `horo.desktop`.
        app_id: Some("horo".into()),
        ..Default::default()
    };
    let handle = cx.open_window(options, |window, cx| {
        let view = cx.new(|cx| views::app::AppView::new(window, cx));
        cx.new(|cx| gpui_component::Root::new(view, window, cx))
    })?;
    cx.set_global(resume::MainWindow(handle.into()));
    cx.activate(true);
    Ok(())
}

/// Open horo's window: on a phone, the screen.
#[cfg(not(desktop))]
pub fn open_window(cx: &mut App) -> anyhow::Result<()> {
    let handle = cx.open_window(WindowOptions::default(), |window, cx| {
        let view = cx.new(|cx| views::app::AppView::new(window, cx));
        cx.new(|cx| gpui_component::Root::new(view, window, cx))
    })?;
    cx.set_global(resume::MainWindow(handle.into()));
    cx.activate(true);
    Ok(())
}


#[cfg(test)]
mod tests {
    use gpui::AssetSource;

    /// Every `icons/….svg` the source names must load: the icon kit
    /// leaves some of Lucide out, and a missing icon draws as nothing (a
    /// button you can't see).
    #[test]
    fn every_icon_used_is_there() {
        fn scan(dir: &std::path::Path, found: &mut std::collections::BTreeSet<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    scan(&path, found);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let mut rest = text.as_str();
                    while let Some(at) = rest.find("\"icons/") {
                        rest = &rest[at + 1..];
                        if let Some(end) = rest.find('"') {
                            let name = &rest[..end];
                            if name.ends_with(".svg") && !name.contains('{') {
                                found.insert(name.to_owned());
                            }
                        }
                    }
                }
            }
        }
        let mut used = std::collections::BTreeSet::new();
        scan(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut used);
        assert!(used.len() > 20, "found only {used:?}");
        let missing: Vec<&String> = used.iter().filter(|p| super::Assets.load(p).ok().flatten().is_none()).collect();
        assert!(missing.is_empty(), "icons that won't load: {missing:?}");
    }
}
