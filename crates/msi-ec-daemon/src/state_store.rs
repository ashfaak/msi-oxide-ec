//! Crash-safe persistence of daemon state that must survive a restart:
//! currently only an active one-shot charge top-up (`state.json`).
//!
//! Writes are atomic and durable: the JSON goes to `<path>.tmp`, is
//! `fsync`ed, then replaces `<path>` with
//! `MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)` (plain `rename` off
//! Windows). A crash therefore leaves either the old or the new file, never
//! a torn one. The production state directory can additionally be locked to
//! `SYSTEM` + `Administrators` so unprivileged users cannot plant a top-up.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use msi_ec_core::{TopUpSchedule, Weekday};
use serde::{Deserialize, Serialize};
use tracing::warn;

/// Current `state.json` layout; any other version is rejected on load.
pub const STATE_SCHEMA_VERSION: u32 = 1;
/// A persisted top-up older than this is stale and is not resumed.
pub const TOP_UP_MAX_AGE_SECS: u64 = 24 * 60 * 60;
/// Tolerated clock skew for a top-up that appears to start in the future.
pub const TOP_UP_FUTURE_SKEW_SECS: u64 = 60;
/// How long AC must stay offline before a top-up is ended, so a brief
/// connector wiggle or a resume-time power-status glitch does not cancel it.
pub const DEFAULT_TOP_UP_UNPLUG_DEBOUNCE: Duration = Duration::from_secs(15);

/// Protected DACL for `state\`: full control for `SYSTEM` and
/// `Administrators` only, inherited by files and subfolders.
#[cfg(windows)]
const STATE_DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// Protected DACL for `%ProgramData%\msi-oxide-ec` and `boards\`: full control
/// for `SYSTEM` and `Administrators`, read-only for `Builtin Users` so CLI/tray
/// can read `config.toml` and `logs\` without elevation while preventing
/// unprivileged users from planting files in `boards\`.
#[cfg(windows)]
pub const DATA_DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)";

/// Contents of `state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedState {
    pub schema_version: u32,
    /// Board the state was written for; state for another board is discarded.
    pub board_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_up: Option<PersistedTopUp>,
    /// Local date (`"YYYY-MM-DD"`) the scheduled top-up last fired, so a
    /// restart inside the schedule window does not fire it twice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_scheduled_top_up_date: Option<String>,
}

/// Length of the window after the scheduled time in which a scheduled
/// top-up may still fire (minutes).
pub const SCHEDULE_WINDOW_MINS: u32 = 30;

/// Local wall-clock time, as used by the top-up schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalWallClock {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub weekday: Weekday,
    pub hour: u8,
    pub minute: u8,
}

/// Current local wall-clock time (`GetLocalTime`).
#[cfg(windows)]
pub fn local_wall_clock() -> LocalWallClock {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: `GetLocalTime` returns a plain `SYSTEMTIME` value.
    let t = unsafe { GetLocalTime() };
    LocalWallClock {
        year: t.wYear,
        month: (t.wMonth as u8).clamp(1, 12),
        day: (t.wDay as u8).clamp(1, 31),
        weekday: Weekday::from_win32_day_of_week(t.wDayOfWeek).unwrap_or(Weekday::Mon),
        hour: (t.wHour as u8).min(23),
        minute: (t.wMinute as u8).min(59),
    }
}

/// Non-Windows stub: a fixed `2026-01-01 Thu 00:00`.
#[cfg(not(windows))]
pub fn local_wall_clock() -> LocalWallClock {
    LocalWallClock {
        year: 2026,
        month: 1,
        day: 1,
        weekday: Weekday::Thu,
        hour: 0,
        minute: 0,
    }
}

fn is_leap_year(y: u16) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: u16, m: u8) -> u8 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(y) => 29,
        2 => 28,
        _ => 31,
    }
}

