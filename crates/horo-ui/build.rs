//! `cfg(desktop)`: macOS, Windows, Linux and the BSDs, everything but the
//! phones. Code that only makes sense on a desktop (updating itself,
//! notification banners, a global push-to-talk key, window chrome) is gated
//! on it, so `not(any(target_os = "macos", windows))` can keep meaning
//! "Linux and the BSDs" inside it rather than quietly taking in iOS too.
//!
//! `cfg(camera)`: where horo can use a camera (the `camera` module).
//! `cfg(screen_share)`: where it can share the screen (the `screen` module):
//! everywhere with a camera but the phones (on an iPhone only a separate
//! broadcast extension sees past the app itself; Android's isn't written).
//!
//! `cfg(plays_media)`: where videos and sounds play inside the window (the
//! `video` module).
//!
//! `cfg(apple)`: macOS and iOS, where AVFoundation plays and captures video
//! and gpui's `surface` element draws its pixel buffers as they are.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(desktop)");
    println!("cargo::rustc-check-cfg=cfg(camera)");
    println!("cargo::rustc-check-cfg=cfg(screen_share)");
    println!("cargo::rustc-check-cfg=cfg(plays_media)");
    println!("cargo::rustc-check-cfg=cfg(apple)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if !matches!(os.as_str(), "ios" | "android") {
        println!("cargo::rustc-cfg=desktop");
    }
    if matches!(os.as_str(), "macos" | "linux" | "windows") {
        println!("cargo::rustc-cfg=screen_share");
    }
    if matches!(os.as_str(), "macos" | "linux" | "windows" | "ios" | "android") {
        println!("cargo::rustc-cfg=camera");
    }
    if matches!(os.as_str(), "macos" | "ios" | "android") {
        println!("cargo::rustc-cfg=plays_media");
    }
    if matches!(os.as_str(), "macos" | "ios") {
        println!("cargo::rustc-cfg=apple");
    }
}
