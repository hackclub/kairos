//! Kairos in the Start menu and in Linux app menus. On macOS the app itself is what Spotlight and Launchpad find.

use std::path::Path;

use anyhow::Result;
use kairos_core::update;

use crate::install;

/// Matches what is in the menu to whether the app is there. kairosd runs this (`kairos menu-entry`) when it adds the app.
pub fn sync() -> Result<()> {
    let dir = install::install_dir()?;
    let app = update::current_target().map(|t| dir.join(update::app_binary(t)));
    match app.filter(|a| a.is_file()) {
        Some(app) => os::add(&app),
        None => os::remove(),
    }
}

pub fn remove() -> Result<()> {
    os::remove()
}

#[cfg(target_os = "linux")]
mod os {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};

    const ICON: &[u8] = include_bytes!("../../../packaging/icons/kairos.png");

    /// The entry and its icon. The window's app id is `kairos` too, which is how desktops put this icon on it.
    fn files() -> Result<[PathBuf; 2]> {
        let data = dirs::data_dir().context("cannot find your data folder")?;
        Ok([data.join("applications/kairos.desktop"), data.join("icons/hicolor/256x256/apps/kairos.png")])
    }

    pub fn add(app: &Path) -> Result<()> {
        let [entry, icon] = files()?;
        for (path, bytes) in [(&icon, ICON), (&entry, super::entry(app, &icon).as_bytes())] {
            if fs::read(path).is_ok_and(|b| b == bytes) {
                continue;
            }
            fs::create_dir_all(path.parent().context("bad data folder")?)?;
            fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))?;
        }
        Ok(())
    }

    pub fn remove() -> Result<()> {
        for path in files()? {
            match fs::remove_file(&path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e).with_context(|| format!("removing {}", path.display())),
                _ => {}
            }
        }
        Ok(())
    }
}

/// `TryExec` hides it while the app is gone. The icon is a full path, so an outdated icon cache can't miss it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn entry(app: &Path, icon: &Path) -> String {
    let plain = |p: &Path| p.display().to_string().replace('\\', "\\\\");
    format!(
        "[Desktop Entry]\nType=Application\nName=Kairos\nComment=Kairos focus time tracker\nExec={}\nTryExec={}\nIcon={}\n\
         Terminal=false\nCategories=Utility;\nStartupWMClass=kairos\n",
        install::desktop_exec(app),
        plain(app),
        plain(icon)
    )
}

#[cfg(windows)]
mod os {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};
    use windows::core::{Interface, HSTRING};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{FOLDERID_Programs, IShellLinkW, SHGetKnownFolderPath, ShellLink, KF_FLAG_DEFAULT};

    fn link() -> Result<PathBuf> {
        let folder = unsafe {
            let p = SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None).context("cannot find your Start menu")?;
            let s = p.to_string();
            CoTaskMemFree(Some(p.0.cast()));
            s?
        };
        Ok(PathBuf::from(folder).join("Kairos.lnk"))
    }

    pub fn add(app: &Path) -> Result<()> {
        let to = link()?;
        fs::create_dir_all(to.parent().context("bad Start menu folder")?)?;
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&HSTRING::from(app))?;
            link.cast::<IPersistFile>()?.Save(&HSTRING::from(to.as_path()), true).context("writing the Start menu entry")?;
        }
        Ok(())
    }

    pub fn remove() -> Result<()> {
        match fs::remove_file(link()?) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e).context("removing the Start menu entry"),
            _ => Ok(()),
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod os {
    use std::path::Path;

    use anyhow::Result;

    pub fn add(_: &Path) -> Result<()> {
        Ok(())
    }

    pub fn remove() -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn the_entry_starts_the_app_from_any_folder() {
        let text = super::entry(Path::new("/home/a b/50% $x/kairos-app"), Path::new("/home/a b/kairos.png"));
        assert!(text.contains("\nExec=\"/home/a b/50%% \\\\$x/kairos-app\"\n"), "{text}");
        assert!(text.contains("\nTryExec=/home/a b/50% $x/kairos-app\n"), "{text}");
        assert!(text.contains("\nIcon=/home/a b/kairos.png\n"), "{text}");
    }
}
