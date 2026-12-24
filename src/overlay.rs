//! The metrics bar drawn over the taskbar.
//!
//! Windows 11 removed DeskBands, so nothing can be embedded in the taskbar. Instead this is a
//! borderless topmost window placed just left of the notification area, put back above the taskbar
//! whenever the taskbar reclaims the z-order.
//!
//! While Start or Quick Settings is open the shell lifts the taskbar from the desktop z-band (1)
//! into band 6, above every ordinary topmost window, and it can stay there after the panel closes
//! (e.g. when the panel is closed by clicking its taskbar button). Windows owned by the taskbar are
//! lifted with it, so the bar is created owned by the taskbar; the shell then drops the ownership
//! but leaves the bar in band 6 for good.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::core::{s, w, Result, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DWMWCP_ROUNDSMALL;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gdi::{px, rgb, round_corners, Canvas, Font};
use crate::i18n::{self, Choice};
use crate::package::packaged;
use crate::{autostart, popup, update, with_monitor};

const CLASS: PCWSTR = w!("TaskbarMonitor.Overlay");
const TIMER_TICK: usize = 1;
const TIMER_UPDATE: usize = 2;
const TIMER_AGY: usize = 3;
const AGY_FIRST_POLL_MS: u32 = 3_000;
const AGY_INTERVALS: [u32; 4] = [1, 3, 5, 15];
const ID_AUTOSTART: usize = 101;
const ID_EXIT: usize = 102;
const ID_UPDATE: usize = 103;
const ID_LANG_AUTO: usize = 110;
const ID_LANG_EN: usize = 111;
const ID_LANG_VI: usize = 112;
const ID_LANG_ZH: usize = 113;
const MA_NOACTIVATE: isize = 3;
/// wParam: 0 = up to date, 1 = update available, 2 = error. lParam: 1 if the user asked for the check.
const WM_APP_CHECKED: u32 = WM_APP + 1;
/// wParam: 1 = exe replaced, 0 = error.
const WM_APP_APPLIED: u32 = WM_APP + 2;
const UPDATE_FIRST_CHECK_MS: u32 = 15_000;
const UPDATE_INTERVAL_MS: u32 = 24 * 60 * 60 * 1000;

/// Tag of a release newer than the running one, if any. Written by the checker thread, read on the UI thread.
static LATEST: Mutex<Option<String>> = Mutex::new(None);
static LAST_ERROR: Mutex<String> = Mutex::new(String::new());
static UPDATING: AtomicBool = AtomicBool::new(false);
/// Set before destroying the bar on purpose. Otherwise its destruction came from the taskbar (its
/// owner) going away with Explorer, and the bar is recreated instead of quitting.
static QUITTING: AtomicBool = AtomicBool::new(false);
/// Posted to the UI thread (no window) to recreate the bar after it was destroyed with its owner.
pub const WM_APP_RECREATE: u32 = WM_APP + 3;
/// Appbar notifications from the shell. wParam: ABN_* code.
const WM_APP_APPBAR: u32 = WM_APP + 4;

const BG: COLORREF = rgb(0x1c, 0x1c, 0x1c);
const DIVIDER: COLORREF = rgb(0x52, 0x52, 0x52);
const LABEL: COLORREF = rgb(0xb4, 0xb4, 0xb4);
const VALUE: COLORREF = rgb(0xf2, 0xf2, 0xf2);
const WARN: COLORREF = rgb(0xff, 0xd1, 0x66);
const HOT: COLORREF = rgb(0xff, 0x6b, 0x6b);
const UPDATE_DOT: COLORREF = rgb(0x4f, 0xa3, 0xff);

const LABELS: [&str; 4] = ["CPU", "GPU", "VRAM", "RAM"];
/// Two-row order: CPU/RAM in column 0, GPU/VRAM in column 1.
const TWO_ROW_ORDER: [usize; 4] = [0, 1, 3, 2];
const ID_SHOW: usize = 120; // + index into LABELS, or + AGY_BIT
/// Bit in SHOWN, after the LABELS bits, for the Antigravity quota.
const AGY_BIT: usize = 4;
/// Antigravity's two quota groups: Gemini models, and Claude and GPT models.
const AGY_LABELS: [&str; 2] = ["Gemini", "Claude"];
const ID_POS_RIGHT: usize = 130;
const ID_POS_LEFT: usize = 131;
const ID_LAYOUT_1: usize = 132;
const ID_LAYOUT_2: usize = 133;
const ID_AGY_REFRESH: usize = 134;
const ID_AGY_INTERVAL: usize = 135; // + index into AGY_INTERVALS
const ID_DISPLAY: usize = 140; // + index into taskbars()

/// Which metrics are on the bar, one bit per entry of LABELS, then AGY_BIT. Stored in
/// HKCU\Software\TaskbarMonitor\Metrics; defaults to CPU, GPU, RAM and the Antigravity quota.
const DEFAULT_SHOWN: u32 = 0b11011;
const SETTINGS_KEY: PCWSTR = w!("Software\\TaskbarMonitor");
const SHOWN_VALUE: PCWSTR = w!("Metrics");
/// Where the bar sits on the taskbar: 0 = right, next to the notification area; 1 = left edge.
const POSITION_VALUE: PCWSTR = w!("Position");
/// Bar layout: 1 = single row, 2 = two rows (default).
const ROWS_VALUE: PCWSTR = w!("Rows");
/// Antigravity quota poll interval in minutes (1, 3, 5, 15; default 5).
const AGY_INTERVAL_VALUE: PCWSTR = w!("AgyInterval");
/// Which display's taskbar the bar sits on: the monitor's device name (e.g. \\.\DISPLAY2).
/// Absent = the primary display.
const DISPLAY_VALUE: PCWSTR = w!("Monitor");
const EXPLORER_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced");

