use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

#[derive(Default, Serialize, Deserialize, PartialEq, Debug)]
#[serde(default)]
pub struct Settings {
    pub language: i32,
    pub panel: i32,
    pub profile: i32,
    pub software_only: bool,
    pub disable_update_checks: bool,
}

impl Settings {
    pub fn read(path: &Path) -> Self {
        let mut prefs: Self = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        if !(0..=2).contains(&prefs.language) {
            prefs.language = 0;
        }
        if !(0..=2).contains(&prefs.panel) {
            prefs.panel = 0;
        }
        if !(0..=3).contains(&prefs.profile) {
            prefs.profile = 0;
        }
        prefs
    }
    pub fn write(&self, path: &Path) -> io::Result<()> {
        fs::create_dir_all(path.parent().unwrap())?;
        let temp = path.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&temp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(temp, path)
    }
}

#[cfg(target_os = "linux")]
fn desktop_exec(exe: &Path) -> io::Result<String> {
    let path = exe
        .to_str()
        .filter(|s| exe.is_absolute() && !s.chars().any(char::is_control))
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut escaped = String::new();
    for ch in path.chars() {
        // The Desktop Entry string is unescaped once before Exec quoting
        // is parsed. Percent signs introduce field codes and must be doubled.
        match ch {
            '%' => escaped.push('%'),
            '\\' => {
                escaped.push_str(r"\\\\");
                continue;
            }
            '"' | '$' | '`' => escaped.push_str(r"\\"),
            _ => {}
        }
        escaped.push(ch);
    }
    Ok(format!("\"{escaped}\" --tray"))
}

#[cfg(target_os = "linux")]
fn startup_exe() -> io::Result<std::path::PathBuf> {
    use std::{env, path::PathBuf};
    let exe = env::current_exe()?;
    // The AppImage's mount point is temporary. Only honor these variables
    // when the running binary really is the payload inside that mount.
    if let Some(dir) = env::var_os("APPDIR").map(PathBuf::from)
        && dir.is_absolute()
        && dir.join("usr/bin/remora") == exe
    {
        return env::var_os("APPIMAGE")
            .map(PathBuf::from)
            .filter(|file| file.is_absolute() && file.is_file())
            .ok_or_else(|| io::ErrorKind::NotFound.into());
    }
    Ok(exe)
}

#[cfg(target_os = "linux")]
pub fn startup(path: &Path, enabled: bool) -> io::Result<()> {
    if !enabled {
        return match fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        };
    }
    let exec = desktop_exec(&startup_exe()?)?;
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(
        path,
        format!(
            "[Desktop Entry]\nType=Application\nName=Remora\nExec={exec}\nIcon=remora\nTerminal=false\n"
        ),
    )
}

#[cfg(target_os = "linux")]
#[test]
fn desktop_command_quotes_paths_and_disallows_extra_lines() {
    assert_eq!(
        desktop_exec(Path::new("/tmp/Remora 100%.AppImage")).unwrap(),
        "\"/tmp/Remora 100%%.AppImage\" --tray"
    );
    assert!(desktop_exec(Path::new("not-absolute")).is_err());
    assert!(desktop_exec(Path::new("/tmp/Remora\nOther=1")).is_err());
}

#[test]
fn preference_roundtrip() {
    let path = std::env::temp_dir().join(format!("remora-test-{}.json", std::process::id()));
    let prefs = Settings {
        language: 1,
        panel: 2,
        profile: 3,
        software_only: true,
        disable_update_checks: true,
    };
    prefs.write(&path).unwrap();
    assert_eq!(Settings::read(&path), prefs);
    fs::write(&path, br#"{"language":99,"panel":-1}"#).unwrap();
    assert_eq!(Settings::read(&path), Settings::default());
    fs::remove_file(path).unwrap();
}
