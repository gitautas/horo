//! Global keybind / Push-to-Talk listener so Push-to-Talk and call shortcuts
//! work even when the horo window is not focused.
//!
//! - **macOS**: polls `CGEventSourceKeyState` / `CGEventSourceFlagsState` via
//!   CoreGraphics every 15 ms (passive, works without stealing keys).
//! - **Windows**: polls `GetAsyncKeyState` via `user32.dll` every 15 ms.
//! - **Linux/X11**: connects directly to X11 with `x11rb` and polls
//!   `QueryKeymap` every 15 ms (pure Rust, no key-repeat issues).
//!
//! Supports both single keys (e.g. `` "`" ``, `"alt"`, `"f13"`, `"v"`) and
//! modifier chords separated by `+` (e.g. `"ctrl+shift+m"`, `"alt+space"`).

/// Running global key listener. Dropping it stops the background watcher
/// cleanly.
pub struct GlobalPtt {
    #[cfg(target_os = "linux")]
    inner: linux::X11Ptt,
    #[cfg(target_os = "macos")]
    inner: macos::MacPtt,
    #[cfg(target_os = "windows")]
    inner: windows::WinPtt,
}

impl GlobalPtt {
    /// Start watching `key` globally, calling `on_change(true)` when pressed
    /// and `on_change(false)` when released. Returns `None` if global input
    /// monitoring is unavailable on the current platform/session.
    pub fn start(key: String, on_change: impl Fn(bool) + Send + 'static) -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            linux::X11Ptt::start(key, on_change).map(|inner| GlobalPtt { inner })
        }
        #[cfg(target_os = "macos")]
        {
            macos::MacPtt::start(key, on_change).map(|inner| GlobalPtt { inner })
        }
        #[cfg(target_os = "windows")]
        {
            windows::WinPtt::start(key, on_change).map(|inner| GlobalPtt { inner })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = (key, on_change);
            None
        }
    }

    /// Update the watched key name without restarting the watcher.
    pub fn set_key(&self, key: String) {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        self.inner.set_key(key);
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        let _ = key;
    }
}

/// Split a keybind string like `"ctrl+shift+m"` or `"+"` into its component
/// key names. A literal `"+"` alone is preserved as `vec!["+"]`.
pub(crate) fn split_chord(spec: &str) -> Vec<&str> {
    if spec == " " || spec == "+" {
        return vec![spec];
    }
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed == "+" {
        return vec!["+"];
    }
    trimmed.split('+').map(str::trim).filter(|s| !s.is_empty()).collect()
}

/// Map a saved horo `ptt_key` string (GPUI `Keystroke::key` / modifier name)
/// to the corresponding X11 KeySyms.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn keysyms_for_key_name(key: &str) -> Vec<u32> {
    if key == " " {
        return vec![0x0020];
    }
    let lower = key.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return Vec::new();
    }
    match lower.as_str() {
        // Modifiers (left and right variants).
        "alt" | "option" => vec![0xffe9, 0xffea, 0xfe03], // XK_Alt_L, XK_Alt_R, XK_ISO_Level3_Shift
        "control" | "ctrl" => vec![0xffe3, 0xffe4],        // XK_Control_L, XK_Control_R
        "shift" => vec![0xffe1, 0xffe2],                   // XK_Shift_L, XK_Shift_R
        "super" | "meta" | "platform" | "cmd" | "command" => vec![0xffeb, 0xffec], // XK_Super_L, XK_Super_R

        // Named keys.
        "space" => vec![0x0020],
        "tab" => vec![0xff09],
        "enter" | "return" => vec![0xff0d, 0xff8d], // XK_Return, XK_KP_Enter
        "backspace" => vec![0xff08],
        "delete" => vec![0xffff, 0xff9f], // XK_Delete, XK_KP_Delete
        "insert" => vec![0xff63, 0xff9e], // XK_Insert, XK_KP_Insert
        "home" => vec![0xff50, 0xff95],
        "end" => vec![0xff57, 0xff9c],
        "pageup" => vec![0xff55, 0xff9a],
        "pagedown" => vec![0xff56, 0xff9b],
        "up" => vec![0xff52, 0xff97],
        "down" => vec![0xff54, 0xff99],
        "left" => vec![0xff51, 0xff96],
        "right" => vec![0xff53, 0xff98],
        "escape" => vec![0xff1b],
        "capslock" | "caps_lock" => vec![0xffe5],
        "`" | "grave" => vec![0x0060, 0xfe50], // XK_grave, XK_dead_grave

        // Function keys F1..=F24 (XK_F1 = 0xffbe).
        s if s.starts_with('f') && s.len() >= 2 && s[1..].bytes().all(|b| b.is_ascii_digit()) => {
            match s[1..].parse::<u32>() {
                Ok(n @ 1..=24) => vec![0xffbe + (n - 1)],
                _ => Vec::new(),
            }
        }

        // Single printable character (letters, digits, punctuation, Unicode).
        _ => {
            let mut chars = key.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => {
                    if ch.is_ascii_alphabetic() {
                        vec![ch.to_ascii_lowercase() as u32, ch.to_ascii_uppercase() as u32]
                    } else if (' '..='~').contains(&ch) || ('\u{00a0}'..='\u{00ff}').contains(&ch) {
                        vec![ch as u32]
                    } else {
                        vec![0x0100_0000 | (ch as u32)]
                    }
                }
                _ => Vec::new(),
            }
        }
    }
}