/// The calendar day before `(y, m, d)`.
fn previous_day(y: u16, m: u8, d: u8) -> (u16, u8, u8) {
    if d > 1 {
        (y, m, d - 1)
    } else if m > 1 {
        (y, m - 1, days_in_month(y, m - 1))
    } else {
        (y.saturating_sub(1), 12, 31)
    }
}

/// If `schedule` is due at `now` and has not fired yet for its scheduled
/// day, returns that day's date (`"YYYY-MM-DD"`), which the caller records
/// as the new `last_fired_date`.
///
/// A schedule is due during `[scheduled, scheduled + 30 min)`; a window that
/// starts late in the evening and crosses midnight is attributed to the
/// previous day (date and weekday). An empty `days` list means every day.
pub fn scheduled_top_up_due_date(
    schedule: &TopUpSchedule,
    now: LocalWallClock,
    last_fired_date: Option<&str>,
) -> Option<String> {
    if !schedule.enabled {
        return None;
    }
    const DAY_MINS: u32 = 24 * 60;
    let now_mins = u32::from(now.hour) * 60 + u32::from(now.minute);
    let sched_mins = u32::from(schedule.hour) * 60 + u32::from(schedule.minute);
    let ((y, m, d), weekday) =
        if now_mins >= sched_mins && now_mins - sched_mins < SCHEDULE_WINDOW_MINS {
            ((now.year, now.month, now.day), now.weekday)
        } else if sched_mins + SCHEDULE_WINDOW_MINS > DAY_MINS
            && now_mins < sched_mins
            && now_mins + DAY_MINS - sched_mins < SCHEDULE_WINDOW_MINS
        {
            (
                previous_day(now.year, now.month, now.day),
                now.weekday.prev(),
            )
        } else {
            return None;
        };
    if !(schedule.days.is_empty() || schedule.days.contains(&weekday)) {
        return None;
    }
    let date = format!("{y:04}-{m:02}-{d:02}");
    (last_fired_date != Some(date.as_str())).then_some(date)
}

/// An active one-shot top-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedTopUp {
    /// Charge limit (%) raised for the top-up.
    pub target_pct: u8,
    /// Charge limit (%) restored when the top-up ends.
    pub revert_pct: u8,
    /// Wall-clock start time (seconds since the Unix epoch).
    pub started_at_unix: u64,
}

impl PersistedTopUp {
    /// Why this top-up must not be resumed at `now_unix`, or `None` if it is
    /// still within [`TOP_UP_MAX_AGE_SECS`] (allowing
    /// [`TOP_UP_FUTURE_SKEW_SECS`] of forward clock skew).
    pub fn expiry_reason(&self, now_unix: u64) -> Option<String> {
        if self.started_at_unix > now_unix.saturating_add(TOP_UP_FUTURE_SKEW_SECS) {
            Some(format!(
                "started {}s in the future (clock moved backwards?)",
                self.started_at_unix - now_unix
            ))
        } else {
            let age = now_unix.saturating_sub(self.started_at_unix);
            (age > TOP_UP_MAX_AGE_SECS)
                .then(|| format!("started {age}s ago (> {TOP_UP_MAX_AGE_SECS}s)"))
        }
    }
}

/// Current wall-clock time in whole seconds since the Unix epoch (`0` if the
/// clock is set before 1970).
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Atomically writes `state` to `path` (creating the parent directory).
/// With `lock_acl`, the parent directory's DACL is first restricted to
/// `SYSTEM` + `Administrators` (best effort, Windows only).
pub fn save(path: &Path, state: &PersistedState, lock_acl: bool) -> Result<(), String> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        if lock_acl {
            lock_dir_acl(dir);
        }
    }
    let json =
        serde_json::to_vec_pretty(state).map_err(|e| format!("cannot serialize state: {e}"))?;
    let tmp = tmp_path(path);
    write_synced(&tmp, &json)
        .and_then(|()| replace_file(&tmp, path))
        .map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("cannot write {}: {e}", path.display())
        })
}

