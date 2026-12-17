# msi-oxide-ec

A Rust Windows service and non-admin CLI for MSI laptop fan curves, Shift performance modes, Cooler Boost, battery charge limits, keyboard backlight, and Win/Fn key swap. It talks to MSI's `root\WMI` (`MSI_ACPI`) interface directly, without WinRing0 or MSI Center.

Dual-licensed under MIT or Apache-2.0.

## Why it exists

- **No WinRing0:** Uses Windows' built-in `root\WMI` → `MSI_ACPI` (`Package_32`) bridge over COM, so there is no vulnerable kernel driver to trigger Defender.
- **No UAC prompts:** The `LocalSystem` service (`msi-oxide-ec`) owns the WMI handle and exposes `\\.\pipe\msi-oxide-ec` locally (`PIPE_REJECT_REMOTE_CLIENTS`). Non-admin clients get read and `FILE_WRITE_DATA` access only (no `FILE_CREATE_PIPE_INSTANCE`).
- **Read-back verification:** Every register write reads before, writes, settles, and reads back (retrying once on mismatch), using read-modify-write for bitfields (`0x98`, `0xE8`).
- **Small footprint:** About 6.5 MB private RAM and near-zero idle CPU.

## Verified hardware

Tested on an **MSI Prestige 14Evo A11M** (`MS-14C4`, EC firmware `14C4EMS1.116`) using [`boards/ms-14c4.toml`](boards/ms-14c4.toml). Other MSI models can be onboarded with `msi-ec-daemon probe` and calibrated with `msi-ec tune` — see [`docs/onboarding.md`](docs/onboarding.md).

## Workspace layout

| Crate | Role |
|---|---|
| [`msi-ec-protocol`](crates/msi-ec-protocol) | Newline-delimited JSON IPC types (`Request`, `Response`, `VerificationReceipt`, `ContextHint`, `OsPowerHint`) |
| [`msi-ec-core`](crates/msi-ec-core) | `EcBackend` trait, COM/WMI `MsiAcpiBackend`, `MockEcBackend`, `EcController`, `DaemonConfig`, and `AutoModeEngine` |
| [`msi-ec-daemon`](crates/msi-ec-daemon) | `LocalSystem` Windows service, Named Pipe server, Session-0 `GetSystemTimes` / `BatteryStatus` telemetry, and S0ix standby/presence tracking |
| [`msi-ec-cli`](crates/msi-ec-cli) | Non-admin `msi-ec` CLI (`ping`, `status`, `mode`, `budget`, `boost`, `charge-limit`, `kbd`, `fn-swap`, `reload`, `verify`, `watch`, `hint`) |
| [`msi-ec-tray`](crates/msi-ec-tray) | Non-admin Windows system tray, 3-tab `egui` dashboard & anchor-curve editor, and user-session `ContextHint` automation ([`docs/tray-gui.md`](docs/tray-gui.md)) |

## How Auto-Mode works

Instead of maintaining five static curves, you set two boundary curves (`quiet_anchor` and `max_anchor`) in `C:\ProgramData\msi-oxide-ec\config.toml`. `AutoModeEngine` blends between them using:

- Asymmetric slew limits and dwell timers so the fan doesn't pulse at idle or step audibly under brief spikes
- Noise budgets (`quiet`, `balanced`, `uncapped`) that set escalation order (cutting power first under `quiet`, ramping fans first under `uncapped`)
- Timed overrides (`--for 30m`, `--until-idle`) that revert to automatic control on expiry
- Bursty vs. sustained `HighPerformance` gating with a clean-window `T_idle` baseline
- S0ix Modern Standby handover (hands the fan to EC `Auto` and pauses polling when the display turns off) and Bag Guard (caps power when closed, display-off, and on battery, without throttling docked clamshell mode)

See [`docs/auto-mode.md`](docs/auto-mode.md) and [`docs/ipc-protocol.md`](docs/ipc-protocol.md) for the full design.

## Build and install

You need the Rust MSVC toolchain (`x86_64-pc-windows-msvc`), Visual Studio Build Tools (`VCTools`), and `MSI_ACPI` registered in `root\WMI` (already present if MSI firmware software has been initialized on the laptop).

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --workspace
```

Install and start the Windows service from an elevated shell once:

```powershell
Copy-Item target\release\msi-ec-daemon.exe, target\release\msi-ec.exe "C:\Program Files\msi-oxide-ec\"
& "C:\Program Files\msi-oxide-ec\msi-ec-daemon.exe" install
Start-Service msi-oxide-ec
```

## CLI usage (no admin required)

```powershell
msi-ec status                          # Live telemetry, Auto-Mode state, and last receipt
msi-ec status --json                   # Machine-readable JSON output
msi-ec mode silent --for 30m           # Temporary Shift override with read-back verification
msi-ec budget uncapped --until-idle    # Allow max cooling until load drops
msi-ec boost toggle                    # Read-modify-write toggle on Cooler Boost (0x98 bit 7)
msi-ec mode auto                       # Return to Auto-Mode immediately
msi-ec charge-limit 60                 # Set battery charge cap (50-100%, verified 0xD7)
msi-ec charge-limit top-up             # Top up to 100% once, then auto-revert to 60%
msi-ec kbd low                         # Keyboard backlight (off | low | med | high | 0..3)
msi-ec fn-swap toggle                  # Swap Win/Fn keys (RMW verified 0xE8 bit 4)
msi-ec reload                          # Hot-reload config.toml without restarting service
msi-ec probe                           # Print draft board profile TOML for this laptop
msi-ec tune --sweep                    # Calibrate PWM -> RPM and anchor recommendations
msi-ec verify                          # Audit all 25 live EC registers against daemon state
msi-ec doctor                          # 7-point health audit & redacted diagnostic bundle
msi-ec record --out log.csv --count 10 # Record CSV/JSONL telemetry for curve tuning
msi-ec watch                           # Live refreshing terminal view
```

## PowerToys

A **Command Palette** extension (`Win + Alt + Space` → `Oxide`, exposing `Oxide EC` and `Oxide EC: ...` commands) and zero-UAC **Keyboard Manager** hotkeys are documented in [`docs/powertoys.md`](docs/powertoys.md). Extension source: [`extensions/powertoys-cmdpal/`](extensions/powertoys-cmdpal/).

## Roadmap

See [`docs/roadmap.md`](docs/roadmap.md) for the full plan. Next up:

- Native Rust tray/GUI curve editor and `ContextHint` app/mic/quiet-hours rules are implemented in [`msi-ec-tray`](crates/msi-ec-tray) ([`docs/tray-gui.md`](docs/tray-gui.md))
- Opt-in `OsPowerHint` (`PERFEPP` / `PERFBOOSTMODE`), `msi-ec doctor`, and `msi-ec record` are documented in [`docs/diagnostics.md`](docs/diagnostics.md)
- `winget` / installer packaging and optional display refresh-rate switching
