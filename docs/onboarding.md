# Onboarding a New MSI Laptop & Calibrating Curves

## 1. Standby Mode & Guided Onboarding (`msi-ec onboard`)

When `msi-ec-daemon` starts on an MSI laptop whose EC firmware does not match any profile in `boards\*.toml`, embedded built-ins, or `boards\drafts\*.toml`, it enters read-only **Standby Mode** instead of crashing or looping in Windows SCM:

- **Zero EC writes** occur while in Standby Mode.
- `msi-ec status`, `msi-ec doctor`, and `msi-ec-tray` report Standby Mode with the detected firmware string and SMBIOS model.
- On non-MSI hardware where `MSI_ACPI` WMI is absent, the service stops cleanly (`Win32(0)`).

To onboard an unsupported MSI laptop, run from an **Administrator** PowerShell prompt:

```powershell
msi-ec onboard
```

The guided workflow runs through the daemon (preventing dual EC writers):

1. **Read-only hardware probe (`probe_hardware_ex`):** inspects CPU and optional GPU fan banks, down-threshold encoding (`offset` vs `absolute`), standard control registers (`0xD2`, `0xD4`, `0x98`, `0xD7`, `0xD3`, `0xE8`), and an optional bounded 256-byte EC RAM dump (`0x00..=0xFF`, 3-pass volatile detection; `include_ec_dump: true` is **admin-gated**, so non-admin callers fall back to `include_ec_dump: false`, or pass `--no-ec-dump` to skip). Any register read errors or anomalies are recorded in a `Failures & Anomalies` table.
2. **Admin-gated write & RPM-formula check (`onboard_verify`):** runs reversible write/read-back checks (and validates known MSI register defaults) plus a 4-second Cooler Boost pulse to detect `rpm_formula` (`period_divisor` vs `linear_factor`) and capture a non-volatile before/after EC diff. If run without admin rights, `msi-ec onboard` still exports the read-only Markdown bundle (without the EC RAM dump or pulse diff) and prints instructions to re-run elevated.
3. **In-memory Trial Mode (`onboard_start_trial`):** requires a verified probe with recognized register defaults, and applies a conservative draft profile (pinned to exact EC firmware, using your `config.toml` when valid, telemetry-only shared GPU curve if 2 fans, optional toggles off by default) for `--duration` seconds (`30..=300`, default `180`) with a **dead-man's switch**:
   - Auto-reverts to EC Auto + Standby (with automatic retry on Standby ticks if the initial Auto restore fails) if the timer expires without `--commit`, CPU/GPU hits critical temperature, telemetry reads fail 3 times, fan reads `0 RPM` at `>= 80 °C` for 3 ticks, or 3 write-readback mismatches occur.
   - Commit with `msi-ec onboard --commit` (writes to `C:\ProgramData\msi-oxide-ec\boards\drafts\draft-<slug>.toml`), or revert immediately with `msi-ec onboard --revert` (or offline `msi-ec-daemon.exe onboard --revert`, which resets the EC to Auto before removing draft files).
   - **Draft Probation Watchdog:** committed draft boards stay under probation — 3 consecutive critical-temperature ticks, 3 stalled-fan ticks (`0 RPM` at `>= 80 °C`), or 3 write-readback mismatches auto-revert EC to Auto, quarantine the draft as `*.toml.reverted`, and fall back to Standby Mode (including on startup validation failure).
4. **Redacted bundle export:** writes `%USERPROFILE%\Desktop\msi-oxide-ec-onboarding-<board>.md` (or current directory if Desktop is absent) containing a privacy notice, probe/failures/EC-dump/pulse-diff report, `doctor` summary, and the last 300 lines of the daemon log (redacted UTF-8 safely for `%USERPROFILE%`, usernames, host/domain names, `OneDrive - <Org>`, and Windows SIDs), plus a short pre-filled GitHub Issue URL.
   - **Interactive `msi-ec onboard` vs `--export-only`:** an interactive elevated `msi-ec onboard` session includes the full EC RAM dump and Cooler Boost pulse diff; `--export-only` (used by the tray wizard or non-admin runs) exports the current cached probe/doctor/log snapshot without running a new pulse, and omits the EC RAM dump if run unprivileged.

### `msi-ec onboard` flag quick-reference

