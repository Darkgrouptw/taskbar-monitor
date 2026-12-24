//! Detail panel shown when the bar is clicked. Two columns: CPU, RAM and system on the left; GPUs on the right.
//! Closes on focus loss or Esc.

use std::cell::{Cell, RefCell};

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DWMWCP_ROUND;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gdi::{blend, px, rgb, round_corners, Canvas, Font};
use crate::metrics::{Monitor, Ring, ENGINE_LABELS};
use crate::{with_monitor, OVERLAY, POPUP};

const CLASS: PCWSTR = w!("TaskbarMonitor.Popup");

const BG: COLORREF = rgb(0x20, 0x20, 0x20);
const PANEL: COLORREF = rgb(0x2a, 0x2a, 0x2a);
const TRACK: COLORREF = rgb(0x3a, 0x3a, 0x3a);
const DIV: COLORREF = rgb(0x34, 0x34, 0x34);
const TEXT: COLORREF = rgb(0xf2, 0xf2, 0xf2);
const DIM: COLORREF = rgb(0x9a, 0x9a, 0x9a);
const C_CPU: COLORREF = rgb(0x4f, 0xa3, 0xff);
const C_RAM: COLORREF = rgb(0xb0, 0x7c, 0xff);
const C_GPU: COLORREF = rgb(0x3d, 0xd6, 0x8c);
const C_VRAM: COLORREF = rgb(0xf5, 0xa5, 0x24);

const COL_W: f32 = 300.0;
const GUTTER: f32 = 32.0;
const PAD: f32 = 16.0;
const AI_TABS: [&str; 1] = ["Antigravity"];

thread_local! {
    static HIDDEN_AT: Cell<u64> = const { Cell::new(0) };
    static ACTIVE_AI_TAB: Cell<usize> = const { Cell::new(0) };
    static AI_TAB_RECTS: RefCell<Vec<RECT>> = const { RefCell::new(Vec::new()) };
    static TOKEN_WEEKLY: Cell<bool> = const { Cell::new(false) };
    static TOKEN_TOGGLE_RECTS: RefCell<Vec<RECT>> = const { RefCell::new(Vec::new()) };
}

pub unsafe fn create(hinst: HINSTANCE) -> Result<HWND> {
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: hinst,
        hCursor: LoadCursorW(None, IDC_ARROW)?,
        lpszClassName: CLASS,
        ..Default::default()
    };
    RegisterClassExW(&wc);
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        CLASS,
        w!("Taskbar Monitor"),
        WS_POPUP,
        0,
        0,
        10,
        10,
        None,
        None,
        Some(hinst),
        None,
    )?;
    round_corners(hwnd, DWMWCP_ROUND);
    Ok(hwnd)
}

pub fn toggle() {
    let p = POPUP.get();
    unsafe {
        if IsWindowVisible(p).as_bool() {
            hide(p);
            return;
        }
        // If this click just closed the popup by stealing focus, don't reopen it
        if GetTickCount64().saturating_sub(HIDDEN_AT.get()) < 250 {
            return;
        }
        place(p);
        let _ = ShowWindow(p, SW_SHOW);
        let _ = SetForegroundWindow(p);
    }
}

/// Close if open (the menu hangs off this window, so it must not stay on top of it).
pub fn close() {
    let p = POPUP.get();
    unsafe {
        if IsWindowVisible(p).as_bool() {
            hide(p);
        }
    }
}

/// Called every second: refresh if open.
pub fn refresh() {
    let p = POPUP.get();
    unsafe {
        if IsWindowVisible(p).as_bool() {
            place(p);
            let _ = InvalidateRect(Some(p), None, false);
        }
    }
}

unsafe fn hide(p: HWND) {
    let _ = ShowWindow(p, SW_HIDE);
    HIDDEN_AT.set(GetTickCount64());
}

fn scale() -> f32 {
    unsafe { GetDpiForWindow(OVERLAY.get()).max(96) as f32 / 96.0 }
}

fn has_agy() -> bool {
    crate::overlay::agy_shown()
}

fn width(s: f32) -> i32 {
    let cols = if has_agy() { 3.0 } else { 2.0 };
    px(2.0 * PAD + cols * COL_W + (cols - 1.0) * GUTTER, s)
}

