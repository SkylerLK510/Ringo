//! Schedules Ringo owns: one-shot (5.3), repeating with mandatory bounds (5.4), and closed-Ringo execution via the
//! user's OS timer (5.5: launchd on macOS, a systemd user timer on Linux; on Windows Ringo has to be open).
//!
//! No thread sleeps waiting for schedules. An open shell gives `next_poll_wait` the next due time, and closed-Ringo runs start `ringo schedule run` once at the earliest due time, run what is due, re-arm, and exit.

use crate::state_file;
use crate::{Agent, Mode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Maximum delay for which a missed schedule still runs once as "late".
pub const LATE_WINDOW_SECS: i64 = 12 * 3600;
/// A run that starts within this long of its time is on time: the system's timers know whole minutes only.
pub const ON_TIME_SECS: i64 = 120;
/// How many finished schedules, and how many results nobody looked at yet, are kept.
const KEEP_FINISHED: usize = 20;
const KEEP_CLOSED_RUNS: usize = 50;
/// Default end bounds for repeating schedules (whichever comes first).
pub const DEFAULT_MAX_RUNS: u32 = 10;
pub const DEFAULT_MAX_DAYS: u32 = 7;
/// Hard ceilings so even explicit overrides remain bounded.
pub const MAX_RUNS_LIMIT: u32 = 1000;
pub const MAX_DAYS_LIMIT: u32 = 365;
/// Consecutive failures before a repeating schedule stops itself.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;
/// Default per-run wall timeout when Ringo is closed (30 minutes).
pub const DEFAULT_CLOSED_TIMEOUT_SECS: u64 = 30 * 60;
/// File name inside Ringo's state root.
pub const SCHEDULES_FILE: &str = "schedules.json";
/// File name storing the result of the latest `/schedule check`.
pub const CHECK_FILE: &str = "schedule-check.json";
/// macOS launchd job label for Ringo's single per-user schedule timer.
pub const LAUNCHD_LABEL: &str = "com.ringo.schedule";

/// Calendar date + clock minute in local wall time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LocalDateTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    /// 0 = Sunday, 1 = Monday, ..., 6 = Saturday.
    pub weekday: u8,
}

impl LocalDateTime {
    pub fn is_weekday(&self) -> bool {
        (1..=5).contains(&self.weekday)
    }

    pub fn ymd_hm(&self) -> (i32, u8, u8, u8, u8) {
        (self.year, self.month, self.day, self.hour, self.minute)
    }
}

/// Timezone abstraction so tests can inject deterministic DST transitions and clock jumps.
pub trait WallTz {
    fn local_at(&self, unix_secs: i64) -> LocalDateTime;
}

/// The operating system's current local timezone (`localtime_r`, `localtime_s` on Windows).
pub struct SystemTz;

impl WallTz for SystemTz {
    fn local_at(&self, unix_secs: i64) -> LocalDateTime {
        // SAFETY: `tm` holds only numbers (and on Unix a pointer that is not read), so all zeros is a value of it.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let t = unix_secs as libc::time_t;
        // SAFETY: `t` and `tm` are valid local values, and both functions are thread-safe.
        #[cfg(unix)]
        let known = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
        #[cfg(windows)]
        let known = unsafe { libc::localtime_s(&mut tm, &t) == 0 };
        if known {
            return LocalDateTime {
                year: tm.tm_year + 1900,
                month: (tm.tm_mon + 1) as u8,
                day: tm.tm_mday as u8,
                hour: tm.tm_hour as u8,
                minute: tm.tm_min as u8,
                second: tm.tm_sec.clamp(0, 59) as u8,
                weekday: tm.tm_wday as u8,
            };
        }
        utc_from_unix(unix_secs)
    }
}

/// Pure UTC conversion (Howard Hinnant's civil-from-days algorithm) for fallbacks and deterministic tests.
pub fn utc_from_unix(unix_secs: i64) -> LocalDateTime {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + i64::from(m <= 2)) as i32;
    let weekday = (days + 4).rem_euclid(7) as u8; // 1970-01-01 was Thursday (4)
    LocalDateTime {
        year,
        month: m as u8,
        day: d as u8,
        hour: (secs_of_day / 3600) as u8,
        minute: ((secs_of_day % 3600) / 60) as u8,
        second: (secs_of_day % 60) as u8,
        weekday,
    }
}

/// Pure civil-date to UTC epoch seconds (seconds = 0).
pub fn unix_from_utc_ymd_hm(year: i32, month: u8, day: u8, hour: u8, minute: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60
}

pub fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            if leap { 29 } else { 28 }
        }
        _ => 30,
    }
}

pub fn next_date(year: i32, month: u8, day: u8) -> (i32, u8, u8) {
    if day < days_in_month(year, month) {
        (year, month, day + 1)
    } else if month < 12 {
        (year, month + 1, 1)
    } else {
        (year + 1, 1, 1)
    }
}

/// Resolve a local wall-clock `(year, month, day, hour, minute)` to a UTC epoch timestamp:
/// - If DST skips the minute (gap): returns the next minute that exists.
/// - If DST repeats the minute (fold): returns the first (earliest) occurrence so it runs once.
pub fn resolve_local_minute(tz: &impl WallTz, year: i32, month: u8, day: u8, hour: u8, minute: u8) -> i64 {
    let target = (year, month, day, hour, minute);
    let approx = unix_from_utc_ymd_hm(year, month, day, hour, minute);
    // Search +/- 16 hours minute-by-minute (covers all real-world timezone offsets and DST transitions).
    // Step coarsely by 15 minutes first to stay fast, then refine minute-by-minute.
    let start = approx - 16 * 3600;
    let end = approx + 16 * 3600;
    let mut prev_lt = false;
    let mut probe = start;
    while probe <= end {
        let local = tz.local_at(probe).ymd_hm();
        if local == target {
            // Walk backward up to 30m in case an earlier minute matched.
            let mut first = probe;
            let mut back = probe - 60;
            while back >= start {
                if tz.local_at(back).ymd_hm() == target {
                    first = back;
                }
                back -= 60;
            }
            return first;
        }
        if local > target && prev_lt {
            // Crossed `target` inside `(probe - 900, probe]` — find exact first minute >= target.
            let mut t = (probe - 900).max(start);
            while t <= probe {
                if tz.local_at(t).ymd_hm() >= target {
                    return t;
                }
                t += 60;
            }
        }
        prev_lt = local < target;
        probe += 900;
    }
    approx
}

/// Next local timestamp strictly after `after_unix` matching `hour:minute` (optionally weekdays only).
pub fn next_daily_time(tz: &impl WallTz, after_unix: i64, hour: u8, minute: u8, weekdays_only: bool) -> i64 {
    let cur = tz.local_at(after_unix);
    let (mut y, mut m, mut d) = (cur.year, cur.month, cur.day);
    for _ in 0..10 {
        let candidate = resolve_local_minute(tz, y, m, d, hour, minute);
        let dt = tz.local_at(candidate);
        if candidate > after_unix && (!weekdays_only || dt.is_weekday()) {
            return candidate;
        }
        (y, m, d) = next_date(y, m, d);
    }
    after_unix + 86_400
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// How a schedule fires.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Cadence {
    Once,
    EverySecs { secs: u64 },
    WeekdayAt { hour: u8, minute: u8 },
}

impl Cadence {
    pub fn is_repeating(&self) -> bool {
        !matches!(self, Self::Once)
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Once => "once".into(),
            Self::EverySecs { secs } => format!("every {}", fmt_interval(*secs)),
            Self::WeekdayAt { hour, minute } => format!("every weekday {hour:02}:{minute:02}"),
        }
    }

    pub fn next_after(&self, tz: &impl WallTz, from_unix: i64) -> Option<i64> {
        match self {
            Self::Once => None,
            Self::EverySecs { secs } => Some(from_unix.saturating_add((*secs).max(60) as i64)),
            Self::WeekdayAt { hour, minute } => Some(next_daily_time(tz, from_unix, *hour, *minute, true)),
        }
    }
}

/// Lifecycle state of a schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleStatus {
    Active,
    Running,
    Done,
    Missed,
    Interrupted,
    Stopped,
}

impl ScheduleStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Running => "running",
            Self::Done => "done",
            Self::Missed => "missed",
            Self::Interrupted => "interrupted",
            Self::Stopped => "stopped",
        }
    }
}

/// Effective mode stored on a schedule: never `full`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleMode {
    Read,
    Ask,
    Auto,
}

impl ScheduleMode {
    /// Clamp a session mode into a schedule mode (`Full` is clamped down to `Ask`).
    pub fn from_session(mode: Mode) -> Self {
        match mode {
            Mode::Read => Self::Read,
            Mode::Ask | Mode::Full => Self::Ask,
            Mode::Auto => Self::Auto,
        }
    }

    pub fn to_session(self) -> Mode {
        match self {
            Self::Read => Mode::Read,
            Self::Ask => Mode::Ask,
            Self::Auto => Mode::Auto,
        }
    }

    /// The less permissive of the schedule's saved mode and the shell's current mode (never `full`).
    pub fn effective_with(self, current: Mode) -> Mode {
        let cur = Self::from_session(current);
        let rank = |m: Self| match m {
            Self::Read => 0,
            Self::Ask => 1,
            Self::Auto => 2,
        };
        if rank(self) <= rank(cur) {
            self.to_session()
        } else {
            cur.to_session()
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Ask => "ask",
            Self::Auto => "auto",
        }
    }
}

/// One persisted schedule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub id: u64,
    pub repo: PathBuf,
    pub agent: String,
    pub text: String,
    pub cadence: Cadence,
    pub mode: ScheduleMode,
    pub status: ScheduleStatus,
    pub created_at: i64,
    pub due_at: i64,
    /// Required end bound for repeating schedules (also set for one-shots via `max_runs = 1`).
    pub max_runs: u32,
    /// Required wall-clock deadline for repeating schedules.
    pub ends_at: Option<i64>,
    pub runs_started: u32,
    pub runs_finished: u32,
    pub skipped: u32,
    pub consecutive_failures: u32,
    /// Total reported tokens across runs; `None` stays `unknown` (never `0`).
    pub tokens_used: Option<u64>,
    /// True if at least one run reported unknown tokens.
    #[serde(default)]
    pub tokens_partial: bool,
    pub last_fired_at: Option<i64>,
    pub last_note: Option<String>,
    /// Set under the lock before launching a run; used to detect crashes and overlaps.
    pub running_pid: Option<u32>,
    /// True if the currently running or most recent run started late after sleep/downtime.
    #[serde(default)]
    pub last_late: bool,
    /// Bare environment snapshot from creation time (5.5): only `PATH` and full agent executable paths.
    #[serde(default)]
    pub saved_path: Option<String>,
    #[serde(default)]
    pub agent_paths: BTreeMap<String, PathBuf>,
    /// Per-run wall timeout for closed-Ringo execution (seconds).
    #[serde(default = "default_closed_timeout")]
    pub closed_timeout_secs: u64,
}

fn default_closed_timeout() -> u64 {
    DEFAULT_CLOSED_TIMEOUT_SECS
}

impl Schedule {
    pub fn tokens_label(&self) -> String {
        match (self.tokens_used, self.tokens_partial) {
            (None, _) => "unknown".into(),
            (Some(n), false) => crate::parse::fmt_tokens(n),
            (Some(n), true) => format!("{}+ (partial)", crate::parse::fmt_tokens(n)),
        }
    }

    pub fn add_tokens(&mut self, reported: Option<u64>) {
        match reported {
            Some(n) => {
                self.tokens_used = Some(self.tokens_used.unwrap_or(0).saturating_add(n));
            }
            None => {
                self.tokens_partial = true;
            }
        }
    }

    pub fn is_expired(&self, _now: i64) -> bool {
        if self.runs_started >= self.max_runs {
            return true;
        }
        // Compare the scheduled slot itself against `ends_at` (inclusive), so `every 1d --days 1` gets 1 run and `every 1d` gets 7.
        self.ends_at.is_some_and(|end| self.due_at > end)
    }

