//! Antigravity model quota, read from the Antigravity CLI (`agy usage --json`, v1.5.22+), which
//! shares its sign-in with the Antigravity App. Polled on a worker thread; the bar reads the last
//! result when it paints.

use std::fs::File;
use std::io::Read;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::StationsAndDesktops::{CreateDesktopW, DESKTOP_CONTROL_FLAGS};
use windows::Win32::System::Threading::*;
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::metrics::{push, Ring};

const TIMEOUT_MS: u32 = 15_000;
const HIDDEN_DESKTOP: &str = "TaskbarMonitor.Hidden";
const DESKTOP_ALL: u32 = 0x000F_01FF;

#[derive(Clone, Copy, Default, PartialEq)]
pub struct Window {
    /// 0..1
    pub remaining: f32,
    /// Unix seconds. Absent while the window hasn't been used yet.
    pub reset: Option<u64>,
}

/// One model group's limits: [five-hour, weekly].
pub type Group = [Option<Window>; 2];

#[derive(Clone, Copy, Default, PartialEq)]
pub struct Quota {
    pub gemini: Group,
    /// Claude and GPT ("3p" in the CLI)
    pub other: Group,
}

#[derive(Clone)]
pub struct State {
    pub quota: Option<Quota>,
    pub updated_at: Option<u64>,
    /// Remaining % (0..100) over the last 60 polls: [group (0=gemini, 1=other)][window (0=5h, 1=weekly)].
    pub hist: [[Ring; 2]; 2],
}

impl State {
    const fn new() -> Self {
        Self {
            quota: None,
            updated_at: None,
            hist: [[Ring::new(), Ring::new()], [Ring::new(), Ring::new()]],
        }
    }
}

static STATE: Mutex<State> = Mutex::new(State::new());
static BUSY: AtomicBool = AtomicBool::new(false);

/// Last result; None if the CLI is missing, signed out, or failed.
pub fn quota() -> Option<Quota> {
    STATE.lock().ok()?.quota
}

/// Snapshot of the latest quota, timestamp and poll history for the detail popup.
pub fn state() -> State {
    STATE.lock().map(|s| s.clone()).unwrap_or_else(|_| State::new())
}

pub fn busy() -> bool {
    BUSY.load(Ordering::Relaxed)
}

fn record(state: &mut State, q: Option<Quota>, now: u64) {
    state.quota = q;
    if let Some(q) = q {
        state.updated_at = Some(now);
        for (gi, g) in [q.gemini, q.other].iter().enumerate() {
            for (wi, &w) in g.iter().enumerate() {
                if let Some((left, _)) = window_status(w, now) {
                    push(&mut state.hist[gi][wi], left);
                }
            }
        }
    }
}

/// Ask the CLI on a worker thread. The bar repaints every second and picks the result up.
pub fn refresh_async() {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        let q = fetch();
        let t = now();
        if let Ok(mut s) = STATE.lock() {
            record(&mut s, q, t);
        }
        BUSY.store(false, Ordering::SeqCst);
    });
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Remaining percent and seconds until reset for one window. Past reset counts as full until next poll.
pub fn window_status(w: Option<Window>, now: u64) -> Option<(f32, Option<u64>)> {
    let w = w?;
    Some(match w.reset {
        Some(r) if r <= now => (100.0, None),
        r => (w.remaining * 100.0, r.map(|r| r - now)),
    })
}

/// Remaining percent of the group's limit that runs out first, and seconds until it resets.
pub fn binding(g: &Group, now: u64) -> Option<(f32, Option<u64>)> {
    g.iter()
        .filter_map(|&w| window_status(w, now))
        .min_by(|a, b| a.0.total_cmp(&b.0))
}

/// 2d5h, 3h07m, 42m
pub fn countdown(secs: u64) -> String {
    let m = secs.div_ceil(60);
    let (d, h, m) = (m / 1440, m / 60 % 24, m % 60);
    if d > 0 {
        format!("{d}d{h}h")
    } else if h > 0 {
        format!("{h}h{m:02}m")
    } else {
        format!("{m}m")
    }
}

static VERIFIED_CLI: Mutex<Option<(PathBuf, Option<SystemTime>)>> = Mutex::new(None);

fn fetch() -> Option<Quota> {
    let exe = find_cli()?;
    // Releases before 1.5.22 take an unknown subcommand as a prompt to the model.
    // Cache by (path, mtime) so we don't spawn an extra process on every poll.
    let stamp = (exe.clone(), std::fs::metadata(&exe).and_then(|m| m.modified()).ok());
    let checked = VERIFIED_CLI.lock().ok().is_some_and(|v| v.as_ref() == Some(&stamp));
    if !checked {
        let v = run(&exe, &["--version"])?;
        let v = v.split_whitespace().find(|t| t.starts_with(|c: char| c.is_ascii_digit()))?;
        if crate::update::parse(v) < (1, 5, 22, 0) {
            return None;
        }
        if let Ok(mut slot) = VERIFIED_CLI.lock() {
            *slot = Some(stamp);
        }
    }
    parse(&run(&exe, &["usage", "--json"])?)
}