thread_local! {
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
    static SHOWN: Cell<u32> = Cell::new(load_shown());
    static LEFT: Cell<bool> = Cell::new(read_dword(SETTINGS_KEY, POSITION_VALUE) == Some(1));
    static TWO_ROWS: Cell<bool> = Cell::new(read_dword(SETTINGS_KEY, ROWS_VALUE) != Some(1));
    static AGY_MINS: Cell<u32> = Cell::new(load_agy_mins());
    static DISPLAY: RefCell<String> = RefCell::new(read_string(DISPLAY_VALUE));
}

fn read_dword(key: PCWSTR, name: PCWSTR) -> Option<u32> {
    let mut v = 0u32;
    let mut size = 4u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as _),
            Some(&mut size),
        )
    };
    (r == ERROR_SUCCESS).then_some(v)
}

pub(crate) fn read_string(name: PCWSTR) -> String {
    let mut buf = [0u16; 256];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            SETTINGS_KEY,
            name,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as _),
            Some(&mut size),
        )
    };
    if r != ERROR_SUCCESS {
        return String::new();
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Empty deletes the value.
pub(crate) fn write_string(name: PCWSTR, s: &str) {
    unsafe {
        if s.is_empty() {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, SETTINGS_KEY, name);
        } else {
            let v: Vec<u16> = s.encode_utf16().chain([0]).collect();
            let _ = RegSetKeyValueW(HKEY_CURRENT_USER, SETTINGS_KEY, name, REG_SZ.0, Some(v.as_ptr() as _), (v.len() * 2) as u32);
        }
    }
}

fn write_setting(name: PCWSTR, v: u32) {
    unsafe {
        let _ = RegSetKeyValueW(HKEY_CURRENT_USER, SETTINGS_KEY, name, REG_DWORD.0, Some(&v as *const u32 as _), 4);
    }
}

fn load_shown() -> u32 {
    match read_dword(SETTINGS_KEY, SHOWN_VALUE).map(|v| v & 0b11111) {
        Some(bits) if bits != 0 => bits,
        _ => DEFAULT_SHOWN,
    }
}

fn load_agy_mins() -> u32 {
    match read_dword(SETTINGS_KEY, AGY_INTERVAL_VALUE) {
        Some(v) if AGY_INTERVALS.contains(&v) => v,
        _ => 5,
    }
}

pub(crate) fn agy_interval_mins() -> u32 {
    AGY_MINS.get()
}

fn set_shown(bits: u32) {
    SHOWN.set(bits);
    write_setting(SHOWN_VALUE, bits);
}

/// With left-aligned taskbar icons the Start button is at the left edge, so the bar can't go there.
fn taskbar_centered() -> bool {
    read_dword(EXPLORER_KEY, w!("TaskbarAl")) != Some(0)
}

fn on_left() -> bool {
    LEFT.get() && taskbar_centered()
}

fn shown(i: usize) -> bool {
    SHOWN.get() & (1 << i) != 0
}

/// The quota comes from the Antigravity CLI over the network, which the Store build must not do.
pub(crate) fn agy_shown() -> bool {
    shown(AGY_BIT) && !packaged()
}

struct Taskbar {
    hwnd: HWND,
    /// Monitor device name, e.g. \\.\DISPLAY2 (can swap across reboots).
    device: String,
    /// Stable monitor device interface path (\\?\DISPLAY#...#UIDxxxx#{...}), or `device` if unavailable.
    id: String,
    monitor: RECT,
    primary: bool,
}

/// Stable per-monitor/port device interface path so a chosen display survives Windows swapping
/// \\.\DISPLAY1 / \\.\DISPLAY2 across reboots.
unsafe fn monitor_id(device_w: &[u16], fallback: &str) -> String {
    let mut first = String::new();
    for i in 0..8 {
        let mut dd = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
        if !EnumDisplayDevicesW(PCWSTR(device_w.as_ptr()), i, &mut dd, EDD_GET_DEVICE_INTERFACE_NAME).as_bool() {
            break;
        }
        let len = dd.DeviceID.iter().position(|&c| c == 0).unwrap_or(dd.DeviceID.len());
        if len == 0 {
            continue;
        }
        let id = String::from_utf16_lossy(&dd.DeviceID[..len]);
        if (dd.StateFlags & DISPLAY_DEVICE_ACTIVE).0 != 0 {
            return id;
        }
        if first.is_empty() {
            first = id;
        }
    }
    if first.is_empty() { fallback.to_string() } else { first }
}

