//! horo on Android.
//!
//! This crate is `libhoro.so`. `GpuiInputActivity` (a NativeActivity) loads
//! it, and android-activity calls [`android_main`] on its own thread, which
//! runs gpui on gpui-pre-mobile's Android platform until the activity ends.
//! `android/build.sh` wraps it in an .apk; there's no Gradle project.

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    use gpui_mobile::android::jni;

    android_logger::init_once(android_logger::Config::default().with_max_level(log::LevelFilter::Info).with_tag("horo"));
    jni::install_panic_hook();

    // The app's private files directory (Context.getFilesDir()). Android sets
    // no HOME, so tell horo where its data lives before anything asks.
    let data_dir = app.internal_data_path().expect("the app's files directory");
    // SAFETY: nothing else is running yet; gpui and tokio start below.
    unsafe { std::env::set_var("HORO_DATA", &data_dir) };
    // Before Android 13 nothing says where an app may put temporary files
    // (videos on their way to the player): its cache directory.
    if std::env::var_os("TMPDIR").is_none() {
        // SAFETY: as above.
        unsafe { std::env::set_var("TMPDIR", data_dir.with_file_name("cache")) };
    }
    log_panics_to(data_dir.join("panic.log"));
    init_logging(&data_dir.join("horo.log"));
    // Before any TLS: matrix-sdk links ring too, and with two providers
    // rustls won't pick one on its own.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    jni::init_platform(&app);
    let Some(platform) = jni::shared_platform() else {
        tracing::error!("gpui-mobile's platform didn't start");
        return;
    };
    horo_ui::back::swipes_with(gpui_mobile::android::window::take_touches);
    let backend = horo_ui::Backend::new(data_dir).expect("a tokio runtime");

    // Blocks in the Android event loop. The closure runs once the first native
    // surface exists, so opening the window here is safe.
    gpui::Application::with_platform(platform.into_rc()).with_assets(horo_ui::assets()).run(|cx| {
        horo_ui::init(backend, cx);
        gpui_mobile::set_system_chrome(&gpui_mobile::SystemChromeStyle {
            status_bar_style: gpui_mobile::StatusBarContentStyle::Light,
            ..Default::default()
        });
        if let Err(e) = horo_ui::open_window(cx) {
            tracing::error!("couldn't open a window: {e}");
        }
    });
}

/// Log to logcat (`adb logcat -s horo`) and to `path`, which survives the app
/// being killed. One previous run's log is kept as `horo.old.log` beside it.
#[cfg(target_os = "android")]
fn init_logging(path: &std::path::Path) {
    use tracing_subscriber::{Layer, layer::SubscriberExt};
    let filter = || {
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "warn,horo=info,horo_ui=info,horo_core=info,horo_rtc=info".into())
    };
    let file = path.parent().and_then(|dir| std::fs::create_dir_all(dir).ok()).and_then(|()| {
        let _ = std::fs::rename(path, path.with_file_name("horo.old.log"));
        std::fs::File::create(path).ok()
    });
    // tracing's events also reach logcat, through LogcatLayer. Not `.init()`:
    // that also installs a `log` logger, and panics because android_logger
    // already is one.
    let subscriber = tracing_subscriber::registry()
        .with(LogcatLayer.with_filter(filter()))
        .with(file.map(|file| {
            tracing_subscriber::fmt::layer().with_ansi(false).with_writer(std::sync::Mutex::new(file)).with_filter(filter())
        }));
    let _ = tracing::subscriber::set_global_default(subscriber);
}

/// Forwards tracing events to the `log` crate, which android_logger sends to
/// logcat.
#[cfg(target_os = "android")]
struct LogcatLayer;

#[cfg(target_os = "android")]
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogcatLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write;
                if field.name() == "message" {
                    let _ = write!(self.0, "{value:?}");
                } else {
                    let _ = write!(self.0, " {}={value:?}", field.name());
                }
            }
        }
        let meta = event.metadata();
        let level = match *meta.level() {
            tracing::Level::ERROR => log::Level::Error,
            tracing::Level::WARN => log::Level::Warn,
            tracing::Level::INFO => log::Level::Info,
            tracing::Level::DEBUG => log::Level::Debug,
            tracing::Level::TRACE => log::Level::Trace,
        };
        let mut message = Message(String::new());
        event.record(&mut message);
        log::log!(target: meta.target(), level, "{}", message.0);
    }
}

/// Append every panic to `path` before the logcat hook runs.
#[cfg(target_os = "android")]
fn log_panics_to(path: std::path::PathBuf) {
    let previous_hook = std::panic::take_hook();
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
        previous_hook(info);
    }));
}
