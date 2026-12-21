# msi-oxide-ec IPC protocol

Status: **v0.1.0** (wire protocol **v3**, `WIRE_PROTOCOL_VERSION = 3`). Source of truth:
`crates/msi-ec-protocol/src/lib.rs`.

## Transport

| Property  | Value                                                   |
|-----------|---------------------------------------------------------|
| Endpoint  | Windows Named Pipe `\\.\pipe\msi-oxide-ec`              |
| Mode      | Byte stream, duplex                                     |
| Encoding  | UTF-8                                                   |
| Framing   | Newline-delimited JSON: one JSON object per line, `\n`  |
| Max frame | 64 KiB per line (`MAX_LINE_BYTES`), excluding the `\n`  |

* The client writes one **Request** per line. The server replies with exactly
  one **Response** line per request, **in order**. A client may pipeline requests.
* Senders must emit compact JSON. `serde_json` escapes newlines inside strings,
  so a frame never contains a raw `\n`.
* Receivers ignore surrounding whitespace and a trailing `\r`.
* If a line is malformed or names an unknown request, the server replies
  `{"type":"error","code":"bad_request",...}` and keeps the connection open.
  If a line is longer than the limit, it replies `line_too_long` and may close
  the connection.

Rust helpers: `msi_ec_protocol::encode_line(&msg)` and `decode_line::<T>(line)`.

## Message envelope

`Request` and `Response` are internally tagged on `"type"`. Variant names are
`snake_case`. A variant's own fields sit next to `"type"`:

```json
{"type":"set_shift_mode","mode":"silent","duration":{"for_secs":600}}
```

## Shared types

### Enumerations (JSON strings)

| Type            | Values                                                              |
|-----------------|---------------------------------------------------------------------|
| `ShiftMode`     | `max_battery`, `silent`, `balanced`, `high_performance`             |
| `FanMode`       | `auto`, `silent`, `basic`, `advanced`                               |
| `NoiseBudget`   | `quiet`, `balanced`, `uncapped`                                     |
| `PresenceState` | `active`, `idle_present`, `away`, `locked`, `bag_guard`             |

### `OverrideDuration`

Externally tagged:

| Variant          | JSON                 | Meaning                                      |
|------------------|----------------------|----------------------------------------------|
| `ForSecs(n)`     | `{"for_secs": 300}`  | Expires `n` seconds after it is applied      |
| `UntilIdle`      | `"until_idle"`       | Expires when the user goes idle or away      |
| `Indefinite`     | `"indefinite"`       | Stays until `set_auto_mode` or a new override |

Wherever `duration` is optional, leaving it out lets the daemon choose its
default.

### `OverrideSpec` (daemon-internal, also used in status)

```json
{"mode":"high_performance","budget":"uncapped","cooler_boost":true,"duration":{"for_secs":60}}
```

`mode`, `budget` and `cooler_boost` are optional (`null` or omitted).

### `RegisterVerification`

The record for one register write:

```json
{"reg":210,"before":192,"expected":193,"actual":193,"retries":0}
```

| Field      | Meaning                                                            |
|------------|--------------------------------------------------------------------|
| `reg`      | EC register (0–255; JSON numbers are decimal, `210` = `0xD2`)      |
| `before`   | Value read before the write                                        |
| `expected` | The full byte that was written. For read-modify-write registers this is the re-encoded byte, not just the masked bits |
| `actual`   | Value read back after the settle delay                             |
| `retries`  | Number of automatic re-writes used (0 or 1)                        |

A write counts as successful when `expected == actual`.

### `VerificationReceipt`

```json
{"verified":true,"operations":[{"reg":210,"before":192,"expected":193,"actual":193,"retries":0}],"note":null}
```

`verified` is `true` only when every operation's read-back matched. `note` is
optional, human-readable context, for example `"2 register(s) differ from expected state"`.

### `TelemetrySnapshot`

```json
{
  "firmware": "14C4EMS1.116",
  "cpu_temp_c": 61, "fan_pct": 42, "fan_rpm": 3120,
  "shift_mode": "balanced", "fan_mode": "auto", "cooler_boost": false,
  "ac_online": true, "battery_pct": 87, "charge_rate_mw": -12345,
  "cpu_util_pct": 17.25,
  "charge_limit_pct": 60, "keyboard_backlight": 0, "fn_swapped": false
}
```

