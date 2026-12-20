//! Opt-in OS power-plan actuator (`PERFEPP`, `PERFEPP1`, `PERFBOOSTMODE`,
//! `PROCTHROTTLEMAX` and `PROCTHROTTLEMAX1` via `PowrProf`).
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
/// Maximum processor state (`bc5038f7-23e0-4960-96da-33abaf5935ec`), `0..=100` %.
pub const SETTING_PROCTHROTTLEMAX_U128: u128 = 0xbc5038f7_23e0_4960_96da_33abaf5935ec;
/// Maximum processor state for Processor Power Efficiency Class 1
/// (`bc5038f7-23e0-4960-96da-33abaf5935ed`) — the E-cores on hybrid CPUs.
pub const SETTING_PROCTHROTTLEMAX1_U128: u128 = 0xbc5038f7_23e0_4960_96da_33abaf5935ed;

/// Windows Settings "Power mode" overlay: Best power efficiency
/// (`961cc777-2547-4f9d-8174-7d86181b8a7a`).
pub const OVERLAY_BEST_EFFICIENCY_U128: u128 = 0x961cc777_2547_4f9d_8174_7d86181b8a7a;
/// Windows Settings "Power mode" overlay: Balanced (no overlay, all-zero GUID).
pub const OVERLAY_BALANCED_U128: u128 = 0;
/// The built-in Balanced power scheme (`381b4222-f694-41f0-9685-ff5bb260df2e`);
/// some builds report it as the effective overlay when no overlay is active.
pub const SCHEME_BALANCED_U128: u128 = 0x381b4222_f694_41f0_9685_ff5bb260df2e;
/// Windows Settings "Power mode" overlay: Best performance
/// (`ded574b5-45a0-4f42-8737-46345c09c238`).
pub const OVERLAY_BEST_PERFORMANCE_U128: u128 = 0xded574b5_45a0_4f42_8737_46345c09c238;

