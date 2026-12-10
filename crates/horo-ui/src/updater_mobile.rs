//! [`crate::updater`] on a phone: the store installs new versions, so the
//! app never can, and the update banner points at the release page as it
//! does for a desktop install that can't replace itself.

/// Whether this copy of horo can install an update over itself: never.
pub fn installable() -> bool {
    false
}

/// Never called, since [`installable`] is false.
pub fn install(_version: &str) -> Result<(), String> {
    Err("updates come from the App Store".into())
}

/// A phone app can't start itself again; quitting is the most it can do.
pub fn relaunch() -> ! {
    std::process::exit(0)
}
