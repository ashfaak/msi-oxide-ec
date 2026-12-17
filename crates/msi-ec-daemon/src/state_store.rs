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

/// Protected DACL: full control for `SYSTEM` and `Administrators` only,
/// inherited by files and subfolders.
#[cfg(windows)]
const STATE_DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// Contents of `state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedState {
    pub schema_version: u32,
    /// Board the state was written for; state for another board is discarded.
    pub board_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_up: Option<PersistedTopUp>,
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

#[cfg(windows)]
fn lock_dir_acl(dir: &Path) {
    if let Err(e) = try_lock_dir_acl(dir) {
        warn!(
            dir = %dir.display(),
            "cannot restrict state directory to SYSTEM + Administrators: {e}"
        );
    }
}

#[cfg(not(windows))]
fn lock_dir_acl(_dir: &Path) {}

/// Applies [`STATE_DIR_SDDL`] as a protected (non-inheriting) DACL.
#[cfg(windows)]
fn try_lock_dir_acl(dir: &Path) -> io::Result<()> {
    use windows::core::{BOOL, HSTRING, PCWSTR};
    use windows::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows::Win32::Security::{
        GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION,
    };

    use crate::pipe::{win_err, SecurityDescriptor};

    let sd = SecurityDescriptor::from_sddl(STATE_DIR_SDDL)?;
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
        }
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