/// Maps an effective power-mode overlay GUID to a stable wire label:
/// `"balanced"`, `"best_power_efficiency"`, `"best_performance"` or `"custom"`.
pub fn classify_power_overlay(guid_u128: u128) -> &'static str {
    match guid_u128 {
        OVERLAY_BALANCED_U128 | SCHEME_BALANCED_U128 => "balanced",
        OVERLAY_BEST_EFFICIENCY_U128 => "best_power_efficiency",
        OVERLAY_BEST_PERFORMANCE_U128 => "best_performance",
        _ => "custom",
    }
}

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
    /// Reads the active Windows power-scheme `PROCTHROTTLEMAX` (maximum
    /// processor state, %) for `ac_online` (`None` when unavailable).
    fn read_max_cpu_pct(&self, _ac_online: bool) -> Option<u8> {
        None
    }
    /// Reads the effective Windows Settings "Power mode" overlay, classified via
    /// [`classify_power_overlay`] (`None` when unavailable).
    fn read_power_overlay(&self) -> Option<String> {
        None
    }
    /// Switches the Windows Settings "Power mode" overlay to Balanced,
    /// snapshotting the previous overlay for `ac_online` so
    /// [`OsPowerActuator::restore_overlay`] can put it back.
    fn set_balanced_overlay(&mut self, _ac_online: bool) -> Result<(), String> {
        Ok(())
    }
    /// Restores the "Power mode" overlay snapshotted by
    /// [`OsPowerActuator::set_balanced_overlay`] (no-op when nothing was changed).
    fn restore_overlay(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// No-op actuator for unit tests and non-Windows platforms.
#[derive(Debug, Default)]
pub struct NoopOsPowerActuator {
    pub last_applied: Option<(OsPowerHint, bool)>,
    pub apply_count: usize,
    pub restore_count: usize,
    pub overlay_set_count: usize,
    pub overlay_restore_count: usize,
    pub overlay_active: bool,
    last_overlay_ac: Option<bool>,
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
        let _ = self.restore_overlay();
        if self.last_applied.take().is_some() {
            self.restore_count += 1;
        }
        Ok(())
    }

    fn set_balanced_overlay(&mut self, ac_online: bool) -> Result<(), String> {
        if !self.overlay_active || self.last_overlay_ac != Some(ac_online) {
            self.overlay_active = true;
            self.last_overlay_ac = Some(ac_online);
            self.overlay_set_count += 1;
        }
        Ok(())
    }

    fn restore_overlay(&mut self) -> Result<(), String> {
        if self.overlay_active {
            self.overlay_active = false;
            self.last_overlay_ac = None;
            self.overlay_restore_count += 1;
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

    fn read_max_cpu_pct(&self, ac_online: bool) -> Option<u8> {
        match &self.last_applied {
            Some((h, ac)) if *ac == ac_online => h.max_cpu_pct.map(|v| v.clamp(5, 100)),
            _ => None,
        }
    }
}

#[cfg(windows)]
#[derive(Debug, Default)]
pub struct WindowsOsPowerActuator {
    last_applied: Option<(OsPowerHint, bool)>,
    saved_ac: Option<SavedIndices>,
    saved_dc: Option<SavedIndices>,
    /// "Power mode" overlay in effect before the first Balanced switch on AC.
    saved_overlay_ac: Option<windows::core::GUID>,
    /// "Power mode" overlay in effect before the first Balanced switch on battery.
    saved_overlay_dc: Option<windows::core::GUID>,
    /// Power source of the most recent [`OsPowerActuator::set_balanced_overlay`].
    last_overlay_ac: Option<bool>,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
struct SavedIndices {
    scheme: windows::core::GUID,
    epp: Option<u32>,
    epp1: Option<u32>,
    boost: Option<u32>,
    max_cpu: Option<u32>,
    max_cpu1: Option<u32>,
}

#[cfg(windows)]
impl WindowsOsPowerActuator {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Loads `powrprof.dll` strictly from `%SystemRoot%\System32`
/// (`LOAD_LIBRARY_SEARCH_SYSTEM32`), so the application directory, current
/// directory and `PATH` are never searched (no DLL-planting/hijacking).
#[cfg(windows)]
fn load_powrprof_system32() -> windows::core::Result<windows::Win32::Foundation::HMODULE> {
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::{LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

    // SAFETY: the file name is a static, NUL-terminated wide string and no
    // file handle is passed. `LOAD_LIBRARY_SEARCH_SYSTEM32` restricts the
    // search strictly to `%SystemRoot%\System32`. Each successful call adds a
    // reference to the module; it is deliberately never `FreeLibrary`'d so
    // function pointers resolved from it stay valid for the process lifetime.
    unsafe { LoadLibraryExW(w!("powrprof.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
}

/// Reads the raw effective Windows Settings "Power mode" overlay GUID via the
/// undocumented `PowerGetEffectiveOverlayScheme` / `PowerGetActualOverlayScheme`
/// `powrprof.dll` exports (`None` when unavailable).
#[cfg(windows)]
fn read_raw_power_overlay() -> Option<windows::core::GUID> {
    use windows::core::{s, GUID};
    use windows::Win32::System::LibraryLoader::GetProcAddress;

    /// `DWORD PowerGetEffectiveOverlayScheme(GUID *EffectiveOverlayGuid)` and
    /// `DWORD PowerGetActualOverlayScheme(GUID *ActualOverlayGuid)` (undocumented
    /// `powrprof.dll` exports, probed at runtime).
    type OverlayFn = unsafe extern "system" fn(*mut GUID) -> u32;

    let module = load_powrprof_system32().ok()?;

    // SAFETY: `module` is `powrprof.dll` loaded only from System32 and is
    // never unloaded (see `load_powrprof_system32`), so the resolved pointer
    // stays valid. The probed exports take a single out-pointer to a
    // caller-owned GUID and return a Win32 error code.
    unsafe {
        let proc = GetProcAddress(module, s!("PowerGetEffectiveOverlayScheme"))
            .or_else(|| GetProcAddress(module, s!("PowerGetActualOverlayScheme")))?;
        let f: OverlayFn = std::mem::transmute::<_, OverlayFn>(proc);
        let mut guid = GUID::from_u128(0);
        if f(&mut guid) != 0 {
            return None;
        }
        Some(guid)
    }
}

/// Sets the Windows Settings "Power mode" overlay via the undocumented
/// `PowerSetActiveOverlayScheme` `powrprof.dll` export (resolved at runtime).
#[cfg(windows)]
fn write_power_overlay(guid: &windows::core::GUID) -> Result<(), String> {
    use windows::core::{s, GUID};
    use windows::Win32::System::LibraryLoader::GetProcAddress;

    /// `DWORD PowerSetActiveOverlayScheme(const GUID *OverlaySchemeGuid)`.
    type SetOverlayFn = unsafe extern "system" fn(*const GUID) -> u32;

    let module = load_powrprof_system32()
        .map_err(|e| format!("powrprof.dll not available from System32: {e}"))?;

    // SAFETY: `module` is `powrprof.dll` loaded only from System32 and is
    // never unloaded (see `load_powrprof_system32`), so the resolved pointer
    // stays valid. The export takes a pointer to a caller-owned GUID that
    // outlives the call and returns a Win32 error code.
    unsafe {
        let proc = GetProcAddress(module, s!("PowerSetActiveOverlayScheme"))
            .ok_or_else(|| "PowerSetActiveOverlayScheme not exported".to_owned())?;
        let f: SetOverlayFn = std::mem::transmute::<_, SetOverlayFn>(proc);
        let err = f(guid as *const GUID);
        if err == 0 {
            Ok(())
        } else {
            Err(format!("PowerSetActiveOverlayScheme failed: {err}"))
        }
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
        let setting_max = GUID::from_u128(SETTING_PROCTHROTTLEMAX_U128);
        let setting_max1 = GUID::from_u128(SETTING_PROCTHROTTLEMAX1_U128);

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
                let mut max_val = 0u32;
                let max_ok = if ac_online {
                    PowerReadACValueIndex(
                        None,
                        Some(&scheme),
                        Some(&subgroup),
                        Some(&setting_max),
                        &mut max_val,
                    )
                } else {
                    WIN32_ERROR(PowerReadDCValueIndex(
                        None,
                        Some(&scheme),
                        Some(&subgroup),
                        Some(&setting_max),
                        &mut max_val,
                    ))
                };
                let mut max1_val = 0u32;
                let max1_ok = if ac_online {
                    PowerReadACValueIndex(
                        None,
                        Some(&scheme),
                        Some(&subgroup),
                        Some(&setting_max1),
                        &mut max1_val,
                    )
                } else {
                    WIN32_ERROR(PowerReadDCValueIndex(
                        None,
                        Some(&scheme),
                        Some(&subgroup),
                        Some(&setting_max1),
                        &mut max1_val,
                    ))
                };
                *saved_slot = Some(SavedIndices {
                    scheme,
                    epp: (epp_ok == ERROR_SUCCESS).then_some(epp_val),
                    epp1: (epp1_ok == ERROR_SUCCESS).then_some(epp1_val),
                    boost: (boost_ok == ERROR_SUCCESS).then_some(boost_val),
                    max_cpu: (max_ok == ERROR_SUCCESS).then_some(max_val),
                    max_cpu1: (max1_ok == ERROR_SUCCESS).then_some(max1_val),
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

            if let Some(pct) = hint.max_cpu_pct {
                let val = u32::from(pct.clamp(5, 100));
                let w = if ac_online {
                    PowerWriteACValueIndex(None, &scheme, Some(&subgroup), Some(&setting_max), val)
                } else {
                    WIN32_ERROR(PowerWriteDCValueIndex(
                        None,
                        &scheme,
                        Some(&subgroup),
                        Some(&setting_max),
                        val,
                    ))
                };
                if w == ERROR_SUCCESS {
                    wrote_any = true;
                } else {
                    errs.push(format!("PowerWrite PROCTHROTTLEMAX failed: {}", w.0));
                }

                // PROCTHROTTLEMAX1 (efficiency class 1 / E-cores) is best-effort.
                let w1 = if ac_online {
                    PowerWriteACValueIndex(None, &scheme, Some(&subgroup), Some(&setting_max1), val)
                } else {
                    WIN32_ERROR(PowerWriteDCValueIndex(
                        None,
                        &scheme,
                        Some(&subgroup),
                        Some(&setting_max1),
                        val,
                    ))
                };
                if w1 == ERROR_SUCCESS {
                    wrote_any = true;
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

        let _ = self.restore_overlay();

        let subgroup = GUID::from_u128(SUBGROUP_PROCESSOR_U128);
        let setting_epp = GUID::from_u128(SETTING_PERFEPP_U128);
        let setting_epp1 = GUID::from_u128(SETTING_PERFEPP1_U128);
        let setting_boost = GUID::from_u128(SETTING_PERFBOOSTMODE_U128);
        let setting_max = GUID::from_u128(SETTING_PROCTHROTTLEMAX_U128);
        let setting_max1 = GUID::from_u128(SETTING_PROCTHROTTLEMAX1_U128);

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
                for (setting, value) in [(&setting_max, s.max_cpu), (&setting_max1, s.max_cpu1)] {
                    let Some(value) = value else {
                        continue;
                    };
                    let _ = if ac_online {
                        PowerWriteACValueIndex(
                            None,
                            &s.scheme,
                            Some(&subgroup),
                            Some(setting),
                            value,
                        )
                    } else {
                        windows::Win32::Foundation::WIN32_ERROR(PowerWriteDCValueIndex(
                            None,
                            &s.scheme,
                            Some(&subgroup),
                            Some(setting),
                            value,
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

    fn read_max_cpu_pct(&self, ac_online: bool) -> Option<u8> {
        use windows::core::GUID;
        use windows::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HLOCAL, WIN32_ERROR};
        use windows::Win32::System::Power::{
            PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex,
        };

        let subgroup = GUID::from_u128(SUBGROUP_PROCESSOR_U128);
        let setting = GUID::from_u128(SETTING_PROCTHROTTLEMAX_U128);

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
            (err == ERROR_SUCCESS).then_some(val.min(100) as u8)
        }
    }

    fn read_power_overlay(&self) -> Option<String> {
        read_raw_power_overlay().map(|g| classify_power_overlay(g.to_u128()).to_owned())
    }

    fn set_balanced_overlay(&mut self, ac_online: bool) -> Result<(), String> {
        use windows::core::GUID;

        let Some(cur) = read_raw_power_overlay() else {
            // Overlay API unavailable (older Windows build): nothing to do.
            return Ok(());
        };
        if ac_online {
            self.saved_overlay_ac.get_or_insert(cur);
        } else {
            self.saved_overlay_dc.get_or_insert(cur);
        }
        self.last_overlay_ac = Some(ac_online);
        if classify_power_overlay(cur.to_u128()) != "balanced" {
            write_power_overlay(&GUID::from_u128(OVERLAY_BALANCED_U128))?;
        }
        Ok(())
    }

    fn restore_overlay(&mut self) -> Result<(), String> {
        let saved_ac = self.saved_overlay_ac.take();
        let saved_dc = self.saved_overlay_dc.take();
        let last_ac = self.last_overlay_ac.take();
        let chosen = match last_ac {
            Some(true) => saved_ac.or(saved_dc),
            Some(false) => saved_dc.or(saved_ac),
            None => saved_ac.or(saved_dc),
        };
        if let Some(g) = chosen {
            if classify_power_overlay(g.to_u128()) != "balanced" {
                write_power_overlay(&g)?;
            }
        }
        Ok(())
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
                max_cpu_pct: None,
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
            max_cpu_pct: None,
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

    #[test]
    fn guids_match_procthrottlemax_and_overlays() {
        assert_eq!(
            SETTING_PROCTHROTTLEMAX_U128,
            0xbc5038f7_23e0_4960_96da_33abaf5935ec
        );
        assert_eq!(
            SETTING_PROCTHROTTLEMAX1_U128,
            0xbc5038f7_23e0_4960_96da_33abaf5935ed
        );
        // PROCTHROTTLEMAX1 is PROCTHROTTLEMAX's efficiency-class-1 sibling (last byte +1).
        assert_eq!(
            SETTING_PROCTHROTTLEMAX1_U128,
            SETTING_PROCTHROTTLEMAX_U128 + 1
        );
        assert_eq!(
            OVERLAY_BEST_EFFICIENCY_U128,
            0x961cc777_2547_4f9d_8174_7d86181b8a7a
        );
        assert_eq!(OVERLAY_BALANCED_U128, 0);
        assert_eq!(SCHEME_BALANCED_U128, 0x381b4222_f694_41f0_9685_ff5bb260df2e);
        assert_eq!(
            OVERLAY_BEST_PERFORMANCE_U128,
            0xded574b5_45a0_4f42_8737_46345c09c238
        );
    }

    #[test]
    fn classify_power_overlay_labels() {
        assert_eq!(classify_power_overlay(OVERLAY_BALANCED_U128), "balanced");
        assert_eq!(classify_power_overlay(SCHEME_BALANCED_U128), "balanced");
        assert_eq!(
            classify_power_overlay(OVERLAY_BEST_EFFICIENCY_U128),
            "best_power_efficiency"
        );
        assert_eq!(
            classify_power_overlay(OVERLAY_BEST_PERFORMANCE_U128),
            "best_performance"
        );
        assert_eq!(classify_power_overlay(SETTING_PERFEPP_U128), "custom");
        assert_eq!(classify_power_overlay(u128::MAX), "custom");
    }

    #[test]
    fn noop_actuator_read_max_cpu_pct_and_overlay() {
        let mut act = NoopOsPowerActuator::default();
        assert_eq!(act.read_max_cpu_pct(true), None);
        assert_eq!(act.read_power_overlay(), None);
        act.apply(
            &OsPowerHint {
                epp_percent: Some(50),
                boost_enabled: None,
                boost_mode: Some(1),
                max_cpu_pct: Some(80),
            },
            true,
        )
        .unwrap();
        assert_eq!(act.read_max_cpu_pct(true), Some(80));
        assert_eq!(act.read_max_cpu_pct(false), None);

        // Out-of-range values are clamped into 5..=100.
        act.apply(
            &OsPowerHint {
                epp_percent: None,
                boost_enabled: None,
                boost_mode: None,
                max_cpu_pct: Some(1),
            },
            false,
        )
        .unwrap();
        assert_eq!(act.read_max_cpu_pct(false), Some(5));
        assert_eq!(act.read_power_overlay(), None);
    }

    #[test]
    fn noop_actuator_balanced_overlay_set_and_restore() {
        let mut act = NoopOsPowerActuator::default();
        assert!(!act.overlay_active);

        // Restoring with nothing set is a no-op.
        act.restore_overlay().unwrap();
        assert_eq!(act.overlay_restore_count, 0);

        act.set_balanced_overlay(true).unwrap();
        act.set_balanced_overlay(true).unwrap();
        assert!(act.overlay_active);
        assert_eq!(act.overlay_set_count, 1);

        // A power-source change re-applies.
        act.set_balanced_overlay(false).unwrap();
        assert_eq!(act.overlay_set_count, 2);

        act.restore_overlay().unwrap();
        act.restore_overlay().unwrap();
        assert!(!act.overlay_active);
        assert_eq!(act.overlay_restore_count, 1);

        // After a restore, the same power source applies again.
        act.set_balanced_overlay(false).unwrap();
        assert_eq!(act.overlay_set_count, 3);
    }

    #[test]
    fn noop_actuator_restore_also_restores_overlay() {
        let mut act = NoopOsPowerActuator::default();
        act.set_balanced_overlay(true).unwrap();
        act.apply(
            &OsPowerHint {
                epp_percent: Some(50),
                boost_enabled: None,
                boost_mode: Some(1),
                max_cpu_pct: None,
            },
            true,
        )
        .unwrap();

        act.restore().unwrap();
        assert!(!act.overlay_active);
        assert_eq!(act.overlay_restore_count, 1);
        assert_eq!(act.restore_count, 1);

        // Overlay-only state is also restored by restore().
        act.set_balanced_overlay(true).unwrap();
        act.restore().unwrap();
        assert_eq!(act.overlay_restore_count, 2);
        assert_eq!(act.restore_count, 1);
    }
}
