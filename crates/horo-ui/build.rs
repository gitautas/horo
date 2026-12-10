//! `cfg(desktop)`: macOS, Windows, Linux and the BSDs, everything but the
//! phones. Code that only makes sense on a desktop (updating itself,
//! notification banners, a global push-to-talk key, window chrome) is gated
//! on it, so `not(any(target_os = "macos", windows))` can keep meaning
//! "Linux and the BSDs" inside it rather than quietly taking in iOS too.
//!
//! `cfg(capture)`: where horo has a camera and screen sharing (the
//! `camera` and `screen` modules), so far macOS, Windows and Linux.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(desktop)");
    println!("cargo::rustc-check-cfg=cfg(capture)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if !matches!(os.as_str(), "ios" | "android") {
        println!("cargo::rustc-cfg=desktop");
    }
    if matches!(os.as_str(), "macos" | "linux" | "windows") {
        println!("cargo::rustc-cfg=capture");
    }
}