`fan_rpm` is `rpm_multiplier / raw`, where `raw` is the 16-bit big-endian
tachometer value. It is `0` when `raw == 0`. `charge_rate_mw` is negative
while the battery discharges.

The last three fields (added in Phase 6) are optional. They are `null` or
missing when the board profile has no such register, when the register holds
a value the profile cannot decode, or when the daemon predates Phase 6.

| Field                | Register (MS-14C4) | Encoding                                          |
|----------------------|--------------------|---------------------------------------------------|
| `charge_limit_pct`   | `0xD7`             | `0x80 + percent` (`0xBC` = 60 %)                  |
| `keyboard_backlight` | `0xD3`             | `0x80 + level`, level `0` (off) … `3`             |
| `fn_swapped`         | `0xE8`             | bit mask `0x10`: `0x10` = swapped, `0x00` = normal |

**GPU fields (Phase 12).** Dual-fan boards (a `[gpu_fan]` bank in the board
profile) add three more optional fields. They are **omitted** from the JSON
(not `null`) when absent, so single-fan payloads are byte-for-byte unchanged,
and older clients ignore them:

```json
{ "...": "...", "gpu_temp_c": 62, "gpu_fan_pct": 48, "gpu_fan_rpm": 3400 }
```

| Field         | Type  | Absent when                                                                 |
|---------------|-------|-----------------------------------------------------------------------------|
| `gpu_temp_c`  | `u8`  | single-fan board, **or the dGPU is asleep** (EC register reads `0x00` / `0xFF`) |
| `gpu_fan_pct` | `u8`  | single-fan board                                                            |
| `gpu_fan_rpm` | `u16` | single-fan board                                                            |

The GPU temperature comes from the EC only (never NVML), so polling never
wakes an Optimus dGPU. `gpu_fan_rpm` uses the bank's `rpm_formula`
(`period_divisor`: `rpm_multiplier / raw`, or `linear_factor`:
`raw × rpm_multiplier`). A fan present with `gpu_temp_c` missing means
"dGPU asleep", not "no GPU".

**Battery health & OS power fields (Phase 13 / 10).** Optional cached Windows battery driver metrics (queried via `SetupDi*` + `IOCTL_BATTERY_QUERY_INFORMATION` every 30 min, omitted when unavailable) and live Windows power-scheme readouts:

| Field                        | Type  | Meaning                                                   |
|------------------------------|-------|-----------------------------------------------------------|
| `battery_design_capacity_mwh`| `u32` | Factory design capacity (mWh)                             |
| `battery_full_capacity_mwh`  | `u32` | Current full-charge capacity (mWh)                        |
| `battery_health_pct`         | `f32` | `100.0 * full / design` (may exceed `100.0` when new)     |
| `battery_cycle_count`        | `u32` | Charge cycle count (omitted when `0` / unsupported)       |
| `os_epp_percent`             | `u8`  | Active Windows power-scheme `PERFEPP` (`0..=100`)         |
| `os_boost_mode`              | `u8`  | Active Windows power-scheme `PERFBOOSTMODE` (`0` = Off, `2` = Aggressive, ...) |
| `os_autonomous_mode`         | `bool` | Active Windows power-scheme `PERFAUTONOMOUS` (Autonomous CPPC); omitted when unknown |
| `os_max_cpu_pct`             | `u8`  | Active Windows power-scheme `PROCTHROTTLEMAX` (maximum processor state, `0..=100` %); omitted when unknown |
| `os_power_overlay`           | `string` | Effective Windows Settings **Power mode** overlay: `"balanced"`, `"best_power_efficiency"`, `"best_performance"` or `"custom"`; omitted when the `powrprof.dll` overlay export is unavailable |

All OS power fields are additive (wire protocol v3 unchanged): they are omitted
(not `null`) when unknown, and payloads from older daemons without them parse
as `None`.

**CPU clock & hardware-throttle fields (v0.1.3).** Live clock readouts from the
Windows PDH `Processor Information` counters (`pdh.dll`, no WMI) plus the
daemon's debounced throttle flag. All three are optional and backward
compatible (wire protocol v3 unchanged):

```json
{ "...": "...", "cpu_freq_mhz": 1470, "cpu_perf_pct": 49.0, "cpu_throttled": true }
```

