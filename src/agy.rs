//! Antigravity model quota, read from the Antigravity CLI (`agy usage --json`, v1.5.22+), which
//! shares its sign-in with the Antigravity App. Polled on a worker thread; the bar reads the last
//! result when it paints.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

static QUOTA: Mutex<Option<Quota>> = Mutex::new(None);
static BUSY: AtomicBool = AtomicBool::new(false);

/// Last result; None if the CLI is missing, signed out, or failed.
pub fn quota() -> Option<Quota> {
    *QUOTA.lock().ok()?
}

/// Ask the CLI on a worker thread. The bar repaints every second and picks the result up.
pub fn refresh_async() {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        let q = fetch();
        if let Ok(mut slot) = QUOTA.lock() {
            *slot = q;
        }
        BUSY.store(false, Ordering::SeqCst);
    });
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Remaining percent of the group's limit that runs out first, and seconds until it resets.
/// A window past its reset time counts as full again until the next poll.
pub fn binding(g: &Group, now: u64) -> Option<(f32, Option<u64>)> {
    g.iter()
        .flatten()
        .map(|w| match w.reset {
            Some(r) if r <= now => (100.0, None),
            r => (w.remaining * 100.0, r.map(|r| r - now)),
        })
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

fn fetch() -> Option<Quota> {
    let exe = find_cli()?;
    // Releases before 1.5.22 take an unknown subcommand as a prompt to the model
    let v = run(&exe, &["--version"])?;
    let v = v.split_whitespace().find(|t| t.starts_with(|c: char| c.is_ascii_digit()))?;
    if crate::update::parse(v) < (1, 5, 22) {
        return None;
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

/// Run without a console window; stdout if it exits with 0 within the timeout.
fn run(exe: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    if let Some(home) = std::env::var_os("USERPROFILE") {
        cmd.current_dir(home);
    }
    let mut child = cmd.spawn().ok()?;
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
}
