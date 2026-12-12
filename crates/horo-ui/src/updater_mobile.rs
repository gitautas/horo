//! [`crate::updater`] on a phone: the app can never install over itself
//! (horo isn't in a store yet; phone builds go on with `apps/ios/ios/build.sh`),
//! so the update banner only says a new version is out, with no button.

/// Whether this copy of horo can install an update over itself: never.
pub fn installable() -> bool {
    false
}

/// Never called, since [`installable`] is false.
pub fn install(_version: &str) -> Result<(), String> {
    Err("a phone build is updated by installing a new one".into())
}

/// A phone app can't start itself again; quitting is the most it can do.
pub fn relaunch() -> ! {
    std::process::exit(0)
}
