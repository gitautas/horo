//! Keep an AppImage's launcher icon current.
//!
//! AppImage integrators (AppImageLauncher, Gear Lever, appimaged, CachyOS's
//! package installer) copy the icon out of the AppImage once, when it is
//! first installed, and write a `.desktop` entry pointing at that copy. horo
//! updates its AppImage in place, so nothing ever refreshes the copy and the
//! launcher keeps showing the icon of whichever version was installed first.
//!
//! On startup, for each user `.desktop` entry that launches this AppImage,
//! this overwrites the icon file that entry points at with the icon built
//! into this binary. It only replaces PNG files that already exist under the
//! user's home, never creates new ones, and leaves files that already match
//! alone.

use std::path::{Path, PathBuf};

/// The squircle icon, at the sizes the packages ship.
const ICONS: &[(u32, &[u8])] = &[
    (32, include_bytes!("../packaging/icons/32x32.png")),
    (128, include_bytes!("../packaging/icons/128x128.png")),
    (256, include_bytes!("../packaging/icons/128x128@2x.png")),
    (512, include_bytes!("../packaging/icons/icon.png")),
];

pub fn refresh() {
    let Some(appimage) = std::env::var_os("APPIMAGE").map(PathBuf::from) else { return };
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return };
    let data = std::env::var_os("XDG_DATA_HOME").map_or_else(|| home.join(".local/share"), PathBuf::from);
    refresh_in(&appimage, &home, &data);
}

fn refresh_in(appimage: &Path, home: &Path, data: &Path) {
    let Ok(entries) = std::fs::read_dir(data.join("applications")) else { return };
    let appimage = appimage.to_string_lossy();

    let mut changed = false;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let Some(icon) = launcher_icon(&text, &appimage) else { continue };
        for file in icon_files(&icon, data) {
            if file.starts_with(home) && replace(&file) {
                tracing::info!("refreshed the launcher icon at {}", file.display());
                changed = true;
            }
        }
    }
    if changed {
        // Icon themes cache by directory mtime; bump it so launchers reload.
        let hicolor = data.join("icons/hicolor");
        if hicolor.is_dir() {
            let _ = std::fs::File::open(&hicolor).and_then(|d| d.set_modified(std::time::SystemTime::now()));
        }
    }
}

/// The `Icon=` of a desktop entry whose `Exec=` launches `appimage`.
fn launcher_icon(desktop: &str, appimage: &str) -> Option<String> {
    let mut in_entry = false;
    let (mut exec, mut icon) = (None, None);
    for line in desktop.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some(v) = line.strip_prefix("Exec=") {
            exec = Some(v);
        } else if let Some(v) = line.strip_prefix("Icon=") {
            icon = Some(v.trim());
        }
    }
    let launches = exec?.split_whitespace().any(|word| word.trim_matches(|c| c == '"' || c == '\'') == appimage);
    let icon = icon.filter(|i| !i.is_empty())?;
    launches.then(|| icon.to_owned())
}

/// The PNG files an `Icon=` value resolves to: the file itself for a path, or
/// every size of a themed name already installed in the user's hicolor theme.
fn icon_files(icon: &str, data: &Path) -> Vec<PathBuf> {
    let path = Path::new(icon);
    if path.is_absolute() {
        return if path.extension().and_then(|e| e.to_str()) == Some("png") && path.is_file() { vec![path.to_owned()] } else { vec![] };
    }
    let Ok(sizes) = std::fs::read_dir(data.join("icons/hicolor")) else { return vec![] };
    sizes
        .flatten()
        .map(|size| size.path().join("apps").join(format!("{icon}.png")))
        .filter(|p| p.is_file())
        .collect()
}

/// Overwrite `file` with the built-in icon closest to its current size.
/// True if it changed.
fn replace(file: &Path) -> bool {
    let Ok(old) = std::fs::read(file) else { return false };
    let Some(width) = png_width(&old) else { return false };
    let new = pick(width);
    if old == new {
        return false;
    }
    let tmp = file.with_extension("png.horo-tmp");
    if std::fs::write(&tmp, new).and_then(|()| std::fs::rename(&tmp, file)).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// The smallest built-in icon at least `width` wide, or the largest.
fn pick(width: u32) -> &'static [u8] {
    ICONS.iter().find(|(size, _)| *size >= width).unwrap_or(&ICONS[ICONS.len() - 1]).1
}