/// Reads `path`. A missing file is `Ok(None)`; unreadable, malformed or
/// wrong-schema files are errors (the file is left in place).
pub fn load(path: &Path) -> Result<Option<PersistedState>, String> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let state: PersistedState = serde_json::from_slice(&bytes)
        .map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
    if state.schema_version != STATE_SCHEMA_VERSION {
        return Err(format!(
            "{}: unsupported schema_version {} (expected {STATE_SCHEMA_VERSION})",
            path.display(),
            state.schema_version
        ));
    }
    Ok(Some(state))
}

/// Deletes `path`; a missing file is fine, other failures are logged.
pub fn remove(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => warn!(path = %path.display(), "cannot remove persisted state: {e}"),
    }
}

/// File name of the onboarding journal, stored next to `state.json`.
pub const ONBOARDING_FILE_NAME: &str = "onboarding.json";
/// Maximum number of journal events kept in `onboarding.json`.
pub const ONBOARDING_MAX_EVENTS: usize = 50;

/// Contents of `onboarding.json`: survives restarts so UIs can explain why a
/// trial or draft board was reverted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedOnboardingState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_revert_reason: Option<String>,
    /// Most recent onboarding events (oldest first), capped at
    /// [`ONBOARDING_MAX_EVENTS`].
    #[serde(default)]
    pub events: Vec<String>,
}

impl PersistedOnboardingState {
    /// Appends `event` (prefixed with the Unix timestamp), dropping the
    /// oldest entries beyond [`ONBOARDING_MAX_EVENTS`].
    pub fn push_event(&mut self, event: impl AsRef<str>) {
        self.events
            .push(format!("{} {}", now_unix_secs(), event.as_ref()));
        self.cap_events();
    }

    fn cap_events(&mut self) {
        if self.events.len() > ONBOARDING_MAX_EVENTS {
            let excess = self.events.len() - ONBOARDING_MAX_EVENTS;
            self.events.drain(..excess);
        }
    }
}

/// `onboarding.json` path in the same directory as `state_path`.
pub fn onboarding_path_for(state_path: &Path) -> PathBuf {
    match state_path.parent() {
        Some(dir) => dir.join(ONBOARDING_FILE_NAME),
        None => PathBuf::from(ONBOARDING_FILE_NAME),
    }
}

/// Atomically writes `state` to `path` (event list capped). With `lock_acl`,
/// the parent directory is restricted to `SYSTEM` + `Administrators`.
pub fn save_onboarding(
    path: &Path,
    state: &PersistedOnboardingState,
    lock_acl: bool,
) -> Result<(), String> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        if lock_acl {
            lock_dir_acl(dir);
        }
    }
    let mut capped = state.clone();
    capped.cap_events();
    let json = serde_json::to_vec_pretty(&capped)
        .map_err(|e| format!("cannot serialize onboarding state: {e}"))?;
    let tmp = tmp_path(path);
    write_synced(&tmp, &json)
        .and_then(|()| replace_file(&tmp, path))
        .map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("cannot write {}: {e}", path.display())
        })
}

/// Reads `onboarding.json`. A missing file is `Ok(None)`.
pub fn load_onboarding(path: &Path) -> Result<Option<PersistedOnboardingState>, String> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let mut state: PersistedOnboardingState = serde_json::from_slice(&bytes)
        .map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
    state.cap_events();
    Ok(Some(state))
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut s = OsString::from(path.as_os_str());
    s.push(".tmp");
    PathBuf::from(s)
}

fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut f = File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

#[cfg(windows)]
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let from = HSTRING::from(from.as_os_str());
    let to = HSTRING::from(to.as_os_str());
    // SAFETY: both are valid NUL-terminated wide strings that outlive the call.
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(crate::pipe::win_err)
}

#[cfg(not(windows))]
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

