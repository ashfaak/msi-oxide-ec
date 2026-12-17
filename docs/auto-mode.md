# Auto-Mode policy specification

Source: `crates/msi-ec-core/src/auto_mode.rs` (engine), `crates/msi-ec-core/src/config.rs` (tuning).

The Auto-Mode engine is a **pure, deterministic state machine**. It never touches WMI, the
OS, or a clock. The daemon calls `tick(now_secs, &SystemSignals)` with a monotonic timestamp and
a fresh sample (every ~2–5 s is fine). It gets back a `PolicyDecision`: what the EC should be set
to, and whether a write is warranted right now. Because of this split, the whole policy can be
unit-tested with fake timestamps.

```
SystemSignals ──► AutoModeEngine::tick ──► PolicyDecision
                    ▲          ▲                │ should_write_* ─► EcController (verified writes)
  set_override ─────┘          └──── push_context_hint
```

## 1. Inputs (no RAPL, no kernel driver)

The Prestige 14Evo has no usable package-power telemetry without a ring-0 driver (MSR/RAPL),
and this project is driver-free by design. Load and thermal state come from three cheap
sources that need no privileges beyond the `MSI_ACPI` WMI class:

| Signal | Source | Use |
|---|---|---|
| `cpu_util_pct` | `GetSystemTimes` deltas: `1 − Δidle / (Δkernel + Δuser)` (kernel time includes idle) | burst/sustained detection, `UntilIdle`, idle tracking |
| `cpu_temp_c`, `fan_rpm` | EC registers over `root\WMI → MSI_ACPI` | thermal pressure, emergency, RPM ceilings |
| `ac_online`, `battery_pct`, `charge_rate_mw` | `GetSystemPowerStatus` / battery IOCTL (`BATTERY_STATUS.Rate`) | battery caps, fast-charge heat bias, idle-window hygiene |
| `presence`, `lid_open`, `display_on` | session / power-setting notifications | Bag Guard, away boost |

Together these stand in for package power. High utilisation means the CPU is drawing power.
The EC temperature slope shows how well the chassis gets rid of it. A high charge rate is a
second heat source inside the chassis that has nothing to do with CPU load.

## 2. Thermal pressure

```
floor    = idle_baseline_max_c                          (no T_idle learned yet)
         = clamp(T_idle + 8, max − 8, max)               (soft bias from learned T_idle)
pressure = max(0, (T − floor) / (high_perf_temp_ceil_c − floor))
```

With the defaults, pressure is 0 at 54 °C and 1 at 84 °C. It is not clamped above 1.

## 3. Anchor interpolation

The fan curve is a continuous blend between two validated anchors:

`curve(t) = round(lerp(quiet_anchor, max_anchor, t))`, where `t = blend_t ∈ [0, 1]`.

After rounding, the curve is repaired so it is always board-safe:

* `up_thresholds` stay strictly increasing. Rounding a linear interpolation of two strictly
  increasing integer sequences already guarantees this, and the repair step is defensive.
* Every `down_delta` stays in `1..=up_threshold`.
* `down_deltas[0] ≥ min_low_hysteresis_c` (default 6). This is the low-end hysteresis that stops
  the fan hunting on and off around the first threshold. The quiet anchor ships with 10 °C.
* `speeds` stay non-decreasing.

`DaemonConfig::validate` requires that the max anchor is everywhere at least as aggressive as the
quiet anchor (thresholds ≤, speeds ≥). It also checks that 21 sample blends pass board
validation. The endpoints are exact: `t = 0` gives `quiet_anchor` and `t = 1` gives `max_anchor`.

## 4. Anti-oscillation

| Layer | Mechanism | Default | Bypass |
|---|---|---|---|
| `blend_t` slew | moves toward target by ≤ `slew_up_per_min·Δt/60` going up and ≤ `slew_down_per_min·Δt/60` going down (Δt capped at 30 s) | 0.30 / 0.10 per min | emergency → jump to 1.0 |
| Curve dwell | no curve write within `min_curve_dwell_secs` of the last one | 25 s | emergency, Bag Guard transition |
| Curve deadband | write only if some speed moves ≥ `curve_speed_deadband` or some threshold/delta moves ≥ `curve_temp_deadband`. Landing exactly on an anchor always flushes. | 3 / 2 °C | same |
| Shift dwell | non-forced changes wait `min_shift_dwell_secs` | 90 s | see below |
| Mid-burst | while `cpu_util ≥ high_load_cpu_pct`, non-forced changes to anything other than `HighPerformance` are deferred | — | see below |
| Latches | HP thermal latch (`ceil` 84 → `rearm` 74), Cooler Boost latch (releases 6 °C below emergency) | — | — |

The shift gating rule is **fast to protect, slow to relax**:

1. **Forced** (written immediately): emergency, power-source change, Bag Guard enter/exit,
   override set/cleared/expired, or an active shift override.
2. **Protective step-down** (written immediately): a move to a lower-power mode that a safety
   rule caused (thermal ceiling, sustained-burst limit, budget heat cap, battery cap). These rules
   have their own hysteresis, so they cannot oscillate faster than the dwell.
