# System Tray, Anchor Curve GUI & `ContextHint` Agent (`msi-ec-tray`)

`msi-ec-tray.exe` is an unprivileged Windows desktop companion for `msi-oxide-ec`. It runs in the interactive user session without UAC elevation and communicates with the `LocalSystem` service strictly over `\\.\pipe\msi-oxide-ec` (`GENERIC_READ | FILE_WRITE_DATA`, `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`).

## CLI flags

Launching `msi-ec-tray.exe` with no arguments starts a lightweight Win32 tray host (`GetMessageW` loop, ~0% idle CPU and no OpenGL context) and opens the Dashboard window as an on-demand child process (`--dashboard-window`). Closing the window exits that child process cleanly—releasing all GPU/OpenGL memory—while the tray host keeps running in the system tray, updating the tray icon/tooltip and pushing `ContextHint` signals. Single-instance guards (`Local\msi-oxide-ec-tray` and `Local\msi-oxide-ec-dashboard`) prevent duplicate tray icons or windows and focus the existing dashboard if launched again interactively, while `tray-icon` automatically restores the icon after an Explorer restart (`TaskbarCreated`).

| Flag | Purpose |
|---|---|
| `--minimized` | Start hidden in the system tray (e.g. for login / Startup shortcuts). |
| `--show` | Open the 3-tab `egui` window on startup (overrides `--minimized`). |
| `--check` | Run a headless `Ping` + `GetStatus` check against the daemon pipe, print a summary line, and exit `0` (or `1` on error). |
| `--enable-startup` | Register **Start with Windows** for the current user (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\OxideEC` = `"<path>\msi-ec-tray.exe" --minimized`) and exit. No admin rights needed; the installer's *Start Oxide EC tray minimized when Windows starts* task runs this as the user who launched Setup. Turn it off again from **Settings → Start with Windows**. |
| `--quit` | Ask a running tray instance in the current session to exit (signals it and waits up to 1.5 s for it to release its single-instance mutex), then exit. A no-op if no tray is running. Used by the installer before upgrades and on uninstall. |
| `--pipe <PATH>` | Override the Named Pipe path (default: `\\.\pipe\msi-oxide-ec`). |

## System tray

The tray icon is rendered programmatically at 32×32 RGBA as a radial gauge arc inside a dark border ring so it stays legible on both light and dark Windows 11 taskbars:

- **Teal (1/3 arc):** `Quiet` noise budget
- **Blue (2/3 arc):** `Balanced` noise budget
- **Amber (3/3 full arc):** `Uncapped` noise budget
- **Red (full ring + core):** Cooler Boost active
- **Cyan/Violet (full ring + center dot):** `Auto-Mode` active
- **Amber (full ring + center dot):** `Standby` mode (unrecognized board, zero EC writes)
- **Slate gray (hollow ring):** Daemon disconnected

Right-clicking the tray icon shows a live status header (including override end clock time) and quick actions (`Open Dashboard`, `Resume Auto`, `Profile: Quiet`, `Profile: Balanced`, `Profile: Uncapped`, `Toggle Cooler Boost`, `Quit`). Double-clicking or left-clicking the tray icon opens or focuses the on-demand dashboard window; closing the window exits the UI child process back to the lightweight tray host.

## 3-tab `egui` window ("Oxide EC")

1. **Dashboard:**
   - Auto-adapting telemetry row, driven by `get_capabilities` and live telemetry:
     - **1-fan laptops** (unchanged): 2 cards — **CPU** temp, load, active Performance Mode, live Windows `EPP` / `Boost`, and a **60s rolling temp/RPM sparkline**; **Fan** RPM, duty %, live Auto blend %.
     - **2-fan laptops** (`has_gpu_fan`, or any `gpu_*` telemetry field present): 3 cards — **CPU**, **GPU** (dGPU temp as `XX°C`, or a muted `Asleep` while the dGPU sleeps; GPU fan RPM and duty %; 60s rolling sparkline), and **Fans** (CPU fan RPM, live Auto blend %, CPU duty %). If the GPU fan exists but its curve is not writable (shared-curve board, or the daemon downgraded it after the firmware ignored GPU curve writes), the GPU card shows a subtle note: *GPU curve: read-only on this firmware*.
   - **Thermal & Fan Profile** card with the **4-stop stepped slider** (`Quiet` — `Balanced` — `Uncapped` — **`Auto`**), explainable Auto caption, clock-time override end readout (`back to Auto at HH:MM`), `Hold for:` duration chips (`30 min`, `1 hour`, `Until idle`, `Until I change it` — shown when a manual override is active), crimson **Cooler Boost** toggle pill, and **Performance Mode** buttons (`Battery Saver`, `Silent`, `Balanced`, `Performance`) highlighting the live EC state.
   - **Battery** card showing charge %, AC/battery state, signed wattage, visual **cap-notch charge bar** (highlighting the active charge limit), **Battery Health** (`Health XX% (full / design Wh)` + cycles when reported), synced **Charge cap** presets (`60%`, `80%`, `100%`) + custom input, and **One-shot top-up** target (`50–100%`, default `100%`) / **Cancel Top-Up**.
   - **Device Controls** card for **Keyboard Backlight** (`Off`, `Low`, `Med`, `High`) and **Swap Win & Fn keys**, plus a clean connection footer (`Connected to Oxide EC service • <Performance Mode>` with the IPC pipe path in a hover tooltip) and auto-fading bottom-right action toasts.
2. **Curves:** Unsaved-changes apply bar (`Discard` / `Save & Reload`), color-coded `Anchor: Quiet | Max` selector (teal / amber) with a matching tinted band table, `Preview (Quiet ↔ Max)` `%` slider, axis-labeled step chart (`30°–100°C`, `0%–100%`) with interactive **hover crosshair** (showing exact temp/duty readout), legend and live CPU marker, live temp/RPM/blend readout below the plot, **Test 15s** (`PreviewCurve`), **Calibrate Fans** (launches `msi-ec tune --sweep --apply`), **Validate**, **Reload**, and **Save & Reload** (persists `config.toml` via daemon `save_config` IPC without UAC, falling back to `%LOCALAPPDATA%\msi-oxide-ec\config.draft.toml` only when the daemon is unreachable), plus **Restore Defaults** for the selected fan's anchors.
   - **`Fan: [CPU] [GPU]` toggle (2-fan laptops with a writable GPU curve only):** shown alongside `Anchor: Quiet | Max` when `has_gpu_fan && gpu_curve_writable`; otherwise hidden and the editor is locked to the CPU fan. With **GPU** selected, the table, plot and **Test 15s** operate on `gpu_quiet_anchor` / `gpu_max_anchor`. Until edited, these show the effective GPU curves (the CPU anchors they fall back to) and nothing is written to `config.toml`; the first edit materializes the override. The plot marker and readout follow the live `gpu_temp_c` (`GPU asleep` when the dGPU sleeps), speeds are bounded by `gpu_speed_range`, **Test 15s** sends `preview_curve` with `"fan": "gpu"`, and **Restore Defaults** clears both GPU overrides so the GPU fan follows the CPU curves again.
3. **Settings:**
   - **Appearance & Windows Startup:** **Theme** selector (`System` following Windows `AppsUseLightTheme`, `Dark`, `Light`) and zero-admin **Start with Windows** toggle (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\OxideEC`, `--minimized`).
   - **Smart Automation (`ContextHint`):** Live desktop sensor strip, `HH:00` Quiet Hours time pickers, removable app pill chips with an **Add app…** running-app picker, and rules for mic-in-use (`tray-mic`), quiet/uncapped foreground `.exe` lists (`tray-app-quiet`, `tray-app-uncapped`), and Quiet Hours (`tray-quiet-hours`), saved to `%LOCALAPPDATA%\msi-oxide-ec\tray-rules.toml`.
   - **Diagnostics:** **Verify EC** and non-blocking **Run Health Check** (`pipe_ping`, `ec_verify`, `hardware_probe`, `thermal_health`) with **Copy Report** to clipboard.
   - **Advanced — Automation & Policy Limits:** Collapsible editor with unsaved-changes bar for `os_power_hints_enabled` (plus a live `EPP XX% • Boost: <Mode>` status readout and per-profile **Windows Power Mode Limits** for `os_epp_{quiet,balanced,uncapped}` and `os_boost_{quiet,balanced,uncapped}`, greyed out when `Sync Windows power mode` is disabled), `away_boost_enabled`, **Allow Battery Saver (MaxBattery) in Quiet mode** (`quiet_allow_max_battery = true` by default — when the CPU heats up under the `Quiet` budget, Quiet Hours, or an active-mic call, Auto-Mode cuts EC Shift `Quiet` → `MaxBattery` (~10-15 W package limit) at thermal pressure ≥ 0.75 and on a sustained emergency, *before* ramping fans or triggering Cooler Boost; untick to stop at `Silent`), **Scheduled One-Shot Top-Up** (`[top_up_schedule]`: `HH:MM`, weekday pills, target %), **Keyboard Backlight Auto-Dim** (`kbd_auto_dim_on_battery`, `kbd_battery_level`, `kbd_dim_on_lid_close`), `quiet_max_rpm`, `balanced_max_rpm`, `quiet_max_blend_t`, battery thresholds (`low_battery_pct`, `mid_battery_pct`), and slew/dwell limits, with **Reload Daemon**, **Save & Reload Daemon**, and **Restore Defaults**.

## Standby Mode & Guided Onboarding Wizard

When `msi-ec-daemon` is in Standby Mode (unsupported board), the tray icon turns amber (`Standby`) and the Dashboard offers **Start Guided Onboarding**. The wizard resumes automatically from the daemon's `OnboardingSummary` (`Standby -> Probed -> Verified -> Trial -> DraftActive`), runs read-only probes unprivileged, invokes sibling `msi-ec.exe` via UAC (`ShellExecuteW("runas")`) only for admin steps (`--verify-only`, `--start-trial`, `--commit`, `--revert`), previews live RPM under both `PeriodDivisor` and `LinearFactor`, enforces a 15-second trial gate before Commit, and exports a redacted Desktop bundle (`--export-only`). Once committed, Step 4 auto-dismisses when you click **Done** or switch tabs (persisted per firmware), while a compact **Draft Board** card remains at the bottom of **Settings** for Export / Issue / Revert and **Optional Features (Extras)** (`Charge Limit`, `Keyboard Backlight`, `Win / Fn Swap` two-step UAC test & opt-in enable, refreshing Dashboard capabilities live).
