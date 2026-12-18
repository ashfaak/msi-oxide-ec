//! Opt-in OS power-plan actuator (`PERFEPP`, `PERFEPP1` and `PERFBOOSTMODE` via `PowrProf`).
//!
//! On hybrid CPUs (Intel 12th-gen+ P-cores + E-cores) Windows exposes a second
//! EPP knob, `PERFEPP1`, that applies to the efficiency class; both are written
//! with the same value. Under Autonomous CPPC (`PERFAUTONOMOUS = 1`) the firmware
//! uses `PERFEPP` to steer boost aggressiveness and `PERFBOOSTMODE` `1..=4` all
//! behave as Boost Enabled; when autonomous mode is off `PERFEPP` is ignored and
//! `PERFBOOSTMODE` `1` (Enabled) vs `2` (Aggressive) applies instead.

use msi_ec_protocol::OsPowerHint;

/// Processor power settings subgroup GUID (`54533251-82be-4824-96c1-47b60b740d00`).
pub const SUBGROUP_PROCESSOR_U128: u128 = 0x54533251_82be_4824_96c1_47b60b740d00;
/// Processor Energy Performance Preference (`36687f9e-e3a5-4dbf-b1dc-15eb381c6863`), `0..=100`.
pub const SETTING_PERFEPP_U128: u128 = 0x36687f9e_e3a5_4dbf_b1dc_15eb381c6863;
/// Processor Energy Performance Preference for Processor Power Efficiency Class 1
/// (`36687f9e-e3a5-4dbf-b1dc-15eb381c6864`), `0..=100` — the E-cores on hybrid CPUs.
pub const SETTING_PERFEPP1_U128: u128 = 0x36687f9e_e3a5_4dbf_b1dc_15eb381c6864;
/// Processor Performance Autonomous Mode (`8baa4a8a-14c6-4451-8e8b-14bdbd197537`),
/// `0`=Disabled, `1`=Enabled (Autonomous CPPC).
pub const SETTING_PERFAUTONOMOUS_U128: u128 = 0x8baa4a8a_14c6_4451_8e8b_14bdbd197537;
/// Processor Performance Boost Mode (`be337238-0d82-4146-a960-4f3749d470c7`), `0`=Disabled, `2`=Aggressive.
pub const SETTING_PERFBOOSTMODE_U128: u128 = 0xbe337238_0d82_4146_a960_4f3749d470c7;

/// Steers OS-level processor power hints and restores original scheme indices on disable/shutdown.
pub trait OsPowerActuator: Send {
    fn apply(&mut self, hint: &OsPowerHint, ac_online: bool) -> Result<(), String>;
    fn restore(&mut self) -> Result<(), String>;
    /// Reads the active Windows power-scheme `PERFEPP` and `PERFBOOSTMODE`
    /// indices for `ac_online` (`(None, None)` when unavailable).
    fn read_current(&self, ac_online: bool) -> (Option<u8>, Option<u8>);
    /// Reads the active Windows power-scheme `PERFAUTONOMOUS` index for
    /// `ac_online` (`None` when unavailable).
    fn read_autonomous(&self, _ac_online: bool) -> Option<bool> {
        None
    }
}

/// No-op actuator for unit tests and non-Windows platforms.
#[derive(Debug, Default)]
pub struct NoopOsPowerActuator {
    pub last_applied: Option<(OsPowerHint, bool)>,
    pub apply_count: usize,
    pub restore_count: usize,
}

impl OsPowerActuator for NoopOsPowerActuator {
    fn apply(&mut self, hint: &OsPowerHint, ac_online: bool) -> Result<(), String> {
        if self.last_applied.as_ref() == Some(&(hint.clone(), ac_online)) {
            return Ok(());
        }
        self.last_applied = Some((hint.clone(), ac_online));
        self.apply_count += 1;
        Ok(())
    }