3. **Everything else** (upgrades, step-downs caused only by load) has to wait for the dwell and is
   deferred while the CPU is under high load.

`PolicyDecision.shift_mode` and `.curve` always report the value that should be in effect after
the tick. When the matching `should_write_*` flag is true, that value is new and should be
written.

## 5. Noise budget

Effective budget = explicit override budget → active `ContextHint` budget → `default_noise_budget`.

| Budget | `blend_t` target | Shift escalation | RPM soft ceiling |
|---|---|---|---|
| `Quiet` | 0 until pressure 0.6, then linear to 1 at pressure 1 | **Shift is cut first:** cap `Balanced` at p ≥ 0.2, `Silent` at p ≥ 0.4. Idle maps to `Silent`. | `quiet_max_rpm` (2800) |
| `Balanced` | `0.85 · p` | Moderate fan ramp. After `sustained_burst_secs` at p ≥ 0.75, cap `Balanced`; at p ≥ 0.9, cap `Silent`. | `balanced_max_rpm` (4200) |
| `Uncapped` | `min(1, 1.5 · p)` | **Fans first.** HP thermal latch and sustained gate are ignored. Shift is cut (to `Balanced`) only at emergency. Cooler Boost at emergency. | none |

**Soft RPM clamp.** While `fan_rpm` is above the budget ceiling and `T < high_perf_temp_ceil_c`,
the `blend_t` target is set to 0. Because of the slow down-slew (0.10/min), this nudges fan noise
down gradually. At or above the ceiling, cooling wins.

**Fast charging.** On AC with `charge_rate_mw ≥ fast_charge_mw_threshold`, `fast_charge_cool_bias`
(0.15) is added to the target.

**Emergency** (`T ≥ emergency_temp_c`, 92 °C): `blend_t = 1.0` immediately, writes are forced, and
Shift is capped (`Silent`, or `Balanced` under `Uncapped`). Cooler Boost turns on under `Uncapped`
or Bag Guard. At `critical_temp_c` (95 °C), Cooler Boost is forced on for every budget and cannot
be overridden.

## 6. Shift selection (Auto)

```
util ≥ high_load:
   battery                        → Balanced (then battery caps)
   thermal latched & !Uncapped    → Balanced           (protective)
   sustained ≥ 45 s & !Uncapped & !away_boost → Balanced (protective)
   else                           → HighPerformance    (burst)
util < low_load & Quiet           → Silent
else                              → Balanced
then: budget caps → emergency cap → battery caps (≤ mid: Silent, ≤ low: MaxBattery, else Balanced)
```

The **away boost** is opt-in (`away_boost_enabled = false` by default). When enabled, it lifts the
sustained-burst limit only while `presence == Away && ac_online && lid_open`. It never bypasses
the thermal latch.

## 7. Bag Guard vs docked clamshell

Bag Guard ⇔ `!lid_open && !display_on && !ac_online`. While active:

* Shift is forced to `MaxBattery`. This beats any override.
* The curve is the elementwise more protective of the current blend and `safe_fallback_curve`
  (lower thresholds, wider hysteresis, higher speeds).
* Cooler Boost turns on at emergency. `os_power_hint = { epp: 100, boost: false }`.
* Writes on entry and exit skip the dwell.

A **docked clamshell** (`lid closed, display on, AC`) is *not* Bag Guard. Neither is lid closed on
AC with the display off, nor lid closed on battery with an external display on. Those are normal
desk setups.

## 8. Overrides and hints

`OverrideSpec { mode?, budget?, cooler_boost?, duration }`, set with `set_override` and cleared
with `clear_override`:

* `ForSecs(n)` expires at `set_time + n`. `override_remaining_secs` counts down.
* `UntilIdle` expires once `cpu_util < low_load_cpu_pct` has held for `until_idle_settle_secs`
  (15 s). Any load blip resets that timer.
* `Indefinite` lasts until cleared.

Expiry returns control to Auto and forces a Shift re-evaluation. A shift override is still capped
at `Balanced` during an emergency and is replaced entirely by Bag Guard.

`ContextHint { budget_override?, ttl_secs }` is an advisory seam, for example a session agent
reporting that a video call is in progress. It sets the budget until `ttl_secs` runs out. An
explicit override budget takes precedence over it, and the hint applies again once that override
is cleared, if its TTL has not run out.

## 9. Clean-window `T_idle`

This is an EMA of idle CPU temperature (first sample seeds it, then α = 0.2, at most one sample
per 60 s). A sample is accepted only after `idle_clean_window_secs` (600 s) of uninterrupted:

* `cpu_util < 8 %`,
* `lid_open` (closed-lid chassis heat-soaks),
* `charge_rate_mw < fast_charge_mw_threshold` (charging heat),
* `T ≤ idle_baseline_max_c` (rejects heat-soak right after load).

`T_idle` is **only a soft bias**: it shifts the pressure floor by at most 8 °C. It never unlocks
`HighPerformance` on its own. The burst gate still requires AC, the absolute thermal ceiling, and
a load-duration check.

## 10. `os_power_hint`

This is a seam for a future phase (EPP / processor boost via power-plan APIs). It is currently
`Some` only under Bag Guard (`epp 100, boost off`) and emergency (`boost off`).
