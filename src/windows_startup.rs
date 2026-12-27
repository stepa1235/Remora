//! Optional, current-user Startup folder entry. A login launch only opens
//! the tray. Remora never listens for connections on startup.
use std::{
    ffi::OsString,
    fs, io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READ,
        },
        UI::Shell::{
            FOLDERID_Startup, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellLink,
        },
    },
    core::{Interface, PCWSTR, w},
};

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn startup_path() -> io::Result<PathBuf> {
    // SAFETY: the shell returns a nul-terminated COM allocation, which
    // we copy before releasing it with the matching allocator.
    unsafe {
        let folder = SHGetKnownFolderPath(&FOLDERID_Startup, KF_FLAG_DEFAULT, None)
            .map_err(io::Error::other)?;
        let path = PathBuf::from(OsString::from_wide(folder.as_wide()));
        CoTaskMemFree(Some(folder.0.cast()));
        Ok(path.join("Remora.lnk"))
    }
}

fn wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

fn link(path: &Path, change: Option<bool>) -> io::Result<bool> {
    let exists = path.try_exists()?;
    if !exists && change != Some(true) {
        return Ok(false);
    }
    let file = wide(path);
    // SAFETY: interfaces and nul-terminated arguments remain on this
    // thread and are released before CoUninitialize.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(io::Error::other)?;
        let _apartment = Apartment;
        let shortcut: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(io::Error::other)?;
        let storage: IPersistFile = shortcut.cast().map_err(io::Error::other)?;
        if exists {
            // Leave an unrelated shortcut with the same name untouched.
            storage
                .Load(PCWSTR(file.as_ptr()), STGM_READ)
                .map_err(io::Error::other)?;
            let mut description = [0u16; 128];
            let mut arguments = [0u16; 128];
            shortcut
                .GetDescription(&mut description)
                .map_err(io::Error::other)?;
            shortcut
                .GetArguments(&mut arguments)
                .map_err(io::Error::other)?;
            if !description.starts_with(&wide("Remora - launch at login"))
                || !arguments.starts_with(&wide("--tray"))
            {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            if change == Some(false) {
                drop(storage);
                drop(shortcut);
                fs::remove_file(path)?;
                return Ok(false);
            }
            return Ok(true);
        }
        let exe = wide(std::env::current_exe()?);
        shortcut
            .SetPath(PCWSTR(exe.as_ptr()))
            .map_err(io::Error::other)?;
        shortcut
            .SetDescription(w!("Remora - launch at login"))
            .map_err(io::Error::other)?;
        shortcut
            .SetArguments(w!("--tray"))
            .map_err(io::Error::other)?;
        storage
            .Save(PCWSTR(file.as_ptr()), true)
            .map_err(io::Error::other)?;
        Ok(true)
    }
}

pub fn update(change: Option<bool>) -> io::Result<bool> {
    // Keep the thread's COM apartment independent of the window backend.
    std::thread::Builder::new()
        .name("remora-startup".into())
        .spawn(move || link(&startup_path()?, change))?
        .join()
        .map_err(|_| io::Error::other("startup preferences unavailable"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn change_shortcut_in_temporary_folder_only() {
        let path =
            std::env::temp_dir().join(format!("remora-startup-test-{}.lnk", std::process::id()));
        assert!(!path.try_exists().unwrap());
        assert!(!link(&path, None).unwrap());
        assert!(link(&path, Some(true)).unwrap());
        assert!(link(&path, None).unwrap());
        assert!(!link(&path, Some(false)).unwrap());
        assert!(!path.try_exists().unwrap());
        fs::write(&path, b"unrelated file").unwrap();
        assert!(link(&path, Some(false)).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"unrelated file");
        fs::remove_file(path).unwrap();
    }
}
