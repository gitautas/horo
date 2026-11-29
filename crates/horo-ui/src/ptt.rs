//! Global Push-to-Talk key listener so Push-to-Talk works even when the horo
//! window is not focused.
//!
//! On Linux/X11 this connects directly to the X11 server with `x11rb` and
//! polls `QueryKeymap` every 15 ms:
//! - works passively without stealing keys from other windows or games
//! - unaffected by X11 key-repeat synthetic release/press pairs
//! - never misses a key release if focus changes or another app grabs the keyboard
//! - requires no X11 extensions or C libraries (`RustConnection` is pure Rust)

/// Running global Push-to-Talk listener. Dropping it stops the background
/// watcher cleanly.
pub struct GlobalPtt {
    #[cfg(target_os = "linux")]
    inner: linux::X11Ptt,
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
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (key, on_change);
            None
        }
    }

    /// Update the watched key name without restarting the watcher.
    pub fn set_key(&self, key: String) {
        #[cfg(target_os = "linux")]
        self.inner.set_key(key);
        #[cfg(not(target_os = "linux"))]
        let _ = key;
    }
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
        "alt" => vec![0xffe9, 0xffea, 0xfe03], // XK_Alt_L, XK_Alt_R, XK_ISO_Level3_Shift
        "control" | "ctrl" => vec![0xffe3, 0xffe4], // XK_Control_L, XK_Control_R
        "shift" => vec![0xffe1, 0xffe2], // XK_Shift_L, XK_Shift_R
        "super" | "meta" | "platform" => vec![0xffeb, 0xffec], // XK_Super_L, XK_Super_R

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

    use super::keysyms_for_key_name;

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

    fn resolve_keycodes(conn: &RustConnection, key: &str) -> Vec<u8> {
        let targets = keysyms_for_key_name(key);
        if targets.is_empty() {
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
        let mut codes = Vec::new();
        for (i, chunk) in reply.keysyms.chunks(per).enumerate() {
            if chunk.iter().any(|&sym| sym != 0 && targets.contains(&sym)) {
                let kc = min_kc.saturating_add(i as u8);
                codes.push(kc);
            }
        }
        codes
    }

    fn run_loop(
        conn: RustConnection,
        stop: Arc<AtomicBool>,
        target_key: Arc<Mutex<String>>,
        on_change: impl Fn(bool),
    ) {
        let mut active_key = target_key.lock().map(|g| g.clone()).unwrap_or_default();
        let mut keycodes = resolve_keycodes(&conn, &active_key);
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
                keycodes = resolve_keycodes(&conn, &active_key);
            }

            let held = if keycodes.is_empty() {
                false
            } else {
                match conn.query_keymap() {
                    Ok(cookie) => match cookie.reply() {
                        Ok(reply) => keycodes.iter().any(|&kc| {
                            let byte = (kc / 8) as usize;
                            let bit = kc % 8;
                            reply.keys.get(byte).is_some_and(|b| (b & (1u8 << bit)) != 0)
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
    use super::keysyms_for_key_name;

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
}
