//! Keeping the screen on during a call: nobody touches the keyboard while
//! they talk or watch a shared screen, so the system would dim, lock or
//! sleep in the middle of it.

/// Keeps the display (and so the computer) awake until it's dropped. Start
/// and drop it on the main thread: Windows ties the request to its thread,
/// and iOS's switch is main-thread only.
pub struct KeepAwake {
    #[cfg(target_os = "macos")]
    activity: objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>>,
    /// Dropping it tells the thread holding the portal's request to let go.
    #[cfg(target_os = "linux")]
    _release: tokio::sync::oneshot::Sender<()>,
}

#[cfg(target_os = "macos")]
impl KeepAwake {
    pub fn start() -> KeepAwake {
        use objc2_foundation::{NSActivityOptions, NSProcessInfo, ns_string};
        // User-initiated also keeps App Nap off a call in a covered window.
        let options = NSActivityOptions::UserInitiated | NSActivityOptions::IdleDisplaySleepDisabled;
        KeepAwake { activity: NSProcessInfo::processInfo().beginActivityWithOptions_reason(options, ns_string!("In a horo call")) }
    }
}

#[cfg(target_os = "macos")]
impl Drop for KeepAwake {
    fn drop(&mut self) {
        // SAFETY: the token `beginActivity` returned, ended once.
        unsafe { objc2_foundation::NSProcessInfo::processInfo().endActivity(&self.activity) };
    }
}

#[cfg(windows)]
mod windows {
    const ES_SYSTEM_REQUIRED: u32 = 0x1;
    const ES_DISPLAY_REQUIRED: u32 = 0x2;
    const ES_CONTINUOUS: u32 = 0x8000_0000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(flags: u32) -> u32;
    }

    pub fn set(on: bool) {
        let flags = if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED } else { ES_CONTINUOUS };
        // SAFETY: takes flags by value; 0 means it refused them.
        if unsafe { SetThreadExecutionState(flags) } == 0 {
            tracing::warn!("couldn't change whether the screen stays on");
        }
    }
}

#[cfg(target_os = "ios")]
mod ios {
    use objc2::{class, msg_send, rc::Retained, runtime::{AnyObject, Bool}};

    pub fn set(on: bool) {
        // SAFETY: UIKit's own accessors, on the main thread (see `KeepAwake`).
        unsafe {
            let app: Option<Retained<AnyObject>> = msg_send![class!(UIApplication), sharedApplication];
            if let Some(app) = app {
                let _: () = msg_send![&*app, setIdleTimerDisabled: Bool::new(on)];
            }
        }
    }
}

#[cfg(any(windows, target_os = "ios", target_os = "android"))]
impl KeepAwake {
    pub fn start() -> KeepAwake {
        #[cfg(windows)]
        windows::set(true);
        #[cfg(target_os = "ios")]
        ios::set(true);
        #[cfg(target_os = "android")]
        horo_rtc::android::keep_screen_on(true);
        KeepAwake {}
    }
}

#[cfg(any(windows, target_os = "ios", target_os = "android"))]
impl Drop for KeepAwake {
    fn drop(&mut self) {
        #[cfg(windows)]
        windows::set(false);
        #[cfg(target_os = "ios")]
        ios::set(false);
        #[cfg(target_os = "android")]
        horo_rtc::android::keep_screen_on(false);
    }
}

/// Through the desktop portal, which GNOME, KDE and the rest answer alike on
/// Wayland and X11. A desktop without one sleeps as it did before.
#[cfg(target_os = "linux")]
impl KeepAwake {
    pub fn start() -> KeepAwake {
        use ashpd::desktop::inhibit::{InhibitFlags, InhibitOptions, InhibitProxy};
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let hold = async move {
            // On a connection of its own: closing it ends the request even
            // where the portal never answers it, so nothing outlives the call.
            let connection = ashpd::zbus::Connection::session().await?;
            let ask = async {
                let proxy = InhibitProxy::with_connection(connection.clone()).await?;
                let options = InhibitOptions::default().set_reason("In a horo call");
                let _request = proxy.inhibit(None, InhibitFlags::Idle.into(), options).await?;
                std::future::pending::<Result<(), ashpd::Error>>().await
            };
            let until_dropped = async {
                let _ = released.await;
                Ok(())
            };
            let result = futures_lite::future::or(ask, until_dropped).await;
            let _ = connection.close().await;
            result
        };
        let spawned = std::thread::Builder::new().name("horo keep awake".into()).spawn(move || {
            if let Err(e) = futures_lite::future::block_on(hold) {
                tracing::warn!("keeping the screen on during a call: {e}");
            }
        });
        if let Err(e) = spawned {
            tracing::warn!("keeping the screen on during a call: {e}");
        }
        KeepAwake { _release: release }
    }
}

#[cfg(not(any(target_os = "macos", windows, target_os = "ios", target_os = "android", target_os = "linux")))]
impl KeepAwake {
    pub fn start() -> KeepAwake {
        KeepAwake {}
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    /// Whether this process holds off display sleep, by the system's word.
    fn held() -> bool {
        let out = std::process::Command::new("pmset").args(["-g", "assertions"]).output().expect("pmset");
        let mine = format!("pid {}(", std::process::id());
        String::from_utf8_lossy(&out.stdout).lines().any(|l| l.contains(&mine) && l.contains("PreventUserIdleDisplaySleep"))
    }

    #[test]
    fn the_display_is_held_until_dropped() {
        assert!(!held());
        let awake = super::KeepAwake::start();
        assert!(held());
        drop(awake);
        assert!(!held());
    }
}