    fn restore(&mut self) -> Result<(), String> {
        if self.last_applied.take().is_some() {
            self.restore_count += 1;
        }
        Ok(())
    }

    fn read_current(&self, ac_online: bool) -> (Option<u8>, Option<u8>) {
        match &self.last_applied {
            Some((h, ac)) if *ac == ac_online => (
                h.epp_percent,
                h.boost_mode
                    .map(|m| m.min(6))
                    .or_else(|| h.boost_enabled.map(|b| if b { 2 } else { 0 })),
            ),
            _ => (None, None),
        }
    }
}

#[cfg(windows)]
#[derive(Debug, Default)]
pub struct WindowsOsPowerActuator {
    last_applied: Option<(OsPowerHint, bool)>,
    saved_ac: Option<SavedIndices>,
    saved_dc: Option<SavedIndices>,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
struct SavedIndices {
    scheme: windows::core::GUID,
    epp: Option<u32>,
    epp1: Option<u32>,
    boost: Option<u32>,
}

#[cfg(windows)]
impl WindowsOsPowerActuator {
    pub fn new() -> Self {
        Self::default()
    }
}

#[cfg(windows)]
impl OsPowerActuator for WindowsOsPowerActuator {
    fn apply(&mut self, hint: &OsPowerHint, ac_online: bool) -> Result<(), String> {
        use windows::core::GUID;
        use windows::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HLOCAL, WIN32_ERROR};
        use windows::Win32::System::Power::{
            PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex,
            PowerSetActiveScheme, PowerWriteACValueIndex, PowerWriteDCValueIndex,
        };

        if self.last_applied.as_ref() == Some(&(hint.clone(), ac_online)) {
            return Ok(());
        }

        let subgroup = GUID::from_u128(SUBGROUP_PROCESSOR_U128);
        let setting_epp = GUID::from_u128(SETTING_PERFEPP_U128);
        let setting_epp1 = GUID::from_u128(SETTING_PERFEPP1_U128);
        let setting_boost = GUID::from_u128(SETTING_PERFBOOSTMODE_U128);