/// agy.exe on PATH, or where the official installer puts it.
fn find_cli() -> Option<PathBuf> {
    let on_path = std::env::var_os("PATH")
        .and_then(|p| std::env::split_paths(&p).map(|d| d.join("agy.exe")).find(|p| p.is_file()));
    on_path.or_else(|| {
        let p = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join(r"agy\bin\agy.exe");
        p.is_file().then_some(p)
    })
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// One non-interactive Win32 desktop for the life of the process. Any window created by `agy.exe`
/// or any child/grandchild it spawns (e.g. MCP servers spawning detached console processes) lands
/// here instead of flashing on the user's visible desktop.
fn hidden_desktop() -> bool {
    static DESK: OnceLock<bool> = OnceLock::new();
    *DESK.get_or_init(|| unsafe {
        CreateDesktopW(
            w!("TaskbarMonitor.Hidden"),
            PCWSTR::null(),
            None,
            DESKTOP_CONTROL_FLAGS(0),
            DESKTOP_ALL,
            None,
        )
        .is_ok()
    })
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Run on a hidden desktop, hidden console, inside a kill-on-close Job Object so neither `agy.exe`
/// nor any MCP child process can flash a console window or linger after exit/timeout.
fn run(exe: &Path, args: &[&str]) -> Option<String> {
    unsafe {
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: TRUE,
        };
        let mut r_pipe = HANDLE::default();
        let mut w_pipe = HANDLE::default();
        CreatePipe(&mut r_pipe, &mut w_pipe, Some(&sa), 0).ok()?;
        let _ = SetHandleInformation(r_pipe, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
        let w_pipe = OwnedHandle(w_pipe);
        // Transfer read end to File so it closes automatically when the reader thread ends
        let mut out_file = File::from_raw_handle(r_pipe.0 as _);

        let nul_in = CreateFileW(
            w!("NUL"),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            Some(&sa),
            OPEN_EXISTING,
            Default::default(),
            None,
        )
        .ok()
        .map(OwnedHandle);
        let nul_err = CreateFileW(
            w!("NUL"),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            Some(&sa),
            OPEN_EXISTING,
            Default::default(),
            None,
        )
        .ok()
        .map(OwnedHandle);

        let job = CreateJobObjectW(None, PCWSTR::null()).ok().map(OwnedHandle);
        if let Some(ref j) = job {
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let _ = SetInformationJobObject(
                j.0,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
        }

        let mut desktop = hidden_desktop().then(|| wide_z(HIDDEN_DESKTOP));
        let si = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: desktop.as_mut().map_or(PWSTR::null(), |d| PWSTR(d.as_mut_ptr())),
            dwFlags: STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW,
            wShowWindow: SW_HIDE.0 as u16,
            hStdInput: nul_in.as_ref().map_or(HANDLE::default(), |h| h.0),
            hStdOutput: w_pipe.0,
            hStdError: nul_err.as_ref().map_or(HANDLE::default(), |h| h.0),
            ..Default::default()
        };

        let mut cmdline = format!("\"{}\"", exe.to_string_lossy());
        for a in args {
            cmdline.push(' ');
            cmdline.push_str(a);
        }
        let mut cmd_w = wide_z(&cmdline);
        let app_w = wide_z(&exe.to_string_lossy());
        let cwd_w = std::env::var_os("USERPROFILE").map(|p| wide_z(&p.to_string_lossy()));

        let mut pi = PROCESS_INFORMATION::default();
        let created = CreateProcessW(
            PCWSTR(app_w.as_ptr()),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_NO_WINDOW | CREATE_SUSPENDED,
            None,
            cwd_w.as_ref().map_or(PCWSTR::null(), |c| PCWSTR(c.as_ptr())),
            &si,
            &mut pi,
        );
        // Drop parent's copy of the write end right away so EOF fires once child tree exits
        drop(w_pipe);
        drop(nul_in);
        drop(nul_err);
        if created.is_err() {
            return None;
        }
        let proc = OwnedHandle(pi.hProcess);
        let thread = OwnedHandle(pi.hThread);
        if let Some(ref j) = job {
            let _ = AssignProcessToJobObject(j.0, proc.0);
        }
        ResumeThread(thread.0);

        let reader = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = out_file.read_to_string(&mut s);
            s
        });

        let waited = WaitForSingleObject(proc.0, TIMEOUT_MS);
        let mut exit_code = 1u32;
        let ok = waited == WAIT_OBJECT_0 && GetExitCodeProcess(proc.0, &mut exit_code).is_ok() && exit_code == 0;
        if !ok {
            let _ = TerminateProcess(proc.0, 1);
        }
        // Closing the Job kills any lingering MCP child (e.g. node.exe) holding the pipe open
        drop(job);
        drop(thread);
        drop(proc);

        let s = reader.join().ok()?;
        ok.then_some(s)
    }
}

