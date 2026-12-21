# msi-oxide-ec

A Rust Windows service, CLI, and system tray app for MSI laptop fan curves, Shift performance modes, Cooler Boost, battery charge limits, keyboard backlight, and Win/Fn key swap — replacing MSI Center and WinRing0-based tools.

Dual-licensed under MIT or Apache-2.0.

## Screenshots

![Oxide EC Dashboard](docs/assets/tray-dashboard.png)

| Curves | Settings |
|---|---|
| ![Oxide EC Curves](docs/assets/tray-curves.png) | ![Oxide EC Settings](docs/assets/tray-settings.png) |

## Why it exists

- **No WinRing0:** Uses Windows' built-in `root\WMI` → `MSI_ACPI` (`Package_32`) bridge over COM, so there is no vulnerable kernel driver to trigger Defender.
- **No UAC prompts:** The `LocalSystem` service (`msi-oxide-ec`) owns the WMI handle and exposes `\\.\pipe\msi-oxide-ec` locally (`PIPE_REJECT_REMOTE_CLIENTS`). Ordinary user-session clients get read and `FILE_WRITE_DATA` access only (no `FILE_CREATE_PIPE_INSTANCE`).
- **Read-back verification:** Every register write reads before, writes, settles, and reads back (retrying once on mismatch), using read-modify-write for bitfields (`0x98`, `0xE8`).
- **Small footprint:** About 6.5 MB private RAM and near-zero idle CPU.

```mermaid
flowchart LR
  subgraph UserSession["User Session (No UAC)"]
    CLI["msi-ec CLI"]
    Tray["msi-ec-tray (egui + ContextHint)"]
    CmdPal["PowerToys CmdPal"]
  end
  Pipe["Named Pipe \\\\.\\pipe\\msi-oxide-ec (v3 JSON, SDDL + Admin token gate)"]
  subgraph LocalSystem["LocalSystem Service (Session 0)"]
    Daemon["msi-ec-daemon"]
    WMI["root\\WMI -> MSI_ACPI / PowrProf"]
    Daemon --> WMI
  end
  CLI & Tray & CmdPal <--> Pipe <--> Daemon
```

## Verified hardware

Tested on an **MSI Prestige 14Evo A11M** (`MS-14C4`, EC firmware `14C4EMS1.116`) using [`boards/ms-14c4.toml`](boards/ms-14c4.toml). Unrecognized MSI models enter read-only **Standby Mode** and can be onboarded safely via `msi-ec onboard` or the tray's Guided Onboarding Wizard, then calibrated with `msi-ec tune --sweep --apply` — see [`docs/onboarding.md`](docs/onboarding.md).

## Workspace layout

| Crate | Role |
|---|---|
| [`msi-ec-protocol`](crates/msi-ec-protocol) | Wire protocol **v3** newline-delimited JSON IPC types (`Request`, `Response`, `BoardCapabilities`, `OnboardingSummary`, `OptionalFeature`, `ContextHint`, `OsPowerHint`) |
| [`msi-ec-core`](crates/msi-ec-core) | `EcBackend` trait, COM/WMI `MsiAcpiBackend`, `MockEcBackend`, `EcController`, `BoardRegistry` (embedded + `boards/drafts/`), `DaemonConfig`, and `AutoModeEngine` |
| [`msi-ec-daemon`](crates/msi-ec-daemon) | `LocalSystem` Windows service, Named Pipe server (with admin-token gating), Standby Mode & Trial Mode watchdog, Session-0 telemetry/battery health, S0ix standby/presence tracking, and opt-in `PowrProf` actuator |
| [`msi-ec-cli`](crates/msi-ec-cli) | `msi-ec` CLI for live control, `onboard` / `--extras` guided onboarding, `tune --sweep --apply` calibration, `doctor` diagnostics, and `record` telemetry logging ([`docs/diagnostics.md`](docs/diagnostics.md)) |
| [`msi-ec-tray`](crates/msi-ec-tray) | Windows system tray, 3-tab `egui` dashboard & curve editor (with Standby Mode Guided Onboarding Wizard), and user-session `ContextHint` automation ([`docs/tray-gui.md`](docs/tray-gui.md)) |

