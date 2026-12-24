//! Antigravity model quota, read from the Antigravity CLI (`agy usage --json`, v1.5.22+), which
//! shares its sign-in with the Antigravity App. Polled on a worker thread; the bar reads the last
//! result when it paints.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, SYSTEMTIME};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};

use crate::metrics::{push, Ring};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TIMEOUT: Duration = Duration::from_secs(15);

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

#[derive(Clone, Copy, Default)]
pub struct TokenBucket {
    pub start_m: u8,
    pub start_d: u8,
    pub end_m: u8,
    pub end_d: u8,
    /// input + cache_read + output
    pub total: u64,
    /// input + output (excluding cache_read)
    pub direct: u64,
}

#[derive(Clone, Copy, Default)]
pub struct TokenStats {
    /// Last 7 local days: oldest (today - 6) .. newest (today).
    pub days: [TokenBucket; 7],
    /// Last 4 local calendar weeks (Monday..Sunday): oldest .. current week.
    pub weeks: [TokenBucket; 4],
}

impl TokenStats {
    pub fn today(&self) -> TokenBucket {
        self.days[6]
    }

    pub fn this_week(&self) -> TokenBucket {
        self.weeks[3]
    }

    pub fn sum_total(buckets: &[TokenBucket]) -> u64 {
        buckets.iter().map(|b| b.total).sum()
    }

    pub fn sum_direct(buckets: &[TokenBucket]) -> u64 {
        buckets.iter().map(|b| b.direct).sum()
    }
}

#[derive(Clone)]
pub struct State {
    pub quota: Option<Quota>,
    pub updated_at: Option<u64>,
    /// Remaining % (0..100) over the last 60 polls: [group (0=gemini, 1=other)][window (0=5h, 1=weekly)].
    pub hist: [[Ring; 2]; 2],
    pub tokens: TokenStats,
}

