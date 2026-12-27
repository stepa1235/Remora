//! A hidden top-level window on its own message pump receives Explorer's
//! TaskbarCreated broadcast. A message-only window would miss that broadcast.
use crate::App;
use slint::ComponentHandle;
use std::{
    cell::OnceCell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        Globalization::GetUserDefaultUILanguage,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
                Shell_NotifyIconW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

const CLASS: PCWSTR = w!("Remora.TrayWindow");
const CALLBACK: u32 = WM_APP + 1;
const SHUTDOWN: u32 = WM_APP + 2;
const RETRY: usize = 1;

pub fn system_ru() -> bool {
    // Primary LANGID is the low ten bits. LANG_RUSSIAN = 0x19.
    unsafe { GetUserDefaultUILanguage() & 0x03ff == 0x19 }
}

pub struct Tray {
    hwnd: HWND,
    ru: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Tray {
    pub fn set_ru(&self, ru: bool) {
        self.ru.store(ru, Ordering::Relaxed);
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            // Dismiss a menu even if its nested message loop is still active.
            let _ = PostMessageW(Some(self.hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(Some(self.hwnd), SHUTDOWN, WPARAM(0), LPARAM(0));
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct State {
    ui: slint::Weak<App>,
    ru: Arc<AtomicBool>,
    icon: NOTIFYICONDATAW,
    taskbar_created: u32,
}

thread_local! {
    static STATE: OnceCell<State> = const { OnceCell::new() };
}

impl State {
    fn show(&self) {
        let _ = self.ui.upgrade_in_event_loop(|ui| {
            let _ = ui.show();
        });
    }

    fn menu(&self) {
        let hwnd = self.icon.hWnd;
        let (open, quit) = if self.ru.load(Ordering::Relaxed) {
            (w!("Открыть Remora"), w!("Выйти"))
        } else {
            (w!("Open Remora"), w!("Quit"))
        };
        let mut point = POINT::default();
        unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            let mut action = 0;
            if AppendMenuW(menu, MF_STRING, 1, open).is_ok()
                && AppendMenuW(menu, MF_STRING, 2, quit).is_ok()
                && GetCursorPos(&mut point).is_ok()
            {
                let _ = SetForegroundWindow(hwnd);
                action = TrackPopupMenu(
                    menu,
                    TPM_RETURNCMD | TPM_RIGHTBUTTON,
                    point.x,
                    point.y,
                    None,
                    hwnd,
                    None,
                )
                .0;
                let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            }
            let _ = DestroyMenu(menu);
            match action {
                1 => self.show(),
                2 => {
                    let _ = self.ui.upgrade_in_event_loop(|ui| ui.invoke_exit_app());
                }
                _ => {}
            }
        }
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    STATE.with(|slot| unsafe {
        if let Some(state) = slot.get() {
            if msg == state.taskbar_created || (msg == WM_TIMER && wp.0 == RETRY) {
                if Shell_NotifyIconW(NIM_ADD, &state.icon).as_bool() {
                    let _ = KillTimer(Some(hwnd), RETRY);
                } else {
                    // Explorer can announce its return before the tray is ready.
                    let _ = SetTimer(Some(hwnd), RETRY, 1500, None);
                }
                return LRESULT(0);
            }
            match msg {
                CALLBACK if wp.0 == state.icon.uID as usize => {
                    match lp.0 as u32 {
                        WM_LBUTTONUP => state.show(),
                        WM_RBUTTONUP => state.menu(),
                        _ => {}
                    }
                    return LRESULT(0);
                }
                SHUTDOWN => {
                    let _ = EndMenu();
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                WM_DESTROY => {
                    let _ = Shell_NotifyIconW(NIM_DELETE, &state.icon);
                    PostQuitMessage(0);
                    return LRESULT(0);
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    })
}

pub fn spawn(ui: &App) -> Option<Tray> {
    let ru = Arc::new(AtomicBool::new(ui.get_ru()));
    let language = ru.clone();
    let weak = ui.as_weak();
    let (ready, rx) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("Remora tray".into())
        .spawn(move || {
            unsafe {
                let Ok(module) = GetModuleHandleW(None) else {
                    return;
                };
                let instance = HINSTANCE(module.0);
                let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
                if taskbar_created == 0 {
                    return;
                }
                // LoadIconW returns shared handles; do not call DestroyIcon on them.
                let Ok(icon) = LoadIconW(Some(instance), PCWSTR(std::ptr::without_provenance(1)))
                    .or_else(|_| LoadIconW(None, IDI_APPLICATION))
                else {
                    return;
                };
                let class = WNDCLASSW {
                    lpfnWndProc: Some(window_proc),
                    hInstance: instance,
                    lpszClassName: CLASS,
                    ..Default::default()
                };
                if RegisterClassW(&class) == 0 {
                    return;
                }
                if let Ok(hwnd) = CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    CLASS,
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(instance),
                    None,
                ) {
                    let mut tip = [0u16; 128];
                    for (dest, unit) in tip.iter_mut().zip("Remora".encode_utf16()) {
                        *dest = unit;
                    }
                    let data = NOTIFYICONDATAW {
                        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                        hWnd: hwnd,
                        uID: 1,
                        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                        uCallbackMessage: CALLBACK,
                        hIcon: icon,
                        szTip: tip,
                        ..Default::default()
                    };
                    STATE.with(|s| {
                        let _ = s.set(State {
                            ui: weak,
                            ru: language,
                            icon: data,
                            taskbar_created,
                        });
                    });
                    if Shell_NotifyIconW(NIM_ADD, &data).as_bool()
                        && ready.send(hwnd.0 as usize).is_ok()
                    {
                        let mut msg = MSG::default();
                        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                    if IsWindow(Some(hwnd)).as_bool() {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                let _ = UnregisterClassW(CLASS, Some(instance));
            }
        })
        .ok()?;
    // Do not hide the main window on close unless Explorer accepted the icon.
    let hwnd = HWND(rx.recv().ok()? as *mut _);
    Some(Tray {
        hwnd,
        ru,
        worker: Some(worker),
    })
}
