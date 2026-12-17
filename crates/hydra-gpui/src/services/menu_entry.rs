//! Linux: Hydrant's entry in the app menu. Nothing installs an AppImage, and
//! without an entry the desktop shows a blank icon for its windows and can't
//! open its links. Rewritten on every start, as an update can rename the file.

use std::path::Path;

use super::taskbar_identity::APP_ID;

static ICON: &[u8] = include_bytes!("../../resources/hydrant.png");

pub fn install() {
    let (Some(appimage), Some(app_dir)) =
        (std::env::var_os("APPIMAGE"), std::env::var_os("APPDIR"))
    else {
        return;
    };
    // a program started from another AppImage inherits its variables
    let ours = std::fs::canonicalize(app_dir)
        .is_ok_and(|dir| std::env::current_exe().is_ok_and(|exe| exe.starts_with(dir)));
    if !ours || hydra_core::test_mode::block("app menu entry") {
        return;
    }
    let Some(data) = dirs::data_dir() else {
        return;
    };
    let icon = data.join(format!("icons/hicolor/256x256/apps/{APP_ID}.png"));
    let entry = data.join(format!("applications/{APP_ID}.desktop"));
    for result in [
        write(&icon, ICON),
        write(&entry, contents(&appimage.to_string_lossy()).as_bytes()),
    ] {
        if let Err(error) = result {
            log::warn!("Couldn't add Hydrant to the app menu: {error}");
        }
    }
}

fn write(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if std::fs::read(path).is_ok_and(|old| old == contents) {
        return Ok(());
    }
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::write(path, contents)
}

/// `TryExec` hides the entry once the AppImage is gone.
fn contents(appimage: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName={}\nComment=Game launcher\nExec={} %U\nTryExec={}\nIcon={APP_ID}\nStartupWMClass={APP_ID}\nTerminal=false\nMimeType=x-scheme-handler/{};\nCategories=Game;\n",
        hydrant::NAME,
        super::autolaunch::exec_program(appimage),
        appimage.replace('\\', "\\\\"),
        super::deeplink::PROTOCOL,
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn quotes_a_path_with_spaces() {
        let entry = super::contents("/home/a b/Hydrant.AppImage");
        assert!(entry.contains("\nExec=\"/home/a b/Hydrant.AppImage\" %U\n"));
        assert!(entry.contains("\nTryExec=/home/a b/Hydrant.AppImage\n"));
    }
}
