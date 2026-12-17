# System Tray, Anchor Curve GUI & `ContextHint` Agent (`msi-ec-tray`)

`msi-ec-tray.exe` is an unprivileged Windows desktop companion for `msi-oxide-ec`. It runs in the interactive user session without UAC elevation and communicates with the `LocalSystem` service strictly over `\\.\pipe\msi-oxide-ec` (`GENERIC_READ | FILE_WRITE_DATA`, `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`).

## CLI flags

Launching `msi-ec-tray.exe` with no arguments opens the GUI directly with no console window; closing the window hides it to the system tray.

| Flag | Purpose |
|---|---|
| `--minimized` | Start hidden in the system tray (e.g. for login / Startup shortcuts). |
| `--show` | Open the 3-tab `egui` window on startup (overrides `--minimized`). |
| `--check` | Run a headless `Ping` + `GetStatus` check against the daemon pipe, print a summary line, and exit `0` (or `1` on error). |
| `--pipe <PATH>` | Override the Named Pipe path (default: `\\.\pipe\msi-oxide-ec`). |

## System tray

The tray icon is rendered programmatically at 32×32 RGBA as a radial gauge arc inside a dark border ring so it stays legible on both light and dark Windows 11 taskbars:

- **Teal (1/3 arc):** `Quiet` noise budget
- **Blue (2/3 arc):** `Balanced` noise budget
- **Amber (3/3 full arc):** `Uncapped` noise budget
- **Red (full ring + core):** Cooler Boost active
- **Cyan/Violet (full ring + center dot):** `Auto-Mode` active
- **Slate gray (hollow ring):** Daemon disconnected

Right-clicking the tray icon opens quick actions (`Open Dashboard`, `Auto Mode`, `Budget: Quiet`, `Budget: Balanced`, `Budget: Uncapped`, `Toggle Cooler Boost`, `Quit`). Double-clicking or left-clicking the tray icon opens the dashboard window; closing the window hides it back to the tray.

## 3-tab `egui` window ("Oxide EC")

1. **Dashboard:** 3-card telemetry row (CPU temperature & load, Fan RPM & blend %, Power/battery & charge cap/configurable top-up target defaulting to 100%), a **4-stop stepped Profile slider** (`Quiet` — `Balanced` — `Uncapped` — **`Auto`**, with `Auto` as the rightmost/last stop) paired with timed-override chips (`Indefinite`, `30m`, `1h`, `Until Idle`), a crimson Cooler Boost toggle pill, Shift override buttons, charge cap controls, a zero-admin **Start with Windows** toggle (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\OxideEC`, launching with `--minimized`), and a footer `Verify EC` button.
2. **Curves:** Visualizes `quiet_anchor` (`t = 0.0`), `max_anchor` (`t = 1.0`), and the live `blend_curves` preview alongside the current CPU temperature marker. Edits are validated with `DaemonConfig::validate` against `BoardProfile::ms_14c4()`. If the non-admin user lacks write access to `C:\ProgramData\msi-oxide-ec\config.toml`, `Save & Reload` writes `%LOCALAPPDATA%\msi-oxide-ec\config.draft.toml` so it can be copied into `ProgramData` and activated with `msi-ec reload`.
3. **Automation (`ContextHint`):** Samples unprivileged user-session signals every 5 seconds and sends `Request::PushContextHint` when a rule matches:
   - **Microphone active** (`IMMDeviceEnumerator` / `IAudioSessionManager2` capture session active) → `Quiet` (`tray-mic`)
   - **Quiet foreground app** (case-insensitive exe basename match, e.g. `zoom.exe`, `ms-teams.exe`) → `Quiet` (`tray-app-quiet`)
   - **Uncapped foreground app** (e.g. `blender.exe`, `rustc.exe`) → `Uncapped` (`tray-app-uncapped`)
   - **Quiet hours** (local hour window, supports midnight wrap such as `22` to `7`) → `Quiet` (`tray-quiet-hours`)

Rules are stored in `%LOCALAPPDATA%\msi-oxide-ec\tray-rules.toml`.
