# msi-oxide-ec IPC protocol

Status: **v0.1.0** (Phase 1). Source of truth: `crates/msi-ec-protocol/src/lib.rs`.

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
  "cpu_util_pct": 17.25
}
```

`fan_rpm` is `rpm_multiplier / raw`, where `raw` is the 16-bit big-endian
tachometer value. It is `0` when `raw == 0`. `charge_rate_mw` is negative
while the battery discharges.

### `StatusSnapshot`

```json
{
  "telemetry": { "...": "TelemetrySnapshot" },
  "auto_mode_enabled": true,
  "noise_budget": "balanced",
  "presence": "idle_present",
  "blend_t": 0.375,
  "active_override_remaining_secs": 120,
  "reason": "idle, quiet budget",
  "last_receipt": { "...": "VerificationReceipt or null" }
}
```

`blend_t` runs from 0.0 (quiet target) to 1.0 (performance target).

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

Clients should treat unknown codes as generic errors.

## Requests

| Request              | Example                                                                 | Success response |
|----------------------|-------------------------------------------------------------------------|------------------|
| `ping`               | `{"type":"ping"}`                                                       | `pong`           |
| `get_status`         | `{"type":"get_status"}`                                                 | `status`         |
| `set_auto_mode`      | `{"type":"set_auto_mode"}`                                              | `applied`        |
| `set_shift_mode`     | `{"type":"set_shift_mode","mode":"silent","duration":"until_idle"}`     | `applied`        |
| `set_noise_budget`   | `{"type":"set_noise_budget","budget":"quiet"}`                          | `applied`        |
| `set_cooler_boost`   | `{"type":"set_cooler_boost","enabled":true,"duration":{"for_secs":120}}`| `applied`        |
| `verify_state`       | `{"type":"verify_state"}`                                               | `verified`       |
| `push_context_hint`  | `{"type":"push_context_hint","source":"session-agent","budget_override":"quiet","ttl_secs":900}` | `hint_accepted` |

* `set_auto_mode` cancels any active override and hands control back to the
  automatic policy.
* `set_*` requests create a manual override with the given `duration`.
* `verify_state` re-reads the EC and compares it with the daemon's intended
  state. It never writes.

Any request can return `error` instead.

## Responses

| Response        | Example                                                      |
|-----------------|--------------------------------------------------------------|
| `pong`          | `{"type":"pong","version":"0.1.0"}`                          |
| `status`        | `{"type":"status", ...StatusSnapshot fields }`               |
| `applied`       | `{"type":"applied","verified":true,"operations":[...],"note":null}` |
| `verified`      | `{"type":"verified","verified":false,"operations":[...],"note":"1 register(s) differ from expected state"}` |
| `hint_accepted` | `{"type":"hint_accepted"}`                                   |
| `error`         | `{"type":"error","code":"bad_request","message":"..."}`      |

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
4. Bitfields such as Cooler Boost use read-modify-write. Unmasked bits are
   preserved, and the read-back is compared against the **whole** re-encoded byte.

The `applied` receipt is therefore evidence read back from the hardware. It is
not just an echo of the request.

## Extension seams (reserved, forward-compatible)

### `ContextHint`: session agent → daemon

```json
{"source":"session-agent","budget_override":"quiet","ttl_secs":900}
```

A future unprivileged per-session agent will know things the SYSTEM-level
daemon cannot see, such as a video call in progress or a full-screen game. It
uses this type to tell the daemon. Hints are **advisory**:

* The daemon may clamp or ignore a hint. Thermal safety rules (`bag_guard`,
  critical temperature) always win.
* A hint expires `ttl_secs` after it is accepted. A newer hint from the same
  `source` replaces the older one.
* `hint_accepted` means the hint was received, not that it changed behaviour.

### `OsPowerHint`: daemon → OS power plan (future)

```json
{"epp_percent":33,"boost_enabled":false}
```

This type is reserved for a later phase, in which the policy engine also
steers the Windows power plan: Energy Performance Preference (0 =
performance … 100 = efficiency) and processor boost. It is defined in the
protocol crate now, so status payloads and tooling can carry it later without
a breaking change. Both fields are optional.

### Compatibility rules

* Adding a new optional field (`Option<T>` with `#[serde(default)]`) is
  non-breaking.
* Adding a new request or response variant is non-breaking for servers. Older
  servers answer `bad_request`.
* Renaming or removing a field or variant, or changing its type, is a breaking
  change and requires a protocol version bump, reported in `pong.version`.
