//! horo on iPhone and iPad.
//!
//! The Rust binary is the app's executable; `ios/build.sh` wraps it in an
//! .app. There's no Xcode project.

#[cfg(target_os = "ios")]
fn main() {
    // HOME is the app's container, so this is its Library/Application Support.
    let data_dir = horo_ui::Backend::default_data_dir();
    log_panics_to(data_dir.join("panic.log"));
    init_logging(&data_dir.join("horo.log"));
    // Before any TLS: matrix-sdk links ring too, and with two providers
    // rustls won't pick one on its own.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let backend = horo_ui::Backend::new(data_dir).expect("a tokio runtime");
    let app = gpui_platform::application().with_assets(horo_ui::assets());
    app.on_open_urls(horo_ui::queue_deep_links);
    app.run(|cx| {
        horo_ui::init(backend, cx);
        gpui_ios::ios::set_status_bar_style(gpui_ios::StatusBarContentStyle::Light);
        if let Err(e) = horo_ui::open_window(cx) {
            tracing::error!("couldn't open a window: {e}");
        }
    });
}

#[cfg(not(target_os = "ios"))]
fn main() {
    eprintln!("Build for an iOS target and package with apps/ios/ios/build.sh.");
}

/// Log to stderr (the device console, or `simctl launch --console`) and to
/// `path`, which survives the app being killed. One previous run's log is
/// kept as `horo.old.log` beside it.
#[cfg(target_os = "ios")]
fn init_logging(path: &std::path::Path) {
    use tracing_subscriber::{Layer, layer::SubscriberExt, util::SubscriberInitExt};
    let filter = || {
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "warn,horo=info,horo_ui=info,horo_core=info,horo_rtc=info".into())
    };
    let file = path.parent().and_then(|dir| std::fs::create_dir_all(dir).ok()).and_then(|()| {
        let _ = std::fs::rename(path, path.with_file_name("horo.old.log"));
        std::fs::File::create(path).ok()
    });
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_ansi(false).with_filter(filter()))
        .with(file.map(|file| {
            tracing_subscriber::fmt::layer().with_ansi(false).with_writer(std::sync::Mutex::new(file)).with_filter(filter())
        }))
        .init();
}

/// Append every panic to `path` before the default hook runs: iOS keeps no
/// stderr for an app started from the home screen.
#[cfg(target_os = "ios")]
fn log_panics_to(path: std::path::PathBuf) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let thread = std::thread::current();
        let entry = format!(
            "--- panic at unix {secs}, thread '{}', horo {}\n{info}\n{}\n",
            thread.name().unwrap_or("<unnamed>"),
            env!("CARGO_PKG_VERSION"),
            std::backtrace::Backtrace::force_capture(),
        );
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = file.write_all(entry.as_bytes());
        }
        default_hook(info);
    }));
}