impl State {
    const fn new() -> Self {
        const EMPTY: TokenBucket = TokenBucket { start_m: 0, start_d: 0, end_m: 0, end_d: 0, total: 0, direct: 0 };
        Self {
            quota: None,
            updated_at: None,
            hist: [[Ring::new(), Ring::new()], [Ring::new(), Ring::new()]],
            tokens: TokenStats { days: [EMPTY; 7], weeks: [EMPTY; 4] },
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
        let tok = scan_tokens(t);
        if let Ok(mut s) = STATE.lock() {
            record(&mut s, q, t);
            s.tokens = tok;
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

struct Job(HANDLE);

impl Job {
    fn new(child_handle: HANDLE) -> Option<Self> {
        unsafe {
            let h = CreateJobObjectW(None, PCWSTR::null()).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let _ = SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            let _ = AssignProcessToJobObject(h, child_handle);
            Some(Self(h))
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Run without a console window, with CLI/MCP auto-updaters disabled so nothing spawns a detached
/// console (which Windows 11 delegates to Windows Terminal on the visible desktop). A kill-on-close
/// Job Object terminates the whole child tree (including MCP servers) on exit or timeout.
fn run(exe: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env("NO_UPDATE_NOTIFIER", "1")
        .env("npm_config_update_notifier", "false")
        .creation_flags(CREATE_NO_WINDOW);
    if let Some(home) = std::env::var_os("USERPROFILE") {
        cmd.current_dir(home);
    }
    let mut child = cmd.spawn().ok()?;
    let _job = Job::new(HANDLE(child.as_raw_handle()));
    // Read on another thread so a full pipe can't stall the child while we wait for it
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    // Close Job before joining reader so any lingering MCP child holding stdout is terminated first
    drop(_job);
    let s = reader.join().ok()?;
    status.success().then_some(s)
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

/// Days since 1970-01-01 (Howard Hinnant's days_from_civil).
fn days_from_civil(y: i64, mo: i64, d: i64) -> i64 {
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((mo + 9) % 12) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// Inverse of `days_from_civil`: returns (month 1..12, day 1..31).
fn civil_from_days(z: i64) -> (u8, u8) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (m as u8, d as u8)
}

fn systemtime_to_unix(st: SYSTEMTIME) -> i64 {
    days_from_civil(st.wYear as i64, st.wMonth as i64, st.wDay as i64) * 86_400
        + st.wHour as i64 * 3600
        + st.wMinute as i64 * 60
        + st.wSecond as i64
}

fn local_offset_secs() -> i64 {
    unsafe {
        let local = GetLocalTime();
        let utc = GetSystemTime();
        // Round to nearest minute so a 1-second boundary tick between the two calls can't skew it
        ((systemtime_to_unix(local) - systemtime_to_unix(utc) + 30) / 60) * 60
    }
}

/// "2026-12-02T14:00:00Z" (UTC, as the CLI writes it) to Unix seconds.
fn unix_time(s: &str) -> Option<u64> {
    let n = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, mo, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let (h, mi, sec) = (n(11, 13)?, n(14, 16)?, n(17, 19)?);
    u64::try_from(days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec).ok()
}

type TranscriptCache = HashMap<PathBuf, (u64, Option<SystemTime>, Vec<(i64, u64, u64)>)>;
static TRANSCRIPT_CACHE: Mutex<Option<TranscriptCache>> = Mutex::new(None);

/// Parse one JSONL line from Antigravity's `transcript.jsonl`.
/// Returns `(utc_unix_secs, total_tokens, direct_tokens)` for `PLANNER_RESPONSE` rows.
fn parse_transcript_line(line: &str) -> Option<(u64, u64, u64)> {
    // Metadata & token counts sit at the start of the JSON object, before thinking/content prose
    let mut cut = line.len().min(512);
    while !line.is_char_boundary(cut) {
        cut -= 1;
    }
    let head = &line[..cut];
    if !head.contains("\"PLANNER_RESPONSE\"") {
        return None;
    }
    let ts = field(head, "created_at").and_then(unix_time)?;
    let num = |k| field(head, k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let input = num("input_tokens");
    let cache_read = num("cache_read_tokens");
    let output = num("output_tokens");
    let direct = input.saturating_add(output);
    let total = direct.saturating_add(cache_read);
    (total > 0).then_some((ts, total, direct))
}

/// Scan local Antigravity `transcript.jsonl` logs for the last 7 local days and 4 calendar weeks
/// (Mon..Sun), caching unchanged files by `(len, mtime)` so subsequent polls only re-read active chats.
fn scan_tokens(now_utc: u64) -> TokenStats {
    let offset = local_offset_secs();
    let today = (now_utc as i64 + offset).div_euclid(86_400);
    let start_day = today - 6;
    // 1970-01-01 (day 0) was Thursday (Mon=0..Sun=6 -> 3)
    let cur_monday = today - (today + 3).rem_euclid(7);
    let first_monday = cur_monday - 21;

    let mut stats = TokenStats::default();
    for i in 0..7 {
        let (m, d) = civil_from_days(start_day + i as i64);
        stats.days[i] = TokenBucket { start_m: m, start_d: d, end_m: m, end_d: d, total: 0, direct: 0 };
    }
    for w in 0..4 {
        let ws = first_monday + w as i64 * 7;
        let (sm, sd) = civil_from_days(ws);
        let (em, ed) = civil_from_days(ws + 6);
        stats.weeks[w] = TokenBucket { start_m: sm, start_d: sd, end_m: em, end_d: ed, total: 0, direct: 0 };
    }

    let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) else {
        return stats;
    };
    let cutoff = SystemTime::now().checked_sub(Duration::from_secs(35 * 86_400));
    let mut cache_guard = match TRANSCRIPT_CACHE.lock() {
        Ok(g) => g,
        Err(_) => return stats,
    };
    let cache = cache_guard.get_or_insert_with(HashMap::new);

    for rel in [r".gemini\antigravity\brain", r".gemini\antigravity-cli\brain"] {
        let Ok(dirs) = std::fs::read_dir(home.join(rel)) else { continue };
        for entry in dirs.flatten() {
            let path = entry.path().join(r".system_generated\logs\transcript.jsonl");
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            let mtime = meta.modified().ok();
            if let (Some(c), Some(m)) = (cutoff, mtime) {
                if m < c {
                    continue;
                }
            }
            let len = meta.len();
            let needs_parse = match cache.get(&path) {
                Some((clen, cmtime, _)) => *clen != len || *cmtime != mtime,
                None => true,
            };
            if needs_parse {
                let mut by_day: HashMap<i64, (u64, u64)> = HashMap::new();
                if let Ok(f) = File::open(&path) {
                    for line in BufReader::new(f).lines().map_while(Result::ok) {
                        if let Some((ts, total, direct)) = parse_transcript_line(&line) {
                            let d = (ts as i64 + offset).div_euclid(86_400);
                            let e = by_day.entry(d).or_default();
                            e.0 = e.0.saturating_add(total);
                            e.1 = e.1.saturating_add(direct);
                        }
                    }
                }
                let rows: Vec<_> = by_day.into_iter().map(|(d, (t, dir))| (d, t, dir)).collect();
                cache.insert(path.clone(), (len, mtime, rows));
            }
            if let Some((_, _, rows)) = cache.get(&path) {
                for &(d, total, direct) in rows {
                    if (start_day..=today).contains(&d) {
                        let slot = &mut stats.days[(d - start_day) as usize];
                        slot.total = slot.total.saturating_add(total);
                        slot.direct = slot.direct.saturating_add(direct);
                    }
                    if (first_monday..cur_monday + 7).contains(&d) {
                        let slot = &mut stats.weeks[((d - first_monday) / 7) as usize];
                        slot.total = slot.total.saturating_add(total);
                        slot.direct = slot.direct.saturating_add(direct);
                    }
                }
            }
        }
    }
    stats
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

    #[test]
    fn parses_transcript_line_and_civil_dates() {
        let line = r#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-18T14:25:05Z","model":"claude-opus-5-5-high","input_tokens":1260,"cache_read_tokens":25916,"output_tokens":276,"thinking":"中文測試"}"#;
        let (ts, total, direct) = parse_transcript_line(line).unwrap();
        assert_eq!(direct, 1536);
        assert_eq!(total, 27_452);
        assert_eq!(civil_from_days((ts as i64 + 8 * 3600).div_euclid(86_400)), (12, 18));
        assert!(parse_transcript_line(r#"{"type":"USER_INPUT","content":"\"input_tokens\":999"}"#).is_none());
    }
}