/// What a single macOS keybind component checks: either a `CGEventFlags` mask
/// (for modifier keys) or a CoreGraphics virtual keycode (`kVK_*`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MacKeyCheck {
    Flag(u64),
    KeyCode(u16),
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_key_check(key: &str) -> Option<MacKeyCheck> {
    if key == " " {
        return Some(MacKeyCheck::KeyCode(0x31)); // kVK_Space
    }
    let lower = key.trim().to_ascii_lowercase();
    match lower.as_str() {
        // Modifier flags (kCGEventFlagMask*)
        "shift" => Some(MacKeyCheck::Flag(0x0002_0000)),
        "control" | "ctrl" => Some(MacKeyCheck::Flag(0x0004_0000)),
        "alt" | "option" => Some(MacKeyCheck::Flag(0x0008_0000)),
        "super" | "meta" | "platform" | "cmd" | "command" => Some(MacKeyCheck::Flag(0x0010_0000)),
        "capslock" | "caps_lock" => Some(MacKeyCheck::Flag(0x0001_0000)),

        // ANSI letters (kVK_ANSI_*)
        "a" => Some(MacKeyCheck::KeyCode(0x00)),
        "s" => Some(MacKeyCheck::KeyCode(0x01)),
        "d" => Some(MacKeyCheck::KeyCode(0x02)),
        "f" => Some(MacKeyCheck::KeyCode(0x03)),
        "h" => Some(MacKeyCheck::KeyCode(0x04)),
        "g" => Some(MacKeyCheck::KeyCode(0x05)),
        "z" => Some(MacKeyCheck::KeyCode(0x06)),
        "x" => Some(MacKeyCheck::KeyCode(0x07)),
        "c" => Some(MacKeyCheck::KeyCode(0x08)),
        "v" => Some(MacKeyCheck::KeyCode(0x09)),
        "b" => Some(MacKeyCheck::KeyCode(0x0b)),
        "q" => Some(MacKeyCheck::KeyCode(0x0c)),
        "w" => Some(MacKeyCheck::KeyCode(0x0d)),
        "e" => Some(MacKeyCheck::KeyCode(0x0e)),
        "r" => Some(MacKeyCheck::KeyCode(0x0f)),
        "y" => Some(MacKeyCheck::KeyCode(0x10)),
        "t" => Some(MacKeyCheck::KeyCode(0x11)),
        "1" => Some(MacKeyCheck::KeyCode(0x12)),
        "2" => Some(MacKeyCheck::KeyCode(0x13)),
        "3" => Some(MacKeyCheck::KeyCode(0x14)),
        "4" => Some(MacKeyCheck::KeyCode(0x15)),
        "6" => Some(MacKeyCheck::KeyCode(0x16)),
        "5" => Some(MacKeyCheck::KeyCode(0x17)),
        "=" | "+" => Some(MacKeyCheck::KeyCode(0x18)),
        "9" => Some(MacKeyCheck::KeyCode(0x19)),
        "7" => Some(MacKeyCheck::KeyCode(0x1a)),
        "-" => Some(MacKeyCheck::KeyCode(0x1b)),
        "8" => Some(MacKeyCheck::KeyCode(0x1c)),
        "0" => Some(MacKeyCheck::KeyCode(0x1d)),
        "]" => Some(MacKeyCheck::KeyCode(0x1e)),
        "o" => Some(MacKeyCheck::KeyCode(0x1f)),
        "u" => Some(MacKeyCheck::KeyCode(0x20)),
        "[" => Some(MacKeyCheck::KeyCode(0x21)),
        "i" => Some(MacKeyCheck::KeyCode(0x22)),
        "p" => Some(MacKeyCheck::KeyCode(0x23)),
        "l" => Some(MacKeyCheck::KeyCode(0x25)),
        "j" => Some(MacKeyCheck::KeyCode(0x26)),
        "'" => Some(MacKeyCheck::KeyCode(0x27)),
        "k" => Some(MacKeyCheck::KeyCode(0x28)),
        ";" => Some(MacKeyCheck::KeyCode(0x29)),
        "\\" => Some(MacKeyCheck::KeyCode(0x2a)),
        "," => Some(MacKeyCheck::KeyCode(0x2b)),
        "/" => Some(MacKeyCheck::KeyCode(0x2c)),
        "n" => Some(MacKeyCheck::KeyCode(0x2d)),
        "m" => Some(MacKeyCheck::KeyCode(0x2e)),
        "." => Some(MacKeyCheck::KeyCode(0x2f)),
        "`" | "grave" => Some(MacKeyCheck::KeyCode(0x32)),

        // Named keys
        "enter" | "return" => Some(MacKeyCheck::KeyCode(0x24)),
        "tab" => Some(MacKeyCheck::KeyCode(0x30)),
        "space" => Some(MacKeyCheck::KeyCode(0x31)),
        "backspace" => Some(MacKeyCheck::KeyCode(0x33)),
        "escape" => Some(MacKeyCheck::KeyCode(0x35)),
        "delete" => Some(MacKeyCheck::KeyCode(0x75)),
        "home" => Some(MacKeyCheck::KeyCode(0x73)),
        "end" => Some(MacKeyCheck::KeyCode(0x77)),
        "pageup" => Some(MacKeyCheck::KeyCode(0x74)),
        "pagedown" => Some(MacKeyCheck::KeyCode(0x79)),
        "left" => Some(MacKeyCheck::KeyCode(0x7b)),
        "right" => Some(MacKeyCheck::KeyCode(0x7c)),
        "down" => Some(MacKeyCheck::KeyCode(0x7d)),
        "up" => Some(MacKeyCheck::KeyCode(0x7e)),

        // Function keys
        "f1" => Some(MacKeyCheck::KeyCode(0x7a)),
        "f2" => Some(MacKeyCheck::KeyCode(0x78)),
        "f3" => Some(MacKeyCheck::KeyCode(0x63)),
        "f4" => Some(MacKeyCheck::KeyCode(0x76)),
        "f5" => Some(MacKeyCheck::KeyCode(0x60)),
        "f6" => Some(MacKeyCheck::KeyCode(0x61)),
        "f7" => Some(MacKeyCheck::KeyCode(0x62)),
        "f8" => Some(MacKeyCheck::KeyCode(0x64)),
        "f9" => Some(MacKeyCheck::KeyCode(0x65)),
        "f10" => Some(MacKeyCheck::KeyCode(0x6d)),
        "f11" => Some(MacKeyCheck::KeyCode(0x67)),
        "f12" => Some(MacKeyCheck::KeyCode(0x6f)),
        "f13" => Some(MacKeyCheck::KeyCode(0x69)),
        "f14" => Some(MacKeyCheck::KeyCode(0x6b)),
        "f15" => Some(MacKeyCheck::KeyCode(0x71)),
        "f16" => Some(MacKeyCheck::KeyCode(0x6a)),
        "f17" => Some(MacKeyCheck::KeyCode(0x40)),
        "f18" => Some(MacKeyCheck::KeyCode(0x4f)),
        "f19" => Some(MacKeyCheck::KeyCode(0x50)),
        "f20" => Some(MacKeyCheck::KeyCode(0x5a)),
        _ => None,
    }
}

