//! horo on the desktop.

// A GUI app on Windows, so no console window sits open beside it. Dev builds
// keep the console for their log; release builds log to `horo.log` only.
// Updating needs no console: the NSIS installer is started through a hidden
// PowerShell and starts horo again itself.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
mod launcher_icon;

fn main() {
    let data_dir = horo_ui::Backend::default_data_dir();
    log_panics_to(data_dir.join("panic.log"));
    init_logging(&data_dir.join("horo.log"));
    // Before any TLS: matrix-sdk links ring too, and with two providers
    // rustls won't pick one on its own.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // The installed app keeps its session secrets in the keychain, where the
    // Tauri app it replaces left them. A build pointed at other data (dev
    // builds are) keeps them in that directory's 0600 file instead, so it
    // never reads or overwrites the installed app's entry (same service,
    // same user id).
    if std::env::var_os("HORO_DATA").is_some() {
        horo_core::matrix::session::use_file_storage();
    }

    let cli_urls: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a.starts_with("horo://") || a.starts_with("matrix:"))
        .collect();
    if !cli_urls.is_empty() {
        horo_ui::queue_deep_links(cli_urls);
    }

    // Register `horo://` and `matrix:` with the OS in the background so
    // in-app updates (and Windows/Linux installs) always handle invite links.
    std::thread::spawn(|| {
        register_url_schemes();
        // An AppImage updated in place keeps its first version's launcher icon.
        #[cfg(target_os = "linux")]
        launcher_icon::refresh();
    });

    let backend = horo_ui::Backend::new(data_dir).expect("a tokio runtime");
    let app = gpui_platform::application().with_assets(horo_ui::assets());
    app.on_open_urls(|urls| horo_ui::queue_deep_links(urls));
    app.run(|cx| {
        horo_ui::init(backend, cx);
        if let Err(e) = horo_ui::open_window(cx) {
            eprintln!("horo: couldn't open a window: {e}");
            cx.quit();
        }
    });
}

/// Log to stderr and to `path`. The app is usually started by `open` or the
/// Dock, which keep no stderr, so the file is the only record of what it was
/// doing. One previous run's log is kept as `horo.old.log` beside it.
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
        .with(tracing_subscriber::fmt::layer().with_filter(filter()))
        .with(file.map(|file| {
            tracing_subscriber::fmt::layer().with_ansi(false).with_writer(std::sync::Mutex::new(file)).with_filter(filter())
        }))
        .init();
}

/// Append every panic to `path` before the default hook runs. Release builds
/// abort on panic and the app is usually started by `open`, which keeps no
/// stderr, so without this a crash report is all that's left — and a stripped
/// binary's report has no symbols. The message and its file:line survive
/// stripping; the backtrace is only readable in builds that keep symbols.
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

#[cfg(test)]
mod tests {
    #[test]
    fn a_panic_lands_in_the_log() {
        let dir = std::env::temp_dir().join(format!("horo-panic-test-{}", std::process::id()));
        let path = dir.join("panic.log");
        super::log_panics_to(path.clone());
        let _ = std::thread::Builder::new().name("boom".into()).spawn(|| panic!("test panic 42")).unwrap().join();
        let _ = std::panic::take_hook();
        let log = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(log.contains("thread 'boom'"), "{log}");
        assert!(log.contains("test panic 42"), "{log}");
        assert!(log.contains("main.rs:"), "{log}");
    }
}

/// Register `horo://` and `matrix:` URL schemes at the OS level (per-user, no
/// admin prompts). Runs once on a background thread at startup.
fn register_url_schemes() {
    let Ok(exe) = std::env::current_exe() else { return };

    #[cfg(target_os = "macos")]
    {
        // Only register packaged `.app` bundles (…/horo.app/Contents/MacOS/horo).
        let Some(app) = exe.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) else {
            return;
        };
        if app.extension().and_then(|e| e.to_str()) != Some("app") {
            return;
        }
        let _ = std::process::Command::new(
            "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
        )
        .arg("-f")
        .arg(app)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let exe_str = exe.to_string_lossy();
        let command = format!("\"{exe_str}\" \"%1\"");
        for (scheme, label) in [("horo", "URL:Horo Protocol"), ("matrix", "URL:Matrix Protocol")] {
            let root = format!("HKCU\\Software\\Classes\\{scheme}");
            let cmd_key = format!("{root}\\shell\\open\\command");
            for args in [
                vec!["add", &root, "/ve", "/d", label, "/f"],
                vec!["add", &root, "/v", "URL Protocol", "/d", "", "/f"],
                vec!["add", &cmd_key, "/ve", "/d", &command, "/f"],
            ] {
                let _ = std::process::Command::new("reg")
                    .args(args)
                    .creation_flags(CREATE_NO_WINDOW)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let exe_str = exe.to_string_lossy();
        if exe_str.contains("/target/debug/") {
            return;
        }
        let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
            return;
        };
        let apps_dir = home.join(".local/share/applications");
        if std::fs::create_dir_all(&apps_dir).is_err() {
            return;
        }
        let desktop_file = apps_dir.join("horo-url-handler.desktop");
        let content = format!(
            "[Desktop Entry]\nType=Application\nName=Horo\nExec=\"{exe_str}\" %u\nStartupNotify=false\nNoDisplay=true\nMimeType=x-scheme-handler/horo;x-scheme-handler/matrix;\n"
        );
        if std::fs::write(&desktop_file, content).is_ok() {
            let _ = std::process::Command::new("xdg-mime")
                .args([
                    "default",
                    "horo-url-handler.desktop",
                    "x-scheme-handler/horo",
                    "x-scheme-handler/matrix",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}
