# msi-oxide-ec Roadmap & Next-Phase Polish

---

## Phase A — Service Lifecycle Polish *(Completed)*

- [x] **Declare `Winmgmt` as an SCM service dependency** (`crates/msi-ec-daemon/src/service.rs` → `ServiceInfo.dependencies`)
- [x] **Remove redundant `GUID_SESSION_USER_PRESENCE` registration in Session 0** (`service.rs`)
- [x] **Live config hot-reload (`msi-ec reload`)** with atomic validation and rollback on error

---

## Phase B — Expanded EC Hardware Features *(Native `MSI_ACPI`)*

### Confirmed on `MS-14C4` (`Prestige 14Evo A11M`)
- [x] **Battery Charge Limit (`0xD7`, `0x80 + %`):** `msi-ec charge-limit <50..100>`, `top-up [50..100]` (one-shot charge to target, default 100% → auto-revert when reached or unplugged), and `cancel-top-up`.
- [x] **Keyboard Backlight (`0xD3`, `0x80..0x83`):** `msi-ec kbd <off|low|med|high|0..3>` with verified read-back *(optional auto-dim on low battery/lid-closed queued)*.
- [x] **Win / Fn Key Swap (`0xE8`, bit 4):** `msi-ec fn-swap <on|off|toggle>` with verified RMW bit preservation.
- [x] **Hardware Fn-Key Event Listener (`root\WMI` → `MSI_Event`):**
  - Subscribes to `MSI_Event` in `ROOT\WMI` so physical Fn hotkeys (Cooler Boost, keyboard backlight, Win/Fn swap) are adopted cooperatively instead of being overwritten on the next policy tick.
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

## Phase C — Multi-Model Onboarding & Profile Tuning Module *(Completed)*

- [x] **Multi-Model `BoardRegistry` & Optional Dual-Fan Schema:** Embedded profiles + `C:\ProgramData\msi-oxide-ec\boards\*.toml` overrides, optional `[gpu_fan]`, `[webcam]`, and `[usb_share]`.
- [x] **Guided Board Onboarding (`msi-ec probe` / `msi-ec-daemon probe`):**
  - Reads SMBIOS board/model + `MSI_ACPI` `Get_EC` firmware string, detects single- vs. dual-fan and `offset` vs. `absolute` down-thresholds, probes optional registers, and emits a validated draft `boards/<board_id>.toml` + GitHub PR Markdown report.
- [x] **Interactive Anchor & Fan Calibration (`msi-ec tune --sweep`):**
  - Safely sweeps `25% / 40% / 55% / 70%` via TTL-bounded `preview_curve` (with `85 °C` thermal backstop), measures PWM → RPM and idle baseline, and outputs `config.toml` anchor/RPM recommendations.

---

## Phase D — PowerToys, Native Rust UI & Smart Automation

- **PowerToys Integration** *(Phase 7 — see [`docs/powertoys.md`](powertoys.md))*:
  - [x] **Keyboard Manager hotkeys:** Bind shortcuts directly to zero-admin `msi-ec` commands (`mode`, `budget`, `boost`, `charge-limit`).
  - [x] **Command Palette (`CmdPal`) extension:** Thin C# WinRT extension ([`extensions/powertoys-cmdpal/`](../extensions/powertoys-cmdpal/)) speaking `docs/ipc-protocol.md` over `\\.\pipe\msi-oxide-ec`.
- **Native Rust Tray & GUI** *(Phase 9 — see [`docs/tray-gui.md`](tray-gui.md))*:
  - [x] Lightweight system tray + live telemetry/anchor curve editor (`eframe`/`egui`) backed by `msi-ec-protocol`.
- **User-Session `ContextHint` Agent & Rules** *(Phase 9 — see [`docs/tray-gui.md`](tray-gui.md))*:
  - [x] **Mic-in-use detection:** Automatically switch to `quiet` budget during video calls or recordings (`IAudioSessionManager2`).
  - [x] **Foreground app rules:** Automatically switch to `quiet` or `uncapped` budget for configured `.exe` names.
  - [x] **Quiet hours schedule:** Automatically prefer `quiet` budget during configured local hours.
- **Optional OS-Level Actuators:**
  - [x] `OsPowerHint` (`PERFEPP` / `PERFBOOSTMODE` via `PowerWriteACValueIndex` / `PowerWriteDCValueIndex` — opt-in via `os_power_hints_enabled`, see [`docs/diagnostics.md`](diagnostics.md)).
  - AC/battery display refresh-rate switching (`ChangeDisplaySettingsEx`).

---

## Phase E — Diagnostics, Observability & Distribution

- **`msi-ec doctor`** *(Phase 10 — see [`docs/diagnostics.md`](diagnostics.md))*:
  - [x] One-command health audit: `MSI_ACPI` availability, Named Pipe ACL verification, EC drift history, thermal throttling summary, and a redacted diagnostic bundle for bug reports.
- **Opt-In Telemetry Recorder** *(Phase 10 — see [`docs/diagnostics.md`](diagnostics.md))*:
  - [x] Local CSV/JSONL logging of CPU temp, fan %, RPM, `blend_t`, Shift mode, and battery rate for empirical curve & anchor tuning (`msi-ec record`).
- **Packaging & CI:**
  - GitHub Actions release workflow building checksummed `msi-ec-daemon.exe` & `msi-ec.exe`, an MSI / Inno installer, and a `winget` manifest so end users never need Rust or Visual Studio Build Tools.