/// `{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"buckets":[
/// {"id":"gemini-5h","remaining_fraction":0.25,"reset_time":"2026-12-02T14:00:00Z"}, ...]}]}}}`
fn parse(json: &str) -> Option<Quota> {
    if field(json, "status") != Some("SUCCESS") {
        return None;
    }
    let mut q = Quota::default();
    // Buckets are the only objects with nothing nested in them: take each `{...}` without inner braces
    let mut pos = 0;
    while let Some(off) = json[pos..].find('}') {
        let end = pos + off;
        if let Some(start) = json[..end].rfind('{').filter(|&s| s >= pos) {
            bucket(&json[start..=end], &mut q);
        }
        pos = end + 1;
    }
    (q != Quota::default()).then_some(q)
}

fn bucket(obj: &str, q: &mut Quota) {
    let Some((group, kind)) = field(obj, "id").and_then(|id| id.rsplit_once('-')) else { return };
    let g = match group {
        "gemini" => &mut q.gemini,
        "3p" => &mut q.other,
        _ => return,
    };
    let slot = match kind {
        "5h" => &mut g[0],
        "weekly" => &mut g[1],
        _ => return,
    };
    if field(obj, "disabled") == Some("true") {
        return;
    }
    let Some(remaining) = field(obj, "remaining_fraction")
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|v| (0.0..=1.0).contains(v))
    else {
        return;
    };
    let reset = field(obj, "reset_time").and_then(unix_time);
    *slot = Some(Window { remaining, reset });
}

/// Raw value of the first `"key": value`: a string's contents, or a number or literal as written.
fn field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let i = json.find(&format!("\"{key}\""))? + key.len() + 2;
    let v = json[i..].trim_start().strip_prefix(':')?.trim_start();
    match v.strip_prefix('"') {
        Some(s) => s.get(..s.find('"')?),
        None => v.get(..v.find([',', '}', ']', ' ', '\r', '\n']).unwrap_or(v.len())),
    }
}

/// "2026-12-02T14:00:00Z" (UTC, as the CLI writes it) to Unix seconds.
fn unix_time(s: &str) -> Option<u64> {
    let n = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, mo, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let (h, mi, sec) = (n(11, 13)?, n(14, 16)?, n(17, 19)?);
    // Days since 1970-01-01 (Howard Hinnant's days_from_civil)
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((mo + 9) % 12) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + sec).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from real `agy usage --json` output (CLI 1.6.0).
    const SAMPLE: &str = r#"{"conversation_id":"","status":"SUCCESS","usage":{"input_tokens":0,"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","description":"It will fully refresh in 6 days, 20 hours.","window":"weekly","remaining_fraction":0.9789588451385498,"reset_time":"2026-12-25T11:50:38Z"},{"id":"gemini-5h","window":"5h","remaining_fraction":0.9215699434280396,"reset_time":"2026-12-18T16:26:26Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","remaining_fraction":0.6069672703742981,"reset_time":"2026-12-25T14:25:01Z"},{"id":"3p-5h","remaining_fraction":1}]}]}}}"#;

    #[test]
    fn parses_real_output() {
        let q = parse(SAMPLE).unwrap();
        let g5 = q.gemini[0].unwrap();
        assert!((g5.remaining - 0.9216).abs() < 1e-3);
        assert_eq!(g5.reset, Some(1_797_611_186));
        assert!(q.gemini[1].is_some());
        // An untouched window has no reset_time
        assert_eq!(q.other[0], Some(Window { remaining: 1.0, reset: None }));
        assert!((q.other[1].unwrap().remaining - 0.607).abs() < 1e-3);
        assert!(parse(r#"{"status":"ERROR"}"#).is_none());
    }

    #[test]
    fn binding_picks_the_limit_with_less_left() {
        let q = parse(SAMPLE).unwrap();
        let now = 1_797_611_186 - 3600;
        let (left, reset) = binding(&q.gemini, now).unwrap();
        assert_eq!((left.round(), reset), (92.0, Some(3600)));
        // Past its reset time the five-hour window counts as full, so the weekly one binds
        let (left, _) = binding(&q.gemini, 1_797_611_186).unwrap();
        assert_eq!(left.round(), 98.0);
        assert_eq!(countdown(3600), "1h00m");
        assert_eq!(countdown(59), "1m");
        assert_eq!(countdown(2 * 86_400 + 5 * 3600), "2d5h");
    }

    #[test]
    fn record_tracks_history_up_to_cap() {
        let q = parse(SAMPLE).unwrap();
        let mut s = State::new();
        let t = 1_797_611_186 - 600;
        for i in 0..70 {
            record(&mut s, Some(q), t + i);
        }
        assert_eq!(s.hist[0][0].len(), crate::metrics::HISTORY_LEN);
        assert_eq!(s.hist[1][1].len(), crate::metrics::HISTORY_LEN);
        assert_eq!(s.updated_at, Some(t + 69));
    }
}
