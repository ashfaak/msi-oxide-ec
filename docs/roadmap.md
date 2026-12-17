# msi-oxide-ec Roadmap & Next-Phase Polish

---

## Phase A — Service Lifecycle Polish *(Completed)*

- [x] **Declare `Winmgmt` as an SCM service dependency** (`crates/msi-ec-daemon/src/service.rs` → `ServiceInfo.dependencies`)
- [x] **Remove redundant `GUID_SESSION_USER_PRESENCE` registration in Session 0** (`service.rs`)
- [x] **Live config hot-reload (`msi-ec reload`)** with atomic validation and rollback on error

---

## Phase B — Expanded EC Hardware Features *(Native `MSI_ACPI`)*

### Confirmed on `MS-14C4` (`Prestige 14Evo A11M`)
- [x] **Battery Charge Limit (`0xD7`, `0x80 + %`):** `msi-ec charge-limit <50..100>`, `top-up` (one-shot 100% → auto-revert when full or unplugged), and `cancel-top-up`.
- [x] **Keyboard Backlight (`0xD3`, `0x80..0x83`):** `msi-ec kbd <off|low|med|high|0..3>` with verified read-back *(optional auto-dim on low battery/lid-closed queued)*.
- [x] **Win / Fn Key Swap (`0xE8`, bit 4):** `msi-ec fn-swap <on|off|toggle>` with verified RMW bit preservation.
- [ ] **Hardware Fn-Key Event Listener (`root\WMI` → `MSI_Event`):**
  - Subscribe to MSI's WMI event class so physical Fn hotkeys (Cooler Boost, webcam, profile key) update daemon state cooperatively instead of being overwritten on the next policy tick.
- *Optional `MS-14C4` read-only probe (`14C4EMS1.116`):* `0x2E`/`0x2F` (`0x0B`), `0x2C` (`0x00`), `0x2D` (`0x04`), `0xBF` (`0x00`), `Get_MasterBattery` (`01 11 ...`) are readable via `MSI_ACPI`.

### Additional EC Features *(Probed Per Board)*
- **Hardware Webcam Kill-Switch (`0x2E` / `0x2F`):** Firmware/USB-level camera disconnect.
- **Mic-Mute & Speaker-Mute Status LEDs (`0x2C` / `0x2D`):** Sync/control keyboard indicator LEDs.
- **USB Power Share / Sleep Charging (`0xBF`):** Toggle USB port power delivery during sleep/shutdown.
- **Firmware Windows-Key Lock:** Disable the Windows key at the EC level.
- **Guided Battery Calibration Workflow:** Clear `0xD7` cap → full charge/discharge cycle → restore conservation cap cleanly.
- **Battery Health & Wear Telemetry (`MSI_Master_Battery` / `Get_MasterBattery`):** Design vs. full-charge capacity, wear %, voltage, and current draw.

### Multi-Model Gaming / dGPU EC Features
- **Dual-Fan Independent CPU + dGPU Curves:** Support second fan registers (`0x80..0x97`, `0xCA:0xCB` 2nd RPM tachometer) for gaming/creator chassis.
- **GPU MUX Switch:** MSHybrid vs. Discrete Graphics switching via `MSI_ACPI` (`Get_Device` / `Set_Device`) on supported laptops.

---

## Phase C — Multi-Model Onboarding & Profile Tuning Module

- **Guided Board Onboarding (`msi-ec probe` / `msi-ec-daemon --probe`):**
  - Reads SMBIOS board/model + `MSI_ACPI` `Get_EC` firmware string.
  - Safely probes single- vs. dual-fan registers and detects `offset` vs. `absolute` down-threshold encoding.
  - Probes optional feature registers (`0xD7`, `0xD3`, `0xE8`, `0x2E`, `0xBF`, `0x2C`) read-only first, with opt-in reversible single-byte verification.
  - Generates a draft `boards/<board_id>.toml` and a GitHub PR-ready hardware compatibility report.
- **Interactive Anchor & Fan Calibration Wizard (`msi-ec tune`):**
  - Sweeps fan duty points briefly to characterize the laptop's real **PWM % → RPM** curve so `quiet_max_rpm` and `balanced_max_rpm` match actual acoustics.
  - Measures the idle thermal floor and recommends wide low-end hysteresis to eliminate fan pulsing.
  - Guided `quiet_anchor` / `max_anchor` tuning with live preview and automatic rollback if unconfirmed.

---

## Phase D — PowerToys, Native Rust UI & Smart Automation

- **PowerToys Integration** *(Phase 7 — see [`docs/powertoys.md`](powertoys.md))*:
  - [x] **Keyboard Manager hotkeys:** Bind shortcuts directly to zero-admin `msi-ec` commands (`mode`, `budget`, `boost`, `charge-limit`).
  - [x] **Command Palette (`CmdPal`) extension:** Thin C# WinRT extension ([`extensions/powertoys-cmdpal/`](../extensions/powertoys-cmdpal/)) speaking `docs/ipc-protocol.md` over `\\.\pipe\msi-oxide-ec`.
- **Native Rust Tray & GUI:**
  - Lightweight system tray + live telemetry/anchor curve editor (`egui` or `iced`) backed by `msi-ec-protocol`.
- **User-Session `ContextHint` Agent & Rules:**
  - **Mic-in-use detection:** Automatically switch to `quiet` budget during video calls or recordings.
  - **Foreground app / fullscreen rules:** Automatically raise budget to `uncapped` for games, builds, or renders.
  - **Dock / external monitor & schedule rules:** Quiet hours at night, or scheduled morning top-up to `100%` before commute.
- **Optional OS-Level Actuators:**
  - `OsPowerHint` (`PERFEPP` / `PERFBOOSTMODE` via `PowerWriteACValueIndex`).
  - AC/battery display refresh-rate switching (`ChangeDisplaySettingsEx`).

---

## Phase E — Diagnostics, Observability & Distribution

- **`msi-ec doctor`:**
  - One-command health audit: `MSI_ACPI` availability, Named Pipe ACL verification, EC drift history, thermal throttling summary, and a redacted diagnostic bundle for bug reports.
- **Opt-In Telemetry Recorder:**
  - Local CSV/JSONL logging of CPU temp, fan %, RPM, `blend_t`, Shift mode, and battery rate for empirical curve & anchor tuning.
- **Packaging & CI:**
  - GitHub Actions release workflow building checksummed `msi-ec-daemon.exe` & `msi-ec.exe`, an MSI / Inno installer, and a `winget` manifest so end users never need Rust or Visual Studio Build Tools.
