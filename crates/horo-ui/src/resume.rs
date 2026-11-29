//! Where the app was, kept across a restart into an update: the window,
//! the open space, room, thread and settings, unsent drafts, how far up
//! the timeline was scrolled, and the call. Written just before
//! [`crate::updater::relaunch`], read (and removed) once when the new
//! version starts. A crash or an ordinary quit leaves none, so only a
//! restart we started comes back this way.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use gpui::{App, Bounds, Global, Pixels, WindowBounds, point, px, size};
use serde::{Deserialize, Serialize};

/// Older than this, a snapshot is from some other time (a relaunch that
/// never came up, say): the app starts as it normally would.
const FRESH_FOR: Duration = Duration::from_secs(10 * 60);

const FILE: &str = "resume.json";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Resume {
    /// Seconds since the epoch.
    pub saved_at: u64,
    pub window: Option<SavedWindow>,
    pub space: Option<String>,
    pub room: Option<String>,
    pub thread: Option<String>,
    /// The settings section open, by its label.
    pub settings: Option<String>,
    pub drafts: HashMap<String, String>,
    pub scroll: Option<ScrollAnchor>,
    pub call: Option<SavedCall>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum WindowState {
    #[default]
    Windowed,
    Maximized,
    Fullscreen,
}

/// The main window's frame (its restore size when maximised or full
/// screen), in global logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SavedWindow {
    pub state: WindowState,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl SavedWindow {
    pub fn from_bounds(bounds: WindowBounds) -> SavedWindow {
        let (state, b) = match bounds {
            WindowBounds::Windowed(b) => (WindowState::Windowed, b),
            WindowBounds::Maximized(b) => (WindowState::Maximized, b),
            WindowBounds::Fullscreen(b) => (WindowState::Fullscreen, b),
        };
        SavedWindow { state, x: b.origin.x.into(), y: b.origin.y.into(), width: b.size.width.into(), height: b.size.height.into() }
    }

    pub fn bounds(&self) -> Bounds<Pixels> {
        Bounds { origin: point(px(self.x), px(self.y)), size: size(px(self.width), px(self.height)) }
    }

    pub fn window_bounds(&self) -> WindowBounds {
        match self.state {
            WindowState::Windowed => WindowBounds::Windowed(self.bounds()),
            WindowState::Maximized => WindowBounds::Maximized(self.bounds()),
            WindowState::Fullscreen => WindowBounds::Fullscreen(self.bounds()),
        }
    }
}

/// The message at the top of a scrolled-up timeline, and how far into it.
/// `None` in the store when the timeline is at the present.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScrollAnchor {
    /// [`horo_core::matrix::timeline::timeline_key`]: the room, or a thread in it.
    pub timeline: String,
    pub event_id: String,
    pub offset: f32,
}

/// The call we were in, to join again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedCall {
    pub room_id: String,
    pub muted: bool,
    pub deafened: bool,
}

fn path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Write `resume` for the next start.
pub fn save(dir: &Path, resume: &Resume) -> std::io::Result<()> {
    let resume = Resume { saved_at: now(), ..resume.clone() };
    let json = serde_json::to_vec(&resume).map_err(std::io::Error::other)?;
    let target = path(dir);
    let temp = target.with_extension("json.tmp");
    std::fs::write(&temp, json)?;
    std::fs::rename(&temp, &target)
}

/// The snapshot a restart left, if a fresh one is there; it's removed
/// either way, so it comes back once.
pub fn take(dir: &Path) -> Option<Resume> {
    let target = path(dir);
    let bytes = std::fs::read(&target).ok()?;
    let _ = std::fs::remove_file(&target);
    let resume: Resume = serde_json::from_slice(&bytes).map_err(|e| tracing::warn!("resume snapshot unreadable: {e}")).ok()?;
    let age = now().saturating_sub(resume.saved_at);
    (age <= FRESH_FOR.as_secs()).then_some(resume)
}

/// The snapshot this start came back from, until the window and the store
/// have each taken their part.
#[derive(Default)]
pub struct Pending(pub Option<Resume>);

impl Global for Pending {}

/// The main window, to read its frame for a snapshot.
pub struct MainWindow(pub gpui::AnyWindowHandle);

impl Global for MainWindow {}

/// The main window's frame now, if it's open.
pub fn main_window(cx: &mut App) -> Option<SavedWindow> {
    let handle = cx.try_global::<MainWindow>()?.0;
    handle.update(cx, |_, window, _| SavedWindow::from_bounds(window.window_bounds())).ok()
}

/// Whether `saved` still lands on a screen (one may have been unplugged):
/// at least a corner of its title strip on some display.
pub fn on_a_display(saved: &SavedWindow, cx: &App) -> bool {
    let strip = Bounds { origin: point(px(saved.x), px(saved.y)), size: size(px(saved.width), px(40.)) };
    cx.displays().iter().any(|d| d.bounds().intersects(&strip))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("horo-resume-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_snapshot_comes_back_once() {
        let dir = dir();
        let resume = Resume {
            room: Some("!a:x".into()),
            drafts: HashMap::from([("!a:x".into(), "half a thought".into())]),
            scroll: Some(ScrollAnchor { timeline: "!a:x".into(), event_id: "$e".into(), offset: 12.5 }),
            call: Some(SavedCall { room_id: "!a:x".into(), muted: true, deafened: false }),
            window: Some(SavedWindow { state: WindowState::Fullscreen, x: 10., y: 20., width: 1200., height: 800. }),
            ..Default::default()
        };
        save(&dir, &resume).unwrap();
        let back = take(&dir).expect("the snapshot");
        assert_eq!(Resume { saved_at: 0, ..back }, resume);
        assert_eq!(take(&dir), None, "taken once");
    }

    #[test]
    fn a_stale_snapshot_is_dropped() {
        let dir = dir();
        let old = Resume { saved_at: now() - FRESH_FOR.as_secs() - 5, room: Some("!a:x".into()), ..Default::default() };
        std::fs::write(path(&dir), serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(take(&dir), None);
        assert!(!path(&dir).exists());
    }

    #[test]
    fn window_bounds_round_trip() {
        let saved = SavedWindow { state: WindowState::Maximized, x: -1440., y: 25., width: 1180., height: 780. };
        assert_eq!(SavedWindow::from_bounds(saved.window_bounds()), saved);
    }
}