/// Place the popup just above the bar, aligned with its outer edge, kept inside the work area.
unsafe fn place(p: HWND) {
    let s = scale();
    let w = width(s);
    let h = {
        let c = Canvas::new(w, 1);
        with_monitor(|m| draw(&c, s, m)).unwrap_or(px(200.0, s))
    };
    let mut a = RECT::default();
    let _ = GetWindowRect(OVERLAY.get(), &mut a);
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = GetMonitorInfoW(MonitorFromRect(&a, MONITOR_DEFAULTTONEAREST), &mut mi);
    let work = mi.rcWork;
    let gap = px(8.0, s);
    let mon = mi.rcMonitor;
    let x = if a.left - mon.left < mon.right - a.right { a.left } else { a.right - w };
    let x = x.min(work.right - w - gap).max(work.left + gap);
    let y = (a.top.min(work.bottom) - h - gap).max(work.top + gap);
    let _ = SetWindowPos(p, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let c = Canvas::new(rc.right, rc.bottom);
    with_monitor(|m| draw(&c, scale(), m));
    c.blit(hdc);
    let _ = EndPaint(hwnd, &ps);
}

/// Draw all content and return the height needed. Call with a 1px-tall canvas to measure.
fn draw(c: &Canvas, s: f32, m: &Monitor) -> i32 {
    let snap = &m.snap;
    c.fill(0, 0, c.w, c.h, BG);
    let pad = px(PAD, s);
    let col_w = px(COL_W, s);
    let mut d = Doc::new(c, s, pad, col_w);

    // Left column
    d.header("CPU", &pct(snap.cpu), C_CPU);
    d.line(&m.cpu_name, "");
    let ghz = if snap.cpu_mhz > 0.0 { format!("{:.2} GHz", snap.cpu_mhz / 1000.0) } else { String::new() };
    let n = snap.cores.len();
    d.line(&tr!(format!("{n} threads"), format!("{n} luồng"), format!("{n} 個執行緒")), &ghz);
    d.spark(&m.cpu_hist, C_CPU, None);
    d.cores(&snap.cores);
    d.divider();
    d.header("RAM", &pct(snap.ram_pct()), C_RAM);
    d.line(tr!("In use", "Đang dùng", "使用中"), &format!("{} / {} GB", gb(snap.ram_used), gb(snap.ram_total)));
    d.line(tr!("Available", "Còn trống", "可用"), &format!("{} GB", gb(snap.ram_total.saturating_sub(snap.ram_used))));
    d.line(tr!("Committed", "Bộ nhớ cam kết", "已認可"), &format!("{} / {} GB", gb(snap.commit_used), gb(snap.commit_limit)));
    d.spark(&m.ram_hist, C_RAM, None);
    d.divider();
    d.header(tr!("System", "Hệ thống", "系統"), "", TEXT);
    d.line(tr!("Processes", "Tiến trình", "處理程序"), &thousands(snap.processes as u64));
    d.line(tr!("Threads", "Luồng", "執行緒"), &thousands(snap.threads as u64));
    d.line(tr!("Handles", "Handle", "控制代碼"), &thousands(snap.handles as u64));
    d.line(tr!("Up time", "Thời gian chạy", "運作時間"), &uptime(snap.uptime_s));
    let left_h = d.y;

    // Right column
    d.x = pad + col_w + px(GUTTER, s);
    d.y = pad;
    if snap.gpus.is_empty() {
        d.header("GPU", "–", DIM);
        d.line(tr!("GPU information unavailable", "Không đọc được thông tin GPU", "無法取得 GPU 資訊"), "");
    }
    for (i, g) in snap.gpus.iter().enumerate() {
        if i > 0 {
            d.divider();
        }
        let title = if snap.gpus.len() > 1 { format!("GPU {i}") } else { "GPU".into() };
        d.header(&title, &pct(g.util), C_GPU);
        d.line(&g.name, "");
        for &(k, v) in &g.engines {
            d.meter(ENGINE_LABELS[k], v, C_GPU);
        }
        d.line("VRAM", &format!("{} / {} GB", gb(g.vram_used), gb(g.vram_total)));
        d.thin_bar(g.vram_pct(), C_VRAM);
        d.line(tr!("Shared memory", "Bộ nhớ dùng chung", "共用記憶體"), &format!("{} GB", gb(g.shared_used)));
        d.spark(&m.gpu_hist[i], C_GPU, Some((&m.vram_hist[i], C_VRAM)));
    }
    let right_h = d.y;

    // Third column: AI tabs (when enabled)
    let mut agy_h = 0;
    let mut tab_rects = Vec::new();
    let mut toggle_rects = Vec::new();
    if has_agy() {
        d.x = pad + 2 * (col_w + px(GUTTER, s));
        d.y = pad;
        let active = ACTIVE_AI_TAB.get().min(AI_TABS.len() - 1);
        tab_rects = d.tabs(&AI_TABS, active, C_CPU);
        let agy = crate::agy::state();
        let now = crate::agy::now();
        let updated = if crate::agy::busy() {
            tr!("Updating…", "Đang cập nhật…", "更新中…").into()
        } else {
            agy.updated_at.map(|t| ago(now.saturating_sub(t))).unwrap_or_else(|| "–".into())
        };
        d.line(tr!("Last updated", "Cập nhật lần cuối", "上次更新"), &updated);
        let mins = crate::overlay::agy_interval_mins();
        d.line(
            tr!("Refresh interval", "Chu kỳ cập nhật", "更新頻率"),
            &tr!(format!("{mins} min"), format!("{mins} phút"), format!("{mins} 分鐘")),
        );
        if let Some(q) = agy.quota {
            let groups = [
                (0, "Gemini", q.gemini, C_CPU, C_GPU),
                (1, "Claude", q.other, C_VRAM, C_RAM),
            ];
            for (gi, name, group, c5h, cwk) in groups {
                d.divider();
                let bind = crate::agy::binding(&group, now).map(|(p, _)| pct(p)).unwrap_or_else(|| "–".into());
                d.header(name, &bind, c5h);
                let windows = [
                    (0, tr!("5-hour", "5 giờ", "5 小時"), c5h),
                    (1, tr!("Weekly", "Theo tuần", "每週"), cwk),
                ];
                for (wi, label, color) in windows {
                    match crate::agy::window_status(group[wi], now) {
                        Some((left, reset)) => {
                            d.meter(label, left, color);
                            let rtxt = reset.map(crate::agy::countdown).unwrap_or_else(|| "–".into());
                            d.line(tr!("Resets in", "Đặt lại sau", "重置倒數"), &rtxt);
                        }
                        None => d.line(label, "–"),
                    }
                }
                d.spark(&agy.hist[gi][0], c5h, Some((&agy.hist[gi][1], cwk)));
            }
        } else {
            d.divider();
            let msg = if crate::agy::busy() {
                tr!("Waiting for Antigravity CLI…", "Đang chờ Antigravity CLI…", "等待 Antigravity CLI 回應…")
            } else {
                tr!("Antigravity CLI unavailable", "Không đọc được Antigravity CLI", "無法讀取 Antigravity CLI")
            };
            d.line(msg, "");
        }
        if agy.tokens.days[6].start_m > 0 {
            d.divider();
            let weekly = TOKEN_WEEKLY.get();
            let buckets: &[crate::agy::TokenBucket] = if weekly { &agy.tokens.weeks } else { &agy.tokens.days };
            let total = crate::agy::TokenStats::sum_total(buckets);
            let direct = crate::agy::TokenStats::sum_direct(buckets);
            let mode_labels = [tr!("Day", "Ngày", "日"), tr!("Week", "Tuần", "週")];
            toggle_rects = d.token_header(
                tr!("Tokens", "Token", "Token"),
                &mode_labels,
                weekly as usize,
                &fmt_tokens(total, false),
                C_CPU,
            );
            if weekly {
                d.line(tr!("This week", "Tuần này", "本週"), &fmt_tokens(agy.tokens.this_week().total, false));
                d.line(
                    tr!("Direct (in + out, 4w)", "Trực tiếp (4 tuần)", "新增輸入／輸出（4 週）"),
                    &fmt_tokens(direct, false),
                );
            } else {
                d.line(tr!("Today", "Hôm nay", "今日"), &fmt_tokens(agy.tokens.today().total, false));
                d.line(
                    tr!("Direct (in + out, 7d)", "Trực tiếp (7 ngày)", "新增輸入／輸出（7 天）"),
                    &fmt_tokens(direct, false),
                );
            }
            d.token_bars(buckets);
        }
        agy_h = d.y;
    }

    if c.h > 1 {
        AI_TAB_RECTS.set(tab_rects);
        TOKEN_TOGGLE_RECTS.set(toggle_rects);
    }
    let h = left_h.max(right_h).max(agy_h) + pad;
    // Column dividers
    let div_w = px(1.0, s).max(1);
    c.fill(pad + col_w + px(GUTTER / 2.0, s), pad, div_w, h - 2 * pad, DIV);
    if has_agy() {
        c.fill(pad + 2 * col_w + px(GUTTER * 1.5, s), pad, div_w, h - 2 * pad, DIV);
    }
    h
}

/// Line-by-line drawing cursor within a column.
struct Doc<'a> {
    c: &'a Canvas,
    s: f32,
    x: i32,
    y: i32,
    w: i32,
    title: Font,
    big: Font,
    body: Font,
}