## How Auto-Mode works

Instead of maintaining five static curves, you set two boundary curves (`quiet_anchor` and `max_anchor`) in `C:\ProgramData\msi-oxide-ec\config.toml`. `AutoModeEngine` blends between them using:

- Asymmetric slew limits and dwell timers so the fan doesn't pulse at idle or step audibly under brief spikes
- Noise budgets (`quiet`, `balanced`, `uncapped`) that set escalation order (cutting power first under `quiet`, ramping fans first under `uncapped`)
- Timed overrides (`--for 30m`, `--until-idle`) that revert to automatic control on expiry
- Bursty vs. sustained `HighPerformance` gating with a clean-window `T_idle` baseline
- S0ix Modern Standby handover (hands the fan to EC `Auto` and pauses polling when the display turns off) and Bag Guard (caps power when closed, display-off, and on battery, without throttling docked clamshell mode)
- Smooth predictive thermal shaping: a temperature EMA, slope and lid/charging offset step EPP, Turbo Boost, Max CPU % and fan slew *ahead* of heat, on AC and battery
- Docked clamshell cooling floor and hardware-throttle recovery (max fans and Shift cap at once, Cooler Boost if the PROCHOT/DPTF clamp persists), with a zero-WMI thermal-zone fallback when the EC is unreachable
- Live CPU clock and hardware-throttle telemetry (`cpu_freq_mhz`, `cpu_throttled`) in the CLI, tray and IPC