        // SAFETY: Win32 PowrProf APIs with stack-allocated GUIDs and LocalFree on scheme pointer.
        unsafe {
            let mut scheme_ptr: *mut GUID = std::ptr::null_mut();
            let err = PowerGetActiveScheme(None, &mut scheme_ptr);
            if err != ERROR_SUCCESS || scheme_ptr.is_null() {
                return Err(format!("PowerGetActiveScheme failed: {}", err.0));
            }
            let scheme = *scheme_ptr;
            let _ = LocalFree(Some(HLOCAL(scheme_ptr.cast())));

            let saved_slot = if ac_online {
                &mut self.saved_ac
            } else {
                &mut self.saved_dc
            };
            if saved_slot.as_ref().map(|s| s.scheme) != Some(scheme) {
                let mut epp_val = 0u32;
                let epp_ok = if ac_online {
                    PowerReadACValueIndex(
                        None,
                        Some(&scheme),
                        Some(&subgroup),
                        Some(&setting_epp),
                        &mut epp_val,
                    )
                } else {
                    WIN32_ERROR(PowerReadDCValueIndex(
                        None,
                        Some(&scheme),
                        Some(&subgroup),
                        Some(&setting_epp),
                        &mut epp_val,
                    ))
                };
                let mut epp1_val = 0u32;
                let epp1_ok = if ac_online {
                    PowerReadACValueIndex(
                        None,
                        Some(&scheme),
                        Some(&subgroup),
                        Some(&setting_epp1),
                        &mut epp1_val,
                    )
                } else {
                    WIN32_ERROR(PowerReadDCValueIndex(
                        None,
                        Some(&scheme),
                        Some(&subgroup),
                        Some(&setting_epp1),
                        &mut epp1_val,
                    ))
                };
                let mut boost_val = 0u32;
                let boost_ok = if ac_online {
                    PowerReadACValueIndex(
                        None,
                        Some(&scheme),
                        Some(&subgroup),
                        Some(&setting_boost),
                        &mut boost_val,
                    )
                } else {
                    WIN32_ERROR(PowerReadDCValueIndex(
                        None,
                        Some(&scheme),
                        Some(&subgroup),
                        Some(&setting_boost),
                        &mut boost_val,
                    ))
                };
                *saved_slot = Some(SavedIndices {
                    scheme,
                    epp: (epp_ok == ERROR_SUCCESS).then_some(epp_val),
                    epp1: (epp1_ok == ERROR_SUCCESS).then_some(epp1_val),
                    boost: (boost_ok == ERROR_SUCCESS).then_some(boost_val),
                });
            }

            let mut errs: Vec<String> = Vec::new();
            let mut wrote_any = false;

            if let Some(epp) = hint.epp_percent {
                let val = u32::from(epp.min(100));
                let w = if ac_online {
                    PowerWriteACValueIndex(None, &scheme, Some(&subgroup), Some(&setting_epp), val)
                } else {
                    WIN32_ERROR(PowerWriteDCValueIndex(
                        None,
                        &scheme,
                        Some(&subgroup),
                        Some(&setting_epp),
                        val,
                    ))
                };
                if w == ERROR_SUCCESS {
                    wrote_any = true;
                } else {
                    errs.push(format!("PowerWrite PERFEPP failed: {}", w.0));
                }

                // PERFEPP1 (efficiency class 1 / E-cores on hybrid CPUs) is best-effort:
                // older Windows builds and some schemes don't expose it.
                let w1 = if ac_online {
                    PowerWriteACValueIndex(None, &scheme, Some(&subgroup), Some(&setting_epp1), val)
                } else {
                    WIN32_ERROR(PowerWriteDCValueIndex(
                        None,
                        &scheme,
                        Some(&subgroup),
                        Some(&setting_epp1),
                        val,
                    ))
                };
                if w1 == ERROR_SUCCESS {
                    wrote_any = true;
                }
            }

            if let Some(val) = hint
                .boost_mode
                .map(|m| u32::from(m.min(6)))
                .or_else(|| hint.boost_enabled.map(|b| if b { 2u32 } else { 0u32 }))
            {
                let w = if ac_online {
                    PowerWriteACValueIndex(
                        None,
                        &scheme,
                        Some(&subgroup),
                        Some(&setting_boost),
                        val,
                    )
                } else {
                    WIN32_ERROR(PowerWriteDCValueIndex(
                        None,
                        &scheme,
                        Some(&subgroup),
                        Some(&setting_boost),
                        val,
                    ))
                };
                if w == ERROR_SUCCESS {
                    wrote_any = true;
                } else {
                    errs.push(format!("PowerWrite PERFBOOSTMODE failed: {}", w.0));
                }
            }

            if wrote_any {
                let act = PowerSetActiveScheme(None, Some(&scheme));
                if act != ERROR_SUCCESS {
                    errs.push(format!("PowerSetActiveScheme failed: {}", act.0));
                }
            }

            if !errs.is_empty() {
                return Err(errs.join("; "));
            }
        }

        self.last_applied = Some((hint.clone(), ac_online));
        Ok(())
    }