impl<'a> Doc<'a> {
    fn new(c: &'a Canvas, s: f32, pad: i32, w: i32) -> Self {
        Self {
            c,
            s,
            x: pad,
            y: pad,
            w,
            title: Font::new(px(14.0, s), 700),
            big: Font::new(px(20.0, s), 700),
            body: Font::new(px(12.5, s), 400),
        }
    }

    fn p(&self, v: f32) -> i32 {
        px(v, self.s)
    }

    fn header(&mut self, label: &str, value: &str, color: COLORREF) {
        self.c.font(&self.title);
        self.c.text(self.x, self.y + self.p(5.0), label, TEXT);
        self.c.font(&self.big);
        self.c.text_right(self.x + self.w, self.y, value, color);
        self.y += self.p(30.0);
    }

    /// Clickable tab strip at the top of a column; returns each tab's hit rectangle.
    fn tabs(&mut self, labels: &[&str], active: usize, accent: COLORREF) -> Vec<RECT> {
        self.c.font(&self.title);
        let h = self.p(28.0);
        let pad_x = self.p(10.0);
        let accent_h = self.p(2.0).max(2);
        let (_, th) = self.c.measure("Ag");
        self.c.fill(self.x, self.y + h - self.p(1.0).max(1), self.w, self.p(1.0).max(1), DIV);
        let mut rects = Vec::with_capacity(labels.len());
        let mut tx = self.x;
        for (i, label) in labels.iter().enumerate() {
            let tw = self.c.measure(label).0 + 2 * pad_x;
            if i == active {
                self.c.fill(tx, self.y, tw, h, PANEL);
                self.c.fill(tx, self.y + h - accent_h, tw, accent_h, accent);
            }
            let ty = self.y + (h - accent_h - th) / 2;
            self.c.text(tx + pad_x, ty, label, if i == active { TEXT } else { DIM });
            rects.push(RECT { left: tx, top: self.y, right: tx + tw, bottom: self.y + h });
            tx += tw + self.p(4.0);
        }
        self.y += h + self.p(10.0);
        rects
    }