| Flag | Elevation | Purpose |
|---|---|---|
| *(none)* | Admin (fallback export if non-admin) | Interactive guided workflow: probe → verify → Trial Mode → commit → export bundle |
| `--no-ec-dump` | Admin / User | Skip the 256-byte EC RAM dump during probing |
| `--duration <SECS>` | Admin | Trial Mode window in seconds (`30..=300`, default `180`) |
| `--verify-only` | Admin | Run `onboard_verify` only and print JSON summary |
| `--start-trial --formula <F>` | Admin | Start Trial Mode (`period_divisor` or `linear_factor`, optional `--gpu-fan`) |
| `--commit` | Admin | Commit active Trial Mode board to `boards\drafts\draft-<slug>.toml` |
| `--revert` | Admin | Revert Trial Mode or committed draft board back to EC Auto + Standby |
| `--export-only` | User (Admin for EC dump) | Export redacted Desktop bundle + Issue URL from current daemon state |
| `--extras` | Admin | Interactive test & opt-in enablement for Charge Limit, Backlight, Win/Fn Swap |
| `--test-feature <F>` | Admin | Reversibly write-test one optional feature (`charge_limit`, `keyboard_backlight`, `fn_swap`) |
| `--enable-feature <F>` / `--disable-feature <F>` | Admin | Enable (after passing test) or disable an optional feature in `draft-*.toml` |

> [!CAUTION]
> **Emergency recovery:** If a Trial Mode or committed draft board misbehaves, run `msi-ec onboard --revert` from an **Administrator** PowerShell prompt to restore EC `Auto` and return to Standby Mode. If the `msi-oxide-ec` service is stopped or unreachable, run `msi-ec-daemon.exe onboard --revert` offline from an elevated prompt—it resets the EC to `Auto` before deleting/quarantining draft files.

You can also run the **Guided Onboarding Wizard** directly from the `msi-ec-tray` Dashboard in Standby Mode: it runs read-only probes unprivileged, hands off UAC steps to sibling `msi-ec.exe` (`--verify-only`, `--start-trial --formula ...`, `--commit`, `--revert`) so the tray itself stays unprivileged, previews live RPM under both formulas, and exports the Desktop bundle (`--export-only`).

### Optional Features ("Extras": Charge Limit, Keyboard Backlight, Win/Fn Swap)

Conservative draft profiles leave `[charge_limit]`, `[keyboard_backlight]`, and `[fn_swap]` disabled (`None`) until verified:

- **Passive filter:** `0xD7` vs `0xEF` ambiguity guard for Charge Limit (`0x8A..=0xE4`), `0xD3` in `0x80..=0x83` for Keyboard Backlight, and `0xE8 != 0xFF` for Win/Fn Swap.
- **Interactive test + opt-in enable:** Run `msi-ec onboard --extras` (or use **Settings -> Draft board active -> Optional Features (Extras)** in `msi-ec-tray`). Each candidate runs a reversible hardware test with read-back & automatic restore (`--test-feature`), and only writes the section to `draft-*.toml` and hot-reloads capabilities after you confirm (`--enable-feature` / `--disable-feature`).

## 2. Board Precedence & Draft Profiles

1. `C:\ProgramData\msi-oxide-ec\boards\*.toml` — explicit user overrides (highest priority).
2. Embedded built-in board profiles.
3. `C:\ProgramData\msi-oxide-ec\boards\drafts\*.toml` — fallback-only profiles pinned to an exact firmware string; never override embedded profiles.

To run standalone probing without the service installed (refuses to run if `\\.\pipe\msi-oxide-ec` is already active):

```powershell
msi-ec-daemon.exe probe --out-toml my-board.toml --out-md report.md
```

### Dual-fan (CPU + dGPU) laptops

When `probe` finds a second fan bank it emits a `[gpu_fan]` table:

- **Shared vs. separate GPU curve:** Many MSI laptops drive both fans from the CPU curve. Draft profiles omit the GPU curve register arrays (`up_threshold_regs`, `down_threshold_regs`, `curve_speed_regs`) so `[gpu_fan]` provides telemetry only (`gpu_curve_writable: false`). Only add those arrays if the board has separate writable GPU curve registers.
- **`rpm_formula`:** `period_divisor` (default, `rpm = rpm_multiplier / raw`) or `linear_factor` (`rpm = raw × rpm_multiplier`).

## 3. Calibrate Fan Noise & Anchors (`msi-ec tune`)

Once a board profile is active, measure your laptop's idle thermal floor and PWM → RPM curve and apply directly:

```powershell
msi-ec tune --sweep --apply
```

- `--sweep` tests four safe fan duties (`25%`, `40%`, `55%`, `70%`) using `preview_curve` with a hard `85 °C → 100%` / `90 °C → 130%` thermal safety backstop and a 10-second TTL, then restores Auto-Mode automatically.
- `--apply` merges `quiet_max_rpm`, `balanced_max_rpm`, `[quiet_anchor]`, and `[max_anchor]` into `C:\ProgramData\msi-oxide-ec\config.toml` and reloads the daemon atomically.
- Use `--dry-run` to sample only the idle baseline, or `--out tuned.toml` to save the snippet without applying.

## 4. Contribute Your Board Profile

Open the pre-filled GitHub Issue URL printed by `msi-ec onboard` (or use [`.github/ISSUE_TEMPLATE/board-probe.yml`](../.github/ISSUE_TEMPLATE/board-probe.yml)) and drag-and-drop your redacted `msi-oxide-ec-onboarding-<board>.md` file.