/// Atomically writes `bytes` to `path` (creating parent dirs if needed) via
/// a synced `.tmp` file and `MoveFileExW` / `rename`.
pub fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = tmp_path(path);
    write_synced(&tmp, bytes)
        .and_then(|()| replace_file(&tmp, path))
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
}

/// Ensures `dir` exists and applies [`DATA_DIR_SDDL`] (non-fatal on failure).
#[cfg(windows)]
pub fn lock_data_dir_acl(dir: &Path) {
    if let Err(e) = fs::create_dir_all(dir) {
        warn!(dir = %dir.display(), "cannot create data directory: {e}");
        return;
    }
    if let Err(e) = try_apply_sddl(dir, DATA_DIR_SDDL) {
        warn!(
            dir = %dir.display(),
            "cannot restrict data directory ACL to SYSTEM + Admins + Read-Only Users: {e}"
        );
    }
}

#[cfg(not(windows))]
pub fn lock_data_dir_acl(dir: &Path) {
    let _ = fs::create_dir_all(dir);
}

#[cfg(windows)]
fn lock_dir_acl(dir: &Path) {
    if let Err(e) = try_apply_sddl(dir, STATE_DIR_SDDL) {
        warn!(
            dir = %dir.display(),
            "cannot restrict state directory to SYSTEM + Administrators: {e}"
        );
    }
}

#[cfg(not(windows))]
fn lock_dir_acl(_dir: &Path) {}

