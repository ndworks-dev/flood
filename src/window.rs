//! The window's place on screen and its tray icon, done with Win32 on the
//! window winit created: Slint has no tray and no way to ask where a
//! maximized window would restore to.
//!
//! The window is subclassed so the tray icon's clicks arrive in its own
//! message loop. Minimizing with the tray enabled hides the window instead
//! of leaving it on the taskbar; the icon (or opening Flood again) brings it
//! back.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};

use serde::{Deserialize, Serialize};
use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::System::DataExchange::{AddClipboardFormatListener, CloseClipboard, GetClipboardData, OpenClipboard};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK,
    NOTIFYICONDATAW, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, GetSystemMetrics, GetWindowPlacement, IMAGE_ICON, IsIconic, IsWindowVisible,
    IsZoomed, LR_DEFAULTCOLOR, LoadImageW, MF_SEPARATOR, MF_STRING, RegisterWindowMessageW, SIZE_MINIMIZED, SM_CXSMICON, SM_CYSMICON,
    SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWMAXIMIZED, SW_SHOWMINNOACTIVE, SW_SHOWNORMAL, SetForegroundWindow, SetWindowPlacement, ShowWindow,
    TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WINDOWPLACEMENT, WM_APP, WM_CLIPBOARDUPDATE, WM_CLOSE, WM_CONTEXTMENU,
    WM_LBUTTONUP, WM_NCDESTROY, WM_RBUTTONUP, WM_SIZE, WPF_RESTORETOMAXIMIZED,
};

use crate::app::post;

use crate::{AppWindow, tr};

/// Where and how the window was when Flood closed. Coordinates are the
/// window's restored (not maximized) rectangle, in physical pixels.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct WindowState {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
    /// Hidden in the tray.
    pub tray: bool,
}

const SUBCLASS_ID: usize = 1;
const TRAY_ID: u32 = 1;
const TRAY_MSG: u32 = WM_APP + 1;
const MENU_OPEN: usize = 1;
const MENU_QUIT: usize = 2;

static HWND_VALUE: AtomicIsize = AtomicIsize::new(0);
static TRAY_ENABLED: AtomicBool = AtomicBool::new(true);
/// Explorer's broadcast after it restarts; the icon has to be added again.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
/// The state captured when the user closed or quit, for main() to save.
static FINAL: Mutex<Option<WindowState>> = Mutex::new(None);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn hwnd() -> Option<HWND> {
    let v = HWND_VALUE.load(Ordering::Relaxed);
    (v != 0).then_some(v as HWND)
}

fn window_hwnd(ui: &AppWindow) -> Option<HWND> {
    ui.window()
        .with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
            _ => None,
        })
        .flatten()
}

/// Before the window first shows: give it its saved size and place, so it
/// doesn't appear elsewhere and jump. install() then sets the rest.
pub fn prepare(ui: &AppWindow, state: Option<WindowState>) {
    let Some(s) = state else { return };
    if s.width > 0 && s.height > 0 {
        ui.window().set_size(slint::PhysicalSize::new(s.width as u32, s.height as u32));
        ui.window().set_position(slint::PhysicalPosition::new(s.x, s.y));
    }
}

