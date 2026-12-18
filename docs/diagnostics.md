# Diagnostics, Telemetry Recording & `OsPowerHint`

`msi-oxide-ec` includes three operational tools for power-plan integration, health auditing, and empirical curve tuning:

## 1. Opt-in `OsPowerHint` Actuator (`PowrProf`)

When `os_power_hints_enabled = true` in `C:\ProgramData\msi-oxide-ec\config.toml` (disabled by default), `msi-ec-daemon` steers the active Windows power scheme's processor settings (`SUBGROUP_PROCESSOR`) via `PowerGetActiveScheme`, `PowerRead{AC,DC}ValueIndex`, `PowerWrite{AC,DC}ValueIndex`, and `PowerSetActiveScheme`:

| Policy State | `PERFEPP` (%) | `PERFBOOSTMODE` |
|---|---|---|
| `Quiet` budget | `os_epp_quiet` (default `75`) | `os_boost_quiet` (default `2` — Aggressive) |
| `Balanced` budget | `os_epp_balanced` (default `50`) | `os_boost_balanced` (default `2` — Aggressive) |
| `Uncapped` budget | `os_epp_uncapped` (default `15`) | `os_boost_uncapped` (default `2` — Aggressive) |
| `BagGuard` | `100` | `0` (Off) |
| Sustained `Emergency` | *(unchanged)* | `0` (Off) |

The per-budget `PERFEPP` (`0..=100%`) and `PERFBOOSTMODE` (`0..=6`) targets can be customized in `config.toml` or **Settings → Advanced → Windows Power Mode Limits** (greyed out when `Sync Windows power mode` is disabled; live values are shown both there and on the Dashboard **CPU** card).

Original AC/DC indices are snapshotted before the first write and restored automatically on daemon shutdown, when `os_power_hints_enabled` is turned off via `save_config` / `msi-ec reload`, or when onboarding is reverted.

## 2. `msi-ec doctor`

Runs a zero-admin, 7-point health audit against the running daemon:

```powershell
msi-ec doctor
msi-ec doctor --bundle .\diagnostic-report.md
msi-ec doctor --json --bundle .\diagnostic-report.json
```

Checks include:
- `pipe_ping` (IPC round-trip latency and protocol version)
- `pipe_sddl` (verifies `GENERIC_WRITE` is denied to non-admin callers; emits `WARN` when run from an elevated prompt since admin callers are expected to have write access)
- `ec_verify` (live EC register read-back against daemon state; emits `WARN` in Standby Mode since no EC writes occur)
- `hardware_probe` (firmware, board ID, fan count)
- `thermal_health` (CPU temp, Cooler Boost, Bag Guard state) — or `standby_mode` (`WARN`) when the daemon is running in read-only Standby Mode on an unsupported board
- `config_file` (`C:\ProgramData\msi-oxide-ec\config.toml` parse & validation)
- `windows_service` (`msi-oxide-ec` service status)
- Conditional state checks when present: `daemon_state` (`state\state.json` top-up persistence) and `onboarding_state` (`state\onboarding.json` draft/revert journal)

Diagnostic bundles automatically redact `%USERPROFILE%`, boundary-matched `%USERNAME%` / `%COMPUTERNAME%` / `%USERDOMAIN%` (UTF-8 safe for non-ASCII usernames), `OneDrive - <Org>` folder segments, and Windows SIDs (`S-1-5-21-...`).

`msi-ec-daemon.exe install` also hardens `C:\ProgramData\msi-oxide-ec`, `boards\`, and `boards\drafts\` with a protected DACL granting Full Control to `SYSTEM` and `Administrators` and Read & Execute (`RX`) to `Builtin Users`, while keeping `state\` (`state.json`, `onboarding.json`) restricted to `SYSTEM` and `Administrators` only.

## 3. `msi-ec record`

Opt-in local telemetry recorder for empirical fan curve & anchor tuning:

```powershell
msi-ec record --out .\session.csv --interval 2s --duration 5m
msi-ec record --out .\session.jsonl --count 30 --interval 1s
```

Writes 18 fields per sample (`timestamp_unix`, `cpu_temp_c`, `cpu_util_pct`, `fan_pct`, `fan_rpm`, `blend_t`, `shift_mode`, `fan_mode`, `noise_budget`, `auto_mode`, `cooler_boost`, `ac_online`, `battery_pct`, `charge_rate_mw`, `presence`, `gpu_temp_c`, `gpu_fan_pct`, `gpu_fan_rpm`) and flushes each row immediately.

The last three GPU columns (Phase 12) are always present, at the end, so existing column positions never shift. On single-fan laptops they are blank in CSV (`...,Active,,,`) and `null` in JSONL. On dual-fan laptops `gpu_fan_pct` / `gpu_fan_rpm` are filled every sample, while `gpu_temp_c` is blank / `null` whenever the dGPU is asleep.
