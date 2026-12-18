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
- [x] **Battery Health & Wear Telemetry:** Design vs. full-charge capacity, wear %, and cycle count *(implemented in Phase 13 via `SetupDi*` + `IOCTL_BATTERY_QUERY_INFORMATION`)*.

### Multi-Model Gaming / dGPU EC Features
- [x] **Dual-Fan Independent CPU + dGPU Curves:** Support second fan registers (`0x80..0x97`, `0xCA:0xCB` 2nd RPM tachometer) for gaming/creator chassis *(implemented in Phase 12)*.
- **GPU MUX Switch:** MSHybrid vs. Discrete Graphics switching via `MSI_ACPI` (`Get_Device` / `Set_Device`) on supported laptops.

---

## Phase C — Multi-Model Onboarding & Profile Tuning Module *(Completed)*

- [x] **Multi-Model `BoardRegistry` & Optional Dual-Fan Schema:** Embedded profiles + `C:\ProgramData\msi-oxide-ec\boards\*.toml` overrides, optional `[gpu_fan]`, `[webcam]`, and `[usb_share]`.
- [x] **Guided Board Onboarding (`msi-ec onboard` / `msi-ec probe`):** See [`docs/onboarding.md`](onboarding.md) for the full Standby Mode, Trial Mode, and Draft Probation Watchdog workflow.
  - Reads SMBIOS board/model + `MSI_ACPI` `Get_EC` firmware string, detects single- vs. dual-fan and `offset` vs. `absolute` down-thresholds, probes optional registers, and emits a validated draft `boards\drafts\draft-<slug>.toml` + redacted GitHub issue bundle.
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
  - [x] `OsPowerHint` (`PERFEPP` / `PERFBOOSTMODE` / `PROCTHROTTLEMAX` via `PowerWriteACValueIndex` / `PowerWriteDCValueIndex` — opt-in via `os_power_hints_enabled`, see [`docs/diagnostics.md`](diagnostics.md)).

---

## Phase E — Diagnostics, Observability & Distribution

- **`msi-ec doctor`** *(Phase 10 — see [`docs/diagnostics.md`](diagnostics.md))*:
  - [x] One-command health audit: `MSI_ACPI` availability, Named Pipe ACL verification, EC drift history, thermal throttling summary, and a redacted diagnostic bundle for bug reports.
- **Opt-In Telemetry Recorder** *(Phase 10 — see [`docs/diagnostics.md`](diagnostics.md))*:
  - [x] Local CSV/JSONL logging of CPU temp, fan %, RPM, `blend_t`, Shift mode, and battery rate for empirical curve & anchor tuning (`msi-ec record`).
- **Packaging & CI:**
  - Moved into **Phase 11a / 11b** below.

---

## Completed Phases (11a–14)

### Phase 11a — Reliability Hardening, Capabilities Protocol & CI / Release Zip
- [x] **Single-instance tray & Explorer restart recovery:** Named mutex `Local\msi-oxide-ec-tray` so a second launch focuses the existing window instead of spawning a duplicate icon, plus `TaskbarCreated` message handling to re-register the tray icon if Explorer restarts.
- [x] **Bounded daemon logs:** Switch `crates/msi-ec-daemon/src/logging.rs` from unbounded daily rolling to `RollingFileAppender::builder().max_log_files(14)`.
- [x] **Crash-safe one-shot Top-Up persistence (`C:\ProgramData\msi-oxide-ec\state\state.json`):**
  - Write-ahead before touching the EC register, using `MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)` inside a `SYSTEM` + `Administrators`-ACL folder.
  - Stores `{ schema_version, board_id, top_up: { target_pct, revert_pct, started_at_unix } }`, clamped to board limits, and preserves the original `revert_pct` if re-triggered mid-top-up.
  - Applies a **15-second AC-offline debounce** at runtime, startup, and resume; expires after >24 hours or backward/forward clock skew; deletes and leaves EC untouched if `board_id` differs; surfaces corrupt state warnings in logs and the GUI without blindly overwriting the user's EC cap.