    /// Dim label on the left, bright value on the right.
    fn line(&mut self, left: &str, right: &str) {
        self.c.font(&self.body);
        let rw = if right.is_empty() { 0 } else { self.c.measure(right).0 + self.p(8.0) };
        self.c.text_fit(self.x, self.y, self.w - rw, self.p(18.0), left, DIM);
        if !right.is_empty() {
            self.c.text_right(self.x + self.w, self.y, right, TEXT);
        }
        self.y += self.p(19.0);
    }

    fn meter(&mut self, label: &str, v: f32, color: COLORREF) {
        self.c.font(&self.body);
        self.c.text(self.x, self.y, label, DIM);
        let (bx, bw, bh) = (self.x + self.p(96.0), self.w - self.p(96.0 + 44.0), self.p(6.0));
        self.c.bar(bx, self.y + self.p(7.0), bw, bh, v, color, TRACK);
        self.c.text_right(self.x + self.w, self.y, &pct(v), TEXT);
        self.y += self.p(20.0);
    }

    fn thin_bar(&mut self, v: f32, color: COLORREF) {
        self.c.bar(self.x, self.y + self.p(2.0), self.w, self.p(6.0), v, color, TRACK);
        self.y += self.p(14.0);
    }

    fn spark(&mut self, data: &Ring, color: COLORREF, second: Option<(&Ring, COLORREF)>) {
        let (y, h) = (self.y + self.p(6.0), self.p(44.0));
        self.c.fill(self.x, y, self.w, h, PANEL);
        let thick = self.p(1.5);
        self.c.spark(self.x, y, self.w, h, data, color, Some(blend(color, PANEL, 0.22)), thick);
        if let Some((d2, c2)) = second {
            self.c.spark(self.x, y, self.w, h, d2, c2, None, thick);
        }
        self.y = y + h + self.p(8.0);
    }

