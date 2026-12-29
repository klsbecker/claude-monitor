//! The UI thread: window classes, the message loop and the strip drawn inside the taskbar.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::MK_CONTROL;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, HICON,
    IDC_ARROW, IsWindow, LoadCursorW, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SetTimer,
    TranslateMessage, WM_APP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW,
    WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::poll::{self, Shared};
use crate::popup::{self, POPUP_CLASS};
use crate::settings::Settings;
use crate::strip::{Drag, Strip};
use crate::time::now_unix;
use crate::util::log;
use crate::{legacy, menu, strip, tray, update};

pub const WM_APP_DATA: u32 = WM_APP + 1;
pub const WM_APP_QUIT: u32 = WM_APP + 2;
pub const WM_APP_LOGIN: u32 = WM_APP + 3;
pub const WM_APP_TRAY: u32 = WM_APP + 4;
const WM_MOUSELEAVE: u32 = 0x02A3;

pub const STRIP_CLASS: PCWSTR = w!("ClaudeMonitor.Strip");
pub const CARD_CLASS: PCWSTR = w!("ClaudeMonitor.Card");
const MAIN_CLASS: PCWSTR = w!("ClaudeMonitor.Main");
const MUTEX_NAME: PCWSTR = w!("Local\\ClaudeMonitor");

const TICK_TIMER: usize = 1;
pub const CARD_TIMER: usize = 2;
pub const NOTIFY_TIMER: usize = 3;

/// The "TaskbarCreated" message Explorer broadcasts when it restarts.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

pub struct App {
    pub hinst: HINSTANCE,
    pub main: HWND,
    pub taskbar: HWND,
    pub strips: Vec<Strip>,
    pub drag: Option<Drag>,
    /// The strip last hovered, which the card hangs from.
    pub hovered: HWND,
    pub card: HWND,
    pub card_shown: bool,
    pub card_pos: POINT,
    /// The cursor over the card, in card coordinates.
    pub card_mouse: Option<(i32, i32)>,
    pub card_left_at: Option<Instant>,
    /// Extra distance from the notification area given with `--offset`, in px at 96 DPI.
    pub offset: i32,
    pub shared: Arc<Mutex<Shared>>,
    pub wake: Sender<()>,
    pub settings: Settings,
    /// Alerts already shown, as "<kind>:<limit key>@<reset>", so each fires once per window.
    pub alerted: HashSet<String>,
    pub started: i64,
    pub notify_icon: Option<HICON>,
    /// Notification-area icons shown in icon mode: id, what is drawn (to skip redraws), icon.
    pub tray: Vec<(u32, tray::IconKey, HICON)>,
    pub tray_hover: Option<u32>,
    /// Between NIN_POPUPOPEN and NIN_POPUPCLOSE: the cursor rests on one of our icons.
    pub tray_hovering: bool,
    pub tray_point: POINT,
    /// Icons whose Windows 11 "show in the taskbar" entry was already handled.
    pub promoted: HashSet<u32>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `f` on the app state, unless it is already borrowed (a modal loop re-entering the window procedure).
pub fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|c| c.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

/// Changes the settings, saves them and redraws.
pub fn change_settings(f: impl FnOnce(&mut Settings)) {
    with_app(|a| {
        f(&mut a.settings);
        a.settings.save();
        a.settings.apply();
        a.invalidate_strips();
        a.tick();
    });
}

impl App {
    pub fn dpi(&self) -> u32 {
        match unsafe { GetDpiForWindow(self.taskbar) } {
            0 => 96,
            d => d,
        }
    }

    /// Brings everything up to date: notifications, the notification-area icon, the strip and the card.
    pub fn tick(&mut self) {
        self.check_alerts();
        self.sync_tray();
        if self.ensure_strips() {
            if self.settings.tray_icon {
                self.hide_strips();
            } else {
                self.render_strips();
                self.place_strips();
            }
            if self.card_shown {
                self.show_card();
            }
        }
    }

