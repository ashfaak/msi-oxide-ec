//! User-session automation rules producing [`ContextHint`] payloads.

use std::path::PathBuf;

use msi_ec_protocol::{ContextHint, NoiseBudget};
use serde::{Deserialize, Serialize};

/// Persisted user-session automation rules (`%LOCALAPPDATA%\msi-oxide-ec\tray-rules.toml`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TrayRulesConfig {
    pub enabled: bool,
    pub quiet_hours_enabled: bool,
    pub quiet_hours_start_hour: u8,
    pub quiet_hours_end_hour: u8,
    pub mic_active_quiet: bool,
    pub quiet_apps: Vec<String>,
    pub uncapped_apps: Vec<String>,
    pub ttl_secs: u64,
}

impl Default for TrayRulesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            quiet_hours_enabled: true,
            quiet_hours_start_hour: 22,
            quiet_hours_end_hour: 7,
            mic_active_quiet: true,
            quiet_apps: vec![
                "zoom.exe".to_owned(),
                "ms-teams.exe".to_owned(),
                "teams.exe".to_owned(),
            ],
            uncapped_apps: Vec::new(),
            ttl_secs: 30,
        }
    }
}

/// Snapshot of user-session signals used to evaluate [`TrayRulesConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionContext {
    pub foreground_exe: Option<String>,
    pub mic_active: bool,
    pub local_hour: u8,
}

impl TrayRulesConfig {
    pub fn rules_path() -> Option<PathBuf> {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .map(|p| p.join("msi-oxide-ec").join("tray-rules.toml"))
    }

    pub fn load_or_default() -> Self {
        let Some(path) = Self::rules_path() else {
            return Self::default();
        };
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        toml::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self) -> Result<PathBuf, String> {
        let path = Self::rules_path()
            .ok_or_else(|| "LOCALAPPDATA environment variable is not set".to_owned())?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize tray rules: {e}"))?;
        std::fs::write(&path, body)
            .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        Ok(path)
    }
}

fn exe_matches_list(exe: Option<&str>, list: &[String]) -> bool {
    let Some(exe) = exe else {
        return false;
    };
    let needle = exe.trim();
    if needle.is_empty() {
        return false;
    }
    list.iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .any(|pat| pat.eq_ignore_ascii_case(needle))
}

fn in_hour_window(hour: u8, start: u8, end: u8) -> bool {
    let h = hour % 24;
    let s = start % 24;
    let e = end % 24;
    if s == e {
        return false;
    }
    if s < e {
        h >= s && h < e
    } else {
        h >= s || h < e
    }
}