| Field           | Type   | Serde                                                        | Meaning |
|-----------------|--------|--------------------------------------------------------------|---------|
| `cpu_freq_mhz`  | `u32`  | `#[serde(default, skip_serializing_if = "Option::is_none")]` | Actual live CPU clock (MHz); omitted when the counter is unavailable |
| `cpu_perf_pct`  | `f32`  | `#[serde(default, skip_serializing_if = "Option::is_none")]` | `% Processor Performance`: actual clock as % of the nominal base clock (may exceed `100` while turbo boosting); omitted when unknown |
| `cpu_throttled` | `bool` | `#[serde(default, skip_serializing_if = "std::ops::Not::not")]` | `true` when the clock is severely throttled below what Windows asks for (lid-closed DPTF or EC BD PROCHOT), after 2 consecutive throttled samples; **omitted when `false`** |

Payloads from older daemons without these keys parse as `None` / `false`.
`cpu_util_pct` is unaffected: it stays `GetSystemTimes` busy time. See
[`docs/auto-mode.md`](auto-mode.md#hardware-throttle-recovery) for the
detection rule and the recovery cooling it drives.

**`OsPowerHint`** (emitted by Auto-Mode, applied by the daemon) carries
`epp_percent`, `boost_enabled`, `boost_mode` (`0..=6`) and the optional
`max_cpu_pct` (`5..=100`, written to `PROCTHROTTLEMAX` and best-effort
`PROCTHROTTLEMAX1`; omitted / `None` leaves the OS value untouched):

```json
{ "epp_percent": 75, "boost_enabled": true, "boost_mode": 1, "max_cpu_pct": 80 }
```

### `StatusSnapshot`

Includes optional `"trial": { ...OnboardingTrialStatus }` when an uncommitted onboarding trial is active.

Both `StatusSnapshot` and `StandbyStatus` carry an optional (additive, still
wire protocol v3) `"onboarding": { ...OnboardingSummary }` so UIs can resume
the guided onboarding on the exact step. On `StatusSnapshot` it is present
only while a Trial Mode or committed draft board is active; on
`StandbyStatus` it reflects the cached probe.

| `OnboardingSummary` field | Type | Notes |
|---|---|---|
| `phase` | `"standby"` \| `"probed"` \| `"verified"` \| `"trial"` \| `"draft_active"` | |
| `probe_id` | `string?` | cached probe (omitted when none / expired) |
| `firmware`, `board_id` | `string` | |
| `fan_count` | `u8` | `0` when unknown |
| `write_checks_ok` | `bool?` | set once `onboard_verify` ran |
| `detected_rpm_formula` | `RpmFormulaWire?` | from the Cooler Boost pulse |
| `ambiguous_rpm` | `bool` | |
| `cpu_raw_before`, `cpu_raw_during` | `u16?` | raw CPU tach before / during the pulse |
| `last_revert_reason` | `string?` | persisted in `state\onboarding.json` across restarts |
| `draft_path` | `string?` | committed draft board file |
| `optional_candidates` | `OptionalFeatureCandidates?` | passive candidate flags and live enabled status (only while a committed draft board is active) |

```json
{
  "telemetry": { "...": "TelemetrySnapshot" },
  "auto_mode_enabled": true,
  "noise_budget": "balanced",
  "presence": "idle_present",
  "blend_t": 0.375,
  "active_override_remaining_secs": 120,
  "reason": "idle, quiet budget",
  "last_receipt": { "...": "VerificationReceipt or null" },
  "top_up_active": true,
  "top_up_revert_pct": 60,
  "top_up_target_pct": 100,
  "state_warning": null
}
```

`blend_t` runs from 0.0 (quiet target) to 1.0 (performance target).
`top_up_active` (default `false`), `top_up_revert_pct` (default `null`),
`top_up_target_pct` (default `null`, meaning 100 %), and `state_warning`
(default `null`, surfaced when persisted top-up state in `state.json` was
unreadable on startup) are all optional for older daemons.

### `BoardCapabilities` (Phase 11a)

Returned by `get_capabilities` once per session so clients do not need to
hardcode `MS-14C4` limits:

```json
{
  "board_id": "MS-14C4",
  "model": "Prestige 14Evo A11M",
  "firmware": "14C4EMS1.116",
  "fan_count": 1,
  "min_speed": 0,
  "max_speed": 150,
  "has_gpu_fan": false,
  "gpu_curve_writable": false,
  "charge_limit_range": [50, 100],
  "keyboard_backlight_max": 3,
  "has_fn_swap": true,
  "has_webcam": false,
  "has_usb_share": false
}
```

A dual-fan board reports `"fan_count": 2`, `"has_gpu_fan": true`, and adds
`"gpu_speed_range": [0, 150]`: the inclusive GPU fan speed range (board
units) from the profile's `[gpu_fan]` `min_speed` / `max_speed`. It is
omitted on single-fan boards and parses as `null` from older daemons.
`gpu_curve_writable` is `true` only when the GPU bank has its own curve
registers **and** the firmware has not rejected them: after 3 consecutive failed
GPU curve verifications the daemon downgrades to read-only for the rest of the
session, and the next `get_capabilities` reports `false`. Shared-curve
boards (GPU fan driven by the CPU curve) always report `false`.

### `ProtocolError`

```json
{"code":"verification_failed","message":"reg 0xD2: expected 0xC1, read back 0xC0"}
```

| `code`                 | Meaning                                        |
|------------------------|------------------------------------------------|
| `bad_request`          | Line is not valid JSON, or names an unknown request |
| `line_too_long`        | Frame exceeded `MAX_LINE_BYTES`                |
| `backend`              | WMI/EC access failed                           |
| `verification_failed`  | A write was not confirmed by read-back         |
| `unsupported_firmware` | EC firmware does not match the board profile   |
| `unsupported`          | Valid request that this daemon/board does not support |
| `internal`             | Unexpected daemon error                        |
| `invalid_config`       | `reload_config`: file unreadable, unparsable or invalid. The running config is unchanged |
| `invalid_argument`     | A value is out of range for this board (e.g. charge limit 40 %) |
| `precondition_failed`  | Valid request that cannot run now (e.g. `start_top_up` on battery) |
| `admin_required`       | Request requires an elevated local Administrator Named Pipe caller |
| `standby_mode`         | Request rejected because the daemon is in read-only Standby Mode |

Clients should treat unknown codes as generic errors.

## Requests

| Request              | Example                                                                 | Success response |
|----------------------|-------------------------------------------------------------------------|------------------|
| `ping`               | `{"type":"ping"}`                                                       | `pong`           |
| `get_capabilities`   | `{"type":"get_capabilities"}`                                           | `capabilities`   |
| `get_status`         | `{"type":"get_status"}`                                                 | `status`         |
| `set_auto_mode`      | `{"type":"set_auto_mode"}`                                              | `applied`        |
| `set_shift_mode`     | `{"type":"set_shift_mode","mode":"silent","duration":"until_idle"}`     | `applied`        |
| `set_noise_budget`   | `{"type":"set_noise_budget","budget":"quiet"}`                          | `applied`        |
| `set_cooler_boost`   | `{"type":"set_cooler_boost","enabled":true,"duration":{"for_secs":120}}`| `applied`        |
| `verify_state`       | `{"type":"verify_state"}`                                               | `verified`       |
| `push_context_hint`  | `{"type":"push_context_hint","source":"session-agent","budget_override":"quiet","ttl_secs":900}` | `hint_accepted` |
| `reload_config`      | `{"type":"reload_config"}`                                              | `config_reloaded` |
| `save_config`        | `{"type":"save_config","toml":"..."}`                                   | `config_reloaded` |
| `set_charge_limit`   | `{"type":"set_charge_limit","percent":80}`                              | `applied`        |
| `start_top_up`       | `{"type":"start_top_up","target_pct":75,"revert_pct":60}` (`target_pct`, `revert_pct` optional) | `applied`        |
| `cancel_top_up`      | `{"type":"cancel_top_up"}`                                              | `applied`        |
| `set_keyboard_backlight` | `{"type":"set_keyboard_backlight","level":2}`                       | `applied`        |
| `set_fn_swap`        | `{"type":"set_fn_swap","swapped":true}`                                 | `applied`        |
| `probe_hardware`     | `{"type":"probe_hardware"}`                                             | `probe_report`   |
| `preview_curve`      | `{"type":"preview_curve","curve":{"...":"FanCurveSpec"},"ttl_secs":15,"fan":"cpu"}` (`fan` optional) | `applied` |
| `probe_hardware_ex`  | `{"type":"probe_hardware_ex","include_ec_dump":false}` (`include_ec_dump: true` requires admin) | `probe_report` |
| `onboard_verify`     | `{"type":"onboard_verify","probe_id":"...","include_ec_dump":false}` (admin) | `onboard_verified` |
| `onboard_start_trial`| `{"type":"onboard_start_trial","probe_id":"...","gpu_fan":false,"rpm_formula":"period_divisor","duration_secs":180}` (admin) | `trial_started` |
| `onboard_commit`     | `{"type":"onboard_commit"}` (admin)                                     | `board_committed`|
| `onboard_revert`     | `{"type":"onboard_revert"}` (admin)                                     | `board_reverted` |
| `onboard_test_feature` | `{"type":"onboard_test_feature","feature":"charge_limit"}` (admin, draft board) | `feature_tested` |
| `onboard_set_feature`  | `{"type":"onboard_set_feature","feature":"charge_limit","enabled":true}` (admin, draft board) | `feature_updated` |

* `set_auto_mode` cancels any active override and hands control back to the
  automatic policy.
* `set_shift_mode`, `set_noise_budget` and `set_cooler_boost` create a manual
  override with the given `duration`.
* `verify_state` re-reads the EC and compares it with the daemon's intended
  state. It never writes. Charge limit, keyboard backlight and Win/Fn swap are
  included once they have been set through the daemon.

### Hardware preferences (Phase 6)

`set_charge_limit`, `set_keyboard_backlight` and `set_fn_swap` write one
register each and answer `applied` with a one-operation receipt. They are
not overrides: they do not expire and they do not affect Auto-Mode. The
daemon leaves these registers alone on S0ix standby and on shutdown, because
the EC keeps them across reboots.

* `set_charge_limit`: `percent` must be in the board's `min_pct..=max_pct`
  (50–100 on MS-14C4). Otherwise the daemon answers `invalid_argument` and
  writes nothing. The request also cancels any running top-up.
* `set_keyboard_backlight`: `level` must be in `0..=max_level` (0–3).
* `set_fn_swap`: read-modify-write of the swap bit. All other bits of the
  register are preserved, and the read-back is checked against the whole
  re-encoded byte.
* Boards whose profile lacks the feature answer `unsupported`.

### Top-up

`start_top_up` raises the charge limit to `target_pct` (default `max_pct`, 100 %)
for a single charge. `target_pct` must be within `min_pct..=max_pct` and strictly
greater than the revert limit. The daemon picks the limit to restore in this order:

1. `revert_pct` from the request (must be within `min_pct..=max_pct`).
2. If a top-up is already running, its existing revert target.
3. The EC's current limit, if it is below `target_pct`.
4. `default_charge_limit_pct` from `config.toml`, or 60 % if that is unset.

The daemon checks on every policy tick, and on every power-status change
(including during standby). When AC is unplugged, when the battery reaches the
completion threshold (`top_up_complete_pct`, default 99 %, for 100 % targets;
`target_pct` for custom targets), or when a custom target `< 100 %` settles 1 %
below target with `charge_rate_mw <= 0`, it writes the revert limit back and
clears `top_up_active`. If that write fails, the top-up stays active and the next
tick retries.

`start_top_up` answers `precondition_failed` without writing when the laptop
is on battery, or when the battery is already at or above the completion
threshold. `cancel_top_up` restores the revert limit
immediately. If no top-up is running it answers `applied` with no
operations. Active top-up state is persisted write-ahead to
`%ProgramData%\msi-oxide-ec\state\state.json` (with a 15-second AC-unplug
debounce) so it survives service restarts and can be cleanly reverted via
`msi-ec-daemon reset-ec`.

### `reload_config`

The daemon re-reads `config.toml` from its config path (by default
`%ProgramData%\msi-oxide-ec\config.toml`) and validates it against the board.
On success it swaps the configuration in atomically and runs a policy tick
immediately, unless the display is off. Active overrides, context hints and
learned `T_idle` survive the reload. It then answers:

```json
{"type":"config_reloaded","note":"reloaded C:\\ProgramData\\msi-oxide-ec\\config.toml; applied immediately (20 register write(s))"}
```

If the file is missing, is not valid TOML, has unknown keys, or fails
validation, the daemon answers `invalid_config`. The running configuration is
left unchanged.

### `probe_hardware` (Phase 8)

A read-only probe of the live EC; it never writes. The daemon reads the
standard MSI CPU and GPU fan banks plus the control registers (`0xD2`,
`0xD4`, `0x98`, `0xD7`, `0xD3`, `0xE8`, `0x2C`–`0x2F`, `0xBF`), and reads the
SMBIOS identity (`Win32_BaseBoard` / `Win32_ComputerSystem`). It answers:

```json
{"type":"probe_report","draft_toml":"board_id = \"MS-14C4\"\n...","markdown":"## Hardware report: ...","firmware":"14C4EMS1.116","board_id":"MS-14C4","fan_count":1}
```

`draft_toml` always parses and validates as a board profile. Mode encodings
(`[shift_modes]`, `[fan_modes]`) are MSI defaults and are marked for review.
`markdown` is a hardware summary you can paste into a GitHub PR.

For the guided onboarding workflow, `probe_hardware_ex` adds an optional
bounded 256-byte EC RAM dump (`include_ec_dump: true`, admin-gated) and
caches a `probe_id` for `onboard_verify`. Reversible write checks and the 4 s
Cooler Boost RPM pulse run via `onboard_verify` (admin-gated over IPC) or
offline via `msi-ec-daemon probe --verify-writes`.

### `preview_curve`

```json
{"type":"preview_curve","curve":{"up_thresholds":[40,50,60,70,85,90],"down_deltas":[4,4,4,4,4,3],"speeds":[40,40,40,40,40,100,130]},"ttl_secs":10}
```

Temporarily applies a validated fan curve for `ttl_secs` (clamped to `1..=30` seconds), used by `msi-ec tune --sweep`. Refused during standby, `BagGuard`, or when CPU temperature is `>= 90 °C`. Automatically reverts to Auto-Mode when the TTL expires, when `set_auto_mode` is called, or if CPU temperature reaches `90 °C`.

**`fan` (Phase 12)** selects the fan bank: `"cpu"` (default) or `"gpu"`. It may be omitted; pre-Phase-12 clients that never send it keep previewing the CPU fan. Unknown values are rejected as `bad_request`.

```json
{"type":"preview_curve","curve":{"...":"FanCurveSpec"},"ttl_secs":15,"fan":"gpu"}
```

A GPU preview validates against `gpu_speed_range` and returns `unsupported` when the board has no separate GPU curve registers or GPU curve control has been downgraded to read-only (`gpu_curve_writable: false`). It additionally ends early once the dGPU reaches `gpu_emergency_temp_c`.

Any request can return `error` instead.

## Responses

| Response        | Example                                                      |
|-----------------|--------------------------------------------------------------|
| `pong`          | `{"type":"pong","version":"0.1.0","protocol_version":3}` (`protocol_version` defaults to `1` if omitted) |
| `capabilities`  | `{"type":"capabilities", ...BoardCapabilities fields }`      |
| `status`        | `{"type":"status", ...StatusSnapshot fields }`               |
| `applied`       | `{"type":"applied","verified":true,"operations":[...],"note":null}` |
| `verified`      | `{"type":"verified","verified":false,"operations":[...],"note":"1 register(s) differ from expected state"}` |
| `hint_accepted` | `{"type":"hint_accepted"}`                                   |
| `config_reloaded` | `{"type":"config_reloaded","note":"reloaded ..."}` (`note` optional) |
| `probe_report`  | `{"type":"probe_report","draft_toml":"...","markdown":"...","firmware":"...","board_id":"...","fan_count":1,"probe_id":"..."}` (`probe_id` optional) |
| `standby`       | `{"type":"standby","reason":"unsupported_board","firmware":"...","smbios_model":"...","smbios_board_id":"...","known_prefixes":[...],"boards_dir":"..."}` |
| `onboard_verified` | `{"type":"onboard_verified","probe_id":"...","write_checks_ok":true,"detected_rpm_formula":"period_divisor","ambiguous_rpm":false,"cpu_raw_before":180,"cpu_raw_during":95,"markdown":"..."}` |
| `trial_started` | `{"type":"trial_started","remaining_secs":180,"board_id":"...","firmware":"...","rpm_formula":"period_divisor","gpu_fan":false}` |
| `board_committed` | `{"type":"board_committed","path":"...","board_id":"...","firmware":"..."}` |
| `board_reverted` | `{"type":"board_reverted","note":"..."}` |
| `feature_tested` | `{"type":"feature_tested","feature":"fn_swap","reg":232,"original":5,"test_value":21,"read_back":21,"restored_value":5,"passive_candidate":true,"writable":true,"restored":true,"note":"ok"}` |
| `feature_updated` | `{"type":"feature_updated","feature":"charge_limit","enabled":true,"path":"...","note":"..."}` |
| `error`         | `{"type":"error","code":"bad_request","message":"..."}`      |

### Onboarding & Standby Extensions (Wire Protocol v3)

- `WIRE_PROTOCOL_VERSION = 3` adds `error_codes::ADMIN_REQUIRED` (`"admin_required"`) and `error_codes::STANDBY_MODE` (`"standby_mode"`).
- `GetStatus` returns `Response::Standby` when the daemon is in read-only Standby Mode.
- `probe_hardware_ex` (`{"type":"probe_hardware_ex","include_ec_dump":true}`) runs a read-only probe with optional bounded 256-byte EC RAM dump (`0x00..=0xFF`, requires an elevated Administrator caller when `include_ec_dump: true`) and returns `probe_report` with a cached `probe_id`.
- `onboard_verify`, `onboard_start_trial`, `onboard_commit`, `onboard_revert`, `onboard_test_feature`, and `onboard_set_feature` require an elevated local Administrator caller, verified on the Named Pipe via `ImpersonateNamedPipeClient` + `TokenElevation` + `CheckTokenMembership(WinBuiltinAdministratorsSid)` (otherwise `admin_required`).
- **Phase 2.5 Optional Features (draft boards):** `onboard_test_feature` (`{"type":"onboard_test_feature","feature":"charge_limit"|"keyboard_backlight"|"fn_swap"}` -> `feature_tested`) runs a passive check plus reversible write/read-back/restore without holding the state lock; `onboard_set_feature` (`{"type":"onboard_set_feature","feature":...,"enabled":true|false}` -> `feature_updated`) updates the committed `draft-*.toml` atomically and hot-swaps the controller. `OnboardingSummary.optional_candidates` reports detected candidates and live enabled flags.

The payload's fields sit at the top level, next to `"type"`.

## Write verification semantics

Every EC write goes through `EcController`, which enforces the following:

1. All register traffic is serialized by one mutex. Compound operations, such
   as read-modify-write or a full fan-curve write, are atomic with respect to
   other clients.
2. Consecutive writes are at least `min_write_spacing` apart (15 ms on hardware).
3. Each write follows `read before → write → settle → read back`. On a
   mismatch the byte is re-written **once**. If it still does not match, the
   request fails with `verification_failed`.
4. Bitfields such as Cooler Boost and Win/Fn swap use read-modify-write. Unmasked bits are
   preserved, and the read-back is compared against the **whole** re-encoded byte.

The `applied` receipt is therefore evidence read back from the hardware. It is
not just an echo of the request.

## Implemented extension types

### `ContextHint`: session agent → daemon

```json
{"source":"session-agent","budget_override":"quiet","ttl_secs":900}
```

The unprivileged per-session tray agent (`msi-ec-tray`) knows things the
`LocalSystem` daemon cannot see, such as mic-in-use (video calls), foreground
applications, or Quiet Hours. It uses this type to advise the daemon. Hints are
**advisory**:

* The daemon may clamp or ignore a hint. Thermal safety rules (`bag_guard`,
  critical temperature) always win.
* A hint expires `ttl_secs` after it is accepted. A newer hint from the same
  `source` replaces the older one.
* `hint_accepted` means the hint was received, not that it changed behaviour.

### `OsPowerHint`: daemon → OS power plan

```json
{"epp_percent":50,"boost_enabled":true,"boost_mode":2}
```

When `os_power_hints_enabled = true` in `config.toml`, the policy engine also
steers the active Windows power plan via `PowrProf` (with smooth thermal
shaping tightening the per-budget baselines, and turbo forced off under Bag
Guard, sustained emergency and hardware-throttle recovery): Energy Performance Preference (`0` = performance … `100` =
efficiency) and processor boost (`boost_mode: Option<u8>` for `PERFBOOSTMODE`
`0..=6`, which takes precedence over `boost_enabled`). All fields are optional.

### Compatibility rules

* Adding a new optional field (`Option<T>` with `#[serde(default)]`) is
  non-breaking.
* Adding a new request or response variant is non-breaking for servers. Older
  servers answer `bad_request`.
* Renaming or removing a field or variant, or changing its type, is a breaking
  change and requires a `pong.protocol_version` bump (`WIRE_PROTOCOL_VERSION`).