/// Every taskbar: the primary one first, then one per other display (those only exist while
/// "Show my taskbar on all displays" is on).
unsafe fn taskbars() -> Vec<Taskbar> {
    let mut out = Vec::new();
    let mut add = |hwnd: HWND, primary: bool| {
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if GetMonitorInfoW(mon, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool() {
            let len = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
            let device = String::from_utf16_lossy(&mi.szDevice[..len]);
            let id = monitor_id(&mi.szDevice, &device);
            out.push(Taskbar { hwnd, device, id, monitor: mi.monitorInfo.rcMonitor, primary });
        }
    };
    if let Ok(h) = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) {
        add(h, true);
    }
    let mut after = None;
    while let Ok(h) = FindWindowExW(None, after, w!("Shell_SecondaryTrayWnd"), PCWSTR::null()) {
        add(h, false);
        after = Some(h);
    }
    out
}

/// The taskbar the bar sits on: the one on the chosen display, or the primary one when that
/// display or its taskbar is gone.
unsafe fn tray() -> Option<HWND> {
    let want = DISPLAY.with_borrow(|d| d.clone());
    if !want.is_empty() {
        if let Some(t) = taskbars().into_iter().find(|t| t.id == want || t.device == want) {
            return Some(t.hwnd);
        }
    }
    FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()).ok()
}

pub unsafe fn create(hinst: HINSTANCE) -> Result<HWND> {
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: hinst,
        hCursor: LoadCursorW(None, IDC_HAND)?,
        lpszClassName: CLASS,
        ..Default::default()
    };
    RegisterClassExW(&wc);
    let owner = tray();
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
        CLASS,
        w!("Taskbar Monitor"),
        WS_POPUP,
        0,
        0,
        0,
        0,
        owner,
        None,
        Some(hinst),
        None,
    )?;
    SetLayeredWindowAttributes(hwnd, COLORREF(0), 245, LWA_ALPHA)?;
    round_corners(hwnd, DWMWCP_ROUNDSMALL);
    TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
    SetTimer(Some(hwnd), TIMER_TICK, 1000, None);
    if !packaged() {
        SetTimer(Some(hwnd), TIMER_UPDATE, UPDATE_FIRST_CHECK_MS, None);
        SetTimer(Some(hwnd), TIMER_AGY, AGY_FIRST_POLL_MS, None);
    }
    appbar(hwnd, ABM_NEW);
    Ok(hwnd)
}

/// Registered as an appbar (without reserving any screen space) only to get ABN_FULLSCREENAPP the
/// moment an app goes fullscreen or leaves it, e.g. a browser video, which resizes its window
/// without a foreground change.
unsafe fn appbar(hwnd: HWND, msg: u32) {
    let mut abd = APPBARDATA {
        cbSize: size_of::<APPBARDATA>() as u32,
        hWnd: hwnd,
        uCallbackMessage: WM_APP_APPBAR,
        ..Default::default()
    };
    SHAppBarMessage(msg, &mut abd);
}

unsafe fn quit(hwnd: HWND) {
    QUITTING.store(true, Ordering::SeqCst);
    let _ = DestroyWindow(hwnd);
}

fn latest() -> Option<String> {
    LATEST.lock().ok()?.clone()
}

/// Owner for menus and message boxes. Windows refuses to open them (access denied) from a window in
/// band 6, so they hang off the detail panel, which stays in the ordinary band.
fn host() -> HWND {
    crate::POPUP.get()
}

fn message(text: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    unsafe { MessageBoxW(Some(host()), &HSTRING::from(text), w!("Taskbar Monitor"), flags) }
}

/// Ask GitHub on a worker thread and report back with WM_APP_CHECKED.
fn check_async(hwnd: HWND, manual: bool) {
    let h = hwnd.0 as isize;
    std::thread::spawn(move || {
        let code = match update::latest_tag() {
            Ok(tag) if update::is_newer(&tag) => {
                *LATEST.lock().unwrap() = Some(tag);
                1
            }
            Ok(_) => 0,
            Err(e) => {
                *LAST_ERROR.lock().unwrap() = e;
                2
            }
        };
        unsafe {
            let _ = PostMessageW(Some(HWND(h as _)), WM_APP_CHECKED, WPARAM(code), LPARAM(manual as isize));
        }
    });
}

/// Download and replace the exe on a worker thread and report back with WM_APP_APPLIED.
fn apply_async(hwnd: HWND, tag: String) {
    if UPDATING.swap(true, Ordering::SeqCst) {
        return;
    }
    let h = hwnd.0 as isize;
    std::thread::spawn(move || {
        let ok = match update::apply(&tag) {
            Ok(()) => 1,
            Err(e) => {
                *LAST_ERROR.lock().unwrap() = e;
                0
            }
        };
        unsafe {
            let _ = PostMessageW(Some(HWND(h as _)), WM_APP_APPLIED, WPARAM(ok), LPARAM(0));
        }
    });
}

unsafe fn on_checked(hwnd: HWND, code: usize, manual: bool) {
    let _ = InvalidateRect(Some(hwnd), None, false);
    if !manual {
        return;
    }
    let v = update::VERSION;
    match code {
        1 => {
            let tag = latest().unwrap_or_default();
            let text = tr!(
                format!("Version {tag} is available (current v{v}).\n\nUpdate now?"),
                format!("Có bản mới {tag} (đang dùng v{v}).\n\nCập nhật ngay?"),
                format!("有新版本 {tag}（目前為 v{v}）。\n\n要立即更新嗎？"),
            );
            if message(&text, MB_YESNO | MB_ICONQUESTION) == IDYES {
                apply_async(hwnd, tag);
            }
        }
        0 => {
            let text = tr!(
                format!("You're on the latest version (v{v})."),
                format!("Bạn đang dùng bản mới nhất (v{v})."),
                format!("已是最新版本（v{v}）。"),
            );
            message(&text, MB_OK | MB_ICONINFORMATION);
        }
        _ => {
            let e = LAST_ERROR.lock().map(|e| e.clone()).unwrap_or_default();
            let text = tr!(
                format!("Couldn't check for updates.\n\n{e}"),
                format!("Không kiểm tra được cập nhật.\n\n{e}"),
                format!("無法檢查更新。\n\n{e}"),
            );
            message(&text, MB_OK | MB_ICONWARNING);
        }
    }
}