    /// One vertical bar per CPU thread, wrapping to more rows when there are many.
    fn cores(&mut self, cores: &[f32]) {
        let n = cores.len();
        if n == 0 {
            return;
        }
        let gap = self.p(2.0).max(1);
        let per_row = (((self.w + gap) / (self.p(6.0) + gap)).max(1) as usize).min(n);
        let rows = n.div_ceil(per_row);
        let bw = (self.w - gap * (per_row as i32 - 1)) / per_row as i32;
        let bh = if rows == 1 { self.p(28.0) } else { self.p(18.0) };
        for (i, &v) in cores.iter().enumerate() {
            let bx = self.x + (i % per_row) as i32 * (bw + gap);
            let by = self.y + (i / per_row) as i32 * (bh + gap);
            self.c.fill(bx, by, bw, bh, TRACK);
            let fh = (bh as f32 * v / 100.0).round() as i32;
            self.c.fill(bx, by + bh - fh, bw, fh, C_CPU);
        }
        self.y += rows as i32 * (bh + gap) + self.p(2.0);
    }

    /// Header with a compact clickable 2-option toggle (`Day` / `Week`) beside the title.
    fn token_header(&mut self, title: &str, opts: &[&str; 2], active: usize, value: &str, color: COLORREF) -> Vec<RECT> {
        self.c.font(&self.title);
        self.c.text(self.x, self.y + self.p(5.0), title, TEXT);
        let title_w = self.c.measure(title).0;

        let small = Font::new(self.p(11.0).max(9), 600);
        self.c.font(&small);
        let (_, th) = self.c.measure("Ag");
        let pad_x = self.p(7.0);
        let btn_h = self.p(20.0);
        let by = self.y + self.p(4.0);
        let mut bx = self.x + title_w + self.p(8.0);
        let mut rects = Vec::with_capacity(2);
        for (i, &opt) in opts.iter().enumerate() {
            let bw = self.c.measure(opt).0 + 2 * pad_x;
            self.c.fill(bx, by, bw, btn_h, if i == active { TRACK } else { PANEL });
            if i == active {
                self.c.fill(bx, by + btn_h - self.p(2.0).max(2), bw, self.p(2.0).max(2), color);
            }
            self.c.text(bx + pad_x, by + (btn_h - th) / 2, opt, if i == active { TEXT } else { DIM });
            rects.push(RECT { left: bx, top: by, right: bx + bw, bottom: by + btn_h });
            bx += bw + self.p(2.0).max(1);
        }

        self.c.font(&self.big);
        self.c.text_right(self.x + self.w, self.y, value, color);
        self.y += self.p(30.0);
        rects
    }