    pub fn repo_matches(&self, repo: &Path) -> bool {
        self.repo == repo
    }
}

/// Summary left behind by a closed-Ringo run so the next shell in that folder can show it and offer `/diff`/`/apply`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedRunSummary {
    pub schedule_id: u64,
    pub repo: PathBuf,
    pub agent: String,
    pub finished_at: i64,
    pub status: String,
    pub late: bool,
    pub needed_you: Option<String>,
    pub worktree: Option<PathBuf>,
    pub base: Option<String>,
    pub job_dir: Option<PathBuf>,
    pub tokens_used: Option<u64>,
}

/// What `/schedule check` was asked in: a timer starts Ringo in no folder and with a bare `PATH`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRequest {
    pub repo: PathBuf,
    pub saved_path: Option<String>,
    pub agent_paths: BTreeMap<String, PathBuf>,
}

impl CheckRequest {
    pub fn here(repo: &Path) -> Self {
        Self {
            repo: repo.to_path_buf(),
            saved_path: std::env::var("PATH").ok(),
            agent_paths: snapshot_agent_paths(),
        }
    }
}

/// Persisted store for all schedules on this machine (for one user).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ScheduleStore {
    pub next_id: u64,
    #[serde(default)]
    pub schedules: Vec<Schedule>,
    #[serde(default)]
    pub closed_runs: Vec<ClosedRunSummary>,
    #[serde(default)]
    pub closed_timer_consent: bool,
    /// Separate consent for the zero-model-call check timer so approving `/schedule check` never authorizes model runs.
    #[serde(default)]
    pub check_timer_consent: bool,
    #[serde(default)]
    pub closed_timer_enabled: bool,
    #[serde(default)]
    pub check_request: Option<CheckRequest>,
}

pub fn store_path(state_root: &Path) -> PathBuf {
    state_root.join(SCHEDULES_FILE)
}

pub fn check_path(state_root: &Path) -> PathBuf {
    state_root.join(CHECK_FILE)
}

pub fn load_store(state_root: &Path) -> Result<ScheduleStore, String> {
    let path = store_path(state_root);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("could not read {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ScheduleStore {
            next_id: 1,
            ..Default::default()
        }),
        Err(e) => Err(format!("could not read {}: {e}", path.display())),
    }
}

fn save_store(state_root: &Path, store: &ScheduleStore) -> Result<(), String> {
    let path = store_path(state_root);
    let data = serde_json::to_vec_pretty(store).map_err(|e| e.to_string())?;
    state_file::replace(&path, &data).map_err(|e| format!("could not write {}: {e}", path.display()))
}

pub fn with_store_mut<T>(
    state_root: &Path,
    f: impl FnOnce(&mut ScheduleStore) -> Result<T, String>,
) -> Result<T, String> {
    let path = store_path(state_root);
    let _lock = state_file::lock(&path).map_err(|e| format!("could not lock {}: {e}", path.display()))?;
    let mut store = load_store(state_root)?;
    if store.next_id == 0 {
        store.next_id = store.schedules.iter().map(|s| s.id).max().unwrap_or(0) + 1;
    }
    let before = serde_json::to_value(&store).ok();
    let out = f(&mut store)?;
    if before.is_none() || serde_json::to_value(&store).ok() != before {
        save_store(state_root, &store)?;
    }
    Ok(out)
}

/// What happened when checking a single schedule against `now`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// Claimed and marked `Running` under the lock BEFORE launching the call.
    Run { schedule: Box<Schedule>, late: bool },
    /// Skipped because a previous run is still alive.
    SkippedOverlap(u64),
    /// Marked `Interrupted` because the previous run's process died without finishing.
    Interrupted(u64),
    /// Marked `Missed` because it is more than 12 hours past due (or past its next slot).
    Missed(u64),
    /// Marked `Stopped` because the project folder no longer exists.
    FolderMissing(u64),
}

/// Decide whether a due schedule runs late, is skipped as missed, or advances past several missed occurrences.
/// Within 12 hours and before its next occurrence: one run marked late. Else marked missed (still advances a
/// repeating schedule to its next future occurrence so it does not burst).
pub fn evaluate_due(schedule: &Schedule, tz: &impl WallTz, now: i64) -> Option<(bool, Option<i64>)> {
    if now < schedule.due_at {
        return None;
    }
    let late_by = now - schedule.due_at;
    let next_from_due = schedule.cadence.next_after(tz, schedule.due_at);
    let mut next_future = next_from_due;
    while let Some(nf) = next_future {
        if nf > now {
            break;
        }
        next_future = schedule.cadence.next_after(tz, nf);
    }
    if late_by <= ON_TIME_SECS {
        return Some((false, next_future));
    }
    // Within 12 hours, collapse one or more missed slots into a single late run (advancing to the next future slot).
    if late_by <= LATE_WINDOW_SECS {
        return Some((true, next_future));
    }
    None
}

/// The file a process that runs schedules holds locked while it is there. A number alone would not do: `/restart` keeps
/// it, and after a reboot it is another program's.
fn runner_lock_path(state_root: &Path, pid: u32) -> PathBuf {
    state_root.join("schedule-runners").join(format!("{pid}.lock"))
}

/// Taken once by a process before it claims anything, and held for as long as it runs.
pub fn acquire_runner_lock(state_root: &Path) -> Result<File, String> {
    let path = runner_lock_path(state_root, std::process::id());
    let said = |e: std::io::Error| format!("could not lock {}: {e}", path.display());
    let file = open_lock(&path).map_err(said)?;
    file.lock().map_err(said)?;
    Ok(file)
}

/// Whether the process that claimed a run as `pid` is still there.
pub fn runner_alive(state_root: &Path, pid: u32) -> bool {
    let path = runner_lock_path(state_root, pid);
    if !is_locked(&path) {
        let _ = fs::remove_file(&path);
        return false;
    }
    true
}