/// Evaluates session signals against [`TrayRulesConfig`] and returns the highest-priority
/// [`ContextHint`], if any rule is active.
pub fn evaluate_rules(cfg: &TrayRulesConfig, ctx: &SessionContext) -> Option<ContextHint> {
    if !cfg.enabled {
        return None;
    }
    let ttl_secs = cfg.ttl_secs.max(5);

    if cfg.mic_active_quiet && ctx.mic_active {
        return Some(ContextHint {
            source: "tray-mic".to_owned(),
            budget_override: Some(NoiseBudget::Quiet),
            ttl_secs,
        });
    }

    let fg = ctx.foreground_exe.as_deref();
    if exe_matches_list(fg, &cfg.quiet_apps) {
        return Some(ContextHint {
            source: "tray-app-quiet".to_owned(),
            budget_override: Some(NoiseBudget::Quiet),
            ttl_secs,
        });
    }

    if exe_matches_list(fg, &cfg.uncapped_apps) {
        return Some(ContextHint {
            source: "tray-app-uncapped".to_owned(),
            budget_override: Some(NoiseBudget::Uncapped),
            ttl_secs,
        });
    }

    if cfg.quiet_hours_enabled
        && in_hour_window(
            ctx.local_hour,
            cfg.quiet_hours_start_hour,
            cfg.quiet_hours_end_hour,
        )
    {
        return Some(ContextHint {
            source: "tray-quiet-hours".to_owned(),
            budget_override: Some(NoiseBudget::Quiet),
            ttl_secs,
        });
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_rules_emit_nothing() {
        let cfg = TrayRulesConfig {
            enabled: false,
            ..Default::default()
        };
        let ctx = SessionContext {
            foreground_exe: Some("zoom.exe".to_owned()),
            mic_active: true,
            local_hour: 23,
        };
        assert_eq!(evaluate_rules(&cfg, &ctx), None);
    }

    #[test]
    fn mic_active_overrides_uncapped_app() {
        let cfg = TrayRulesConfig {
            uncapped_apps: vec!["blender.exe".to_owned()],
            ..Default::default()
        };
        let ctx = SessionContext {
            foreground_exe: Some("BLENDER.EXE".to_owned()),
            mic_active: true,
            local_hour: 14,
        };
        let hint = evaluate_rules(&cfg, &ctx).expect("mic hint");
        assert_eq!(hint.source, "tray-mic");
        assert_eq!(hint.budget_override, Some(NoiseBudget::Quiet));
    }

    #[test]
    fn quiet_and_uncapped_apps_match_case_insensitively() {
        let cfg = TrayRulesConfig {
            quiet_hours_enabled: false,
            mic_active_quiet: false,
            quiet_apps: vec!["zoom.exe".to_owned()],
            uncapped_apps: vec!["rustc.exe".to_owned()],
            ..Default::default()
        };

        let q = evaluate_rules(
            &cfg,
            &SessionContext {
                foreground_exe: Some("Zoom.EXE".to_owned()),
                mic_active: false,
                local_hour: 12,
            },
        )
        .unwrap();
        assert_eq!(q.source, "tray-app-quiet");
        assert_eq!(q.budget_override, Some(NoiseBudget::Quiet));

        let u = evaluate_rules(
            &cfg,
            &SessionContext {
                foreground_exe: Some("RUSTC.EXE".to_owned()),
                mic_active: false,
                local_hour: 12,
            },
        )
        .unwrap();
        assert_eq!(u.source, "tray-app-uncapped");
        assert_eq!(u.budget_override, Some(NoiseBudget::Uncapped));
    }

    #[test]
    fn quiet_hours_handles_midnight_wrap_and_same_day() {
        let cfg = TrayRulesConfig {
            mic_active_quiet: false,
            quiet_apps: vec![],
            uncapped_apps: vec![],
            quiet_hours_enabled: true,
            quiet_hours_start_hour: 22,
            quiet_hours_end_hour: 7,
            ..Default::default()
        };
        for hour in [22, 23, 0, 6] {
            let h = evaluate_rules(
                &cfg,
                &SessionContext {
                    foreground_exe: None,
                    mic_active: false,
                    local_hour: hour,
                },
            );
            assert!(h.is_some(), "expected quiet hours at {hour}");
        }
        for hour in [7, 12, 21] {
            let h = evaluate_rules(
                &cfg,
                &SessionContext {
                    foreground_exe: None,
                    mic_active: false,
                    local_hour: hour,
                },
            );
            assert!(h.is_none(), "expected no quiet hours at {hour}");
        }

        let same_day = TrayRulesConfig {
            quiet_hours_start_hour: 13,
            quiet_hours_end_hour: 15,
            ..cfg
        };
        assert!(evaluate_rules(
            &same_day,
            &SessionContext {
                foreground_exe: None,
                mic_active: false,
                local_hour: 14,
            }
        )
        .is_some());
        assert!(evaluate_rules(
            &same_day,
            &SessionContext {
                foreground_exe: None,
                mic_active: false,
                local_hour: 15,
            }
        )
        .is_none());
    }

    #[test]
    fn toml_roundtrip_preserves_fields() {
        let cfg = TrayRulesConfig {
            enabled: true,
            quiet_hours_enabled: false,
            quiet_hours_start_hour: 23,
            quiet_hours_end_hour: 6,
            mic_active_quiet: true,
            quiet_apps: vec!["obs64.exe".to_owned()],
            uncapped_apps: vec!["blender.exe".to_owned()],
            ttl_secs: 45,
        };
        let encoded = toml::to_string_pretty(&cfg).unwrap();
        let decoded: TrayRulesConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(cfg, decoded);
    }
}