- [x] **Clean EC reset subcommand (`msi-ec-daemon reset-ec`):** Reverts any active top-up, removes `state.json`, and restores firmware `Auto` fan mode for clean uninstalls.
- [x] **IPC Protocol v2 & `BoardCapabilities`:** Add `protocol_version: u32` (default `1`) to `Response::Pong` and `Request::GetCapabilities` -> `Response::Capabilities(BoardCapabilities)` (`board_id`, `model`, `fan_count`, `has_gpu_fan`, `gpu_curve_writable`, `charge_limit_range`, `keyboard_backlight_max`, `has_fn_swap`, `has_webcam`, `has_usb_share`) so `msi-ec-tray`, `msi-ec`, and CmdPal drop hardcoded `MS-14C4` assumptions.
- [x] **Config versioning:** Add `config_version = 1` to `config.toml` ahead of Phase 12 schema additions.
- [x] **GitHub Actions CI & tagged release zip:** Run `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, mock-only `cargo test`, and `cargo-deny`; publish tagged checksummed zip (`msi-ec-daemon.exe`, `msi-ec.exe`, `msi-ec-tray.exe`, `boards/`, `SHA256SUMS.txt`, `actions/attest-build-provenance`).

### Phase 11b — Installer & `winget` Distribution
- [x] **Inno Setup installer (`installer/msi-oxide-ec.iss`):** Integrates with `msi-ec-daemon install` (SCM + recovery), clean tray shutdown via `msi-ec-tray --quit` + `taskkill` fallback (no `AppMutex`: the tray mutex is per-session `Local\`), stop-wait-replace-start upgrade flow (`sc stop` + 15 s `STOPPED` poll, recovery-safe force-kill fallback), shared `HKCU\...\Run\OxideEC` startup entry via `msi-ec-tray --enable-startup` as the original user, optional duplicate-free system `PATH` entry, and `msi-ec-daemon uninstall` + `reset-ec` on uninstall while preserving `%ProgramData%\msi-oxide-ec\config.toml`.
- [x] **Release pipeline:** `release.yml` builds the installer with ISCC alongside the zip, writes `SHA256SUMS.txt` for both, and attests both with `actions/attest-build-provenance`; CI runs `cargo-deny` in a separate parallel Linux job.
- [x] **`winget` manifests:** `packaging/winget/` (`ManifestVersion: 1.9.0`, `Ashfaak.MsiOxideEc`, `inno`, machine scope) plus `scripts/update-winget-manifest.ps1` (version / SHA-256 bump + `winget validate`). Submission checklist in [`installation.md`](installation.md#maintainer-submission-checklist).
- [x] **Signing evaluation:** SignPath Foundation OSS signing plan documented in [`installation.md`](installation.md#code-signing-roadmap); SmartScreen guidance and `gh attestation verify` instructions for unsigned releases.
- [ ] **Follow-ups:** First `winget-pkgs` submission after the `v0.1.0` tag, SignPath application, and shipping the PowerToys CmdPal MSIX as a separate release asset.

### Phase 12 — Dual-Fan / GPU Laptop Support & Auto-Adapting UI
- [x] **12a — Read-only GPU telemetry, schema refinements & adaptive UI:**
  - Keep `BoardProfile`'s existing `gpu_fan: Option<SecondaryFanConfig>`, make its curve registers optional (`Option<GpuCurveRegs>`) for shared-curve boards, and add `RpmFormula` (`PeriodDivisor` vs `LinearFactor`).
  - Read GPU temp exclusively from the EC (never NVML) and treat `0` / `0xFF` as `None` (dGPU asleep — contributes zero thermal pressure and never triggers thermal failsafe).
  - Expose optional GPU temp / fan % / RPM in `TelemetrySnapshot` and `msi-ec record`.
  - Wire capability-driven auto-adapting UI in `msi-ec-tray`: 1-fan laptops stay unchanged, while 2-fan laptops automatically show a GPU telemetry bar on Dashboard and a `Fan: [CPU] [GPU]` toggle on Curves. Keep single-binary `eframe`/`glow` (no `wgpu`, no `NvOptimusEnablement`) and verify zero Optimus dGPU wake on real hardware before considering a subprocess split.
- [x] **12b — Verified dual-fan curve writes:** Per-fan anchor curves (`gpu_quiet_anchor`, `gpu_max_anchor` in `config.toml`) driven by one shared `blend_t = max(cpu_pressure, gpu_pressure)` (shared MSI heatpipes), global Cooler Boost & Fan Mode, with graceful read-only fallback if firmware ignores GPU curve writes.
- [x] **12c — Community board catalog:** GitHub "Submit `msi-ec probe` report" issue template ([`.github/ISSUE_TEMPLATE/board-probe.yml`](../.github/ISSUE_TEMPLATE/board-probe.yml)) and verified `boards/*.toml` library.

### Phase 13 — Focused Hardware & UX Polish *(Completed)*
- [x] **Battery Health / Wear %:** Read factory design vs. full-charge capacity (and cycle count when reported) via `SetupDi*` + `IOCTL_BATTERY_QUERY_INFORMATION` (cached every 30 min off-thread), surfaced in `msi-ec status` and the tray Battery card.
- [x] **Scheduled One-Shot Top-Up:** Time/weekday schedule (`[top_up_schedule]` in `config.toml` + tray Settings editor) built on Phase 11a's crash-safe `state.json` with 30-min trigger window and per-date deduplication.
- [x] **Event-Driven Keyboard Backlight Auto-Dim:** Opt-in `kbd_auto_dim_on_battery` / `kbd_dim_on_lid_close` transitions that restore on AC/lid-open only if the user hasn't manually changed the backlight.
- **Hardware-Verified Optional Toggles *(Queued)*:** Expose Webcam kill-switch and USB Power Share in Device Controls once verified on real hardware via `BoardCapabilities`.
- **Explicitly Cut:** AC/battery display refresh-rate switching (`ChangeDisplaySettingsEx`) — Windows 11 DRR handles it natively, Session-0 cannot call it directly, and Optimus/MUX setups fight it.

### Phase 14 — Onboarding Hardening & Guided Tray Onboarding Wizard *(Completed)*
- [x] **Standby Mode & SCM Hardening:** Unrecognized MSI boards run in zero-write read-only **Standby Mode** instead of looping in SCM; non-MSI hardware without `MSI_ACPI` stops cleanly (`Win32(0)`). `C:\ProgramData\msi-oxide-ec` DACL locked (`SYSTEM` + `Admins` Full, `Users` Read & Execute) and `config.toml` writes made atomic.
- [x] **Admin-Gated Onboarding, Trial Mode & Draft Probation Watchdog:** Lock-free `ProbeHardwareEx` (optional bounded 256-byte EC RAM dump), `OnboardVerify` (reversible writes + 4s Cooler Boost `rpm_formula` pulse + non-volatile EC diff), in-memory `Trial Mode` with dead-man's switch + pending EC Auto retry, `boards/drafts/*.toml` fallback-only persistence, `state\onboarding.json` journal, and Draft Probation Watchdog (`*.toml.reverted` quarantine).
- [x] **CLI & Tray Guided Onboarding Wizard:** `msi-ec onboard` (`--verify-only`, `--start-trial`, `--commit`, `--revert`, `--export-only` to Desktop with UTF-8 safe redaction), `msi-ec tune --sweep --apply`, amber `Standby` tray icon, and resumable `OnboardingSummary`-driven Dashboard wizard launching UAC steps only via sibling `msi-ec.exe` ([`docs/onboarding.md`](onboarding.md)).
- [x] **Phase 2.5 — Opt-In Optional Feature Verification:** Passive register candidate detection (`0xD7` vs `0xEF` ambiguity guard for Charge Limit, `0xD3` in `0x80..=0x83` for Keyboard Backlight, `0xE8` 7-bit-safe mask for Win/Fn Swap), reversible UAC-gated test (`--test-feature` / `OnboardTestFeature`), interactive CLI (`--extras`) and Tray Settings **Optional Features (Extras)** Yes/No confirmation, atomic `draft-*.toml` update (`--enable-feature` / `OnboardSetFeature`), and live `GetCapabilities` refresh.

---

## Remaining / Queued

- [ ] **`winget-pkgs` & Code Signing (Phase 11b follow-ups):** First `winget-pkgs` submission after the `v0.1.0` tag, SignPath Foundation OSS signing application, and shipping the PowerToys CmdPal MSIX as a separate release asset.
- [ ] **Hardware-Verified Optional Toggles (Phase 13 queued):** Expose Webcam kill-switch and USB Power Share in Device Controls once verified on real hardware via `BoardCapabilities`.
- [ ] **Optional PowerToys Command Palette installer toggle (deferred):** Let the Inno Setup installer optionally install the CmdPal extension, either as a signed `.msix` (needs a trusted code-signing certificate) or behind a Developer-Mode-gated `[Tasks]` checkbox (sideloading an unsigned package). Deferred for now; the extension stays a separate manual install (see [`docs/powertoys.md`](powertoys.md)).
- [ ] **Additional EC Features (Phase B queued):** GPU MUX Switch, Mic/Speaker-Mute status LEDs, Firmware Windows-Key Lock, and Guided Battery Calibration Workflow as community board profiles are contributed.