fn open_lock(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        crate::private_dir(parent).map_err(std::io::Error::other)?;
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

/// Whether anyone holds this lock file. One that cannot be read counts as held: a run is then left alone.
fn is_locked(path: &Path) -> bool {
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    match opts.open(path) {
        Ok(file) => file.try_lock().is_err(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Context passed to `claim_next_due` so callers stay concise and testable with fake clocks/checks.
pub struct ClaimRequest<'a, Tz: WallTz> {
    pub repo_filter: Option<&'a Path>,
    pub tz: &'a Tz,
    pub now: i64,
    pub pid: u32,
}

/// Claim at most one due schedule for `req.repo_filter` (or any folder when `None`) under the state lock.
/// Marks it `Running` with `running_pid` and bumps `runs_started` BEFORE returning, so no crash or second shell can
/// ever run the same slot twice.
pub fn claim_next_due<Tz: WallTz>(
    state_root: &Path,
    req: ClaimRequest<'_, Tz>,
    is_exhausted: impl Fn(&str) -> bool,
    is_folder_locked: impl Fn(&Path) -> bool,
    alive_check: impl Fn(u32) -> bool,
) -> Result<Vec<ClaimOutcome>, String> {
    let ClaimRequest {
        repo_filter,
        tz,
        now,
        pid,
    } = req;
    with_store_mut(state_root, |store| {
        let mut outcomes = Vec::new();
        // First pass: detect dead `Running` entries from crashes and mark them interrupted (never re-run).
        for s in &mut store.schedules {
            if repo_filter.is_some_and(|r| !s.repo_matches(r)) {
                continue;
            }
            if s.status == ScheduleStatus::Running {
                let alive = s.running_pid.is_some_and(&alive_check);
                if !alive {
                    interrupt(s, now);
                    outcomes.push(ClaimOutcome::Interrupted(s.id));
                }
            }
        }
        // Second pass: claim due active schedules (at most one run per repo at a time).
        let mut claimed_one = false;
        for s in &mut store.schedules {
            if repo_filter.is_some_and(|r| !s.repo_matches(r)) {
                continue;
            }
            if s.status == ScheduleStatus::Running && now >= s.due_at && s.cadence.is_repeating() {
                s.skipped = s.skipped.saturating_add(1);
                s.last_note = Some("skipped: previous run still going".into());
                if let Some(next) = evaluate_due(s, tz, now).and_then(|(_, n)| n) {
                    s.due_at = next;
                } else if let Some(mut nf) = s.cadence.next_after(tz, s.due_at) {
                    while nf <= now {
                        nf = s.cadence.next_after(tz, nf).unwrap_or(now + 60);
                    }
                    s.due_at = nf;
                }
                outcomes.push(ClaimOutcome::SkippedOverlap(s.id));
                continue;
            }
            if s.status != ScheduleStatus::Active {
                continue;
            }
            if s.is_expired(now) {
                s.status = ScheduleStatus::Done;
                s.last_note = Some("reached limit".into());
                continue;
            }
            if now < s.due_at {
                continue;
            }
            // Do not re-fire if wall clock moved backward across an already-fired slot.
            if s.last_fired_at.is_some_and(|last| s.due_at <= last) {
                if let Some(next) = s.cadence.next_after(tz, s.due_at) {
                    s.due_at = next;
                } else {
                    s.status = ScheduleStatus::Done;
                }
                continue;
            }
            if repo_filter.is_none() && is_folder_locked(&s.repo) {
                // An open shell on that folder goes first (5.5).
                continue;
            }
            if !s.repo.is_dir() {
                s.status = ScheduleStatus::Stopped;
                s.last_note = Some("folder no longer exists".into());
                outcomes.push(ClaimOutcome::FolderMissing(s.id));
                continue;
            }
            if is_exhausted(&s.agent) {
                s.skipped = s.skipped.saturating_add(1);
                s.last_note = Some("skipped: plan limit used up".into());
                if let Some(mut next) = s.cadence.next_after(tz, s.due_at) {
                    while next <= now {
                        next = s.cadence.next_after(tz, next).unwrap_or(now + 60);
                    }
                    s.due_at = next;
                } else {
                    s.status = ScheduleStatus::Missed;
                }
                continue;
            }
            let Some((late, next_due)) = evaluate_due(s, tz, now) else {
                s.last_note = Some("missed (>12h late)".into());
                if let Some(mut next) = s.cadence.next_after(tz, s.due_at) {
                    while next <= now {
                        next = s.cadence.next_after(tz, next).unwrap_or(now + 60);
                    }
                    s.due_at = next;
                } else {
                    s.status = ScheduleStatus::Missed;
                }
                outcomes.push(ClaimOutcome::Missed(s.id));
                continue;
            };
            if claimed_one {
                continue;
            }
            // Mark started under the lock BEFORE returning so a crash cannot double-run.
            s.status = ScheduleStatus::Running;
            s.running_pid = Some(pid);
            s.runs_started = s.runs_started.saturating_add(1);
            s.last_fired_at = Some(now);
            s.last_late = late;
            if let Some(next) = next_due {
                s.due_at = next;
            }
            s.last_note = Some(if late {
                "started (late)".into()
            } else {
                "started".into()
            });
            outcomes.push(ClaimOutcome::Run {
                schedule: Box::new(s.clone()),
                late,
            });
            claimed_one = true;
        }
        Ok(outcomes)
    })
}

/// A run that ended without a result is not run again. A repeating schedule goes on with its next time.
fn interrupt(s: &mut Schedule, now: i64) {
    s.running_pid = None;
    s.last_note = Some("interrupted (Ringo ended during the run); not run again".into());
    s.status = if !s.cadence.is_repeating() {
        ScheduleStatus::Interrupted
    } else if s.is_expired(now) {
        ScheduleStatus::Done
    } else {
        ScheduleStatus::Active
    };
}

/// Records that a run ended with the shell it ran in.
pub fn interrupt_run(state_root: &Path, id: u64) -> Result<(), String> {
    with_store_mut(state_root, |store| {
        for s in store.schedules.iter_mut().filter(|s| s.id == id) {
            if s.status == ScheduleStatus::Running {
                interrupt(s, now_unix());
            }
        }
        Ok(())
    })
}

/// Release a schedule claim that was queued inside an open shell that exited cleanly before launching any agent process.
pub fn release_unstarted_claim(state_root: &Path, id: u64) -> Result<(), String> {
    with_store_mut(state_root, |store| {
        if let Some(s) = store
            .schedules
            .iter_mut()
            .find(|s| s.id == id && s.status == ScheduleStatus::Running)
        {
            s.status = ScheduleStatus::Active;
            s.running_pid = None;
            s.runs_started = s.runs_started.saturating_sub(1);
            // The time it was claimed for is still to be run, late, by whoever is there next.
            if let Some(claimed) = s.last_fired_at.take() {
                s.due_at = claimed;
            }
            s.last_note = Some("deferred (shell closed before launch)".into());
        }
        Ok(())
    })
}

/// How a started run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunEnd {
    Done,
    Failed,
    /// The agent's plan was used up: skipped, and not a failure of the task's.
    PlanLimit,
}

impl RunEnd {
    pub fn of(job: &crate::Job) -> Self {
        use crate::limits::LimitKind;
        match (&job.status, &job.limit) {
            (crate::Status::Done, _) => Self::Done,
            (_, Some(limit)) if limit.kind == LimitKind::Usage => Self::PlanLimit,
            _ => Self::Failed,
        }
    }
}

/// Record the outcome of a started schedule run under the lock.
pub fn finish_run(
    state_root: &Path,
    id: u64,
    end: RunEnd,
    tokens: Option<u64>,
    note: Option<String>,
    now: i64,
) -> Result<(), String> {
    with_store_mut(state_root, |store| {
        let Some(s) = store.schedules.iter_mut().find(|s| s.id == id) else {
            return Ok(());
        };
        s.running_pid = None;
        s.runs_finished = s.runs_finished.saturating_add(1);
        s.add_tokens(tokens);
        match end {
            RunEnd::Done => s.consecutive_failures = 0,
            RunEnd::Failed => s.consecutive_failures = s.consecutive_failures.saturating_add(1),
            RunEnd::PlanLimit => s.skipped = s.skipped.saturating_add(1),
        }
        if let Some(n) = note {
            s.last_note = Some(n);
        } else {
            s.last_note = Some(match end {
                RunEnd::Done if s.last_late => "done (late)".into(),
                RunEnd::Done => "done".into(),
                RunEnd::PlanLimit => "skipped: plan limit used up".into(),
                RunEnd::Failed => format!(
                    "failed ({}/{MAX_CONSECUTIVE_FAILURES} in a row)",
                    s.consecutive_failures
                ),
            });
        }
        if !s.cadence.is_repeating() {
            s.status = ScheduleStatus::Done;
        } else if s.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
            s.status = ScheduleStatus::Stopped;
            s.last_note = Some(format!("stopped after {MAX_CONSECUTIVE_FAILURES} failures in a row"));
        } else if s.is_expired(now) {
            s.status = ScheduleStatus::Done;
            s.last_note = Some("reached limit".into());
        } else {
            s.status = ScheduleStatus::Active;
        }
        Ok(())
    })
}

/// Add a schedule atomically (refuses if `RINGO_CHILD` or `RINGO_PIPELINE_CHILD` is set).
pub fn add_schedule(state_root: &Path, mut schedule: Schedule) -> Result<Schedule, String> {
    refuse_if_nested()?;
    if schedule.max_runs == 0 || schedule.max_runs > MAX_RUNS_LIMIT {
        return Err(format!("max runs must be between 1 and {MAX_RUNS_LIMIT}"));
    }
    if schedule.cadence.is_repeating() && schedule.ends_at.is_none() {
        return Err("repeating schedules must have an end date".into());
    }
    schedule.saved_path = std::env::var("PATH").ok();
    with_store_mut(state_root, |store| {
        schedule.id = store.next_id;
        store.next_id += 1;
        let open = |s: &Schedule| matches!(s.status, ScheduleStatus::Active | ScheduleStatus::Running);
        let mut old = store
            .schedules
            .iter()
            .filter(|s| !open(s))
            .count()
            .saturating_sub(KEEP_FINISHED);
        store.schedules.retain(|s| {
            let drop = old > 0 && !open(s);
            old -= usize::from(drop);
            !drop
        });
        store.schedules.push(schedule.clone());
        Ok(schedule)
    })
}

/// Creates what `spec` (`ScheduleSpec::Create`) asks for, for `agent` where it names none. In `full` mode it is held to
/// `ask`, as every schedule is.
pub fn create(
    state_root: &Path,
    repo: &Path,
    agent: Agent,
    mode: Mode,
    spec: ScheduleSpec,
) -> Result<Schedule, String> {
    let ScheduleSpec::Create {
        cadence,
        due_at,
        agent: named,
        text,
        max_runs,
        ends_at,
    } = spec
    else {
        return Err(SCHEDULE_USAGE.into());
    };
    let agent = match named {
        Some(name) => Agent::from_name(&name).ok_or_else(|| format!("unknown agent `{name}`"))?,
        None => agent,
    };
    let schedule = Schedule {
        id: 0,
        repo: repo.to_path_buf(),
        agent: agent.name().to_string(),
        text,
        cadence,
        mode: ScheduleMode::from_session(mode),
        status: ScheduleStatus::Active,
        created_at: now_unix(),
        due_at,
        max_runs,
        ends_at,
        runs_started: 0,
        runs_finished: 0,
        skipped: 0,
        consecutive_failures: 0,
        tokens_used: None,
        tokens_partial: false,
        last_fired_at: None,
        last_note: None,
        running_pid: None,
        last_late: false,
        saved_path: None,
        agent_paths: snapshot_agent_paths(),
        closed_timeout_secs: DEFAULT_CLOSED_TIMEOUT_SECS,
    };
    add_schedule(state_root, schedule)
}

/// Remove schedule `id` (for `repo` when called from a shell, or any when `None`).
pub fn drop_schedule(state_root: &Path, repo: Option<&Path>, id: u64) -> Result<Schedule, String> {
    refuse_if_nested()?;
    with_store_mut(state_root, |store| {
        let idx = store
            .schedules
            .iter()
            .position(|s| s.id == id && repo.is_none_or(|r| s.repo_matches(r)))
            .ok_or_else(|| format!("no schedule #{id} here"))?;
        Ok(store.schedules.remove(idx))
    })
}

/// Refuse creating, changing, or running schedules from inside an agent or pipeline (5.5).
pub fn refuse_if_nested() -> Result<(), String> {
    if std::env::var_os("RINGO_CHILD").is_some() || std::env::var_os("RINGO_PIPELINE_CHILD").is_some() {
        return Err(
            "refused: schedules cannot be created, changed, or run inside an agent turn (RINGO_CHILD / RINGO_PIPELINE_CHILD)"
                .into(),
        );
    }
    Ok(())
}

/// Snapshot full paths of configured agents at creation time (5.5 bare env).
pub fn snapshot_agent_paths() -> BTreeMap<String, PathBuf> {
    let mut map = BTreeMap::new();
    for agent in Agent::all() {
        let prog = &agent.spec().program;
        if let Some(full) = find_on_path(prog) {
            map.insert(agent.name().to_string(), full);
        }
    }
    map
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    find_on_path_in(program, std::env::var("PATH").ok().as_deref())
}

fn find_on_path_in(program: &str, path: Option<&str>) -> Option<PathBuf> {
    let p = Path::new(program);
    if p.is_absolute() && p.is_file() {
        return Some(p.to_path_buf());
    }
    std::env::split_paths(path?)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
}

/// When the next schedule of this folder is due.
pub fn next_due_in(store: &ScheduleStore, repo: &Path) -> Option<i64> {
    let due = |s: &&Schedule| s.repo_matches(repo) && is_waiting(s);
    store.schedules.iter().filter(due).map(|s| s.due_at).min()
}

/// Earliest due time across all folders, for the single OS timer.
pub fn earliest_global_due(store: &ScheduleStore) -> Option<i64> {
    store.schedules.iter().filter(|s| is_waiting(s)).map(|s| s.due_at).min()
}

/// Whether a schedule has a time to come. A repeating one counts while it runs, by its next time: a shell that died
/// during a run would otherwise leave it running for ever, with nothing to notice.
fn is_waiting(s: &Schedule) -> bool {
    match s.status {
        ScheduleStatus::Active => true,
        ScheduleStatus::Running => s.cadence.is_repeating() && !s.is_expired(s.due_at),
        _ => false,
    }
}

/// Open-shell folder lock path so `ringo schedule run` defers to an open shell on that folder (5.5).
pub fn shell_lock_path(state_root: &Path, repo: &Path) -> PathBuf {
    let hash = crate::trace::sha256_hex(repo.to_string_lossy().as_bytes());
    state_root.join("schedule-shells").join(format!("{}.lock", &hash[..24]))
}

/// Acquire a non-blocking shared lock marking that an interactive shell is open on `repo`.
/// Shared locks allow multiple shells on the same folder to protect it until the last shell closes.
pub fn acquire_shell_lock(state_root: &Path, repo: &Path) -> Option<File> {
    let file = open_lock(&shell_lock_path(state_root, repo)).ok()?;
    file.try_lock_shared().ok()?;
    Some(file)
}

/// True if another process currently holds the open-shell lock for `repo`.
pub fn is_shell_open(state_root: &Path, repo: &Path) -> bool {
    is_locked(&shell_lock_path(state_root, repo))
}

/// Parse `/schedule ...` arguments (everything after `/schedule`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScheduleSpec {
    List,
    Drop(u64),
    Closed(bool),
    Check,
    Create {
        cadence: Cadence,
        due_at: i64,
        agent: Option<String>,
        text: String,
        max_runs: u32,
        ends_at: Option<i64>,
    },
}

pub fn parse_schedule_args(args: &str, tz: &impl WallTz, now: i64) -> Result<ScheduleSpec, String> {
    let args = args.trim();
    if args.is_empty() || args == "list" {
        return Ok(ScheduleSpec::List);
    }
    let words: Vec<&str> = args.split_whitespace().collect();
    if words[0] == "drop" {
        let id = words
            .get(1)
            .and_then(|w| w.trim_start_matches('#').parse::<u64>().ok())
            .ok_or("usage: /schedule drop N")?;
        return Ok(ScheduleSpec::Drop(id));
    }
    if words[0] == "closed" {
        return match words.get(1).copied() {
            Some("on") => Ok(ScheduleSpec::Closed(true)),
            Some("off") => Ok(ScheduleSpec::Closed(false)),
            _ => Err("usage: /schedule closed on|off".into()),
        };
    }
    if words[0] == "check" {
        return Ok(ScheduleSpec::Check);
    }
    if words[0] == "in" {
        let dur_word = words.get(1).ok_or("usage: /schedule in 30m [@agent] TEXT")?;
        let secs = parse_duration(dur_word)?;
        let tail = parse_tail(&words[2..], false)?;
        return Ok(ScheduleSpec::Create {
            cadence: Cadence::Once,
            due_at: now.saturating_add(secs as i64),
            agent: tail.agent,
            text: tail.text,
            max_runs: 1,
            ends_at: None,
        });
    }
    if words[0] == "at" {
        let time_word = words.get(1).ok_or("usage: /schedule at 09:00 [@agent] TEXT")?;
        let (hour, minute) = parse_hhmm(time_word)?;
        let tail = parse_tail(&words[2..], false)?;
        let due_at = next_daily_time(tz, now, hour, minute, false);
        return Ok(ScheduleSpec::Create {
            cadence: Cadence::Once,
            due_at,
            agent: tail.agent,
            text: tail.text,
            max_runs: 1,
            ends_at: None,
        });
    }
    if words[0] == "every" {
        if words.get(1).copied() == Some("weekday") {
            let time_word = words
                .get(2)
                .ok_or("usage: /schedule every weekday 09:00 [@agent] [--runs N] [--days N] TEXT")?;
            let (hour, minute) = parse_hhmm(time_word)?;
            let tail = parse_tail(&words[3..], true)?;
            let due_at = next_daily_time(tz, now, hour, minute, true);
            let max_runs = tail.runs.unwrap_or(DEFAULT_MAX_RUNS);
            let max_days = tail.days.unwrap_or(DEFAULT_MAX_DAYS);
            validate_bounds(max_runs, max_days)?;
            let ends_at = now.saturating_add(i64::from(max_days) * 86_400);
            if due_at > ends_at {
                return Err("first scheduled occurrence is after --days limit".into());
            }
            return Ok(ScheduleSpec::Create {
                cadence: Cadence::WeekdayAt { hour, minute },
                due_at,
                agent: tail.agent,
                text: tail.text,
                max_runs,
                ends_at: Some(ends_at),
            });
        }
        let dur_word = words
            .get(1)
            .ok_or("usage: /schedule every 1h [@agent] [--runs N] [--days N] TEXT")?;
        let secs = parse_duration(dur_word)?;
        if secs < 60 {
            return Err("repeating interval must be at least 1m".into());
        }
        let tail = parse_tail(&words[2..], true)?;
        let max_runs = tail.runs.unwrap_or(DEFAULT_MAX_RUNS);
        let max_days = tail.days.unwrap_or(DEFAULT_MAX_DAYS);
        validate_bounds(max_runs, max_days)?;
        let due_at = now.saturating_add(secs as i64);
        let ends_at = now.saturating_add(i64::from(max_days) * 86_400);
        if due_at > ends_at {
            return Err("first scheduled occurrence is after --days limit".into());
        }
        return Ok(ScheduleSpec::Create {
            cadence: Cadence::EverySecs { secs },
            due_at,
            agent: tail.agent,
            text: tail.text,
            max_runs,
            ends_at: Some(ends_at),
        });
    }
    Err(SCHEDULE_USAGE.into())
}

