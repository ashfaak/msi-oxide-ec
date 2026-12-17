# msi-oxide-ec Roadmap & Next-Phase Polish

## 1. Service Lifecycle Polish
- **Declare `Winmgmt` as an SCM service dependency** (`crates/msi-ec-daemon/src/service.rs` → `ServiceInfo.dependencies`):
  - Ensures Windows stops `msi-oxide-ec` *before* the WMI service (`Winmgmt`) shuts down during OS reboot/shutdown, eliminating harmless `0x80041033` / `0x800706BE` WMI errors in the shutdown log.
- **Remove redundant `GUID_SESSION_USER_PRESENCE` registration in Session 0** (`service.rs`):
  - Windows only delivers `GUID_SESSION_USER_PRESENCE` to interactive sessions and rejects it for Session-0 services (`0x80070057`), while `GUID_GLOBAL_USER_PRESENCE` already provides Session-0 presence events. Removing the duplicate registration keeps startup logs warning-free.

## 2. Battery Charge Limit (`0xD7`)
- Add verified Read-Modify-Write / offset-encoded support (`0x80 + percent`, e.g., `60%` → `0xBC`, `80%` → `0xD0`, `100%` → `0xE4`) to `BoardProfile`, `EcController`, `msi-ec-protocol`, and `msi-ec charge-limit <60|78|100|percent>`.

## 3. PowerToys Integration
- **Quick hotkeys:** Bind PowerToys Keyboard Manager shortcuts directly to zero-admin `msi-ec` CLI commands (`msi-ec mode ...`, `msi-ec budget ...`, `msi-ec boost toggle`, future `msi-ec charge-limit ...`).
- **Command Palette (`CmdPal`) extension:** Thin C# WinRT extension speaking `docs/ipc-protocol.md` over `\\.\pipe\msi-oxide-ec`.

## 4. Native Rust UI, Extensions & Multi-Board Support
- Lightweight Rust system tray + live curve/anchor editor (`egui` or `iced`) backed by `msi-ec-protocol`.
- Optional user-session `ContextHint` agent (foreground app / game / meeting detection).
- Optional OS power-plan actuator (`OsPowerHint` → `PERFEPP` / `PERFBOOSTMODE` via `PowerWriteACValueIndex`).
- Keyboard backlight (`0xD3`) and Win/Fn key swap (`0xE8`).
- Additional MSI laptop TOML profiles under `boards/`.