/// Map a saved horo key name to Win32 Virtual-Key codes (`VK_*`).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn windows_vkeys(key: &str) -> Vec<i32> {
    if key == " " {
        return vec![0x20]; // VK_SPACE
    }
    let lower = key.trim().to_ascii_lowercase();
    match lower.as_str() {
        "shift" => vec![0x10],                           // VK_SHIFT
        "control" | "ctrl" => vec![0x11],                // VK_CONTROL
        "alt" | "option" => vec![0x12],                  // VK_MENU
        "super" | "meta" | "platform" => vec![0x5b, 0x5c], // VK_LWIN, VK_RWIN
        "capslock" | "caps_lock" => vec![0x14],          // VK_CAPITAL
        "space" => vec![0x20],
        "tab" => vec![0x09],
        "enter" | "return" => vec![0x0d],
        "backspace" => vec![0x08],
        "escape" => vec![0x1b],
        "delete" => vec![0x2e],
        "insert" => vec![0x2d],
        "home" => vec![0x24],
        "end" => vec![0x23],
        "pageup" => vec![0x21],
        "pagedown" => vec![0x22],
        "left" => vec![0x25],
        "up" => vec![0x26],
        "right" => vec![0x27],
        "down" => vec![0x28],
        "`" | "grave" => vec![0xc0], // VK_OEM_3
        "-" => vec![0xbd],           // VK_OEM_MINUS
        "=" | "+" => vec![0xbb],     // VK_OEM_PLUS
        "[" => vec![0xdb],           // VK_OEM_4
        "]" => vec![0xdd],           // VK_OEM_6
        "\\" => vec![0xdc],          // VK_OEM_5
        ";" => vec![0xba],           // VK_OEM_1
        "'" => vec![0xde],           // VK_OEM_7
        "," => vec![0xbc],           // VK_OEM_COMMA
        "." => vec![0xbe],           // VK_OEM_PERIOD
        "/" => vec![0xbf],           // VK_OEM_2
        s if s.starts_with('f') && s.len() >= 2 && s[1..].bytes().all(|b| b.is_ascii_digit()) => {
            match s[1..].parse::<i32>() {
                Ok(n @ 1..=24) => vec![0x70 + (n - 1)], // VK_F1..VK_F24
                _ => Vec::new(),
            }
        }
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            if b.is_ascii_lowercase() {
                vec![b.to_ascii_uppercase() as i32]
            } else if b.is_ascii_digit() {
                vec![b as i32]
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use super::{MacKeyCheck, macos_key_check, split_chord};

    const POLL_INTERVAL: Duration = Duration::from_millis(15);
    /// `kCGEventSourceStateCombinedSessionState`
    const COMBINED_SESSION_STATE: i32 = 0;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
        fn CGEventSourceFlagsState(state_id: i32) -> u64;
    }

    pub struct MacPtt {
        stop: Arc<AtomicBool>,
        target_key: Arc<Mutex<String>>,
    }

    impl MacPtt {
        pub fn start(key: String, on_change: impl Fn(bool) + Send + 'static) -> Option<Self> {
            let stop = Arc::new(AtomicBool::new(false));
            let target_key = Arc::new(Mutex::new(key));
            let stop_thread = stop.clone();
            let key_thread = target_key.clone();

            let spawned = std::thread::Builder::new()
                .name("horo-ptt-macos".into())
                .spawn(move || {
                    run_loop(stop_thread, key_thread, on_change);
                });
            if let Err(e) = spawned {
                tracing::warn!("couldn't spawn macOS global key thread: {e}");
                return None;
            }
            Some(MacPtt { stop, target_key })
        }

        pub fn set_key(&self, key: String) {
            if let Ok(mut guard) = self.target_key.lock() {
                *guard = key;
            }
        }
    }

    impl Drop for MacPtt {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn resolve_checks(spec: &str) -> Vec<MacKeyCheck> {
        let parts = split_chord(spec);
        if parts.is_empty() {
            return Vec::new();
        }
        let mut checks = Vec::with_capacity(parts.len());
        for part in parts {
            match macos_key_check(part) {
                Some(check) => checks.push(check),
                None => return Vec::new(),
            }
        }
        checks
    }

    fn run_loop(stop: Arc<AtomicBool>, target_key: Arc<Mutex<String>>, on_change: impl Fn(bool)) {
        let mut active_key = target_key.lock().map(|g| g.clone()).unwrap_or_default();
        let mut checks = resolve_checks(&active_key);
        let mut was_held = false;

        while !stop.load(Ordering::Relaxed) {
            if let Ok(guard) = target_key.lock()
                && *guard != active_key
            {
                active_key = guard.clone();
                checks = resolve_checks(&active_key);
            }

            let held = if checks.is_empty() {
                false
            } else {
                let flags = unsafe { CGEventSourceFlagsState(COMBINED_SESSION_STATE) };
                checks.iter().all(|c| match *c {
                    MacKeyCheck::Flag(mask) => (flags & mask) != 0,
                    MacKeyCheck::KeyCode(kc) => unsafe { CGEventSourceKeyState(COMBINED_SESSION_STATE, kc) },
                })
            };

            if held != was_held {
                was_held = held;
                on_change(held);
            }

            std::thread::sleep(POLL_INTERVAL);
        }

        if was_held {
            on_change(false);
        }
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use super::{split_chord, windows_vkeys};

    const POLL_INTERVAL: Duration = Duration::from_millis(15);

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetAsyncKeyState(vkey: i32) -> i16;
    }

    pub struct WinPtt {
        stop: Arc<AtomicBool>,
        target_key: Arc<Mutex<String>>,
    }

    impl WinPtt {
        pub fn start(key: String, on_change: impl Fn(bool) + Send + 'static) -> Option<Self> {
            let stop = Arc::new(AtomicBool::new(false));
            let target_key = Arc::new(Mutex::new(key));
            let stop_thread = stop.clone();
            let key_thread = target_key.clone();

            let spawned = std::thread::Builder::new()
                .name("horo-ptt-win".into())
                .spawn(move || {
                    run_loop(stop_thread, key_thread, on_change);
                });
            if let Err(e) = spawned {
                tracing::warn!("couldn't spawn Windows global key thread: {e}");
                return None;
            }
            Some(WinPtt { stop, target_key })
        }

        pub fn set_key(&self, key: String) {
            if let Ok(mut guard) = self.target_key.lock() {
                *guard = key;
            }
        }
    }

    impl Drop for WinPtt {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn resolve_groups(spec: &str) -> Vec<Vec<i32>> {
        let parts = split_chord(spec);
        if parts.is_empty() {
            return Vec::new();
        }
        let mut groups = Vec::with_capacity(parts.len());
        for part in parts {
            let vks = windows_vkeys(part);
            if vks.is_empty() {
                return Vec::new();
            }
            groups.push(vks);
        }
        groups
    }

    fn run_loop(stop: Arc<AtomicBool>, target_key: Arc<Mutex<String>>, on_change: impl Fn(bool)) {
        let mut active_key = target_key.lock().map(|g| g.clone()).unwrap_or_default();
        let mut groups = resolve_groups(&active_key);
        let mut was_held = false;

        while !stop.load(Ordering::Relaxed) {
            if let Ok(guard) = target_key.lock()
                && *guard != active_key
            {
                active_key = guard.clone();
                groups = resolve_groups(&active_key);
            }

            let held = !groups.is_empty()
                && groups.iter().all(|vks| {
                    vks.iter().any(|&vk| (unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000) != 0)
                });

            if held != was_held {
                was_held = held;
                on_change(held);
            }

            std::thread::sleep(POLL_INTERVAL);
        }

        if was_held {
            on_change(false);
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use x11rb::{
        connection::Connection,
        protocol::{Event, xproto::ConnectionExt},
        rust_connection::RustConnection,
    };

    use super::{keysyms_for_key_name, split_chord};

    const POLL_INTERVAL: Duration = Duration::from_millis(15);

    pub struct X11Ptt {
        stop: Arc<AtomicBool>,
        target_key: Arc<Mutex<String>>,
    }

    impl X11Ptt {
        pub fn start(key: String, on_change: impl Fn(bool) + Send + 'static) -> Option<Self> {
            let (conn, _screen) = match RustConnection::connect(None) {
                Ok(c) => c,
                Err(e) => {
                    tracing::debug!("global X11 PTT unavailable: {e}");
                    return None;
                }
            };

            let stop = Arc::new(AtomicBool::new(false));
            let target_key = Arc::new(Mutex::new(key));
            let stop_thread = stop.clone();
            let key_thread = target_key.clone();

            let spawned = std::thread::Builder::new()
                .name("horo-ptt-x11".into())
                .spawn(move || {
                    run_loop(conn, stop_thread, key_thread, on_change);
                });
            if let Err(e) = spawned {
                tracing::warn!("couldn't spawn X11 PTT thread: {e}");
                return None;
            }

            Some(X11Ptt { stop, target_key })
        }

        pub fn set_key(&self, key: String) {
            if let Ok(mut guard) = self.target_key.lock() {
                *guard = key;
            }
        }
    }

    impl Drop for X11Ptt {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn resolve_keycodes_groups(conn: &RustConnection, spec: &str) -> Vec<Vec<u8>> {
        let parts = split_chord(spec);
        if parts.is_empty() {
            return Vec::new();
        }
        let setup = conn.setup();
        let min_kc = setup.min_keycode;
        let max_kc = setup.max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        let Ok(cookie) = conn.get_keyboard_mapping(min_kc, count) else {
            return Vec::new();
        };
        let Ok(reply) = cookie.reply() else {
            return Vec::new();
        };
        let per = reply.keysyms_per_keycode as usize;
        if per == 0 {
            return Vec::new();
        }

        let mut groups = Vec::with_capacity(parts.len());
        for part in parts {
            let targets = keysyms_for_key_name(part);
            if targets.is_empty() {
                return Vec::new();
            }
            let mut codes = Vec::new();
            for (i, chunk) in reply.keysyms.chunks(per).enumerate() {
                if chunk.iter().any(|&sym| sym != 0 && targets.contains(&sym)) {
                    let kc = min_kc.saturating_add(i as u8);
                    codes.push(kc);
                }
            }
            if codes.is_empty() {
                return Vec::new();
            }
            groups.push(codes);
        }
        groups
    }

    fn run_loop(
        conn: RustConnection,
        stop: Arc<AtomicBool>,
        target_key: Arc<Mutex<String>>,
        on_change: impl Fn(bool),
    ) {
        let mut active_key = target_key.lock().map(|g| g.clone()).unwrap_or_default();
        let mut keycode_groups = resolve_keycodes_groups(&conn, &active_key);
        let mut was_held = false;

        while !stop.load(Ordering::Relaxed) {
            let mut remap = false;
            while let Ok(Some(ev)) = conn.poll_for_event() {
                if matches!(ev, Event::MappingNotify(_)) {
                    remap = true;
                }
            }

            if let Ok(guard) = target_key.lock()
                && *guard != active_key
            {
                active_key = guard.clone();
                remap = true;
            }

            if remap {
                keycode_groups = resolve_keycodes_groups(&conn, &active_key);
            }

            let held = if keycode_groups.is_empty() {
                false
            } else {
                match conn.query_keymap() {
                    Ok(cookie) => match cookie.reply() {
                        Ok(reply) => keycode_groups.iter().all(|codes| {
                            codes.iter().any(|&kc| {
                                let byte = (kc / 8) as usize;
                                let bit = kc % 8;
                                reply.keys.get(byte).is_some_and(|b| (b & (1u8 << bit)) != 0)
                            })
                        }),
                        Err(_) => break,
                    },
                    Err(_) => break,
                }
            };

            if held != was_held {
                was_held = held;
                on_change(held);
            }

            std::thread::sleep(POLL_INTERVAL);
        }

        if was_held {
            on_change(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MacKeyCheck, keysyms_for_key_name, macos_key_check, split_chord, windows_vkeys};

    #[test]
    fn maps_common_ptt_keys() {
        assert_eq!(keysyms_for_key_name("`"), vec![0x0060, 0xfe50]);
        assert_eq!(keysyms_for_key_name("v"), vec![b'v' as u32, b'V' as u32]);
        assert_eq!(keysyms_for_key_name(" "), vec![0x0020]);
        assert_eq!(keysyms_for_key_name("space"), vec![0x0020]);
        assert_eq!(keysyms_for_key_name("alt"), vec![0xffe9, 0xffea, 0xfe03]);
        assert_eq!(keysyms_for_key_name("control"), vec![0xffe3, 0xffe4]);
        assert_eq!(keysyms_for_key_name("shift"), vec![0xffe1, 0xffe2]);
        assert_eq!(keysyms_for_key_name("f1"), vec![0xffbe]);
        assert_eq!(keysyms_for_key_name("f12"), vec![0xffc9]);
    }

    #[test]
    fn maps_macos_and_windows_keys_and_chords() {
        assert_eq!(split_chord("ctrl+shift+m"), vec!["ctrl", "shift", "m"]);
        assert_eq!(split_chord("`"), vec!["`"]);
        assert_eq!(split_chord(" "), vec![" "]);
        assert_eq!(macos_key_check("`"), Some(MacKeyCheck::KeyCode(0x32)));
        assert_eq!(macos_key_check("alt"), Some(MacKeyCheck::Flag(0x0008_0000)));
        assert_eq!(macos_key_check("v"), Some(MacKeyCheck::KeyCode(0x09)));
        assert_eq!(windows_vkeys("`"), vec![0xc0]);
        assert_eq!(windows_vkeys("v"), vec![b'V' as i32]);
        assert_eq!(windows_vkeys("f12"), vec![0x7b]);
    }
}
