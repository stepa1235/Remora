#![cfg_attr(
    all(target_os = "windows", not(feature = "smoke")),
    windows_subsystem = "windows"
)]
mod audio;
mod capture;
mod connection;
mod direct;
mod directory;
mod events;
#[cfg(any(test, feature = "smoke"))]
mod fixture;
#[cfg(not(feature = "smoke"))]
mod input;
// Cargo features are additive. Keep the desktop dependency in the manifest
// while excluding the entire native input implementation from test clients.
#[cfg(feature = "smoke")]
use enigo as _;
mod invite;
#[cfg(all(target_os = "linux", not(feature = "smoke")))]
mod linux_capture;
mod media;
mod nvenc;
mod picture;
mod quic;
mod session;
mod settings;
#[cfg(not(feature = "smoke"))]
mod sound_device;
mod updates;
mod video;
#[cfg(all(target_os = "windows", not(feature = "smoke")))]
mod windows_capture;
#[cfg(target_os = "windows")]
mod windows_shell;
#[cfg(target_os = "windows")]
mod windows_startup;
mod wire;
use settings::Settings;
use slint::ComponentHandle;

slint::slint! { #[edition = "1.19"] export { App, ShareKind } from "src/app.slint"; }

#[cfg(target_os = "linux")]
mod tray {
    use super::*;
    use ksni::blocking::TrayMethods;
    pub struct Tray {
        ui: slint::Weak<App>,
        pub ru: bool,
    }

    impl ksni::Tray for Tray {
        fn id(&self) -> String {
            "remora".into()
        }
        fn title(&self) -> String {
            "Remora".into()
        }
        fn icon_name(&self) -> String {
            "remora".into()
        }
        fn activate(&mut self, _: i32, _: i32) {
            let _ = self.ui.upgrade_in_event_loop(|ui| {
                let _ = ui.show();
            });
        }
        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            use ksni::menu::StandardItem;
            vec![
                StandardItem {
                    label: if self.ru {
                        "Открыть Remora"
                    } else {
                        "Open Remora"
                    }
                    .into(),
                    activate: Box::new(|tray: &mut Self| tray.activate(0, 0)),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: if self.ru { "Выйти" } else { "Quit" }.into(),
                    activate: Box::new(|tray: &mut Self| {
                        let _ = tray.ui.upgrade_in_event_loop(|ui| ui.invoke_exit_app());
                    }),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }

    pub fn spawn(ui: &App) -> Option<ksni::blocking::Handle<Tray>> {
        Tray {
            ui: ui.as_weak(),
            ru: ui.get_ru(),
        }
        .spawn()
        .map_err(|e| eprintln!("Tray: {e}"))
        .ok()
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A hidden Hyprland workspace may suspend GPU swaps and stall the UI loop.
    if std::env::var_os("SLINT_BACKEND").is_none()
        && (cfg!(feature = "smoke")
            || std::env::var("XDG_CURRENT_DESKTOP")
                .unwrap_or_default()
                .contains("Hyprland"))
    {
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("software".into())
            .select()?;
    }
    #[cfg(feature = "smoke")]
    if std::env::args().any(|arg| arg == "--smoke") {
        return smoke::run();
    }
    let dir = dirs::config_dir().ok_or("No config directory")?;
    let path = dir.join("remora/preferences.json");
    let prefs = Settings::read(&path);
    let ui = App::new()?;
    #[cfg(target_os = "linux")]
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    #[cfg(target_os = "linux")]
    ui.set_system_ru(locale.starts_with("ru"));
    #[cfg(target_os = "windows")]
    ui.set_system_ru(windows_shell::system_ru());
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.set_auto_check(!prefs.disable_update_checks);
    if !cfg!(feature = "smoke") {
        updates::install(&ui);
    }
    ui.set_profile(prefs.profile);
    ui.set_hardware(!prefs.software_only);
    ui.set_language(prefs.language);
    let weak = ui.as_weak();
    ui.on_refresh(move || {
        if let Some(app) = weak.upgrade() {
            let mut addrs: Vec<_> = if_addrs::get_if_addrs()
                .unwrap_or_default()
                .into_iter()
                .filter(|a| !a.is_loopback())
                .map(|a| a.ip())
                .filter(|ip| {
                    !ip.is_unspecified()
                        && !ip.is_multicast()
                        && !matches!(ip,std::net::IpAddr::V6(v6) if v6.is_unicast_link_local())
                })
                .collect();
            addrs.sort_unstable();
            addrs.dedup();
            let strings: Vec<slint::SharedString> =
                addrs.into_iter().map(|ip| ip.to_string().into()).collect();
            app.set_addresses(std::rc::Rc::new(slint::VecModel::from(strings)).into());
        }
    });
    ui.set_panel(prefs.panel);
    #[cfg(target_os = "linux")]
    let tray = {
        let file = dir.join("autostart/remora.desktop");
        ui.set_startup(file.is_file());
        let weak = ui.as_weak();
        ui.on_toggle_startup(move |enabled| {
            if let Some(app) = weak.upgrade() {
                app.set_failed(settings::startup(&file, enabled).is_err());
                app.set_startup(file.is_file());
            }
        });
        tray::spawn(&ui)
    };
    #[cfg(target_os = "windows")]
    let tray = {
        ui.set_startup(windows_startup::update(None).unwrap_or(false));
        let weak = ui.as_weak();
        ui.on_toggle_startup(move |enabled| {
            if let Some(app) = weak.upgrade() {
                let result = windows_startup::update(Some(enabled));
                app.set_failed(result.is_err());
                app.set_startup(result.unwrap_or(!enabled));
            }
        });
        windows_shell::spawn(&ui)
    };
    ui.set_has_tray(tray.is_some());
    session::install(&ui);
    let weak = ui.as_weak();
    ui.on_save(move || {
        if let Some(app) = weak.upgrade() {
            let prefs = Settings {
                language: app.get_language(),
                panel: app.get_panel(),
                software_only: !app.get_hardware(),
                disable_update_checks: !app.get_auto_check(),
                profile: app.get_profile(),
            };
            app.set_failed(prefs.write(&path).is_err());
            #[cfg(target_os = "windows")]
            if let Some(t) = &tray {
                t.set_ru(app.get_ru());
            }
            #[cfg(target_os = "linux")]
            if let Some(t) = &tray {
                t.update(|t| t.ru = app.get_ru());
            }
        }
    });
    if ui.get_has_tray() {
        if !std::env::args().any(|arg| arg == "--tray") {
            ui.show()?;
        }
        slint::run_event_loop_until_quit()?;
    } else {
        ui.run()?;
    }
    #[cfg(not(feature = "smoke"))]
    directory::finish_revocations();
    Ok(())
}

#[cfg(feature = "smoke")]
mod smoke;