See the [Auto-Mode flowcharts](docs/auto-mode.md#flowcharts), [`docs/auto-mode.md`](docs/auto-mode.md) and [`docs/ipc-protocol.md`](docs/ipc-protocol.md) for the full design.

## Download and install

Grab the latest build from [GitHub Releases](https://github.com/ashfaak/msi-oxide-ec/releases):

- **`msi-oxide-ec-<version>-x64-setup.exe`** (recommended): registers and starts the `msi-oxide-ec` service, adds Start-menu shortcuts, and can optionally start the tray at login and add `msi-ec` to `PATH`. Upgrades in place and keeps `config.toml`.
- **`msi-oxide-ec-v<version>-x86_64-pc-windows-msvc.zip`**: portable binaries for a manual setup.
- **`SHA256SUMS.txt`**: checksums. Both artifacts also carry GitHub build-provenance attestations (`gh attestation verify`).

Releases aren't code-signed yet, so SmartScreen may warn on first run. [`docs/installation.md`](docs/installation.md) covers installer vs. portable setup, upgrade/uninstall behavior, download verification, and `winget`.

## Build from source

Requires the Rust MSVC toolchain (`x86_64-pc-windows-msvc`), Visual Studio Build Tools (`VCTools`), and `MSI_ACPI` registered in `root\WMI` (already present if MSI firmware software has been initialized on the laptop).

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --workspace
```

Install and start the Windows service from an elevated PowerShell **inside the repository root** (note that an elevated shell defaults to `C:\WINDOWS\system32`):

```powershell
cd <path-to>\msi-oxide-ec
New-Item -ItemType Directory -Force "C:\Program Files\msi-oxide-ec" | Out-Null
Copy-Item target\release\msi-ec-daemon.exe, target\release\msi-ec.exe, target\release\msi-ec-tray.exe "C:\Program Files\msi-oxide-ec\"
& "C:\Program Files\msi-oxide-ec\msi-ec-daemon.exe" install
Start-Service msi-oxide-ec
```

Then, from a normal (non-elevated) terminal, optionally add `C:\Program Files\msi-oxide-ec` to your `PATH` (or use the Inno Setup installer to do this automatically), enable login startup, and open the tray/GUI:

```powershell
& "C:\Program Files\msi-oxide-ec\msi-ec-tray.exe" --enable-startup
& "C:\Program Files\msi-oxide-ec\msi-ec-tray.exe"
```

## CLI usage

### Everyday control

```powershell
msi-ec status                          # Live telemetry, Auto-Mode state, and last receipt
msi-ec status --json                   # Machine-readable JSON output
msi-ec watch                           # Live refreshing terminal view
msi-ec mode silent --for 30m           # Temporary Shift override
msi-ec budget uncapped --until-idle    # Allow max cooling until load drops
msi-ec boost toggle                    # Toggle Cooler Boost
msi-ec mode auto                       # Return to Auto-Mode immediately
```

### Hardware preferences

```powershell
msi-ec charge-limit [50..100]          # Set battery charge cap (50-100%)
msi-ec charge-limit top-up [50..100]   # Top up to target (default 100%) once, then auto-revert
msi-ec kbd low                         # Keyboard backlight (off | low | med | high | 0..3)
msi-ec fn-swap toggle                  # Swap Win and Fn keys
```

### Onboarding & calibration

```powershell
msi-ec onboard                         # Guided Standby -> Verify -> Trial -> Commit + Desktop bundle (admin)
msi-ec onboard --extras                # Test & opt into Charge Limit / Backlight / Win-Fn on draft boards (admin)
msi-ec probe                           # Print draft board profile TOML for this laptop
msi-ec tune --sweep --apply            # Calibrate PWM -> RPM, update config.toml, and hot-reload
msi-ec capabilities                    # Print active board capabilities JSON
```

### Diagnostics & telemetry

```powershell
msi-ec verify                          # Audit all live EC registers against daemon state
msi-ec doctor                          # 7-point health audit & redacted diagnostic bundle
msi-ec reload                          # Hot-reload config.toml without restarting service
msi-ec record --out log.csv --count 10 # Record CSV/JSONL telemetry for curve tuning
```

> [!TIP]
> **Quickstart / Troubleshooting:** If the tray icon is **amber (Standby)**, your laptop's EC firmware isn't in `boards/` yet—run `msi-ec onboard` from an elevated PowerShell or click **Start Guided Onboarding** in the tray Dashboard. If `msi-ec` reports the daemon isn't running, check `Get-Service msi-oxide-ec` and run `msi-ec doctor`.

## PowerToys

A **Command Palette** extension (`Win + Alt + Space` → `Oxide`, exposing `Oxide EC` and `Oxide EC: ...` commands) and **Keyboard Manager** hotkeys are documented in [`docs/powertoys.md`](docs/powertoys.md). Extension source: [`extensions/powertoys-cmdpal/`](extensions/powertoys-cmdpal/).

## Built with

- **Stack:** Rust (`x86_64-pc-windows-msvc`), `windows` (`windows-rs` for COM/WMI, Win32 Named Pipes, Registry, Core Audio, and `PowrProf`), `windows-service`, `eframe`/`egui` + `tray-icon`, `clap`, `serde`/`toml`/`tracing`, and C# / WinRT (`Microsoft.CommandPalette.Extensions`) for the PowerToys Command Palette extension.
- **Development & design tools:** Google Antigravity, Claude Code CLI, and Nano Banana 2 (tray icon and GUI concept drafts).

## Roadmap

See [`docs/roadmap.md`](docs/roadmap.md) for the full plan.

- **Completed (Phases 11a–14 & 2.5):** Inno Setup installer & `winget` manifests, dual-fan / GPU laptop support with capability-driven adaptive UI, battery health telemetry & scheduled one-shot top-up, keyboard backlight auto-dim, Standby Mode + admin-gated Trial Mode & Draft Probation Watchdog, Tray Guided Onboarding Wizard, and opt-in optional-feature verification (`--extras`).
- **Next up:** `winget-pkgs` community manifest submission, SignPath Foundation OSS code signing, and shipping the PowerToys CmdPal MSIX as a separate release asset.
