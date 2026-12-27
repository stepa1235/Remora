use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

#[derive(Default, Serialize, Deserialize, PartialEq, Debug)]
#[serde(default)]
pub struct Settings {
    pub language: i32,
    pub panel: i32,
    pub profile: i32,
    pub software_only: bool,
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
pub fn startup(path: &Path, enabled: bool) -> io::Result<()> {
    if !enabled {
        return match fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        };
    }
    let exe = std::env::current_exe()?;
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(
        path,
        format!(
            "[Desktop Entry]\nType=Application\nName=Remora\nExec=\"{}\" --tray\nIcon=remora\nTerminal=false\n",
            exe.display()
        ),
    )
}

#[test]
fn preference_roundtrip() {
    let path = std::env::temp_dir().join(format!("remora-test-{}.json", std::process::id()));
    let prefs = Settings {
        language: 1,
        panel: 2,
        profile: 3,
        software_only: true,
    };
    prefs.write(&path).unwrap();
    assert_eq!(Settings::read(&path), prefs);
    fs::write(&path, br#"{"language":99,"panel":-1}"#).unwrap();
    assert_eq!(Settings::read(&path), Settings::default());
    fs::remove_file(path).unwrap();
}