    fn restore(&mut self) -> Result<(), String> {
        use windows::core::GUID;
        use windows::Win32::Foundation::ERROR_SUCCESS;
        use windows::Win32::System::Power::{
            PowerSetActiveScheme, PowerWriteACValueIndex, PowerWriteDCValueIndex,
        };

        let subgroup = GUID::from_u128(SUBGROUP_PROCESSOR_U128);
        let setting_epp = GUID::from_u128(SETTING_PERFEPP_U128);
        let setting_epp1 = GUID::from_u128(SETTING_PERFEPP1_U128);
        let setting_boost = GUID::from_u128(SETTING_PERFBOOSTMODE_U128);

        let mut last_scheme: Option<GUID> = None;
        for (ac_online, saved) in [(true, self.saved_ac.take()), (false, self.saved_dc.take())] {
            let Some(s) = saved else {
                continue;
            };
            last_scheme = Some(s.scheme);
            // SAFETY: Win32 PowrProf restore of previously snapshotted indices.
            unsafe {
                if let Some(epp) = s.epp {
                    let _ = if ac_online {
                        PowerWriteACValueIndex(
                            None,
                            &s.scheme,
                            Some(&subgroup),
                            Some(&setting_epp),
                            epp,
                        )
                    } else {
                        windows::Win32::Foundation::WIN32_ERROR(PowerWriteDCValueIndex(
                            None,
                            &s.scheme,
                            Some(&subgroup),
                            Some(&setting_epp),
                            epp,
                        ))
                    };
                }
                if let Some(epp1) = s.epp1 {
                    let _ = if ac_online {
                        PowerWriteACValueIndex(
                            None,
                            &s.scheme,
                            Some(&subgroup),
                            Some(&setting_epp1),
                            epp1,
                        )
                    } else {
                        windows::Win32::Foundation::WIN32_ERROR(PowerWriteDCValueIndex(
                            None,
                            &s.scheme,
                            Some(&subgroup),
                            Some(&setting_epp1),
                            epp1,
                        ))
                    };
                }
                if let Some(boost) = s.boost {
                    let _ = if ac_online {
                        PowerWriteACValueIndex(
                            None,
                            &s.scheme,
                            Some(&subgroup),
                            Some(&setting_boost),
                            boost,
                        )
                    } else {
                        windows::Win32::Foundation::WIN32_ERROR(PowerWriteDCValueIndex(
                            None,
                            &s.scheme,
                            Some(&subgroup),
                            Some(&setting_boost),
                            boost,
                        ))
                    };
                }
            }
        }

        if let Some(scheme) = last_scheme {
            // SAFETY: Reactivate scheme so restored indices take effect.
            let act = unsafe { PowerSetActiveScheme(None, Some(&scheme)) };
            if act != ERROR_SUCCESS {
                return Err(format!("PowerSetActiveScheme restore failed: {}", act.0));
            }
        }
        self.last_applied = None;
        Ok(())
    }

    fn read_current(&self, ac_online: bool) -> (Option<u8>, Option<u8>) {
        use windows::core::GUID;
        use windows::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HLOCAL, WIN32_ERROR};
        use windows::Win32::System::Power::{
            PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex,
        };

        let subgroup = GUID::from_u128(SUBGROUP_PROCESSOR_U128);
        let setting_epp = GUID::from_u128(SETTING_PERFEPP_U128);
        let setting_boost = GUID::from_u128(SETTING_PERFBOOSTMODE_U128);

