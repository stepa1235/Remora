//! Metadata only. A release can provide a version number, never a URL to open
//! or a command to execute. The only external link is a user-initiated action.
use crate::App;
use semver::Version;
use serde::{Deserialize, Serialize};
use slint::ComponentHandle;
use std::{
    fs, io,
    path::Path,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const RELEASES: &str = "https://github.com/stepa1235/Remora/releases";
const FEED: &str = "https://api.github.com/repos/stepa1235/Remora/releases?per_page=30";
const DAY: u64 = 24 * 60 * 60;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    prerelease: bool,
    draft: bool,
}

fn stable(tag: &str) -> Option<Version> {
    let version = Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()?;
    (version.pre.is_empty() && version.build.is_empty()).then_some(version)
}

fn latest(bytes: &[u8]) -> io::Result<Option<Version>> {
    Ok(serde_json::from_slice::<Vec<Release>>(bytes)?
        .into_iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| stable(&r.tag_name))
        .max())
}

fn fetch() -> io::Result<Option<Version>> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .user_agent("Remora-Update-Check")
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into();
    let mut response = agent
        .get(FEED)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(io::Error::other)?;
    if response.status() != 200 {
        return Err(io::Error::other("unexpected update check response"));
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_vec()
        .map_err(io::Error::other)?;
    latest(&bytes)
}

#[derive(Serialize, Deserialize)]
struct Cache {
    checked: u64,
    latest: Option<String>,
}

fn cached(path: &Path, now: u64) -> Option<Option<Version>> {
    let saved: Cache = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    if now.checked_sub(saved.checked)? >= DAY {
        return None;
    }
    match saved.latest {
        Some(tag) => stable(&tag).map(Some),
        None => Some(None),
    }
}

fn check(
    file: Option<&Path>,
    now: u64,
    manual: bool,
    request: impl FnOnce() -> io::Result<Option<Version>>,
) -> io::Result<Option<Version>> {
    if !manual && let Some(result) = file.and_then(|path| cached(path, now)) {
        return Ok(result);
    }
    let version = request()?;
    if let Some(path) = file
        && let Some(dir) = path.parent()
    {
        let value = Cache {
            checked: now,
            latest: version.as_ref().map(ToString::to_string),
        };
        // A read-only profile should not turn a successful check into an error.
        if let Ok(bytes) = serde_json::to_vec(&value) {
            let _ = fs::create_dir_all(dir).and_then(|_| fs::write(path, bytes));
        }
    }
    Ok(version)
}

fn check_in_background(ui: &App, manual: bool) {
    if ui.get_checking() || (!manual && !ui.get_auto_check()) {
        return;
    }
    ui.set_checking(true);
    let weak = ui.as_weak();
    thread::spawn(move || {
        let file = dirs::cache_dir().map(|d| d.join("remora/releases.json"));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let result = check(file.as_deref(), now, manual, fetch);
        let current = Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
        let _ = weak.upgrade_in_event_loop(move |app| {
            app.set_checking(false);
            app.set_check_failed(result.is_err());
            if let Ok(found) = result {
                app.set_checked(true);
                app.set_no_releases(found.is_none());
                let new = found.filter(|v| v > &current);
                app.set_available_version(new.map(|v| v.to_string()).unwrap_or_default().into());
            }
        });
    });
}

pub fn install(ui: &App) {
    let weak = ui.as_weak();
    ui.on_check_updates(move |manual| {
        if let Some(app) = weak.upgrade() {
            check_in_background(&app, manual);
        }
    });
    let weak = ui.as_weak();
    ui.on_open_releases(move || {
        let ui = weak.clone();
        thread::spawn(move || {
            let failed = webbrowser::open(RELEASES).is_err();
            let _ = ui.upgrade_in_event_loop(move |app| app.set_open_failed(failed));
        });
    });
    ui.invoke_check_updates(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_published_stable_versions_are_candidates() {
        let body = br#"[
            {"tag_name":"v0.9.0","draft":false,"prerelease":false},
            {"tag_name":"0.10.0","draft":false,"prerelease":false},
            {"tag_name":"v2.0.0-beta.3","draft":false,"prerelease":false},
            {"tag_name":"v3.0.0","draft":true,"prerelease":false},
            {"tag_name":"v4.0.0","draft":false,"prerelease":true},
            {"tag_name":"https://example.invalid","draft":false,"prerelease":false}
        ]"#;
        assert_eq!(latest(body).unwrap(), Some(Version::new(0, 10, 0)));
        assert_eq!(latest(b"[]").unwrap(), None);
        assert!(latest(b"{}").is_err());
        assert!(latest(b"[{}]").is_err());
    }

    #[test]
    fn successful_results_are_cached_and_manual_checks_bypass_cache() {
        let file = std::env::temp_dir().join(format!("remora-feed-{}.json", std::process::id()));
        let path = Some(file.as_path());
        let no_network = || panic!("cache miss");
        let version = Some(Version::new(1, 0, 0));
        assert_eq!(
            check(path, 1, true, || Ok(version.clone())).unwrap(),
            version
        );
        assert_eq!(check(path, DAY, false, no_network).unwrap(), version);
        assert!(check(path, 2, true, || Err(io::ErrorKind::TimedOut.into())).is_err());
        assert_eq!(check(path, 3, false, no_network).unwrap(), version);
        assert_eq!(cached(&file, 0), None);
        assert_eq!(cached(&file, DAY + 1), None);
        check(path, DAY + 1, false, || Ok(None)).unwrap();
        assert_eq!(check(path, DAY + 2, false, no_network).unwrap(), None);
        fs::remove_file(file).unwrap();
    }

    #[test]
    #[ignore = "contacts the public GitHub Releases API"]
    fn official_release_feed() {
        println!("Latest stable release: {:?}", fetch().unwrap());
    }
}