pub const SCHEDULE_USAGE: &str = "\
usage: /schedule | /schedule in 30m [@agent] TEXT | /schedule at 09:00 [@agent] TEXT | \
/schedule every 1h [@agent] [--runs N] [--days N] TEXT | \
/schedule every weekday 09:00 [@agent] [--runs N] [--days N] TEXT | \
/schedule drop N | /schedule closed on|off | /schedule check";

fn validate_bounds(max_runs: u32, max_days: u32) -> Result<(), String> {
    if max_runs == 0 || max_runs > MAX_RUNS_LIMIT {
        return Err(format!(
            "--runs must be between 1 and {MAX_RUNS_LIMIT} (repeating schedules must have an end)"
        ));
    }
    if max_days == 0 || max_days > MAX_DAYS_LIMIT {
        return Err(format!(
            "--days must be between 1 and {MAX_DAYS_LIMIT} (repeating schedules must have an end)"
        ));
    }
    Ok(())
}

struct ParsedTail {
    agent: Option<String>,
    text: String,
    runs: Option<u32>,
    days: Option<u32>,
}

fn parse_tail(words: &[&str], allow_bounds: bool) -> Result<ParsedTail, String> {
    let mut i = 0;
    let mut agent = None;
    let mut runs = None;
    let mut days = None;
    while i < words.len() {
        let w = words[i];
        if agent.is_none()
            && let Some(name) = w.strip_prefix('@')
            && !name.is_empty()
        {
            agent = Some(name.trim_end_matches('!').to_string());
            i += 1;
            continue;
        }
        if allow_bounds && w == "--runs" {
            let n = words
                .get(i + 1)
                .and_then(|v| v.parse::<u32>().ok())
                .ok_or("--runs needs a positive number")?;
            runs = Some(n);
            i += 2;
            continue;
        }
        if allow_bounds && w == "--days" {
            let n = words
                .get(i + 1)
                .and_then(|v| v.parse::<u32>().ok())
                .ok_or("--days needs a positive number")?;
            days = Some(n);
            i += 2;
            continue;
        }
        break;
    }
    let text = words[i..].join(" ");
    if text.trim().is_empty() {
        return Err("schedule needs task text".into());
    }
    Ok(ParsedTail {
        agent,
        text,
        runs,
        days,
    })
}

pub fn parse_duration(raw: &str) -> Result<u64, String> {
    let raw = raw.trim().to_ascii_lowercase();
    let split = raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len());
    let (num, unit) = raw.split_at(split);
    let n: u64 = num.parse().map_err(|_| format!("invalid duration `{raw}`"))?;
    if n == 0 {
        return Err("duration must be positive".into());
    }
    let mult = match unit {
        "s" | "sec" | "secs" => 1u64,
        "m" | "min" | "mins" => 60,
        "h" | "hr" | "hrs" => 3600,
        "d" | "day" | "days" => 86_400,
        _ => return Err(format!("invalid duration unit in `{raw}` (use s, m, h, or d)")),
    };
    n.checked_mul(mult)
        .ok_or_else(|| format!("duration `{raw}` is too large"))
}

pub fn parse_hhmm(raw: &str) -> Result<(u8, u8), String> {
    let (h, m) = raw
        .split_once(':')
        .ok_or_else(|| format!("invalid time `{raw}` (use HH:MM)"))?;
    let hour: u8 = h.parse().map_err(|_| format!("invalid hour in `{raw}`"))?;
    let minute: u8 = m.parse().map_err(|_| format!("invalid minute in `{raw}`"))?;
    if hour > 23 || minute > 59 {
        return Err(format!("time `{raw}` out of range (00:00..23:59)"));
    }
    Ok((hour, minute))
}

pub fn fmt_interval(secs: u64) -> String {
    if secs.is_multiple_of(86_400) {
        format!("{}d", secs / 86_400)
    } else if secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

pub fn fmt_local(tz: &impl WallTz, unix: i64) -> String {
    let dt = tz.local_at(unix);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        dt.year, dt.month, dt.day, dt.hour, dt.minute
    )
}

/// Format a folder's schedules for `/schedule` listing.
pub fn format_list(store: &ScheduleStore, repo: &Path, tz: &impl WallTz) -> String {
    let mut lines = Vec::new();
    let here: Vec<&Schedule> = store.schedules.iter().filter(|s| s.repo_matches(repo)).collect();
    if here.is_empty() {
        lines.push("  no schedules for this folder.".into());
    } else {
        for s in &here {
            let end = s
                .ends_at
                .map(|e| format!(", until {}", fmt_local(tz, e)))
                .unwrap_or_default();
            let note = s.last_note.as_deref().map(|n| format!(" · {n}")).unwrap_or_default();
            lines.push(format!(
                "  #{} [{}] {} · @{} · {} mode · next {} · runs {}/{}{} · skipped {} · tokens {}{}",
                s.id,
                s.status.label(),
                s.cadence.describe(),
                s.agent,
                s.mode.name(),
                fmt_local(tz, s.due_at),
                s.runs_started,
                s.max_runs,
                end,
                s.skipped,
                s.tokens_label(),
                note,
            ));
            lines.push(format!("     {}", crate::parse::short(&s.text, 100)));
        }
    }
    if store.closed_timer_enabled {
        lines.push("  closed-Ringo timer: on (runs via system timer while logged in).".into());
    } else {
        lines.push("  Ringo must be open for schedules to run (/schedule closed on enables the system timer).".into());
    }
    lines.join("\n")
}

/// OS timer backend for 5.5 (one entry for all schedules, per user, never root, no secrets).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerBackend {
    Launchd,
    SystemdUser,
    /// Windows too, until its Task Scheduler was tried for real.
    Unsupported,
}

impl TimerBackend {
    pub fn current() -> Self {
        match std::env::consts::OS {
            "macos" => Self::Launchd,
            "linux" => Self::SystemdUser,
            _ => Self::Unsupported,
        }
    }

    /// Plain-language behavior note shown when enabling closed-Ringo schedules (5.5 table).
    pub fn disclosure(self) -> &'static str {
        match self {
            Self::Launchd => {
                "macOS (launchd): runs while logged in; after sleep launchd starts it on waking (man launchd.plist). \
                 Logging out stops it. Desktop/Documents/Downloads may need Full Disk Access. Never wakes a sleeping machine."
            }
            Self::SystemdUser => {
                "Linux (systemd --user, Persistent=true): a missed time runs when the timer is back. Logging out stops it \
                 unless lingering is on (run manually if you want it: `loginctl enable-linger $USER`). Under WSL it runs only while WSL does, and Windows ends an idle WSL. \
                 Never wakes a sleeping machine."
            }
            Self::Unsupported => "schedules with Ringo closed are not supported on this system: keep Ringo open",
        }
    }
}