/// Hook up the shown window: put it where it was last time, add the tray
/// icon. `start_in_tray` lets a restored tray state stand; otherwise the
/// window shows. `force_tray` starts in the tray regardless (`--tray`, when
/// Windows starts Flood).
pub fn install(ui: &AppWindow, state: Option<WindowState>, tray_enabled: bool, start_in_tray: bool, force_tray: bool) {
    let Some(hwnd) = window_hwnd(ui) else {
        // winit only creates the native window once the event loop runs;
        // try again from inside it.
        let weak = ui.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(10), move || {
            if let Some(ui) = weak.upgrade() {
                install(&ui, state, tray_enabled, start_in_tray, force_tray);
            }
        });
        return;
    };
    HWND_VALUE.store(hwnd as isize, Ordering::Relaxed);
    TRAY_ENABLED.store(tray_enabled, Ordering::Relaxed);
    TASKBAR_CREATED.store(unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) }, Ordering::Relaxed);
    unsafe {
        SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0);
        AddClipboardFormatListener(hwnd);
    }
    add_tray_icon(hwnd);

    let hidden = force_tray || state.is_some_and(|s| s.tray && start_in_tray && tray_enabled);
    let Some(s) = state else {
        if hidden {
            unsafe { ShowWindow(hwnd, SW_HIDE) };
        }
        return;
    };
    let mut wp: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
    wp.length = size_of::<WINDOWPLACEMENT>() as u32;
    // Windows moves the rectangle onto a monitor if its own is gone.
    wp.rcNormalPosition = RECT { left: s.x, top: s.y, right: s.x + s.width, bottom: s.y + s.height };
    wp.showCmd = if hidden {
        SW_SHOWMINNOACTIVE as u32
    } else if s.maximized {
        SW_SHOWMAXIMIZED as u32
    } else {
        SW_SHOWNORMAL as u32
    };
    if hidden && s.maximized {
        wp.flags = WPF_RESTORETOMAXIMIZED;
    }
    unsafe {
        SetWindowPlacement(hwnd, &wp);
        // Into the tray even when minimizing to it is off.
        if hidden {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// The window as it is now.
fn current_state(hwnd: HWND) -> Option<WindowState> {
    let mut wp: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
    wp.length = size_of::<WINDOWPLACEMENT>() as u32;
    if unsafe { GetWindowPlacement(hwnd, &mut wp) } == 0 {
        return None;
    }
    let r = wp.rcNormalPosition;
    let minimized = unsafe { IsIconic(hwnd) } != 0;
    let maximized = if minimized { (wp.flags & WPF_RESTORETOMAXIMIZED) != 0 } else { unsafe { IsZoomed(hwnd) != 0 } };
    Some(WindowState {
        x: r.left,
        y: r.top,
        width: r.right - r.left,
        height: r.bottom - r.top,
        maximized,
        tray: unsafe { IsWindowVisible(hwnd) } == 0,
    })
}

/// Remember the window as it is, for main() to save on the way out. Call
/// before the window closes: afterwards it is hidden and reads as "in tray".
pub fn capture() {
    if let Some(s) = hwnd().and_then(current_state) {
        *FINAL.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
    }
}

pub fn final_state() -> Option<WindowState> {
    *FINAL.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn set_tray_enabled(enabled: bool) {
    TRAY_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Bring the window back from the tray or the taskbar, and to the front.
pub fn show() {
    let Some(hwnd) = hwnd() else { return };
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
        }
        SetForegroundWindow(hwnd);
    }
}

fn tray_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ID;
    nid
}

fn add_tray_icon(hwnd: HWND) {
    let mut nid = tray_data(hwnd);
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = TRAY_MSG;
    // Resource 1 is the app icon (app.rc).
    nid.hIcon = unsafe {
        LoadImageW(
            GetModuleHandleW(std::ptr::null()),
            1 as _,
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR,
        )
    };
    copy_wide(&mut nid.szTip, "Flood");
    unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
}

/// The tray icon's hover text.
pub fn set_tray_tip(tip: &str) {
    let Some(hwnd) = hwnd() else { return };
    let mut nid = tray_data(hwnd);
    nid.uFlags = NIF_TIP;
    copy_wide(&mut nid.szTip, tip);
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
}

/// A Windows notification from the tray icon; clicking it sends
/// NIN_BALLOONUSERCLICK.
pub fn notify(title: &str, text: &str) {
    let Some(hwnd) = hwnd() else { return };
    let mut nid = tray_data(hwnd);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_INFO;
    copy_wide(&mut nid.szInfoTitle, title);
    copy_wide(&mut nid.szInfo, text);
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

/// The clipboard's text, if it holds any.
fn clipboard_text(hwnd: HWND) -> Option<String> {
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        let ptr = if handle.is_null() { std::ptr::null_mut() } else { GlobalLock(handle) as *const u16 };
        let text = (!ptr.is_null()).then(|| {
            let len = (0..).take_while(|&i| *ptr.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
        });
        if !ptr.is_null() {
            GlobalUnlock(handle);
        }
        CloseClipboard();
        text
    }
}

pub fn remove_tray_icon() {
    if let Some(hwnd) = hwnd() {
        unsafe { Shell_NotifyIconW(NIM_DELETE, &tray_data(hwnd)) };
    }
}

fn quit() {
    capture();
    remove_tray_icon();
    let _ = slint::quit_event_loop();
}

fn tray_menu(hwnd: HWND) {
    let open = wide(&tr!("Abrir o Flood", "Open Flood"));
    let exit = wide(&tr!("Sair", "Quit"));
    unsafe {
        let menu = CreatePopupMenu();
        AppendMenuW(menu, MF_STRING, MENU_OPEN, open.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING, MENU_QUIT, exit.as_ptr());
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        // Without this the menu doesn't close when clicking elsewhere.
        SetForegroundWindow(hwnd);
        let picked = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, std::ptr::null());
        DestroyMenu(menu);
        match picked as usize {
            MENU_OPEN => show(),
            MENU_QUIT => quit(),
            _ => {}
        }
    }
}

unsafe extern "system" fn subclass_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _id: usize, _data: usize) -> LRESULT {
    match msg {
        TRAY_MSG => {
            match lparam as u32 {
                WM_LBUTTONUP => show(),
                WM_RBUTTONUP | WM_CONTEXTMENU => tray_menu(hwnd),
                NIN_BALLOONUSERCLICK => post(|app| app.accept_clip()),
                _ => {}
            }
            return 0;
        }
        WM_CLIPBOARDUPDATE => {
            if let Some(text) = clipboard_text(hwnd) {
                post(move |app| app.on_clipboard(text));
            }
        }
        WM_SIZE if wparam as u32 == SIZE_MINIMIZED && TRAY_ENABLED.load(Ordering::Relaxed) => {
            // Off the taskbar; the tray icon brings it back.
            unsafe { ShowWindow(hwnd, SW_HIDE) };
        }
        WM_CLOSE => {
            capture();
            remove_tray_icon();
        }
        WM_NCDESTROY => {
            remove_tray_icon();
            unsafe { RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID) };
        }
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => add_tray_icon(hwnd),
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}