    /// Vertical token bar chart (oldest left, latest right). Bright base = direct in+out, muted top = cache read.
    fn token_bars(&mut self, buckets: &[crate::agy::TokenBucket]) {
        let n = buckets.len() as i32;
        if n == 0 {
            return;
        }
        let box_y = self.y + self.p(4.0);
        let box_h = self.p(58.0);
        self.c.fill(self.x, box_y, self.w, box_h, PANEL);

        let small = Font::new(self.p(10.5).max(9), 400);
        self.c.font(&small);
        let (_, lh) = self.c.measure("0");

        let pad_x = self.p(6.0);
        let pad_top = lh + self.p(4.0);
        let pad_bot = self.p(4.0);
        let max_bh = (box_h - pad_top - pad_bot).max(self.p(10.0));
        let gap = self.p(if n <= 4 { 10.0 } else { 6.0 }).max(2);
        let bw = (self.w - 2 * pad_x - (n - 1) * gap) / n;
        let x0 = self.x + (self.w - (n * bw + (n - 1) * gap)) / 2;
        let base_y = box_y + box_h - pad_bot;
        let max_v = buckets.iter().map(|b| b.total).max().unwrap_or(0).max(1);
        let cache_col = blend(C_CPU, PANEL, 0.50);
        let last_idx = buckets.len() - 1;

        for (i, b) in buckets.iter().enumerate() {
            let bx = x0 + i as i32 * (bw + gap);
            let lbl_col = if i == last_idx { TEXT } else { DIM };
            if b.total > 0 {
                let bh = ((max_bh as f64 * b.total as f64 / max_v as f64).round() as i32)
                    .max(self.p(2.0).max(2))
                    .min(max_bh);
                self.c.fill(bx, base_y - bh, bw, bh, cache_col);
                let dh = if b.direct > 0 {
                    ((bh as f64 * b.direct as f64 / b.total as f64).round() as i32)
                        .max(self.p(1.5).max(1))
                        .min(bh)
                } else {
                    0
                };
                self.c.fill(bx, base_y - dh, bw, dh, C_CPU);
                let val = fmt_tokens(b.total, true);
                let (vw, _) = self.c.measure(&val);
                let vy = (base_y - bh - lh - self.p(1.0)).max(box_y + self.p(1.0));
                self.c.text(bx + (bw - vw) / 2, vy, &val, lbl_col);
            } else {
                self.c.fill(bx, base_y - 1, bw, 1, TRACK);
            }
            let lbl = if b.start_m == b.end_m && b.start_d == b.end_d {
                format!("{}/{}", b.start_m, b.start_d)
            } else if b.start_m == b.end_m {
                format!("{}/{}-{}", b.start_m, b.start_d, b.end_d)
            } else {
                format!("{}/{}-{}/{}", b.start_m, b.start_d, b.end_m, b.end_d)
            };
            let (dw, _) = self.c.measure(&lbl);
            self.c.text(bx + (bw - dw) / 2, box_y + box_h + self.p(3.0), &lbl, lbl_col);
        }
        // Deselect `small` before it drops (DeleteObject fails on a selected font)
        self.c.font(&self.body);
        self.y = box_y + box_h + lh + self.p(6.0);
    }

    fn divider(&mut self) {
        self.y += self.p(10.0);
        self.c.fill(self.x, self.y, self.w, self.p(1.0).max(1), DIV);
        self.y += self.p(12.0);
    }
}

impl Drop for Doc<'_> {
    // Deselect Doc's fonts before they are deleted (DeleteObject fails on a selected font)
    fn drop(&mut self) {
        self.c.release_font();
    }
}

fn pct(v: f32) -> String {
    format!("{v:.0}%")
}

fn gb(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / (1u64 << 30) as f64)
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let sep = tr!(',', '.', ',');
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(sep);
        }
        out.push(ch);
    }
    out
}

fn fmt_tokens(n: u64, compact: bool) -> String {
    if n >= 1_000_000_000 {
        format!("{:.1}B", n as f64 / 1e9)
    } else if n >= 10_000_000 && compact {
        format!("{:.0}M", n as f64 / 1e6)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.0}K", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

fn ago(secs: u64) -> String {
    if secs < 5 {
        tr!("Just now", "Vừa xong", "剛才").into()
    } else if secs < 60 {
        tr!(format!("{secs}s ago"), format!("{secs} giây trước"), format!("{secs} 秒前"))
    } else {
        let m = secs / 60;
        tr!(format!("{m}m ago"), format!("{m} phút trước"), format!("{m} 分鐘前"))
    }
}

fn uptime(secs: u64) -> String {
    let (d, h, m, s) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60, secs % 60);
    if d > 0 {
        let days = tr!(if d == 1 { "day" } else { "days" }, "ngày", "天");
        format!("{d} {days} {h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => paint(hwnd),
        WM_ERASEBKGND => return LRESULT(1),
        WM_LBUTTONUP => {
            let (x, y) = ((lp.0 as i16) as i32, ((lp.0 >> 16) as i16) as i32);
            let hit_in = |rs: &[RECT]| rs.iter().position(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom);
            if let Some(i) = AI_TAB_RECTS.with_borrow(|rs| hit_in(rs)) {
                if ACTIVE_AI_TAB.replace(i) != i {
                    place(hwnd);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            } else if let Some(i) = TOKEN_TOGGLE_RECTS.with_borrow(|rs| hit_in(rs)) {
                let want = i == 1;
                if TOKEN_WEEKLY.replace(want) != want {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
        }
        WM_ACTIVATE if (wp.0 & 0xffff) as u32 == WA_INACTIVE => hide(hwnd),
        WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => hide(hwnd),
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}