fn png_width(bytes: &[u8]) -> Option<u32> {
    if bytes.get(..8)? != b"\x89PNG\r\n\x1a\n" || bytes.get(12..16)? != b"IHDR" {
        return None;
    }
    Some(u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const APPIMAGE: &str = "/home/me/Applications/horo_0.12.35_x86_64.AppImage";

    #[test]
    fn finds_the_icon_of_an_entry_that_launches_this_appimage() {
        let entry = format!("[Desktop Entry]\nType=Application\nExec={APPIMAGE}\nIcon=/home/me/.cache/horo.png\nName=horo\n");
        assert_eq!(launcher_icon(&entry, APPIMAGE).as_deref(), Some("/home/me/.cache/horo.png"));
        let quoted = format!("[Desktop Entry]\nExec=\"{APPIMAGE}\" %U\nIcon=appimagekit_abc-horo\n");
        assert_eq!(launcher_icon(&quoted, APPIMAGE).as_deref(), Some("appimagekit_abc-horo"));
    }

    #[test]
    fn ignores_other_apps_and_actions() {
        let other = "[Desktop Entry]\nExec=/usr/bin/firefox %u\nIcon=firefox\n";
        assert_eq!(launcher_icon(other, APPIMAGE), None);
        let prefix = format!("[Desktop Entry]\nExec={APPIMAGE}.old\nIcon=horo\n");
        assert_eq!(launcher_icon(&prefix, APPIMAGE), None);
        let action = format!("[Desktop Entry]\nExec=/usr/bin/true\nIcon=x\n[Desktop Action new]\nExec={APPIMAGE}\n");
        assert_eq!(launcher_icon(&action, APPIMAGE), None);
    }

    #[test]
    fn picks_the_built_in_icon_by_size() {
        for (size, bytes) in ICONS {
            assert_eq!(png_width(bytes), Some(*size));
        }
        assert_eq!(png_width(pick(16)), Some(32));
        assert_eq!(png_width(pick(128)), Some(128));
        assert_eq!(png_width(pick(200)), Some(256));
        assert_eq!(png_width(pick(1024)), Some(512));
        assert_eq!(png_width(b"not a png"), None);
    }

    #[test]
    fn replaces_stale_icons_of_this_appimages_entries_only() {
        let home = std::env::temp_dir().join(format!("horo-icon-test-{}", std::process::id()));
        let data = home.join(".local/share");
        let apps = data.join("applications");
        let themed = data.join("icons/hicolor/256x256/apps");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::create_dir_all(&themed).unwrap();
        let appimage = home.join("horo.AppImage");
        // A stale icon: 128px wide, but not the bytes this build ships.
        let mut stale = ICONS[1].1.to_vec();
        stale.extend_from_slice(b"old");
        let cached = home.join("cache/horo.png");
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, &stale).unwrap();
        std::fs::write(themed.join("appimagekit-horo.png"), &stale).unwrap();
        let other = home.join("cache/other.png");
        std::fs::write(&other, &stale).unwrap();
        let a = appimage.display();
        std::fs::write(apps.join("horo.desktop"), format!("[Desktop Entry]\nExec={a}\nIcon={}\n", cached.display())).unwrap();
        std::fs::write(apps.join("horo-ail.desktop"), format!("[Desktop Entry]\nExec=\"{a}\" %U\nIcon=appimagekit-horo\n")).unwrap();
        std::fs::write(apps.join("other.desktop"), format!("[Desktop Entry]\nExec=/usr/bin/other\nIcon={}\n", other.display())).unwrap();

        refresh_in(&appimage, &home, &data);
        let cached_now = std::fs::read(&cached).unwrap();
        let themed_now = std::fs::read(themed.join("appimagekit-horo.png")).unwrap();
        let other_now = std::fs::read(&other).unwrap();
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(cached_now, ICONS[1].1);
        assert_eq!(themed_now, ICONS[1].1, "picked by the file's own width");
        assert_eq!(other_now, stale);
    }
}
