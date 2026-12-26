#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
mod capture;
mod events;
mod input;
mod session;
mod settings;
mod wire;
use settings::Settings;
use slint::ComponentHandle;

slint::slint! { #[edition = "1.19"] export { App } from "src/app.slint"; }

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
                    activate: Box::new(|_| {
                        let _ = slint::quit_event_loop();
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
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    ui.set_system_ru(locale.starts_with("ru"));
    ui.set_language(prefs.language);
    ui.set_panel(prefs.panel);
    #[cfg(target_os = "linux")]
    let tray = {
        ui.set_linux(true);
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
    #[cfg(target_os = "linux")]
    ui.set_has_tray(tray.is_some());
    session::install(&ui);
    let weak = ui.as_weak();
    ui.on_save(move || {
        if let Some(app) = weak.upgrade() {
            let prefs = Settings {
                language: app.get_language(),
                panel: app.get_panel(),
            };
            app.set_failed(prefs.write(&path).is_err());
            #[cfg(target_os = "linux")]
            if let Some(t) = &tray {
                t.update(|t| t.ru = app.get_ru());
            }
        }
    });
    ui.on_exit_app(|| {
        let _ = slint::quit_event_loop();
    });
    if ui.get_has_tray() {
        if !std::env::args().any(|arg| arg == "--tray") {
            ui.show()?;
        }
        slint::run_event_loop_until_quit()?;
    } else {
        ui.run()?;
    }
    Ok(())
}

#[cfg(feature = "smoke")]
mod smoke;