unsafe fn on_applied(hwnd: HWND, ok: bool) {
    UPDATING.store(false, Ordering::SeqCst);
    if !ok {
        let e = LAST_ERROR.lock().map(|e| e.clone()).unwrap_or_default();
        let text = tr!(format!("Update failed.\n\n{e}"), format!("Cập nhật thất bại.\n\n{e}"), format!("更新失敗。\n\n{e}"));
        message(&text, MB_OK | MB_ICONWARNING);
        return;
    }
    // The exe has been replaced: start the new version (it waits for this one to exit before taking the single-instance lock)
    if let Some(exe) = update::exe_path() {
        let _ = std::process::Command::new(exe).arg("--after-update").spawn();
    }
    quit(hwnd);
}

struct Layout {
    two_rows: bool,
    pad: i32,
    gap_label: i32,
    gap_item: i32,
    label_w: [i32; 4],
    col_label_w: [i32; 2],
    value_w: i32,
    div_w: i32,
    agy_label_w: [i32; 2],
    countdown_w: i32,
    width: i32,
}

fn font(scale: f32) -> Font {
    Font::new(px(if TWO_ROWS.get() { 12.0 } else { 14.0 }, scale), 700)
}

fn layout(scale: f32) -> Layout {
    let two_rows = TWO_ROWS.get();
    let f = font(scale);
    let c = Canvas::new(1, 1);
    c.font(&f);
    let p = |v| px(v, scale);
    let label_w = LABELS.map(|l| c.measure(l).0);
    // Value slots are sized for "100%" so the bar doesn't change width as numbers change
    let value_w = c.measure("100%").0;
    let (pad, gap_label, gap_item) = if two_rows { (p(10.0), p(5.0), p(12.0)) } else { (p(12.0), p(6.0), p(16.0)) };
    let div_w = if two_rows { p(1.0).max(1) } else { c.measure("|").0 };
    let agy_label_w = AGY_LABELS.map(|l| c.measure(l).0);
    // Sized for the widest countdown, for the same reason
    let countdown_w = c.measure("(00h00m)").0;

    let sys: Vec<usize> = TWO_ROW_ORDER.into_iter().filter(|&i| shown(i)).collect();
    let mut col_label_w = [0; 2];
    let mut width = 2 * pad;
    if two_rows {
        let cols = sys.len().div_ceil(2);
        for (k, &i) in sys.iter().enumerate() {
            col_label_w[k % cols] = col_label_w[k % cols].max(label_w[i]);
        }
        if cols > 0 {
            width += (0..cols).map(|col| col_label_w[col] + gap_label + value_w).sum::<i32>()
                + (cols as i32 - 1) * gap_item;
        }
        if agy_shown() {
            if cols > 0 {
                width += gap_item + div_w + gap_item;
            }
            let agy_lw = agy_label_w[0].max(agy_label_w[1]);
            width += agy_lw + gap_label + value_w + gap_label + countdown_w;
        }
    } else {
        let n = sys.len() as i32;
        if n > 0 {
            width += sys.iter().map(|&i| label_w[i]).sum::<i32>() + n * (gap_label + value_w) + (n - 1) * gap_item;
        }
        if agy_shown() {
            if n > 0 {
                width += gap_item + div_w + gap_item;
            }
            width += agy_label_w.iter().sum::<i32>() + 2 * (2 * gap_label + value_w + countdown_w) + gap_item;
        }
    }
    Layout { two_rows, pad, gap_label, gap_item, label_w, col_label_w, value_w, div_w, agy_label_w, countdown_w, width }
}

fn load_color(v: f32) -> COLORREF {
    if v >= 85.0 {
        HOT
    } else if v >= 60.0 {
        WARN
    } else {
        VALUE
    }
}

