# Diagnostics, Telemetry Recording & `OsPowerHint`

Phase 10 adds three operational tools to `msi-oxide-ec`:

## 1. Opt-in `OsPowerHint` Actuator (`PowrProf`)

When `os_power_hints_enabled = true` in `C:\ProgramData\msi-oxide-ec\config.toml` (disabled by default), `msi-ec-daemon` steers the active Windows power scheme's processor settings (`SUBGROUP_PROCESSOR`) via `PowerGetActiveScheme`, `PowerRead{AC,DC}ValueIndex`, `PowerWrite{AC,DC}ValueIndex`, and `PowerSetActiveScheme`:

| Policy State | `PERFEPP` (%) | `PERFBOOSTMODE` |
|---|---|---|
| `Quiet` budget | `75` | Enabled (`2`) |
| `Balanced` budget | `50` | Enabled (`2`) |
| `Uncapped` budget | `15` | Enabled (`2`) |
| `BagGuard` | `100` | Disabled (`0`) |
| Sustained `Emergency` | *(unchanged)* | Disabled (`0`) |

Original AC/DC indices are snapshotted before the first write and restored automatically on daemon shutdown or when `os_power_hints_enabled` is turned off via `msi-ec reload`.

## 2. `msi-ec doctor`

Runs a zero-admin, 7-point health audit against the running daemon:

```powershell
msi-ec doctor
msi-ec doctor --bundle .\diagnostic-report.md
msi-ec doctor --json --bundle .\diagnostic-report.json
```

Checks include:
- `pipe_ping` (IPC round-trip latency and protocol version)
- `pipe_sddl` (verifies `GENERIC_WRITE` is denied to non-admin callers)
- `ec_verify` (live EC register read-back against daemon state)
- `hardware_probe` (firmware, board ID, fan count)
- `thermal_health` (CPU temp, Cooler Boost, Bag Guard state)
- `config_file` (`C:\ProgramData\msi-oxide-ec\config.toml` parse & validation)
- `windows_service` (`msi-oxide-ec` service status)

Diagnostic bundles automatically redact `%USERPROFILE%`, `%USERNAME%`, and `%COMPUTERNAME%`.

## 3. `msi-ec record`

Opt-in local telemetry recorder for empirical fan curve & anchor tuning:

```powershell
msi-ec record --out .\session.csv --interval 2s --duration 5m
msi-ec record --out .\session.jsonl --count 30 --interval 1s
```

Writes 18 fields per sample (`timestamp_unix`, `cpu_temp_c`, `cpu_util_pct`, `fan_pct`, `fan_rpm`, `blend_t`, `shift_mode`, `fan_mode`, `noise_budget`, `auto_mode`, `cooler_boost`, `ac_online`, `battery_pct`, `charge_rate_mw`, `presence`, `gpu_temp_c`, `gpu_fan_pct`, `gpu_fan_rpm`) and flushes each row immediately.

The last three GPU columns (Phase 12) are always present, at the end, so existing column positions never shift. On single-fan laptops they are blank in CSV (`...,Active,,,`) and `null` in JSONL. On dual-fan laptops `gpu_fan_pct` / `gpu_fan_rpm` are filled every sample, while `gpu_temp_c` is blank / `null` whenever the dGPU is asleep.