        // SAFETY: Win32 PowrProf read queries with stack GUIDs and LocalFree on scheme_ptr.
        unsafe {
            let mut scheme_ptr: *mut GUID = std::ptr::null_mut();
            if PowerGetActiveScheme(None, &mut scheme_ptr) != ERROR_SUCCESS || scheme_ptr.is_null()
            {
                return (None, None);
            }
            let scheme = *scheme_ptr;
            let _ = LocalFree(Some(HLOCAL(scheme_ptr.cast())));

            let read_idx = |setting: &GUID| -> Option<u8> {
                let mut val = 0u32;
                let err = if ac_online {
                    PowerReadACValueIndex(
                        None,
                        Some(&scheme),
                        Some(&subgroup),
                        Some(setting),
                        &mut val,
                    )
                } else {
                    WIN32_ERROR(PowerReadDCValueIndex(
                        None,
                        Some(&scheme),
                        Some(&subgroup),
                        Some(setting),
                        &mut val,
                    ))
                };
                (err == ERROR_SUCCESS && val <= 255).then_some(val as u8)
            };

            let epp = read_idx(&setting_epp).map(|v| v.min(100));
            let boost = read_idx(&setting_boost);
            (epp, boost)
        }
    }

    fn read_autonomous(&self, ac_online: bool) -> Option<bool> {
        use windows::core::GUID;
        use windows::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HLOCAL, WIN32_ERROR};
        use windows::Win32::System::Power::{
            PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex,
        };

        let subgroup = GUID::from_u128(SUBGROUP_PROCESSOR_U128);
        let setting = GUID::from_u128(SETTING_PERFAUTONOMOUS_U128);

        // SAFETY: Win32 PowrProf read query with stack GUIDs and LocalFree on scheme_ptr.
        unsafe {
            let mut scheme_ptr: *mut GUID = std::ptr::null_mut();
            if PowerGetActiveScheme(None, &mut scheme_ptr) != ERROR_SUCCESS || scheme_ptr.is_null()
            {
                return None;
            }
            let scheme = *scheme_ptr;
            let _ = LocalFree(Some(HLOCAL(scheme_ptr.cast())));

            let mut val = 0u32;
            let err = if ac_online {
                PowerReadACValueIndex(
                    None,
                    Some(&scheme),
                    Some(&subgroup),
                    Some(&setting),
                    &mut val,
                )
            } else {
                WIN32_ERROR(PowerReadDCValueIndex(
                    None,
                    Some(&scheme),
                    Some(&subgroup),
                    Some(&setting),
                    &mut val,
                ))
            };
            (err == ERROR_SUCCESS).then_some(val != 0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guids_match_windows_power_constants() {
        assert_eq!(
            SUBGROUP_PROCESSOR_U128,
            0x54533251_82be_4824_96c1_47b60b740d00
        );
        assert_eq!(SETTING_PERFEPP_U128, 0x36687f9e_e3a5_4dbf_b1dc_15eb381c6863);
        assert_eq!(
            SETTING_PERFBOOSTMODE_U128,
            0xbe337238_0d82_4146_a960_4f3749d470c7
        );
    }

    #[test]
    fn guids_match_perfepp1_and_perfautonomous() {
        assert_eq!(
            SETTING_PERFEPP1_U128,
            0x36687f9e_e3a5_4dbf_b1dc_15eb381c6864
        );
        assert_eq!(
            SETTING_PERFAUTONOMOUS_U128,
            0x8baa4a8a_14c6_4451_8e8b_14bdbd197537
        );
        // PERFEPP1 is PERFEPP's efficiency-class-1 sibling (last byte +1).
        assert_eq!(SETTING_PERFEPP1_U128, SETTING_PERFEPP_U128 + 1);
    }

    #[test]
    fn noop_actuator_read_autonomous_defaults_to_none() {
        let mut act = NoopOsPowerActuator::default();
        assert_eq!(act.read_autonomous(true), None);
        assert_eq!(act.read_autonomous(false), None);
        act.apply(
            &OsPowerHint {
                epp_percent: Some(33),
                boost_enabled: None,
                boost_mode: Some(2),
            },
            true,
        )
        .unwrap();
        assert_eq!(act.read_autonomous(true), None);
    }

    #[test]
    fn noop_actuator_deduplicates_and_restores() {
        let mut act = NoopOsPowerActuator::default();
        let h1 = OsPowerHint {
            epp_percent: Some(50),
            boost_enabled: Some(true),
            boost_mode: Some(4),
        };
        act.apply(&h1, true).unwrap();
        act.apply(&h1, true).unwrap();
        assert_eq!(act.apply_count, 1);
        assert_eq!(act.read_current(true), (Some(50), Some(4)));

        act.apply(&h1, false).unwrap();
        assert_eq!(act.apply_count, 2);

        act.restore().unwrap();
        act.restore().unwrap();
        assert_eq!(act.restore_count, 1);
    }
}
