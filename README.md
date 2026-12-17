# msi-oxide-ec

A clean-room, driver-free Rust Windows Service and zero-admin CLI for MSI laptop Embedded Controller (EC) fan curves, Shift performance modes, Cooler Boost, and presence-aware Auto-Mode — communicating over MSI's native `root\WMI` → `MSI_ACPI` interface with **no WinRing0** and **no bloated vendor suites**.

Dual-licensed under **MIT OR Apache-2.0**.

---

## Why `msi-oxide-ec`?

- **Zero WinRing0:** Uses Windows' built-in ACPI-WMI bridge (`root\WMI` → `MSI_ACPI` `Package_32`) via native COM — no vulnerable kernel drivers and no Windows Defender headaches.
- **Zero UAC for daily use:** The `LocalSystem` Windows Service (`msi-oxide-ec`) owns the WMI/EC connection and exposes a hardened Named Pipe (`\\.\pipe\msi-oxide-ec`) with `PIPE_REJECT_REMOTE_CLIENTS` and an explicit DACL (`SYSTEM`, `Administrators`, and `OW` full control; Interactive/Authenticated users get `GENERIC_READ | FILE_WRITE_DATA` only — no `FILE_CREATE_PIPE_INSTANCE`).
- **Verified EC writes:** Every register write runs `read_before → write → settle → read_after` (with 1 automatic retry) and strict Read-Modify-Write bit preservation on bitfields (`0x98`), returning a register-level `VerificationReceipt`.
- **Featherweight footprint:** ~6.5 MB private RAM, ~0% idle CPU.

---

## Verified Hardware

- **MSI Prestige 14Evo A11M** (`MS-14C4`, EC firmware `14C4EMS1.116`) — single-fan chassis defined in [`boards/ms-14c4.toml`](boards/ms-14c4.toml).
- Additional MSI models can be added via declarative TOML board profiles.

---

## Workspace Architecture

| Crate | Purpose |
|---|---|
| [`msi-ec-protocol`](crates/msi-ec-protocol) | Newline-delimited JSON IPC contract (`Request`, `Response`, `VerificationReceipt`, `ContextHint`, `OsPowerHint`) |
| [`msi-ec-core`](crates/msi-ec-core) | `EcBackend` trait, native COM/WMI `MsiAcpiBackend`, `MockEcBackend`, `EcController` write-verify engine, `DaemonConfig`, and deterministic `AutoModeEngine` |
| [`msi-ec-daemon`](crates/msi-ec-daemon) | `LocalSystem` Windows Service, hardened Named Pipe server, Session-0 `GetSystemTimes` & `BatteryStatus` telemetry, S0ix Modern Standby / lid / display / lock presence tracker |
| [`msi-ec-cli`](crates/msi-ec-cli) | Zero-admin `msi-ec` CLI (`ping`, `status`, `mode`, `budget`, `boost`, `verify`, `watch`, `hint`, `--json`) |

---

## Auto-Mode Overview

Instead of juggling static curves, you define **two extreme anchors** (`quiet_anchor` and `max_anchor`) in `C:\ProgramData\msi-oxide-ec\config.toml`, and `AutoModeEngine` continuously blends between them with:

- **Asymmetric slew limiting & dwell timers** (eliminates Tiger Lake idle fan pulsing and audible stepping)
- **Noise budgets (`quiet` | `balanced` | `uncapped`)** that control escalation order (cutting power first under `quiet`, ramping fans first under `uncapped`)
- **Timed overrides** (`--for 30m`, `--until-idle`) that automatically revert to Auto-Mode
- **Bursty vs. sustained `HighPerformance` gating** + clean-window `T_idle` thermal baseline bias
- **S0ix Modern Standby & Bag Guard** (re-applies on display/lid wake; caps power when lid is closed, display is off, and on battery — without throttling docked clamshell mode)

See [`docs/auto-mode.md`](docs/auto-mode.md) and [`docs/ipc-protocol.md`](docs/ipc-protocol.md) for full technical specifications.

---

## Build & Install

### Prerequisites
- Rust MSVC toolchain (`x86_64-pc-windows-msvc`) + Visual Studio Build Tools (`VCTools`)
- MSI `MSI_ACPI` WMI class present in `root\WMI` (already present on MSI laptops that have had MSI firmware/software initialized)

### Build & Test
```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --workspace
```

### Install Windows Service (Elevated once)
```powershell
Copy-Item target\release\msi-ec-daemon.exe, target\release\msi-ec.exe "C:\Program Files\msi-oxide-ec\"
& "C:\Program Files\msi-oxide-ec\msi-ec-daemon.exe" install
Start-Service msi-oxide-ec
```

---

## CLI Usage (No Admin Required)

```powershell
msi-ec status                          # Live telemetry, Auto-Mode state, and last receipt
msi-ec status --json                   # Machine-readable JSON output
msi-ec mode silent --for 30m           # Temporary Shift override with read-back verification
msi-ec budget uncapped --until-idle    # Allow max cooling until load drops
msi-ec boost toggle                    # Read-Modify-Write toggle on Cooler Boost (0x98 bit 7)
msi-ec mode auto                       # Return to Auto-Mode immediately
msi-ec charge-limit 60                 # Set battery charge cap (50-100%, verified 0xD7)
msi-ec charge-limit top-up             # Top up to 100% once, then auto-revert to 60%
msi-ec kbd low                         # Keyboard backlight (off | low | med | high | 0..3)
msi-ec fn-swap toggle                  # Swap Win/Fn keys (RMW verified 0xE8 bit 4)
msi-ec reload                          # Hot-reload config.toml without restarting service
msi-ec verify                          # Audit all 25 live EC registers against daemon state
msi-ec watch                           # Live refreshing terminal view
```

### PowerToys

A **Command Palette** extension (`Win + Alt + Space` → `MSI`) and zero-UAC **Keyboard Manager**
hotkeys are documented in [`docs/powertoys.md`](docs/powertoys.md). Source:
[`extensions/powertoys-cmdpal/`](extensions/powertoys-cmdpal/).

---

## Roadmap

See [`docs/roadmap.md`](docs/roadmap.md) for the full next-phase polish & feature plan, including:

- Service shutdown/startup log polish (`Winmgmt` SCM dependency & Session-0 cleanup)
- Battery charge threshold (`0xD7`) & keyboard backlight (`0xD3`) controls
- PowerToys **Command Palette (`CmdPal`)** extension & hotkey integration over `\\.\pipe\msi-oxide-ec`
- Native Rust tray / GUI curve editor
- Optional OS power-plan (`PERFEPP` / `PERFBOOSTMODE`) actuator & user-session `ContextHint` agent
- Additional MSI laptop TOML board profiles
