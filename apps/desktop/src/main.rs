//! horo on the desktop.

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,horo_ui=info,horo_core=info,horo_rtc=info".into()),
        )
        .init();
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
    std::thread::spawn(register_url_schemes);

    let backend = horo_ui::Backend::new(horo_ui::Backend::default_data_dir()).expect("a tokio runtime");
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