    /// Takes the notification-area icons and the strip away before quitting.
    fn shut_down(&mut self) {
        self.end_notify();
        self.remove_tray();
        self.destroy_strips();
    }
}

pub fn quit() {
    with_app(App::shut_down);
    unsafe { PostQuitMessage(0) };
}

enum Action {
    Handled,
    Menu,
    Default,
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_APP_QUIT {
        with_app(App::shut_down);
        unsafe {
            let _ = DestroyWindow(hwnd);
            PostQuitMessage(0);
        }
        return LRESULT(0);
    }
    if msg == WM_APP_LOGIN {
        crate::login::offer(hwnd);
        return LRESULT(0);
    }
    // try_borrow: a dialog's modal loop re-enters here; a tick skipped meanwhile is harmless.
    let action = APP.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return Action::Default;
        };
        let Some(app) = guard.as_mut() else {
            return Action::Default;
        };
        if hwnd == app.main {
            return match msg {
                WM_TIMER if wp.0 == CARD_TIMER => {
                    app.card_tick();
                    Action::Handled
                }
                WM_TIMER if wp.0 == NOTIFY_TIMER => {
                    app.end_notify();
                    Action::Handled
                }
                WM_TIMER | WM_APP_DATA => {
                    app.tick();
                    Action::Handled
                }
                WM_APP_TRAY => {
                    if app.tray_event(lp) {
                        Action::Menu
                    } else {
                        Action::Handled
                    }
                }
                m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
                    // Explorer restarted: its notification area forgot our icons.
                    for (_, _, icon) in std::mem::take(&mut app.tray) {
                        unsafe {
                            let _ = DestroyIcon(icon);
                        }
                    }
                    app.tick();
                    Action::Handled
                }
                _ => Action::Default,
            };
        }
        let Some(index) = app.strips.iter().position(|s| s.hwnd == hwnd) else {
            return Action::Default;
        };
        match msg {
            WM_LBUTTONDOWN if wp.0 & MK_CONTROL.0 as usize != 0 => {
                app.start_drag(index);
                Action::Handled
            }
            WM_MOUSEMOVE if app.drag_move() => Action::Handled,
            WM_LBUTTONUP if app.end_drag() => Action::Handled,
            WM_MOUSEMOVE => {
                if !app.strips[index].hover {
                    app.strips[index].hover = true;
                    app.hovered = hwnd;
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = unsafe { TrackMouseEvent(&mut tme) };
                    app.render_strip(index);
                    app.show_card();
                }
                Action::Handled
            }
            WM_MOUSELEAVE => {
                app.strips[index].hover = false;
                app.render_strip(index);
                Action::Handled
            }
            WM_LBUTTONUP | WM_RBUTTONUP => Action::Menu,
            WM_MBUTTONUP => {
                let _ = app.wake.send(());
                Action::Handled
            }
            _ => Action::Default,
        }
    });
    match action {
        Action::Handled => LRESULT(0),
        Action::Menu => {
            menu::show();
            LRESULT(0)
        }
        Action::Default => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Makes this process the running instance, until it ends; false while there is another one.
fn claim_instance() -> bool {
    unsafe {
        let mutex = CreateMutexW(None, false, MUTEX_NAME);
        let taken = GetLastError() == ERROR_ALREADY_EXISTS;
        if let (true, Ok(h)) = (taken, mutex) {
            let _ = CloseHandle(h);
        }
        !taken
    }
}

/// Asks the window of class `class` to quit and waits up to 5 s for it to go away.
pub fn close_instance(class: PCWSTR) {
    unsafe {
        if let Ok(old) = FindWindowW(class, PCWSTR::null()) {
            let _ = PostMessageW(Some(old), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            for _ in 0..50 {
                if !IsWindow(Some(old)).as_bool() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// Starts the app and runs the message loop until it quits.
pub fn run(demo: bool, offset: i32) {
    unsafe {
        // A new launch replaces the running instance, so an updated exe takes effect without killing the old one.
        if !claim_instance() {
            close_instance(MAIN_CLASS);
            // Its window goes away a moment before the process does.
            let gone = (0..100).any(|_| {
                std::thread::sleep(Duration::from_millis(50));
                claim_instance()
            });
            if !gone {
                log("another instance is still running");
                return;
            }
        }
        // The folder picker is a COM object.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        legacy::migrate();
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        for class in [MAIN_CLASS, STRIP_CLASS, CARD_CLASS, POPUP_CLASS] {
            let proc = if class == POPUP_CLASS { popup::wndproc } else { wndproc };
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(proc),
                hInstance: hinst,
                hCursor: cursor,
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc);
        }
        let Ok(main) = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            MAIN_CLASS,
            w!("Claude Monitor"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        ) else {
            log("could not create the main window");
            return;
        };
        let settings = Settings::load();
        settings.apply();
        let (wake_tx, wake_rx) = mpsc::channel();
        let shared = Arc::new(Mutex::new(Shared::default()));
        APP.with(|c| {
            *c.borrow_mut() = Some(App {
                hinst,
                main,
                taskbar: HWND::default(),
                strips: Vec::new(),
                drag: None,
                hovered: HWND::default(),
                card: HWND::default(),
                card_shown: false,
                card_pos: POINT::default(),
                card_mouse: None,
                card_left_at: None,
                offset,
                shared: shared.clone(),
                wake: wake_tx,
                settings,
                alerted: HashSet::new(),
                started: now_unix(),
                notify_icon: None,
                tray: Vec::new(),
                tray_hover: None,
                tray_hovering: false,
                tray_point: POINT::default(),
                promoted: HashSet::new(),
            })
        });
        let main_raw = main.0 as isize;
        std::thread::spawn(move || poll::run(shared, main_raw, demo, wake_rx));
        update::start(demo);
        strip::watch_widgets_button();
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);
        SetTimer(Some(main), TICK_TIMER, 1000, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// The cursor position on screen.
pub fn cursor_pos() -> POINT {
    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    pt
}