/// Reposition, resize and push above the taskbar. Called every second and on every foreground change.
///
/// Only moves in the z-order when the taskbar has covered the bar, and then lands directly above
/// the taskbar rather than at the very top, so it never jumps over a shell flyout.
pub fn update_position(hwnd: HWND) {
    unsafe {
        let visible = IsWindowVisible(hwnd).as_bool();
        let Some((tray, (x, y, w, h))) = target_rect() else {
            if visible {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            return;
        };
        let mut flags = SWP_NOACTIVATE;
        if !visible {
            flags |= SWP_SHOWWINDOW;
        }
        let after = if !visible || is_above(tray, hwnd) {
            match GetWindow(tray, GW_HWNDPREV) {
                Ok(p) if p != hwnd => p,
                _ => HWND_TOPMOST,
            }
        } else {
            flags |= SWP_NOZORDER;
            let mut r = RECT::default();
            let _ = GetWindowRect(hwnd, &mut r);
            if (r.left, r.top, r.right - r.left, r.bottom - r.top) == (x, y, w, h) {
                return;
            }
            HWND::default()
        };
        let _ = SetWindowPos(hwnd, Some(after), x, y, w, h, flags);
    }
}

/// Some top-level window changed z-order (fires often): only do the full update when the taskbar
/// has just come over the bar.
pub fn on_reorder(hwnd: HWND) {
    unsafe {
        if let Some(tray) = tray() {
            if IsWindowVisible(hwnd).as_bool() && is_above(tray, hwnd) {
                update_position(hwnd);
            }
        }
    }
}

/// The bar is only lifted with the taskbar while the taskbar owns it. If the shell dropped the
/// ownership without lifting it (the bar was created while the taskbar was already up in band 6),
/// or another taskbar owns it (the chosen display's taskbar appeared after the bar was created,
/// e.g. at sign-in), recreate it, owned by the right taskbar, once the taskbar is back down.
pub fn ensure_lifted(hwnd: HWND) {
    unsafe {
        let Some(tray) = tray() else { return };
        if band(hwnd) == Some(1) && band(tray) == Some(1) && GetWindow(hwnd, GW_OWNER).ok() != Some(tray) {
            // WM_DESTROY asks the UI thread to create a new one
            let _ = DestroyWindow(hwnd);
        }
    }
}

/// The z-band a window is in (undocumented user32 GetWindowBand). 1 is the ordinary desktop band.
fn band(hwnd: HWND) -> Option<u32> {
    type GetWindowBand = unsafe extern "system" fn(HWND, *mut u32) -> BOOL;
    static PROC: OnceLock<Option<GetWindowBand>> = OnceLock::new();
    let f = (*PROC.get_or_init(|| unsafe {
        let user32 = GetModuleHandleW(w!("user32.dll")).ok()?;
        GetProcAddress(user32, s!("GetWindowBand")).map(|p| std::mem::transmute::<_, GetWindowBand>(p))
    }))?;
    let mut b = 0;
    unsafe { f(hwnd, &mut b).as_bool().then_some(b) }
}

/// Whether `a` is above `b` in the z-order.
unsafe fn is_above(a: HWND, b: HWND) -> bool {
    let mut h = b;
    while let Ok(p) = GetWindow(h, GW_HWNDPREV) {
        if p == a {
            return true;
        }
        h = p;
    }
    false
}

unsafe fn target_rect() -> Option<(HWND, (i32, i32, i32, i32))> {
    let tray = tray()?;
    if !IsWindowVisible(tray).as_bool() || fullscreen_app_active(tray) {
        return None;
    }
    let mut tr = RECT::default();
    GetWindowRect(tray, &mut tr).ok()?;

    // Auto-hidden taskbar is tucked away: hide too
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    if GetMonitorInfoW(MonitorFromWindow(tray, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool()
        && tr.bottom > mi.rcMonitor.bottom + 1
    {
        return None;
    }

    let scale = GetDpiForWindow(tray) as f32 / 96.0;
    let l = layout(scale);
    let th = tr.bottom - tr.top;
    let h = if l.two_rows {
        (th - px(6.0, scale)).max(px(36.0, scale)).min(th)
    } else {
        (th - px(12.0, scale)).max(px(24.0, scale)).min(th)
    };
    let y = tr.top + (th - h) / 2;
    if on_left() {
        // The Widgets button (on unless turned off) takes the left edge of a centered taskbar
        let widgets = read_dword(EXPLORER_KEY, w!("TaskbarDa")) != Some(0);
        let x = tr.left + px(if widgets { 220.0 } else { 8.0 }, scale);
        return Some((tray, (x, y, l.width, h)));
    }
    // Taskbars on other displays have no TrayNotifyWnd (their clock is XAML): use the fallback
    let right = match FindWindowExW(Some(tray), None, w!("TrayNotifyWnd"), PCWSTR::null()) {
        Ok(n) => {
            let mut r = RECT::default();
            let _ = GetWindowRect(n, &mut r);
            r.left
        }
        Err(_) => tr.right - px(300.0, scale),
    };
    Some((tray, (right - px(8.0, scale) - l.width, y, l.width, h)))
}

/// Whether a fullscreen app (game, video) is active on the taskbar's monitor.
unsafe fn fullscreen_app_active(tray: HWND) -> bool {
    let fg = GetForegroundWindow();
    if fg.is_invalid() {
        return false;
    }
    let mut cls = [0u16; 64];
    let n = GetClassNameW(fg, &mut cls) as usize;
    let cls = String::from_utf16_lossy(&cls[..n]);
    if matches!(cls.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
        || cls.starts_with("TaskbarMonitor")
    {
        return false;
    }
    let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
    if mon != MonitorFromWindow(tray, MONITOR_DEFAULTTONEAREST) {
        return false;
    }
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let mut r = RECT::default();
    if !GetMonitorInfoW(mon, &mut mi).as_bool() || GetWindowRect(fg, &mut r).is_err() {
        return false;
    }
    let m = mi.rcMonitor;
    r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
    let l = layout(scale);

    let f = font(scale);
    let c = Canvas::new(rc.right, rc.bottom);
    c.fill(0, 0, c.w, c.h, BG);
    c.font(&f);

    let vals = with_monitor(|m| {
        let g = m.snap.main_gpu();
        [Some(m.snap.cpu), g.map(|g| g.util), g.map(|g| g.vram_pct()), Some(m.snap.ram_pct())]
    })
    .unwrap_or([None; 4]);

    let text_h = c.measure("0").1;
    let q = agy_shown().then(crate::agy::quota).flatten();
    let now = crate::agy::now();
    if l.two_rows {
        let row_gap = px(1.0, scale);
        let y0 = (c.h - (2 * text_h + row_gap)) / 2;
        let ys = [y0, y0 + text_h + row_gap];
        let sys: Vec<usize> = TWO_ROW_ORDER.into_iter().filter(|&i| shown(i)).collect();
        let mut x = l.pad;
        if !sys.is_empty() {
            let cols = sys.len().div_ceil(2);
            let col_x = [x, x + l.col_label_w[0] + l.gap_label + l.value_w + l.gap_item];
            for (k, &i) in sys.iter().enumerate() {
                let (row, col) = (k / cols, k % cols);
                let cy = if sys.len() == 1 && !agy_shown() { (c.h - text_h) / 2 } else { ys[row] };
                c.text(col_x[col], cy, LABELS[i], LABEL);
                let vx = col_x[col] + l.col_label_w[col] + l.gap_label + l.value_w;
                match vals[i] {
                    Some(v) => c.text_right(vx, cy, &format!("{v:.0}%"), load_color(v)),
                    None => c.text_right(vx, cy, "–", LABEL),
                }
            }
            x = col_x[cols - 1] + l.col_label_w[cols - 1] + l.gap_label + l.value_w + l.gap_item;
        }
        if agy_shown() {
            if !sys.is_empty() {
                let dy = px(6.0, scale);
                c.fill(x, dy, l.div_w, c.h - 2 * dy, DIVIDER);
                x += l.div_w + l.gap_item;
            }
            let agy_lw = l.agy_label_w[0].max(l.agy_label_w[1]);
            for (i, label) in AGY_LABELS.iter().enumerate() {
                let cy = ys[i];
                c.text(x, cy, label, LABEL);
                let vx = x + agy_lw + l.gap_label + l.value_w;
                let group = q.map(|q| if i == 0 { q.gemini } else { q.other });
                match group.and_then(|g| crate::agy::binding(&g, now)) {
                    Some((left, reset)) => {
                        c.text_right(vx, cy, &format!("{left:.0}%"), load_color(100.0 - left));
                        if let Some(s) = reset {
                            c.text(vx + l.gap_label, cy, &format!("({})", crate::agy::countdown(s)), LABEL);
                        }
                    }
                    None => c.text_right(vx, cy, "–", LABEL),
                }
            }
        }
    } else {
        let y = (c.h - text_h) / 2;
        let mut x = l.pad;
        for (i, label) in LABELS.iter().enumerate().filter(|&(i, _)| shown(i)) {
            c.text(x, y, label, LABEL);
            x += l.label_w[i] + l.gap_label + l.value_w;
            match vals[i] {
                Some(v) => c.text_right(x, y, &format!("{v:.0}%"), load_color(v)),
                None => c.text_right(x, y, "–", LABEL),
            }
            x += l.gap_item;
        }
        if agy_shown() {
            if x > l.pad {
                c.text(x, y, "|", LABEL);
                x += l.div_w + l.gap_item;
            }
            for (i, label) in AGY_LABELS.iter().enumerate() {
                c.text(x, y, label, LABEL);
                x += l.agy_label_w[i] + l.gap_label + l.value_w;
                let group = q.map(|q| if i == 0 { q.gemini } else { q.other });
                match group.and_then(|g| crate::agy::binding(&g, now)) {
                    Some((left, reset)) => {
                        c.text_right(x, y, &format!("{left:.0}%"), load_color(100.0 - left));
                        if let Some(s) = reset {
                            c.text(x + l.gap_label, y, &format!("({})", crate::agy::countdown(s)), LABEL);
                        }
                    }
                    None => c.text_right(x, y, "–", LABEL),
                }
                x += l.gap_label + l.countdown_w + l.gap_item;
            }
        }
    }
    if latest().is_some() {
        // Update-available dot
        let d = px(6.0, scale);
        c.dot(c.w - d - px(4.0, scale), px(4.0, scale), d, UPDATE_DOT);
    }
    c.blit(hdc);
    let _ = EndPaint(hwnd, &ps);
}

unsafe fn context_menu(hwnd: HWND) {
    popup::close();
    let Ok(menu) = CreatePopupMenu() else { return };
    let latest = latest();
    let v = update::VERSION;
    let update_label = match &latest {
        Some(tag) => tr!(
            format!("Update to {tag} (current v{v})"),
            format!("Cập nhật lên {tag} (đang dùng v{v})"),
            format!("更新至 {tag}（目前為 v{v}）"),
        ),
        None => tr!(format!("Check for updates (v{v})"), format!("Kiểm tra cập nhật (v{v})"), format!("檢查更新（v{v}）")),
    };
    let item = |m: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
        let _ = AppendMenuW(m, flags, id, &HSTRING::from(text));
    };
    if packaged() {
        // The Store keeps it up to date: just show the version
        item(menu, MF_STRING | MF_GRAYED, 0, &format!("Taskbar Monitor v{v}"));
    } else {
        item(menu, MF_STRING, ID_UPDATE, &update_label);
    }
    item(menu, MF_SEPARATOR, 0, "");
    let check = |on: bool| if on { MF_CHECKED } else { MF_UNCHECKED };
    // Count only what can appear: the Store build never shows AI quotas
    let visible = if packaged() { SHOWN.get() & !(1 << AGY_BIT) } else { SHOWN.get() };
    let last = visible.count_ones() == 1;
    if let Ok(sub) = CreatePopupMenu() {
        for (i, label) in LABELS.iter().enumerate() {
            // The last metric left can't be turned off, or the bar would be empty
            let grayed = if last && shown(i) { MF_GRAYED } else { MF_ENABLED };
            item(sub, MF_STRING | check(shown(i)) | grayed, ID_SHOW + i, label);
        }
        item(menu, MF_POPUP, sub.0 as usize, tr!("Show on taskbar", "Hiển thị trên taskbar", "在工作列上顯示"));
    }
    if let Ok(sub) = CreatePopupMenu() {
        let two = TWO_ROWS.get();
        item(sub, MF_STRING | check(!two), ID_LAYOUT_1, tr!("1 row", "1 dòng", "單行"));
        item(sub, MF_STRING | check(two), ID_LAYOUT_2, tr!("2 rows", "2 dòng", "兩行"));
        item(menu, MF_POPUP, sub.0 as usize, tr!("Layout", "Bố cục", "排版"));
    }
    if !packaged() {
        if let (Ok(ai), Ok(agy)) = (CreatePopupMenu(), CreatePopupMenu()) {
            let grayed = if last && shown(AGY_BIT) { MF_GRAYED } else { MF_ENABLED };
            item(
                agy,
                MF_STRING | check(shown(AGY_BIT)) | grayed,
                ID_SHOW + AGY_BIT,
                tr!("Show on taskbar", "Hiển thị trên taskbar", "在工作列上顯示"),
            );
            item(agy, MF_SEPARATOR, 0, "");
            item(agy, MF_STRING, ID_AGY_REFRESH, tr!("Refresh now", "Cập nhật ngay", "立即更新"));
            item(agy, MF_SEPARATOR, 0, "");
            let cur = AGY_MINS.get();
            for (i, &m) in AGY_INTERVALS.iter().enumerate() {
                let label = tr!(
                    if m == 1 { "Every 1 minute".into() } else { format!("Every {m} minutes") },
                    format!("Mỗi {m} phút"),
                    format!("每 {m} 分鐘"),
                );
                item(agy, MF_STRING | check(cur == m), ID_AGY_INTERVAL + i, &label);
            }
            item(ai, MF_POPUP, agy.0 as usize, "Antigravity");
            item(menu, MF_POPUP, ai.0 as usize, "AI");
        }
    }
    if let Ok(sub) = CreatePopupMenu() {
        let left = on_left();
        let left_ok = if taskbar_centered() { MF_ENABLED } else { MF_GRAYED };
        item(sub, MF_STRING | check(!left), ID_POS_RIGHT, tr!("Right, next to the notification area", "Bên phải, cạnh khay hệ thống", "右側，通知區域旁"));
        item(sub, MF_STRING | check(left) | left_ok, ID_POS_LEFT, tr!("Left edge of the taskbar", "Mép trái taskbar", "工作列左側"));
        item(menu, MF_POPUP, sub.0 as usize, tr!("Position", "Vị trí", "位置"));
    }
    let bars = taskbars();
    if let Ok(sub) = CreatePopupMenu() {
        let current = tray();
        for (i, t) in bars.iter().enumerate() {
            // \\.\DISPLAY2 -> 2 (may differ from the numbers in Settings > Display)
            let n: String = t.device.chars().filter(|c| c.is_ascii_digit()).collect();
            let (w, h) = (t.monitor.right - t.monitor.left, t.monitor.bottom - t.monitor.top);
            let mut label = format!("{} {n}: {w}×{h}", tr!("Display", "Màn hình", "螢幕"));
            if t.primary {
                label += tr!(" (primary)", " (chính)", "（主螢幕）");
            }
            item(sub, MF_STRING | check(current == Some(t.hwnd)), ID_DISPLAY + i, &label);
        }
        item(menu, MF_POPUP, sub.0 as usize, tr!("Display", "Màn hình", "螢幕"));
    }
    item(menu, MF_STRING | check(autostart::enabled()), ID_AUTOSTART, tr!("Start with Windows", "Khởi động cùng Windows", "開機時啟動"));
    if let Ok(sub) = CreatePopupMenu() {
        // Language names stay in their own language so anyone can find theirs
        let current = i18n::choice();
        item(sub, MF_STRING | check(current == Choice::Auto), ID_LANG_AUTO, tr!("Automatic (Windows)", "Tự động (theo Windows)", "自動（依 Windows 設定）"));
        item(sub, MF_STRING | check(current == Choice::En), ID_LANG_EN, "English");
        item(sub, MF_STRING | check(current == Choice::Vi), ID_LANG_VI, "Tiếng Việt");
        item(sub, MF_STRING | check(current == Choice::ZhTw), ID_LANG_ZH, "繁體中文");
        item(menu, MF_POPUP, sub.0 as usize, tr!("Language", "Ngôn ngữ", "語言"));
    }
    item(menu, MF_SEPARATOR, 0, "");
    item(menu, MF_STRING, ID_EXIT, tr!("Exit", "Thoát", "結束"));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    // Open above the bar: the menu is in the ordinary band, so the taskbar may be drawn over it
    let mut r = RECT::default();
    let _ = GetWindowRect(hwnd, &mut r);
    // Must be foreground or the menu won't close when clicking elsewhere
    let _ = SetForegroundWindow(host());
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_RIGHTALIGN,
        pt.x,
        r.top,
        None,
        host(),
        None,
    );
    let _ = DestroyMenu(menu);
    match cmd.0 as usize {
        ID_UPDATE => match latest {
            Some(tag) => apply_async(hwnd, tag),
            None => check_async(hwnd, true),
        },
        ID_AUTOSTART => {
            if !autostart::set(!autostart::enabled()) {
                let text = tr!(
                    "Windows didn't allow starting with Windows. Turn Taskbar Monitor on in Settings > Apps > Startup.",
                    "Windows không cho bật khởi động cùng Windows. Hãy bật Taskbar Monitor trong Cài đặt > Ứng dụng > Khởi động.",
                    "Windows 不允許開機時啟動。請至「設定 > 應用程式 > 啟動」開啟 Taskbar Monitor。",
                );
                message(text, MB_OK | MB_ICONINFORMATION);
            }
        }
        id if (ID_SHOW..=ID_SHOW + AGY_BIT).contains(&id) => {
            set_shown(SHOWN.get() ^ (1 << (id - ID_SHOW)));
            if id == ID_SHOW + AGY_BIT && agy_shown() {
                crate::agy::refresh_async();
            }
            update_position(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        id @ (ID_LAYOUT_1 | ID_LAYOUT_2) => {
            TWO_ROWS.set(id == ID_LAYOUT_2);
            write_setting(ROWS_VALUE, if TWO_ROWS.get() { 2 } else { 1 });
            update_position(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        ID_AGY_REFRESH => {
            SetTimer(Some(hwnd), TIMER_AGY, AGY_MINS.get() * 60_000, None);
            crate::agy::refresh_async();
        }
        id if (ID_AGY_INTERVAL..ID_AGY_INTERVAL + AGY_INTERVALS.len()).contains(&id) => {
            let mins = AGY_INTERVALS[id - ID_AGY_INTERVAL];
            AGY_MINS.set(mins);
            write_setting(AGY_INTERVAL_VALUE, mins);
            SetTimer(Some(hwnd), TIMER_AGY, mins * 60_000, None);
        }
        id @ (ID_POS_RIGHT | ID_POS_LEFT) => {
            LEFT.set(id == ID_POS_LEFT);
            write_setting(POSITION_VALUE, LEFT.get() as u32);
            update_position(hwnd);
        }
        id if (ID_DISPLAY..ID_DISPLAY + bars.len()).contains(&id) => {
            let t = &bars[id - ID_DISPLAY];
            let id = if t.primary { String::new() } else { t.id.clone() };
            write_string(DISPLAY_VALUE, &id);
            DISPLAY.set(id);
            // Recreated (WM_DESTROY posts WM_APP_RECREATE) so it is owned by, and lifted with, the new taskbar
            let _ = DestroyWindow(hwnd);
        }
        id @ (ID_LANG_AUTO | ID_LANG_EN | ID_LANG_VI | ID_LANG_ZH) => {
            i18n::set_choice(match id {
                ID_LANG_EN => Choice::En,
                ID_LANG_VI => Choice::Vi,
                ID_LANG_ZH => Choice::ZhTw,
                _ => Choice::Auto,
            });
            // The font can change with the language, and with it the bar's width
            update_position(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        ID_EXIT => quit(hwnd),
        _ => {}
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER if wp.0 == TIMER_TICK => crate::tick(),
        WM_TIMER if wp.0 == TIMER_UPDATE => {
            // First check after 15 seconds, then once a day
            SetTimer(Some(hwnd), TIMER_UPDATE, UPDATE_INTERVAL_MS, None);
            if latest().is_none() {
                check_async(hwnd, false);
            }
        }
        WM_TIMER if wp.0 == TIMER_AGY => {
            // First poll after 3 seconds, then at the configured interval
            SetTimer(Some(hwnd), TIMER_AGY, AGY_MINS.get() * 60_000, None);
            if agy_shown() {
                crate::agy::refresh_async();
            }
        }
        WM_APP_CHECKED => on_checked(hwnd, wp.0, lp.0 != 0),
        WM_APP_APPLIED => on_applied(hwnd, wp.0 != 0),
        WM_PAINT => paint(hwnd),
        WM_ERASEBKGND => return LRESULT(1),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE),
        WM_LBUTTONUP => popup::toggle(),
        WM_RBUTTONUP => context_menu(hwnd),
        WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE => update_position(hwnd),
        WM_APP_APPBAR if wp.0 as u32 == ABN_FULLSCREENAPP => update_position(hwnd),
        WM_DESTROY => {
            appbar(hwnd, ABM_REMOVE);
            if QUITTING.load(Ordering::SeqCst) {
                PostQuitMessage(0);
            } else {
                let _ = PostThreadMessageW(GetCurrentThreadId(), WM_APP_RECREATE, WPARAM(0), LPARAM(0));
            }
        }
        m if m == TASKBAR_CREATED.get() => {
            // A new Explorer has forgotten the appbar registration
            appbar(hwnd, ABM_REMOVE);
            appbar(hwnd, ABM_NEW);
            update_position(hwnd);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}