/// Rendered OS timer file(s) to show the owner before consent and to write once agreed.
pub fn render_timer_files(
    backend: TimerBackend,
    home: &Path,
    ringo_exe: &Path,
    due_unix: i64,
    tz: &impl WallTz,
    is_check: bool,
) -> Vec<(PathBuf, String)> {
    let dt = tz.local_at(due_unix);
    let subarg = if is_check { "check-run" } else { "run" };
    // Ringo's own state folder, where the owner moved it: the run has to find these schedules
    let state_home = std::env::var("RINGO_RELEASE_HOME").ok();
    match backend {
        TimerBackend::Launchd => {
            let path = home.join(format!("Library/LaunchAgents/{LAUNCHD_LABEL}.plist"));
            let env = state_home.map_or(String::new(), |root| {
                format!(
                    "<key>EnvironmentVariables</key>\n<dict><key>RINGO_RELEASE_HOME</key><string>{}</string></dict>\n",
                    xml_escape(&root)
                )
            });
            let exe = xml_escape(&ringo_exe.to_string_lossy());
            // launchd makes up for a time that passed asleep, not for one that passed switched off: `run` looks for that
            // when the owner logs in, and does nothing when nothing is due.
            let at_load = !is_check;
            let content = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                 <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
                 <plist version=\"1.0\">\n\
                 <dict>\n\
                   <key>Label</key><string>{LAUNCHD_LABEL}</string>\n\
                   <key>ProgramArguments</key>\n\
                   <array>\n\
                     <string>{exe}</string>\n\
                     <string>schedule</string>\n\
                     <string>{subarg}</string>\n\
                   </array>\n\
                   {env}<key>StartCalendarInterval</key>\n\
                   <dict>\n\
                     <key>Month</key><integer>{}</integer>\n\
                     <key>Day</key><integer>{}</integer>\n\
                     <key>Hour</key><integer>{}</integer>\n\
                     <key>Minute</key><integer>{}</integer>\n\
                   </dict>\n\
                   <key>RunAtLoad</key><{at_load}/>\n\
                   <key>AbandonProcessGroup</key><true/>\n\
                 </dict>\n\
                 </plist>\n",
                dt.month, dt.day, dt.hour, dt.minute
            );
            vec![(path, content)]
        }
        TimerBackend::SystemdUser => {
            let dir = home.join(".config/systemd/user");
            // systemd reads `%` as the start of a name of its own
            let quoted = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%");
            let exe = quoted(&ringo_exe.to_string_lossy());
            let env = state_home.map_or(String::new(), |root| {
                format!("Environment=\"RINGO_RELEASE_HOME={}\"\n", quoted(&root))
            });
            let service = format!(
                "[Unit]\nDescription=Ringo scheduled run\n\n\
                 [Service]\nType=oneshot\n{env}ExecStart=\"{exe}\" schedule {subarg}\n"
            );
            let timer = format!(
                "[Unit]\nDescription=Ringo schedule timer\n\n\
                 [Timer]\nOnCalendar={:04}-{:02}-{:02} {:02}:{:02}:00\nPersistent=true\n\n\
                 [Install]\nWantedBy=timers.target\n",
                dt.year, dt.month, dt.day, dt.hour, dt.minute
            );
            vec![
                (dir.join("ringo-schedule.service"), service),
                (dir.join("ringo-schedule.timer"), timer),
            ]
        }
        TimerBackend::Unsupported => Vec::new(),
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Round `due_unix` up to the next whole minute and ensure it is strictly in the future relative to `now`,
/// because launchd `StartCalendarInterval` and systemd `OnCalendar` truncate seconds.
pub fn arm_time_for(due_unix: i64, now: i64) -> i64 {
    let rounded_due = if due_unix.rem_euclid(60) == 0 {
        due_unix
    } else {
        due_unix + (60 - due_unix.rem_euclid(60))
    };
    // a minute that begins while the entry is still being loaded is gone, and launchd would wait a year for the next
    let next_minute = ((now + 15).div_euclid(60) + 1) * 60;
    rounded_due.max(next_minute)
}

/// Install or update the single per-user OS timer for `due_unix`. Removes it when `due_unix` is `None`.
pub fn sync_os_timer(
    backend: TimerBackend,
    home: &Path,
    ringo_exe: &Path,
    due_unix: Option<i64>,
    tz: &impl WallTz,
    is_check: bool,
) -> Result<(), String> {
    sync_os_timer_inner(backend, home, ringo_exe, due_unix, tz, is_check, false)
}

fn sync_os_timer_inner(
    backend: TimerBackend,
    home: &Path,
    ringo_exe: &Path,
    due_unix: Option<i64>,
    tz: &impl WallTz,
    is_check: bool,
    in_timer_job: bool,
) -> Result<(), String> {
    let Some(due) = due_unix else {
        return remove_os_timer_inner(backend, home, in_timer_job);
    };
    let armed_due = arm_time_for(due, now_unix());
    let files = render_timer_files(backend, home, ringo_exe, armed_due, tz, is_check);
    if files.is_empty() {
        return Err("closed-Ringo schedules are not supported on this OS".into());
    }
    // The entry starts a run as it is loaded too, so one that is right already is left alone: each run would load it again
    // and so start the next.
    if in_timer_job
        && files
            .iter()
            .all(|(p, c)| fs::read_to_string(p).is_ok_and(|now| now == *c))
    {
        return Ok(());
    }
    for (path, content) in &files {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        state_file::replace(path, content.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    match backend {
        TimerBackend::Launchd => launchctl(&files[0].0, true, in_timer_job),
        TimerBackend::SystemdUser => {
            systemctl(&["daemon-reload"])?;
            systemctl(&["enable", "ringo-schedule.timer"])?;
            // `start` leaves a timer that is on already at its old time
            systemctl(&["restart", "ringo-schedule.timer"])
        }
        TimerBackend::Unsupported => Err(backend.disclosure().into()),
    }
}

/// Unloads the launchd entry by its name, then loads it again from its file or takes the file away. Unloading by the
/// file's path fails once the file is gone, and leaves the entry in place until the owner logs out. launchd ends the
/// job it unloads, and with a job whatever is left in the job's process group, so from inside a timer run a helper in a
/// session of its own does this once the run is over. From anywhere else a run that is going on is left alone: it sets
/// or removes the entry as it ends.
fn launchctl(plist: &Path, load: bool, in_timer_job: bool) -> Result<(), String> {
    const SCRIPT: &str = r#"
if [ "$3" = 1 ]; then sleep 1
elif launchctl print "$1" 2>/dev/null | grep -q 'state = running'; then exit 0
fi
[ "$4" = 1 ] || rm -f "$2"
launchctl bootout "$1" 2>/dev/null
for i in 1 2 3 4 5 6 7 8 9 10; do
  if [ "$4" = 1 ]; then
    launchctl bootstrap "${1%/*}" "$2" 2>/dev/null && exit 0
  else
    launchctl print "$1" >/dev/null 2>&1 || exit 0
  fi
  sleep 0.2
done
exit 1"#;
    let flag = |on: bool| if on { "1" } else { "0" };
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", SCRIPT, "sh", &format!("gui/{}/{LAUNCHD_LABEL}", current_uid())])
        .arg(plist)
        .args([flag(in_timer_job), flag(load)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let failed = |e| format!("could not run launchctl: {e}");
    if in_timer_job {
        return crate::workbench::os::spawn_apart(&mut cmd).map(drop).map_err(failed);
    }
    match cmd.status().map_err(failed)?.success() {
        true => Ok(()),
        false if load => Err(format!("launchd did not take {}", plist.display())),
        false => Err(format!(
            "launchd still has {LAUNCHD_LABEL}; `launchctl bootout gui/{}/{LAUNCHD_LABEL}` removes it",
            current_uid()
        )),
    }
}

/// `systemctl --user`, its words kept off the shell's screen.
fn systemctl(args: &[&str]) -> Result<(), String> {
    let out = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not run systemctl: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "systemctl --user {}: {}",
        args.join(" "),
        crate::parse::short(said.trim(), 160)
    ))
}

/// Remove the single per-user OS timer entry (used when last schedule ends, `/schedule closed off`, or uninstall).
pub fn remove_os_timer(backend: TimerBackend, home: &Path) -> Result<(), String> {
    remove_os_timer_inner(backend, home, false)
}

fn remove_os_timer_inner(backend: TimerBackend, home: &Path, in_timer_job: bool) -> Result<(), String> {
    match backend {
        TimerBackend::Launchd => launchctl(
            &home.join(format!("Library/LaunchAgents/{LAUNCHD_LABEL}.plist")),
            false,
            in_timer_job,
        ),
        TimerBackend::SystemdUser => {
            let files =
                ["ringo-schedule.timer", "ringo-schedule.service"].map(|n| home.join(".config/systemd/user").join(n));
            if files.iter().all(|p| !p.exists()) {
                return Ok(());
            }
            let off = systemctl(&["disable", "--now", "ringo-schedule.timer"]);
            for p in files.iter().filter(|p| p.exists()) {
                fs::remove_file(p).map_err(|e| format!("{}: {e}", p.display()))?;
            }
            let _ = systemctl(&["daemon-reload"]);
            off
        }
        TimerBackend::Unsupported => Ok(()),
    }
}

fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Sanitize a project name so no control characters or escape codes reach notifications (matches 2.1).
pub fn clean_project_name(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_control()).collect()
}

/// Build the privacy-safe notification text (never holds the task, reply, command, or file name).
pub fn notification_text(agent: &str, verb: &str, repo: &Path) -> String {
    let project = repo
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".into());
    format!("Ringo: {agent} {verb} · {}", clean_project_name(&project))
}

/// Send a desktop notification when Ringo is closed (`osascript` on macOS, `notify-send` on Linux).
/// Never includes private task/reply/command/file text.
pub fn notify_desktop(text: &str) {
    #[cfg(target_os = "macos")]
    {
        const SCRIPT: &str = "on run argv\ndisplay notification (item 1 of argv) with title \"Ringo\"\nend run";
        let mut cmd = Command::new("/usr/bin/osascript");
        cmd.args(["-e", SCRIPT, "--", text])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::agent_env(&mut cmd);
        let _ = cmd.status();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("notify-send")
            .args(["Ringo", text])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = text;
    }
}

/// Clean minimal environment for a closed-Ringo run (5.5): keeps saved `PATH` and essential OS vars, drops secrets.
pub fn apply_bare_env(cmd: &mut Command, saved_path: Option<&str>) {
    cmd.env_clear();
    for key in [
        "HOME",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "TEMP",
        "TMP",
        "LANG",
        "LC_ALL",
        "TERM",
        "USERPROFILE",
        "SystemRoot",
        "APPDATA",
        "LOCALAPPDATA",
        "PROGRAMFILES",
        "COMSPEC",
        "PATHEXT",
    ] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    if let Some(path) = saved_path {
        cmd.env("PATH", path);
    } else if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    cmd.env("RINGO_CHILD", "1");
    cmd.env("RINGO_SCHEDULED_CLOSED", "1");
}

/// Execute `/schedule check`'s zero-model-call probe (also invoked by the timer as `ringo schedule check-run`).
/// Looks where and with what `/schedule check` was asked (`CheckRequest`).
pub fn run_check_probe(state_root: &Path, repo: &Path) -> Result<String, String> {
    let request = load_store(state_root)?.check_request;
    let saved_path = request.as_ref().and_then(|r| r.saved_path.as_deref());
    let agent_paths = request.as_ref().map(|r| &r.agent_paths);
    let readable = fs::read_dir(repo).is_ok();
    let git_ok = crate::snapshot::git(repo, &["rev-parse", "--is-inside-work-tree"]).is_ok();
    let mut agents_report = Vec::new();
    for agent in Agent::all() {
        let prog = agent_paths
            .and_then(|m| m.get(agent.name()))
            .filter(|p| p.is_file())
            .cloned()
            .or_else(|| find_on_path_in(&agent.spec().program, saved_path))
            .or_else(|| find_on_path(&agent.spec().program));
        let status = match prog {
            Some(path) => match crate::sign_in(agent, &path) {
                crate::SignIn::Yes(_) => "signed in".to_string(),
                crate::SignIn::No(why) => format!("signed out ({why})"),
                crate::SignIn::Unknown => "unknown".to_string(),
            },
            None => "not installed".into(),
        };
        agents_report.push(serde_json::json!({
            "agent": agent.name(),
            "status": status,
        }));
    }
    let report = serde_json::json!({
        "checked_at": now_unix(),
        "ringo_started": true,
        "repo": repo,
        "folder_readable": readable,
        "git_runs": git_ok,
        "agents": agents_report,
    });
    let text = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    let _ = state_file::replace(&check_path(state_root), text.as_bytes());
    Ok(text)
}

/// The last `/schedule check` in a line, or none.
pub fn check_line(state_root: &Path, tz: &impl WallTz) -> Option<String> {
    let report: serde_json::Value = serde_json::from_slice(&fs::read(check_path(state_root)).ok()?).ok()?;
    let yes = |key: &str| if report[key] == true { "yes" } else { "NO" };
    let agents: Vec<String> = report["agents"]
        .as_array()?
        .iter()
        .filter(|a| a["status"] != "not installed")
        .filter_map(|a| Some(format!("{} {}", a["agent"].as_str()?, a["status"].as_str()?)))
        .collect();
    Some(format!(
        "  last check, {}: the timer started Ringo · folder can be read: {} · git runs: {} · {}",
        fmt_local(tz, report["checked_at"].as_i64()?),
        yes("folder_readable"),
        yes("git_runs"),
        agents.join(" · ")
    ))
}

/// Re-arm or remove the OS timer based on current `ScheduleStore` state.
pub fn rearm_timer_if_enabled(state_root: &Path, home: &Path, exe: &Path) -> Result<(), String> {
    rearm_timer_if_enabled_inner(state_root, home, exe, false)
}

fn rearm_timer_if_enabled_inner(state_root: &Path, home: &Path, exe: &Path, in_timer_job: bool) -> Result<(), String> {
    let store = load_store(state_root)?;
    if !store.closed_timer_enabled {
        // turned off while this run was going
        return match in_timer_job {
            true => remove_os_timer_inner(TimerBackend::current(), home, true),
            false => Ok(()),
        };
    }
    let due = earliest_global_due(&store);
    sync_os_timer_inner(TimerBackend::current(), home, exe, due, &SystemTz, false, in_timer_job)
}

/// Standalone CLI entry point for `ringo schedule ...`.
/// `web_access` and `paused_connectors` are the owner's settings, which a run with Ringo closed keeps to as a shell does.
pub fn run_cli(args: &[String], web_access: bool, paused_connectors: Vec<String>) -> i32 {
    if let Err(msg) = refuse_if_nested() {
        eprintln!("ringo schedule: {msg}");
        return 2;
    }
    let state_root = crate::state_root();
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default();
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ringo"));
    let repo = std::env::current_dir()
        .map(|d| crate::resolved(&d))
        .unwrap_or_else(|_| PathBuf::from("."));
    let sub = args.first().map(String::as_str).unwrap_or("list");
    match sub {
        "run" => match run_due_closed(&ClosedRun {
            state_root: &state_root,
            home: &home,
            exe: &exe,
            web_access,
            paused_connectors,
            by_timer: true,
        }) {
            Ok(msg) => {
                if !msg.is_empty() {
                    println!("{msg}");
                }
                0
            }
            Err(e) => {
                eprintln!("ringo schedule run: {e}");
                1
            }
        },
        "check-run" => {
            let store = load_store(&state_root).unwrap_or_default();
            if let Some(path) = store.check_request.as_ref().and_then(|r| r.saved_path.as_deref()) {
                take_path(path);
            }
            let target = store.check_request.as_ref().map_or(repo, |r| r.repo.clone());
            let checked = run_check_probe(&state_root, &target);
            // the check took the one entry: the schedules get it back, or it goes
            let armed = match store.closed_timer_enabled {
                true => rearm_timer_if_enabled_inner(&state_root, &home, &exe, true),
                false => remove_os_timer_inner(TimerBackend::current(), &home, true),
            };
            match checked.and_then(|text| armed.map(|()| text)) {
                Ok(text) => {
                    println!("{text}");
                    0
                }
                Err(e) => {
                    eprintln!("ringo schedule check-run: {e}");
                    1
                }
            }
        }
        "closed" if args.get(1).map(String::as_str) == Some("off") => match turn_closed_off(&state_root, &home) {
            Ok(()) => {
                println!("closed-Ringo timer removed.");
                0
            }
            Err(e) => {
                eprintln!("ringo schedule: {e}");
                1
            }
        },
        "list" | "" => match load_store(&state_root) {
            Ok(store) => {
                println!("{}", format_list(&store, &repo, &SystemTz));
                if let Some(line) = check_line(&state_root, &SystemTz) {
                    println!("{line}");
                }
                0
            }
            Err(e) => {
                eprintln!("ringo schedule: {e}");
                1
            }
        },
        "drop" => {
            let Some(id) = args.get(1).and_then(|s| s.trim_start_matches('#').parse::<u64>().ok()) else {
                eprintln!("usage: ringo schedule drop N");
                return 2;
            };
            match drop_schedule(&state_root, None, id) {
                Ok(s) => {
                    let _ = rearm_timer_if_enabled(&state_root, &home, &exe);
                    println!("dropped schedule #{}", s.id);
                    0
                }
                Err(e) => {
                    eprintln!("ringo schedule: {e}");
                    1
                }
            }
        }
        _ => {
            eprintln!("usage: ringo schedule [list | drop N | closed off] (/schedule in the shell makes them)");
            2
        }
    }
}

/// `closed off`: no run without an open shell from here on, also when the system's entry could not be taken away.
pub fn turn_closed_off(state_root: &Path, home: &Path) -> Result<(), String> {
    with_store_mut(state_root, |store| {
        store.closed_timer_enabled = false;
        store.closed_timer_consent = false;
        store.check_timer_consent = false;
        Ok(())
    })?;
    remove_os_timer(TimerBackend::current(), home)
}

/// Makes the `PATH` a schedule was made with this process's own: a timer's is bare, and `git` may need programs that are
/// not on it. Only a timer run calls it, before it starts its first thread.
fn take_path(path: &str) {
    // SAFETY: no other thread is there yet to read the environment.
    unsafe { std::env::set_var("PATH", path) };
}

/// What a run with Ringo closed works with.
pub struct ClosedRun<'a> {
    pub state_root: &'a Path,
    pub home: &'a Path,
    pub exe: &'a Path,
    pub web_access: bool,
    pub paused_connectors: Vec<String>,
    /// The system's timer started this process for it, so it may notify the owner and set the timer again.
    pub by_timer: bool,
}

/// How far back a limit still counts: the longest, a week's, and a day more.
const LIMIT_MEMORY_SECS: u64 = 8 * 86_400;

/// Whether the usage log's last limit for `agent_name` has not started over yet.
pub fn is_agent_exhausted_at(state_root: &Path, agent_name: &str, now_unix: u64) -> bool {
    if Agent::from_name(agent_name).is_some_and(|a| crate::billing::bills_key(state_root, a)) {
        return false; // the limit is the plan's
    }
    let ledger = crate::usage_ledger::JsonlUsageLedger::new(state_root.join("usage.jsonl"));
    crate::usage_ledger::limits_hit_since(&ledger, LIMIT_MEMORY_SECS)
        .into_iter()
        .any(|(agent, _kind, _at, resets_at)| agent == agent_name && resets_at.is_some_and(|r| r > now_unix))
}

/// Entry point invoked by the OS timer (`ringo schedule run`): runs due schedules whose folder has no open shell,
/// one a start, always using a detached worktree copy for editing turns, declining any permission prompt, timing out after
/// `closed_timeout_secs`, sending a sanitized desktop notification, re-arming the single timer, and exiting.
pub fn run_due_closed(run: &ClosedRun<'_>) -> Result<String, String> {
    refuse_if_nested()?;
    let (state_root, home) = (run.state_root, run.home);
    let store = load_store(state_root)?;
    // `closed off` holds also where an entry was left behind
    if run.by_timer && !store.closed_timer_enabled {
        return remove_os_timer_inner(TimerBackend::current(), home, true).map(|()| String::new());
    }
    let _runner = acquire_runner_lock(state_root)?;
    let notify = |agent: Agent, verb: &str, repo: &Path| {
        if run.by_timer {
            notify_desktop(&notification_text(agent.name(), verb, repo));
        }
    };
    let now = now_unix();
    let pid = std::process::id();
    let claimed = claim_next_due(
        state_root,
        ClaimRequest {
            repo_filter: None,
            tz: &SystemTz,
            now,
            pid,
        },
        |agent_name| is_agent_exhausted_at(state_root, agent_name, now.max(0) as u64),
        |repo| is_shell_open(state_root, repo),
        |pid| runner_alive(state_root, pid),
    )?;
    let mut notes = Vec::new();
    for outcome in claimed {
        match outcome {
            ClaimOutcome::Run { schedule, late } => {
                let agent = Agent::from_name(&schedule.agent).ok_or_else(|| {
                    let msg = format!("unknown agent `{}`", schedule.agent);
                    let _ = finish_run(
                        state_root,
                        schedule.id,
                        RunEnd::Failed,
                        None,
                        Some(msg.clone()),
                        now_unix(),
                    );
                    msg
                });
                let Ok(agent) = agent else {
                    continue;
                };
                if run.by_timer
                    && let Some(path) = &schedule.saved_path
                {
                    take_path(path);
                }
                // Open a fresh Session purely for this single closed run.
                let mut session = match crate::Session::with_state_home(&schedule.repo, state_root, home) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = finish_run(
                            state_root,
                            schedule.id,
                            RunEnd::Failed,
                            None,
                            Some(e.clone()),
                            now_unix(),
                        );
                        notify(agent, "stopped", &schedule.repo);
                        continue;
                    }
                };
                // Enforce schedule mode (never `full`) and bare agent path snapshot.
                session.mode = schedule.mode.to_session();
                session.scheduled_closed = true;
                session.hold_agents_to_the_mode();
                session.web_access = run.web_access;
                session.paused_connectors = run.paused_connectors.clone();
                session.scheduled_path = schedule.saved_path.clone();
                if let Some(full) = schedule.agent_paths.get(agent.name()) {
                    session.programs.insert(agent, full.clone());
                }
                let edit = schedule.mode != ScheduleMode::Read;
                if edit && !session.git {
                    let msg = "refused: closed-Ringo editing schedule requires a git repository (never edits the owner's folder directly)".to_string();
                    let _ = finish_run(
                        state_root,
                        schedule.id,
                        RunEnd::Failed,
                        None,
                        Some(msg.clone()),
                        now_unix(),
                    );
                    notify(agent, "stopped", &schedule.repo);
                    notes.push(msg);
                    continue;
                }
                let id = match session.launch_scheduled_agent(agent, edit, &schedule.text, session.mode) {
                    Ok(id) => id,
                    Err(e) => {
                        let _ = finish_run(
                            state_root,
                            schedule.id,
                            RunEnd::Failed,
                            None,
                            Some(e.clone()),
                            now_unix(),
                        );
                        notify(agent, "stopped", &schedule.repo);
                        notes.push(e);
                        continue;
                    }
                };
                let timeout = Duration::from_secs(schedule.closed_timeout_secs.max(60));
                let started = Instant::now();
                let mut needed_you: Option<String> = None;
                let mut timed_out = false;
                while session.jobs[id - 1].running() {
                    session.pump();
                    // Nobody is there to answer (5.5): decline every question and remember what was asked.
                    while let Some((jid, perm)) = session.pending().map(|(j, p)| (j, p.clone())) {
                        needed_you.get_or_insert_with(|| crate::parse::short(&perm.what, 160));
                        let _ = session.decide(jid, &perm.id, crate::Decision::Deny);
                    }
                    if started.elapsed() >= timeout {
                        timed_out = true;
                        let _ = session.kill(id);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                // Wait briefly for killed process group cleanup.
                let grace = Instant::now();
                while session.jobs[id - 1].running() && grace.elapsed() < Duration::from_secs(5) {
                    session.pump();
                    std::thread::sleep(Duration::from_millis(50));
                }
                let job = &session.jobs[id - 1];
                let end = if timed_out { RunEnd::Failed } else { RunEnd::of(job) };
                let ok = end == RunEnd::Done;
                let total_tokens = job.tokens.total();
                let tokens = (total_tokens > 0).then_some(total_tokens);
                let status_label = if timed_out {
                    "timed out".to_string()
                } else if needed_you.is_some() {
                    "needed you".to_string()
                } else if ok {
                    if late { "done (late)" } else { "done" }.to_string()
                } else if end == RunEnd::PlanLimit {
                    "skipped: plan limit used up".to_string()
                } else {
                    "failed".to_string()
                };
                let note = match (&needed_you, timed_out) {
                    (Some(asked), _) => Some(format!("needed you: {asked}")),
                    (_, true) => Some(format!("timed out after {}s", timeout.as_secs())),
                    _ => None,
                };
                let summary = ClosedRunSummary {
                    schedule_id: schedule.id,
                    repo: schedule.repo.clone(),
                    agent: schedule.agent.clone(),
                    finished_at: now_unix(),
                    status: status_label,
                    late,
                    needed_you: needed_you.clone(),
                    worktree: job.worktree.clone(),
                    base: job.base.clone(),
                    job_dir: Some(job.dir.clone()),
                    tokens_used: tokens,
                };
                let _ = with_store_mut(state_root, |store| {
                    store.closed_runs.push(summary);
                    let old = store.closed_runs.len().saturating_sub(KEEP_CLOSED_RUNS);
                    store.closed_runs.drain(..old);
                    Ok(())
                });
                let _ = finish_run(state_root, schedule.id, end, tokens, note, now_unix());
                let verb = if needed_you.is_some() {
                    "needs you"
                } else if ok {
                    "finished"
                } else {
                    "stopped"
                };
                notify(agent, verb, &schedule.repo);
                notes.push(format!("schedule #{}: {verb}", schedule.id));
            }
            other => notes.push(format!("{other:?}")),
        }
    }
    if run.by_timer {
        rearm_timer_if_enabled_inner(state_root, home, run.exe, true)?;
    }
    Ok(notes.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fake US-style DST timezone for deterministic tests:
    /// Spring forward on 2026-03-08 at 07:00 UTC (01:59 EST -05:00 -> 03:00 EDT -04:00).
    /// Fall back on 2026-11-01 at 06:00 UTC (01:59 EDT -04:00 -> 01:00 EST -05:00).
    struct FakeDstTz;
    impl WallTz for FakeDstTz {
        fn local_at(&self, unix_secs: i64) -> LocalDateTime {
            let spring = unix_from_utc_ymd_hm(2026, 3, 8, 7, 0);
            let fall = unix_from_utc_ymd_hm(2026, 11, 1, 6, 0);
            let offset = if unix_secs >= spring && unix_secs < fall {
                -4 * 3600
            } else {
                -5 * 3600
            };
            utc_from_unix(unix_secs + offset)
        }
    }

    #[test]
    fn dst_spring_forward_skips_to_next_minute_and_fall_back_runs_once() {
        let tz = FakeDstTz;
        // 02:30 does not exist on 2026-03-08; resolves to 03:00 EDT (07:00 UTC).
        let spring = resolve_local_minute(&tz, 2026, 3, 8, 2, 30);
        let dt = tz.local_at(spring);
        assert_eq!((dt.year, dt.month, dt.day, dt.hour, dt.minute), (2026, 3, 8, 3, 0));

        // 01:30 occurs twice on 2026-11-01 (05:30 UTC EDT and 06:30 UTC EST); picks first (05:30 UTC).
        let fall = resolve_local_minute(&tz, 2026, 11, 1, 1, 30);
        assert_eq!(fall, unix_from_utc_ymd_hm(2026, 11, 1, 5, 30));
    }

    #[test]
    fn two_claims_run_once_and_dead_running_is_interrupted_without_rerun() {
        let dir = std::env::temp_dir().join(format!("ringo-sched-{}", crate::task::request_id()));
        let repo = dir.join("proj");
        fs::create_dir_all(&repo).unwrap();
        let tz = FakeDstTz;
        let t0 = unix_from_utc_ymd_hm(2026, 6, 1, 12, 0);
        let s = add_schedule(
            &dir,
            Schedule {
                id: 0,
                repo: repo.clone(),
                agent: "claude".into(),
                text: "check tests".into(),
                cadence: Cadence::Once,
                mode: ScheduleMode::from_session(Mode::Full),
                status: ScheduleStatus::Active,
                created_at: t0,
                due_at: t0 + 60,
                max_runs: 1,
                ends_at: None,
                runs_started: 0,
                runs_finished: 0,
                skipped: 0,
                consecutive_failures: 0,
                tokens_used: None,
                tokens_partial: false,
                last_fired_at: None,
                last_note: None,
                running_pid: None,
                last_late: false,
                saved_path: None,
                agent_paths: BTreeMap::new(),
                closed_timeout_secs: DEFAULT_CLOSED_TIMEOUT_SECS,
            },
        )
        .unwrap();
        assert_eq!(s.mode, ScheduleMode::Ask, "full mode is never saved");

        // First claim wins; second sees it running (no double run).
        let c1 = claim_next_due(
            &dir,
            ClaimRequest {
                repo_filter: Some(&repo),
                tz: &tz,
                now: t0 + 60,
                pid: 4242,
            },
            |_| false,
            |_| false,
            |_| true,
        )
        .unwrap();
        let c2 = claim_next_due(
            &dir,
            ClaimRequest {
                repo_filter: Some(&repo),
                tz: &tz,
                now: t0 + 60,
                pid: 9999,
            },
            |_| false,
            |_| false,
            |_| true,
        )
        .unwrap();
        assert!(matches!(c1.as_slice(), [ClaimOutcome::Run { late: false, .. }]));
        assert!(c2.is_empty());

        // Crash after marking started (pid no longer alive): marked Interrupted, never run again.
        let c3 = claim_next_due(
            &dir,
            ClaimRequest {
                repo_filter: Some(&repo),
                tz: &tz,
                now: t0 + 120,
                pid: 9999,
            },
            |_| false,
            |_| false,
            |_| false,
        )
        .unwrap();
        assert!(matches!(c3.as_slice(), [ClaimOutcome::Interrupted(_)]));
        let c4 = claim_next_due(
            &dir,
            ClaimRequest {
                repo_filter: Some(&repo),
                tz: &tz,
                now: t0 + 180,
                pid: 9999,
            },
            |_| false,
            |_| false,
            |_| false,
        )
        .unwrap();
        assert!(c4.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeating_schedule_pins_exact_call_count_overlap_late_and_failures() {
        let dir = std::env::temp_dir().join(format!("ringo-sched-rep-{}", crate::task::request_id()));
        let repo = dir.join("proj");
        fs::create_dir_all(&repo).unwrap();
        let tz = FakeDstTz;
        let t0 = unix_from_utc_ymd_hm(2026, 6, 1, 12, 0);
        let spec = parse_schedule_args("every 1h --runs 3 --days 7 @claude ping", &tz, t0).unwrap();
        let ScheduleSpec::Create {
            cadence,
            due_at,
            agent,
            text,
            max_runs,
            ends_at,
        } = spec
        else {
            panic!("expected create");
        };
        let s = add_schedule(
            &dir,
            Schedule {
                id: 0,
                repo: repo.clone(),
                agent: agent.unwrap(),
                text,
                cadence,
                mode: ScheduleMode::Ask,
                status: ScheduleStatus::Active,
                created_at: t0,
                due_at,
                max_runs,
                ends_at,
                runs_started: 0,
                runs_finished: 0,
                skipped: 0,
                consecutive_failures: 0,
                tokens_used: None,
                tokens_partial: false,
                last_fired_at: None,
                last_note: None,
                running_pid: None,
                last_late: false,
                saved_path: None,
                agent_paths: BTreeMap::new(),
                closed_timeout_secs: DEFAULT_CLOSED_TIMEOUT_SECS,
            },
        )
        .unwrap();

        let mut calls = 0u32;
        // Run 1 on time
        let c = claim_next_due(
            &dir,
            ClaimRequest {
                repo_filter: Some(&repo),
                tz: &tz,
                now: t0 + 3600,
                pid: 101,
            },
            |_| false,
            |_| false,
            |_| true,
        )
        .unwrap();
        if matches!(c.as_slice(), [ClaimOutcome::Run { late: false, .. }]) {
            calls += 1;
        }
        // Overlap at +2h while pid 101 is still alive -> skipped, NOT run
        let ov = claim_next_due(
            &dir,
            ClaimRequest {
                repo_filter: Some(&repo),
                tz: &tz,
                now: t0 + 7200,
                pid: 102,
            },
            |_| false,
            |_| false,
            |_| true,
        )
        .unwrap();
        assert!(matches!(ov.as_slice(), [ClaimOutcome::SkippedOverlap(_)]));
        // Finish run 1 with unknown tokens -> stays unknown
        finish_run(&dir, s.id, RunEnd::Done, None, None, t0 + 7300).unwrap();
        let after1 = load_store(&dir).unwrap();
        assert_eq!(after1.schedules[0].tokens_label(), "unknown");

        // Clock jumped back before last_fired_at -> does NOT re-fire
        let back = claim_next_due(
            &dir,
            ClaimRequest {
                repo_filter: Some(&repo),
                tz: &tz,
                now: t0 + 500,
                pid: 103,
            },
            |_| false,
            |_| false,
            |_| false,
        )
        .unwrap();
        assert!(back.is_empty());

        // Sleep 3.5h past next due (within 12h) -> ONE late run, not multiple
        let late = claim_next_due(
            &dir,
            ClaimRequest {
                repo_filter: Some(&repo),
                tz: &tz,
                now: t0 + 10_800 + 1800,
                pid: 104,
            },
            |_| false,
            |_| false,
            |_| false,
        )
        .unwrap();
        assert!(matches!(late.as_slice(), [ClaimOutcome::Run { late: true, .. }]));
        calls += 1;
        finish_run(&dir, s.id, RunEnd::Done, Some(500), None, t0 + 12_700).unwrap();

        // Run 3 (hits max_runs = 3)
        let r3 = claim_next_due(
            &dir,
            ClaimRequest {
                repo_filter: Some(&repo),
                tz: &tz,
                now: t0 + 14_400,
                pid: 105,
            },
            |_| false,
            |_| false,
            |_| false,
        )
        .unwrap();
        assert!(matches!(r3.as_slice(), [ClaimOutcome::Run { .. }]));
        calls += 1;
        finish_run(&dir, s.id, RunEnd::Done, Some(300), None, t0 + 14_500).unwrap();

        // Past max_runs -> 0 more calls ever
        let r4 = claim_next_due(
            &dir,
            ClaimRequest {
                repo_filter: Some(&repo),
                tz: &tz,
                now: t0 + 20_000,
                pid: 106,
            },
            |_| false,
            |_| false,
            |_| false,
        )
        .unwrap();
        assert!(r4.is_empty());
        assert_eq!(calls, 3);
        let final_store = load_store(&dir).unwrap();
        assert_eq!(final_store.schedules[0].status, ScheduleStatus::Done);
        assert_eq!(final_store.schedules[0].skipped, 1);
        assert_eq!(final_store.schedules[0].tokens_label(), "800+ (partial)");

        // Sleep > 12h on a one-shot -> Missed, 0 runs
        let one = add_schedule(
            &dir,
            Schedule {
                id: 0,
                repo: repo.clone(),
                agent: "claude".into(),
                text: "too late".into(),
                cadence: Cadence::Once,
                mode: ScheduleMode::Ask,
                status: ScheduleStatus::Active,
                created_at: t0,
                due_at: t0 + 60,
                max_runs: 1,
                ends_at: None,
                runs_started: 0,
                runs_finished: 0,
                skipped: 0,
                consecutive_failures: 0,
                tokens_used: None,
                tokens_partial: false,
                last_fired_at: None,
                last_note: None,
                running_pid: None,
                last_late: false,
                saved_path: None,
                agent_paths: BTreeMap::new(),
                closed_timeout_secs: DEFAULT_CLOSED_TIMEOUT_SECS,
            },
        )
        .unwrap();
        let miss = claim_next_due(
            &dir,
            ClaimRequest {
                repo_filter: Some(&repo),
                tz: &tz,
                now: t0 + 60 + LATE_WINDOW_SECS + 1,
                pid: 200,
            },
            |_| false,
            |_| false,
            |_| false,
        )
        .unwrap();
        assert!(matches!(miss.as_slice(), [ClaimOutcome::Missed(id)] if *id == one.id));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stops_after_three_consecutive_failures_and_renders_timer_files() {
        let dir = std::env::temp_dir().join(format!("ringo-sched-fail-{}", crate::task::request_id()));
        let repo = dir.join("proj");
        fs::create_dir_all(&repo).unwrap();
        let tz = FakeDstTz;
        let t0 = unix_from_utc_ymd_hm(2026, 6, 1, 12, 0);
        let s = add_schedule(
            &dir,
            Schedule {
                id: 0,
                repo: repo.clone(),
                agent: "claude".into(),
                text: "flaky".into(),
                cadence: Cadence::EverySecs { secs: 60 },
                mode: ScheduleMode::Ask,
                status: ScheduleStatus::Active,
                created_at: t0,
                due_at: t0 + 60,
                max_runs: 10,
                ends_at: Some(t0 + 86_400),
                runs_started: 0,
                runs_finished: 0,
                skipped: 0,
                consecutive_failures: 0,
                tokens_used: None,
                tokens_partial: false,
                last_fired_at: None,
                last_note: None,
                running_pid: None,
                last_late: false,
                saved_path: None,
                agent_paths: BTreeMap::new(),
                closed_timeout_secs: DEFAULT_CLOSED_TIMEOUT_SECS,
            },
        )
        .unwrap();
        for i in 1..=3 {
            let c = claim_next_due(
                &dir,
                ClaimRequest {
                    repo_filter: Some(&repo),
                    tz: &tz,
                    now: t0 + i * 60,
                    pid: 300 + i as u32,
                },
                |_| false,
                |_| false,
                |_| false,
            )
            .unwrap();
            assert_eq!(c.len(), 1);
            finish_run(&dir, s.id, RunEnd::Failed, None, None, t0 + i * 60 + 5).unwrap();
        }
        let st = load_store(&dir).unwrap();
        assert_eq!(st.schedules[0].status, ScheduleStatus::Stopped);

        // Render macOS and Linux timer files without any secrets, including AbandonProcessGroup for launchd re-arming.
        let mac = render_timer_files(
            TimerBackend::Launchd,
            Path::new("/Users/me"),
            Path::new("/usr/local/bin/ringo"),
            t0,
            &tz,
            false,
        );
        assert_eq!(mac.len(), 1);
        assert!(mac[0].1.contains("com.ringo.schedule") && mac[0].1.contains("<string>run</string>"));
        assert!(
            mac[0].1.contains("<key>AbandonProcessGroup</key><true/>"),
            "launchd plist must keep AbandonProcessGroup=true so detached re-arm survives job exit: {}",
            mac[0].1
        );
        // a time that passed switched off is looked for at login; a check waits for its own time
        let at_load = |is_check| {
            let (home, exe) = (Path::new("/Users/me"), Path::new("/usr/local/bin/ringo"));
            render_timer_files(TimerBackend::Launchd, home, exe, t0, &tz, is_check)[0]
                .1
                .contains("<key>RunAtLoad</key><true/>")
        };
        assert!(at_load(false) && !at_load(true));
        let linux = render_timer_files(
            TimerBackend::SystemdUser,
            Path::new("/home/me"),
            Path::new("/usr/local/bin/ringo"),
            t0,
            &tz,
            false,
        );
        assert_eq!(linux.len(), 2);
        assert!(linux[1].1.contains("Persistent=true"));

        // Sanitize notification text
        let msg = notification_text("claude", "needs you", Path::new("/tmp/my\x1b]9;bad\x07proj"));
        assert_eq!(msg, "Ringo: claude needs you · my]9;badproj");
        assert!(!msg.contains('\x1b') && !msg.contains('\x07'));
        let _ = fs::remove_dir_all(&dir);
    }

    fn made(dir: &Path, spec: &str, now: i64) -> Schedule {
        let repo = dir.join("proj");
        fs::create_dir_all(&repo).unwrap();
        let ScheduleSpec::Create {
            cadence,
            due_at,
            text,
            max_runs,
            ends_at,
            ..
        } = parse_schedule_args(spec, &FakeDstTz, now).unwrap()
        else {
            panic!("{spec}");
        };
        let s = Schedule {
            id: 0,
            repo,
            agent: "claude".into(),
            text,
            cadence,
            mode: ScheduleMode::Ask,
            status: ScheduleStatus::Active,
            created_at: now,
            due_at,
            max_runs,
            ends_at,
            runs_started: 0,
            runs_finished: 0,
            skipped: 0,
            consecutive_failures: 0,
            tokens_used: None,
            tokens_partial: false,
            last_fired_at: None,
            last_note: None,
            running_pid: None,
            last_late: false,
            saved_path: None,
            agent_paths: BTreeMap::new(),
            closed_timeout_secs: DEFAULT_CLOSED_TIMEOUT_SECS,
        };
        add_schedule(dir, s).unwrap()
    }

    fn claimed(dir: &Path, now: i64) -> Vec<ClaimOutcome> {
        let (repo_filter, tz, pid) = (None, &FakeDstTz, std::process::id());
        let req = ClaimRequest {
            repo_filter,
            tz,
            now,
            pid,
        };
        claim_next_due(dir, req, |_| false, |_| false, |pid| runner_alive(dir, pid)).unwrap()
    }

    fn only(dir: &Path) -> Schedule {
        load_store(dir).unwrap().schedules.pop().unwrap()
    }

    #[test]
    fn a_run_is_its_process_own_only_while_that_holds_its_lock() {
        let dir = std::env::temp_dir().join(format!("ringo-sched-own-{}", crate::task::request_id()));
        let t0 = unix_from_utc_ymd_hm(2026, 6, 1, 12, 0);
        made(&dir, "every 1h --runs 5 ping", t0);
        // the number of this process is alive throughout, as it is after `/restart`
        let lock = acquire_runner_lock(&dir).unwrap();
        assert!(matches!(
            claimed(&dir, t0 + 3600).as_slice(),
            [ClaimOutcome::Run { late: false, .. }]
        ));
        assert!(matches!(
            claimed(&dir, t0 + 7200).as_slice(),
            [ClaimOutcome::SkippedOverlap(_)]
        ));
        drop(lock);
        // the time after that is run, and the one that was cut short is not
        let next = claimed(&dir, t0 + 10_800);
        assert!(
            matches!(
                next.as_slice(),
                [ClaimOutcome::Interrupted(_), ClaimOutcome::Run { .. }]
            ),
            "{next:?}"
        );
        assert_eq!(only(&dir).runs_started, 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_time_given_back_is_still_run_and_the_timer_is_set_while_a_run_goes_on() {
        let dir = std::env::temp_dir().join(format!("ringo-sched-back-{}", crate::task::request_id()));
        let t0 = unix_from_utc_ymd_hm(2026, 6, 1, 12, 0);
        let s = made(&dir, "every 1h --runs 5 ping", t0);
        let _lock = acquire_runner_lock(&dir).unwrap();
        // started by a timer that knows whole minutes: on time
        assert!(matches!(
            claimed(&dir, t0 + 3660).as_slice(),
            [ClaimOutcome::Run { late: false, .. }]
        ));
        let store = load_store(&dir).unwrap();
        assert_eq!(earliest_global_due(&store), Some(t0 + 7200));
        assert_eq!(next_due_in(&store, &s.repo), Some(t0 + 7200));
        release_unstarted_claim(&dir, s.id).unwrap();
        assert_eq!(only(&dir).runs_started, 0);
        assert!(matches!(
            claimed(&dir, t0 + 4500).as_slice(),
            [ClaimOutcome::Run { late: true, .. }]
        ));
        assert_eq!((only(&dir).runs_started, only(&dir).due_at), (1, t0 + 3660 + 3600));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_used_up_plan_is_no_failure_and_the_store_stays_small() {
        let dir = std::env::temp_dir().join(format!("ringo-sched-plan-{}", crate::task::request_id()));
        let t0 = unix_from_utc_ymd_hm(2026, 6, 1, 12, 0);
        let s = made(&dir, "every 1m --runs 9 ping", t0);
        let _lock = acquire_runner_lock(&dir).unwrap();
        for i in 1..=4 {
            assert!(matches!(
                claimed(&dir, t0 + i * 60).as_slice(),
                [ClaimOutcome::Run { .. }]
            ));
            finish_run(&dir, s.id, RunEnd::PlanLimit, None, None, t0 + i * 60 + 1).unwrap();
        }
        let now = only(&dir);
        assert_eq!(
            (now.status, now.skipped, now.consecutive_failures),
            (ScheduleStatus::Active, 4, 0)
        );
        assert!(now.last_note.unwrap().contains("plan limit"));

        // nothing to do, nothing written
        let written = || fs::metadata(store_path(&dir)).unwrap().modified().unwrap();
        let before = written();
        assert!(claimed(&dir, t0 + 241).is_empty());
        assert_eq!(written(), before);

        for _ in 0..KEEP_FINISHED + 5 {
            let done = made(&dir, "in 1m x", t0);
            finish_run(&dir, done.id, RunEnd::Done, Some(1), None, t0).unwrap();
        }
        let kept = load_store(&dir).unwrap().schedules;
        assert_eq!(
            kept.len(),
            KEEP_FINISHED + 2,
            "the finished ones, the last one made and the one that goes on"
        );
        assert!(kept.iter().any(|k| k.id == s.id));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_timer_entry_is_never_set_for_a_minute_that_is_gone_once_it_is_loaded() {
        assert_eq!(
            arm_time_for(600, 1190),
            1260,
            "ten seconds before a minute begins is too close to it"
        );
        assert_eq!(arm_time_for(600, 1180), 1200);
        let odd = Path::new("/home/me/100%/a \"b\"/ringo");
        let unit = &render_timer_files(
            TimerBackend::SystemdUser,
            Path::new("/home/me"),
            odd,
            0,
            &FakeDstTz,
            false,
        )[0]
        .1;
        assert!(
            unit.contains(r#"ExecStart="/home/me/100%%/a \"b\"/ringo" schedule run"#),
            "{unit}"
        );
    }

    #[test]
    fn closed_exhaustion_check_skips_active_limit_without_burning_failures() {
        use crate::usage_ledger::UsageWriter;
        let dir = std::env::temp_dir().join(format!("ringo-sched-exhaust-{}", crate::task::request_id()));
        let repo = dir.join("proj");
        fs::create_dir_all(&repo).unwrap();
        let now = crate::limits::unix_now();
        let ledger = crate::usage_ledger::JsonlUsageLedger::new(dir.join("usage.jsonl"));
        assert!(ledger.append(&serde_json::json!({
            "at": now.saturating_sub(60),
            "agent": "claude",
            "limit": { "kind": "5h", "resets_at": now + 3600 }
        })));
        assert!(ledger.append(&serde_json::json!({
            "at": now.saturating_sub(120),
            "agent": "codex",
            "limit": { "kind": "5h", "resets_at": now.saturating_sub(60) }
        })));

        assert!(is_agent_exhausted_at(&dir, "claude", now));
        assert!(!is_agent_exhausted_at(&dir, "codex", now));
        assert!(!is_agent_exhausted_at(&dir, "agy", now));

        let tz = FakeDstTz;
        let now_i = now as i64;
        add_schedule(
            &dir,
            Schedule {
                id: 0,
                repo: repo.clone(),
                agent: "claude".into(),
                text: "check status".into(),
                cadence: Cadence::EverySecs { secs: 600 },
                mode: ScheduleMode::Read,
                status: ScheduleStatus::Active,
                created_at: now_i - 1200,
                due_at: now_i - 60,
                max_runs: 5,
                ends_at: Some(now_i + 86_400),
                runs_started: 0,
                runs_finished: 0,
                skipped: 0,
                consecutive_failures: 0,
                tokens_used: None,
                tokens_partial: false,
                last_fired_at: None,
                last_note: None,
                running_pid: None,
                last_late: false,
                saved_path: None,
                agent_paths: BTreeMap::new(),
                closed_timeout_secs: DEFAULT_CLOSED_TIMEOUT_SECS,
            },
        )
        .unwrap();

        let claimed = claim_next_due(
            &dir,
            ClaimRequest {
                repo_filter: None,
                tz: &tz,
                now: now_i,
                pid: 4242,
            },
            |name| is_agent_exhausted_at(&dir, name, now),
            |_| false,
            |_| false,
        )
        .unwrap();
        assert!(claimed.is_empty(), "exhausted agent must not be claimed");
        let store = load_store(&dir).unwrap();
        assert_eq!(store.schedules[0].skipped, 1);
        assert_eq!(store.schedules[0].consecutive_failures, 0);
        assert_eq!(store.schedules[0].status, ScheduleStatus::Active);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_bounds_and_unbounded_rejected() {
        let tz = FakeDstTz;
        let t0 = unix_from_utc_ymd_hm(2026, 6, 1, 12, 0);
        assert!(parse_schedule_args("every 1h --runs 0 ping", &tz, t0).is_err());
        assert!(parse_schedule_args("every 1h --days 0 ping", &tz, t0).is_err());
        assert!(parse_schedule_args("every 1h --runs 5000 ping", &tz, t0).is_err());
        let default_rep = parse_schedule_args("every weekday 09:00 check", &tz, t0).unwrap();
        match default_rep {
            ScheduleSpec::Create { max_runs, ends_at, .. } => {
                assert_eq!(max_runs, DEFAULT_MAX_RUNS);
                assert_eq!(ends_at, Some(t0 + i64::from(DEFAULT_MAX_DAYS) * 86_400));
            }
            _ => panic!("expected create"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn open_lock_enforces_private_modes_and_rejects_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("ringo-sched-lock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let lock_path = base.join("sub").join("state.lock");
        let file = open_lock(&lock_path).unwrap();
        drop(file);
        let dir_mode = fs::metadata(lock_path.parent().unwrap()).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        let link_path = base.join("sub").join("link.lock");
        std::os::unix::fs::symlink(&lock_path, &link_path).unwrap();
        assert!(open_lock(&link_path).is_err());
        let _ = fs::remove_dir_all(&base);
    }
}