/// Applies `sddl` as a protected (non-inheriting) DACL.
#[cfg(windows)]
fn try_apply_sddl(dir: &Path, sddl: &str) -> io::Result<()> {
    use windows::core::{BOOL, HSTRING, PCWSTR};
    use windows::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows::Win32::Security::{
        GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION,
    };

    use crate::pipe::{win_err, SecurityDescriptor};

    let sd = SecurityDescriptor::from_sddl(sddl)?;
    let mut present = BOOL::default();
    let mut defaulted = BOOL::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `sd` is a valid self-relative descriptor; `dacl` points into it
    // and is only used while `sd` is alive.
    unsafe { GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) }
        .map_err(win_err)?;
    if !present.as_bool() || dacl.is_null() {
        return Err(io::Error::other("state directory SDDL has no DACL"));
    }
    let name = HSTRING::from(dir.as_os_str());
    // SAFETY: `name` is NUL-terminated and `dacl` is valid for the call.
    unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(name.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl.cast_const()),
            None,
        )
    }
    .ok()
    .map_err(win_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_state(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("msi-oxide-ec-state-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("state").join("state.json")
    }

    fn sample() -> PersistedState {
        PersistedState {
            schema_version: STATE_SCHEMA_VERSION,
            board_id: "MS-14C4".into(),
            top_up: Some(PersistedTopUp {
                target_pct: 100,
                revert_pct: 60,
                started_at_unix: 1_700_000_000,
            }),
            last_scheduled_top_up_date: None,
        }
    }

    #[test]
    fn last_scheduled_date_is_optional_and_roundtrips() {
        // Pre-Phase-13 files (no field) still load.
        let old: PersistedState = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "board_id": "MS-14C4"
        }))
        .unwrap();
        assert_eq!(old.last_scheduled_top_up_date, None);

        let s = PersistedState {
            top_up: None,
            last_scheduled_top_up_date: Some("2026-03-02".into()),
            ..sample()
        };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["last_scheduled_top_up_date"], "2026-03-02");
        assert!(v.get("top_up").is_none());
        let p = temp_state("sched-date");
        save(&p, &s, false).unwrap();
        assert_eq!(load(&p).unwrap(), Some(s));
        remove(&p);
    }

    fn sched(hour: u8, minute: u8, days: Vec<Weekday>) -> TopUpSchedule {
        TopUpSchedule {
            enabled: true,
            hour,
            minute,
            days,
            target_pct: 100,
            revert_pct: None,
        }
    }

    /// Tuesday 2026-03-03 at `hour:minute`.
    fn at(hour: u8, minute: u8) -> LocalWallClock {
        LocalWallClock {
            year: 2026,
            month: 3,
            day: 3,
            weekday: Weekday::Tue,
            hour,
            minute,
        }
    }

    #[test]
    fn schedule_window_bounds() {
        let s = sched(6, 0, vec![]);
        let due = |c| scheduled_top_up_due_date(&s, c, None);
        assert_eq!(due(at(6, 0)).as_deref(), Some("2026-03-03"), "exact match");
        assert_eq!(due(at(6, 15)).as_deref(), Some("2026-03-03"), "+15 min");
        assert_eq!(due(at(6, 29)).as_deref(), Some("2026-03-03"), "+29 min");
        assert_eq!(due(at(6, 30)), None, "+30 min is outside");
        assert_eq!(due(at(5, 59)), None, "before");
        assert_eq!(due(at(18, 0)), None);

        let disabled = TopUpSchedule {
            enabled: false,
            ..s.clone()
        };
        assert_eq!(scheduled_top_up_due_date(&disabled, at(6, 0), None), None);
    }

    #[test]
    fn schedule_midnight_rollover_uses_previous_day() {
        let s = sched(23, 50, vec![Weekday::Sat]);
        // Sunday 2026-03-01 00:10 -> fired for Saturday 2026-02-28.
        let now = LocalWallClock {
            year: 2026,
            month: 3,
            day: 1,
            weekday: Weekday::Sun,
            hour: 0,
            minute: 10,
        };
        assert_eq!(
            scheduled_top_up_due_date(&s, now, None).as_deref(),
            Some("2026-02-28")
        );
        // Only Sunday selected: the window belongs to Saturday, so no.
        assert_eq!(
            scheduled_top_up_due_date(&sched(23, 50, vec![Weekday::Sun]), now, None),
            None
        );
        // 00:20 is 30 min after 23:50: outside.
        assert_eq!(
            scheduled_top_up_due_date(&s, LocalWallClock { minute: 20, ..now }, None),
            None
        );
        // Year and leap-year rollover.
        let ny = LocalWallClock {
            year: 2026,
            month: 1,
            day: 1,
            weekday: Weekday::Thu,
            hour: 0,
            minute: 5,
        };
        assert_eq!(
            scheduled_top_up_due_date(&sched(23, 45, vec![]), ny, None).as_deref(),
            Some("2025-12-31")
        );
        let leap = LocalWallClock {
            year: 2028,
            month: 3,
            day: 1,
            weekday: Weekday::Wed,
            hour: 0,
            minute: 0,
        };
        assert_eq!(
            scheduled_top_up_due_date(&sched(23, 59, vec![Weekday::Tue]), leap, None).as_deref(),
            Some("2028-02-29")
        );
        assert_eq!(previous_day(2100, 3, 1), (2100, 2, 28));
        assert_eq!(previous_day(2000, 3, 1), (2000, 2, 29));
        assert_eq!(previous_day(2026, 5, 1), (2026, 4, 30));
    }

    #[test]
    fn schedule_weekday_filter_daily_and_dedupe() {
        let weekdays = sched(6, 0, vec![Weekday::Mon, Weekday::Wed]);
        assert_eq!(scheduled_top_up_due_date(&weekdays, at(6, 5), None), None);
        let wed = LocalWallClock {
            day: 4,
            weekday: Weekday::Wed,
            ..at(6, 5)
        };
        assert_eq!(
            scheduled_top_up_due_date(&weekdays, wed, None).as_deref(),
            Some("2026-03-04")
        );

        // `days: []` = every day.
        let daily = sched(6, 0, vec![]);
        for (day, wd) in [(2, Weekday::Mon), (7, Weekday::Sat), (8, Weekday::Sun)] {
            let c = LocalWallClock {
                day,
                weekday: wd,
                ..at(6, 0)
            };
            assert!(
                scheduled_top_up_due_date(&daily, c, None).is_some(),
                "{wd:?}"
            );
        }

        // Already fired today: deduped; yesterday's date does not block.
        assert_eq!(
            scheduled_top_up_due_date(&daily, at(6, 10), Some("2026-03-03")),
            None
        );
        assert_eq!(
            scheduled_top_up_due_date(&daily, at(6, 10), Some("2026-03-02")).as_deref(),
            Some("2026-03-03")
        );
    }

    #[test]
    fn save_load_remove_roundtrip() {
        let p = temp_state("roundtrip");
        assert_eq!(load(&p).unwrap(), None, "missing file is not an error");
        save(&p, &sample(), false).unwrap();
        assert_eq!(load(&p).unwrap(), Some(sample()));
        assert!(!tmp_path(&p).exists(), "temp file is renamed away");

        // Overwrite in place.
        let cleared = PersistedState {
            top_up: None,
            ..sample()
        };
        save(&p, &cleared, false).unwrap();
        assert_eq!(load(&p).unwrap(), Some(cleared));

        remove(&p);
        assert!(!p.exists());
        remove(&p); // missing is fine
    }

    #[test]
    fn rejects_corrupt_and_foreign_schema() {
        let p = temp_state("corrupt");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "{ not json").unwrap();
        assert!(load(&p).unwrap_err().contains("cannot parse"));

        let mut v = serde_json::to_value(sample()).unwrap();
        v["schema_version"] = 99.into();
        fs::write(&p, v.to_string()).unwrap();
        assert!(load(&p).unwrap_err().contains("schema_version 99"));
        assert!(p.exists(), "a bad file is left for inspection");
    }

    #[test]
    fn wire_format_is_stable() {
        assert_eq!(
            serde_json::to_value(sample()).unwrap(),
            serde_json::json!({
                "schema_version": 1,
                "board_id": "MS-14C4",
                "top_up": {"target_pct": 100, "revert_pct": 60, "started_at_unix": 1_700_000_000u64}
            })
        );
    }

    #[test]
    fn onboarding_state_roundtrip_and_cap() {
        let p = temp_state("onboarding");
        let op = onboarding_path_for(&p);
        assert_eq!(op.parent(), p.parent());
        assert!(op.ends_with(ONBOARDING_FILE_NAME));
        assert_eq!(load_onboarding(&op).unwrap(), None);

        let mut s = PersistedOnboardingState {
            last_revert_reason: Some("trial expired".into()),
            events: Vec::new(),
        };
        for i in 0..(ONBOARDING_MAX_EVENTS + 7) {
            s.push_event(format!("event {i}"));
        }
        assert_eq!(s.events.len(), ONBOARDING_MAX_EVENTS);
        assert!(s.events[0].ends_with("event 7"));
        save_onboarding(&op, &s, false).unwrap();
        assert_eq!(load_onboarding(&op).unwrap(), Some(s));

        // Old / minimal files parse.
        fs::write(&op, "{}").unwrap();
        assert_eq!(
            load_onboarding(&op).unwrap(),
            Some(PersistedOnboardingState::default())
        );
        remove(&op);
    }

    #[test]
    fn expiry_window() {
        let t = PersistedTopUp {
            target_pct: 100,
            revert_pct: 60,
            started_at_unix: 1_000_000,
        };
        assert_eq!(t.expiry_reason(1_000_000), None);
        assert_eq!(t.expiry_reason(1_000_000 + TOP_UP_MAX_AGE_SECS), None);
        assert!(t
            .expiry_reason(1_000_000 + TOP_UP_MAX_AGE_SECS + 1)
            .is_some());
        assert_eq!(t.expiry_reason(1_000_000 - TOP_UP_FUTURE_SKEW_SECS), None);
        assert!(t
            .expiry_reason(1_000_000 - TOP_UP_FUTURE_SKEW_SECS - 1)
            .unwrap()
            .contains("future"));
    }
}
