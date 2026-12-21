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

## Flowcharts

Three views of one daemon tick. Details and exact thresholds are in sections 1–11 below;
section [11](#11-smooth-predictive-thermal-shaping-clamshell--throttle-recovery) covers shaping,
clamshell and throttle recovery.

### Chart 1: Tick, sensor and safety pipeline

```mermaid
flowchart TD
  Tick["Policy tick (every 2 s)"] --> OS["GetSystemTimes busy % (cpu_util_pct)"]
  Tick --> PDH["pdh.dll: cpu_freq_mhz, cpu_perf_pct, thermal_zone_temp_c"]
  Tick --> EC["EC WMI read: read_telemetry_ec_opts (preferences cached 30 s)"]
  OS --> Thr["Hardware-throttle debounce: 2 ticks, at least 1 s apart (cpu_throttled)"]
  PDH --> Thr
  PDH --> TZ["Thermal-zone tracker (30 s stale guard)"]
  EC --> Ok{"EC read OK?"}
  TZ --> Ok
  Ok -- No --> FbOs["Zero-WMI OS shaping: T = thermal zone + tz_ec_offset_c, ladder tighten-only"]
  Ok -- No --> FbBoost["Throttled past sustain: uncancelled write-only Cooler Boost ON"]
  FbOs --> Retry["force_reapply: full EC reconcile on next good read"]
  FbBoost --> Retry
  Ok -- Yes --> Learn["Learn tz_ec_offset_c (EMA, bounded to 15 °C)"]
  Learn --> Bag{"Bag Guard?"}
  Thr --> Bag
  Bag -- Yes --> BagAct["Shift MaxBattery, protective curve, EPP 100, turbo off, Max CPU 50%"]
  Bag -- No --> Emer{"Emergency?"}
  Emer -- Yes --> EmerAct["blend_t = 1.0, forced writes, Shift cap, turbo off"]
  Emer -- No --> HwT{"HW throttle recovery?"}
  HwT -- Yes --> HwAct["blend_t = 1.0, Shift cap, Cooler Boost after sustain"]
  HwT -- No --> Normal["Normal Auto-Mode: pressure, budget, shaping ladder"]
  BagAct --> W1["Write 1: Cooler Boost ON first"]
  EmerAct --> W1
  HwAct --> W1
  Normal --> W1
  W1 --> W2["Write 2: Shift + changed curve registers only"]
  W2 --> W3["Write 3: Cooler Boost OFF last"]
  W3 --> Hint["PowrProf OS hints (when os_power_hints_enabled)"]
```

### Chart 2: Smooth predictive thermal shaping ladder

```mermaid
flowchart TD
  Raw["Raw EC CPU temperature T"] --> Ema["T_ema: time-based EMA (tau = 6 s)"]
  Ema --> Slope["slope vs newest sample at least 4 s old (0 to 1.5 °C/s)"]
  Env["env_offset: +4 °C docked clamshell, +2 °C fast charge (AC), max +6 °C, slewed at 1 °C/s"]
  Ema --> Pred["T_pred = T_ema + 5 s x slope + env_offset"]
  Slope --> Pred
  Env --> Pred
  Pred --> Teff["Tighten on T_eff = max(T, T_pred)"]
  Ema --> Trel["Relax on T_rel = max(T, T_ema + env_offset)"]
  Teff --> Budget{"Noise budget"}
  Trel --> Budget
  Budget -- Quiet --> Q["Quiet: EPP 85 at 70 °C, EPP 100 at 74 °C, Boost Off at 80 °C, PROCTHROTTLEMAX 90% -> 80% -> 70% at 82 / 85 / 88 °C"]
  Budget -- Balanced --> B["Balanced: EPP 70 -> 85 -> 100 at 72 / 78 / 84 °C, Boost Off at 84 °C, PROCTHROTTLEMAX 90% -> 80% -> 70% at 86 / 88 / 90 °C, Shift -> Silent at 88 °C"]
  Budget -- Uncapped --> U["Uncapped: EPP baseline, Boost Off at 90 °C, PROCTHROTTLEMAX 90% at 91 °C"]
  Pred --> Fan["Fans: adaptive up-slew once T_ema >= 74 °C and rising; snap to target when T_pred >= 86 °C and slope >= 0.5 °C/s"]
  Q --> Pace["Tighten immediately, hold 30 s after a tighten, relax at most 1 step per 30 s (Boost cut held at least 20 s)"]
  B --> Pace
  U --> Pace
  Raw --> Hard["Hard limits stay on raw T: thermal latch, emergency 92 °C, critical 95 °C, Cooler Boost"]
```

### Chart 3: Hardware-throttle recovery and clamshell

```mermaid
flowchart TD
  Sample["Tick: PDH clock and perf %, GetSystemTimes busy %, PROCTHROTTLEMAX"] --> Slow{"perf < 25% or clock < 600 MHz, busy >= 50%, os_max_cpu >= 35%?"}
  Slow -- No --> Reset["Streak reset"]
  Slow -- Yes --> Count["Count sample (at least 1 s apart)"]
  Count --> Two{"2 consecutive samples?"}
  Two -- No --> Sample
  Two -- Yes --> Thr["cpu_throttled = true"]
  Thr --> Stage1["Stage 1: blend_t = 1.0, bypass RPM clamp, Quiet cap and curve dwell; Shift cap (Silent in Quiet, else Balanced); turbo off when OS power sync on"]
  Stage1 --> Sus{"Throttled for 15 s (30 s in Quiet)?"}
  Sus -- Yes --> Stage2["Stage 2: Cooler Boost ON"]
  Sus -- No --> Clear{"Throttle cleared?"}
  Stage2 --> Clear
  Clear -- No --> Stage1
  Clear -- Yes --> Tail["30 s cooldown tail: Stage 1 and Cooler Boost held; DPTF flickers never flap Boost or reset the sustain timer"]
  Tail --> Expired{"Cooldown expired?"}
  Expired -- Rethrottled --> Stage1
  Expired -- Yes --> Done["Clear: Cooler Boost off, normal blend_t down-slew"]
  Lid{"Lid closed, display on, not Bag Guard?"} -- Yes --> Clam["Docked clamshell: blend_t floor clamshell_cool_bias (50%), env_offset +4 °C, HighPerformance capped at Balanced, Balanced EPP floor 60"]
  Lid -- No --> Open["Normal lid-open policy"]
```

## 1. Inputs (no RAPL, no kernel driver)

The Prestige 14Evo has no usable package-power telemetry without a ring-0 driver (MSR/RAPL),
and this project is driver-free by design. Load and thermal state come from five cheap
sources that need no privileges beyond the `MSI_ACPI` WMI class:

| Signal | Source | Use |
|---|---|---|
| `cpu_util_pct` | `GetSystemTimes` deltas: `1 − Δidle / (Δkernel + Δuser)` (kernel time includes idle) | burst/sustained detection, `UntilIdle`, idle tracking |
| `cpu_freq_mhz`, `cpu_perf_pct`, `thermal_zone_temp_c` | `pdh.dll` (loaded with `LOAD_LIBRARY_SEARCH_SYSTEM32`): `\Processor Information(_Total)\Actual Frequency` (or `Processor Frequency × % Processor Performance`), `% Processor Performance`, and the hottest zone of the wildcard `\Thermal Zone Information(*)\Temperature` | hardware-throttle detection, live clock telemetry, zero-WMI thermal fallback |
| `cpu_temp_c`, `fan_rpm` | EC registers over `root\WMI → MSI_ACPI` | thermal pressure, emergency, RPM ceilings |
| `ac_online`, `battery_pct`, `charge_rate_mw` | `GetSystemPowerStatus` / battery IOCTL (`BATTERY_STATUS.Rate`) | battery caps, fast-charge heat bias, idle-window hygiene |
| `presence`, `lid_open`, `display_on` | session / power-setting notifications | Bag Guard, away boost |

`cpu_util_pct` deliberately stays on `GetSystemTimes` busy time, never PDH `% Processor
Utility`: Utility scales with clock speed, so a CPU pinned at 200 MHz under full load would read
as idle and Turbo Boost would saturate it early. Throttling and turbo therefore never skew the
policy's load signal; the PDH clock counters only feed throttle detection and telemetry.

Together these stand in for package power. High utilisation means the CPU is drawing power.
The EC temperature slope shows how well the chassis gets rid of it. A high charge rate is a
second heat source inside the chassis that has nothing to do with CPU load.

## 2. Thermal pressure

```
floor    = idle_baseline_max_c                          (no T_idle learned yet)
         = clamp(T_idle + 8, max − 8, max)               (soft bias from learned T_idle)
pressure = max(0, (T − floor) / (high_perf_temp_ceil_c − floor))
```

With the defaults, pressure is 0 at 54 °C and 1 at 84 °C (each 0.1 of pressure ≈ 3 °C). It is
not clamped above 1.

## 3. Anchor interpolation

The fan curve is a continuous blend between two validated anchors:

`curve(t) = round(lerp(quiet_anchor, max_anchor, t))`, where `t = blend_t ∈ [0, 1]`.

After rounding, the curve is repaired so it is always board-safe:

* `up_thresholds` stay strictly increasing. Rounding a linear interpolation of two strictly
  increasing integer sequences already guarantees this, and the repair step is defensive.
* Every `down_delta` stays in `1..=up_threshold`.
* `down_deltas[0] ≥ min_low_hysteresis_c` (default 6). This is the low-end hysteresis that stops
  the fan hunting on and off around the first threshold. The quiet anchor ships with 8 °C.
* `speeds` stay non-decreasing.

Default curves (`up_thresholds` °C / `down_deltas` °C / `speeds` %):

| Curve | `up_thresholds` | `down_deltas` | `speeds` |
|---|---|---|---|
| `quiet_anchor` (proven Prestige 14Evo quiet curve) | 52, 59, 66, 73, 82, 90 | 8, 5, 4, 4, 4, 3 | 0, 22, 32, 38, 44, 52, 60 |
| `safe_fallback_curve` (between the two) | 50, 58, 65, 72, 81, 90 | 7, 4, 4, 3, 4, 4 | 0, 30, 38, 44, 52, 66, 100 |
| `max_anchor` (Prestige 14Evo high-cooling curve) | 50, 57, 64, 71, 81, 90 | 6, 3, 3, 3, 4, 5 | 0, 40, 45, 50, 60, 80, 144 |

`DaemonConfig::validate` requires that the max anchor is everywhere at least as aggressive as the
quiet anchor (thresholds ≤, speeds ≥). It also checks that 21 sample blends pass board
validation. The endpoints are exact: `t = 0` gives `quiet_anchor` and `t = 1` gives `max_anchor`.

## 4. Anti-oscillation

| Layer | Mechanism | Default | Bypass |
|---|---|---|---|
| `blend_t` slew | moves toward target by ≤ `slew_up_per_min·Δt/60` going up and ≤ `slew_down_per_min·Δt/60` going down (Δt capped at 30 s). Down-slew takes ~5 min from 1.0 to 0.0. | 0.30 / 0.20 per min | sustained emergency or hardware-throttle recovery → jump to 1.0; shaping snap-up (section 11); explicit budget/mode/Auto change → snap *down* to the new target |
| Curve dwell | no curve write within `min_curve_dwell_secs` of the last one | 25 s | emergency, hardware-throttle recovery, shaping snap-up, Bag Guard transition, override set/cleared (budget or mode), config reload |
| Curve deadband | write only if some speed moves ≥ `curve_speed_deadband` or some threshold/delta moves ≥ `curve_temp_deadband`. Landing exactly on an anchor always flushes. | 3 / 2 °C | same |
| Shift dwell | non-forced changes wait `min_shift_dwell_secs` | 90 s | see below |
| Mid-burst | while `cpu_util ≥ high_load_cpu_pct`, only non-protective step-**downs** (`rank(target) < rank(prev)`) are deferred. Step-ups such as `Silent → Balanced` are never deferred, so a loaded machine cannot stay stuck in a low Shift mode. | — | see below |
| Latches | HP thermal latch (`ceil` 84 → `rearm` 74), Cooler Boost latch (releases 6 °C below emergency) | — | — |

The shift gating rule is **fast to protect, slow to relax**:

1. **Forced** (written immediately): emergency, power-source change, Bag Guard enter/exit,
   override set/cleared/expired, or an active shift override.
2. **Protective step-down** (written immediately): a move to a lower-power mode that a safety
   rule caused (thermal ceiling, sustained-burst limit, budget heat cap, battery cap, shaping
   Silent cut, clamshell cap, hardware-throttle cap). These rules have their own hysteresis, so
   they cannot oscillate faster than the dwell.
3. **Everything else** (upgrades, step-downs caused only by load) has to wait for the dwell.
   Load-only step-downs are additionally deferred while the CPU is under high load; upgrades are
   not.

`PolicyDecision.shift_mode` and `.curve` always report the value that should be in effect after
the tick. When the matching `should_write_*` flag is true, that value is new and should be
written.

## 5. Noise budget

Effective budget = explicit override budget → active `ContextHint` budget → `default_noise_budget`.

| Budget | `blend_t` target | Shift escalation | RPM soft ceiling |
|---|---|---|---|
| `Quiet` | 0 until pressure 0.65 (~73.5 °C), then `(p − 0.65) / 0.35`, **capped at `quiet_max_blend_t` (0.25)** below a sustained emergency | **Shift is cut first:** cap `Balanced` at p ≥ 0.2, `Silent` at p ≥ 0.4, `MaxBattery` at p ≥ 0.75 (~76.5 °C; when `quiet_allow_max_battery`, default `true`). Idle maps to `Silent`. | `quiet_max_rpm` (2800) |
| `Balanced` (default) | 0 (**exactly `quiet_anchor`**) until pressure 0.35 (~64.5 °C), then `(p − 0.35) / 0.65 · 0.75`, capped at 0.75 | Moderate fan ramp. After `sustained_burst_secs` at p ≥ 0.75, cap `Balanced`; at p ≥ 0.9, cap `Silent`. | `balanced_max_rpm` (4200) |
| `Uncapped` | `min(1, 1.5 · p)` | **Fans first.** HP thermal latch and sustained gate are ignored. Shift is cut (to `Balanced`) only at emergency. Cooler Boost at emergency. | none |

So under the default `Balanced` budget, light and moderate use (≤ ~64 °C) runs the proven quiet
curve unchanged, and normal heat never pushes past 75 % of the way to `max_anchor`. Only a
sustained emergency reaches the full max anchor.

**Quiet → MaxBattery escalation.** Under `Quiet` (including `Quiet` reached via a `ContextHint`
such as Quiet Hours or an active-mic call), heat is shed by cutting the CPU power limit rather
than by spinning fans up. With `quiet_allow_max_battery = true` (the default), once CPU pressure
reaches **0.75** (~76.5 °C with the default 54 °C floor / 84 °C ceiling) — and on a sustained
emergency — Shift is capped at `MaxBattery` (Battery Saver, ~10-15 W package limit), with the
reason `quiet: high heat — shift cut to max battery`. The fan blend stays under
`quiet_max_blend_t` until a sustained emergency, and Cooler Boost is still reserved for
`critical_temp_c`. Set `quiet_allow_max_battery = false` to restore the previous behaviour
(`Quiet` bottoms out at `Silent`, emergency caps at `Silent`).

```toml
quiet_allow_max_battery = true   # default; false = Quiet never goes below Silent
```

**Soft RPM clamp.** While `fan_rpm` is above the budget ceiling and `T < high_perf_temp_ceil_c`,
the `blend_t` target is set to 0. Because of the slow down-slew (0.20/min), this nudges fan noise
down gradually. At or above the ceiling, cooling wins.

**Fast charging.** On AC with `charge_rate_mw ≥ fast_charge_mw_threshold`, `fast_charge_cool_bias`
(0.15) is added to the target (it can lift `Balanced` above 0.75). The `Quiet` cap still applies
on top of the bias.

**Explicit changes snap down.** Picking a budget or Shift mode (`set_override` with `budget` or
`mode`) or returning to Auto (`clear_override`) arms a one-shot snap: on the next tick, if the new
target is *below* the current `blend_t`, `blend_t` jumps straight to it and the curve is written
without waiting for the curve dwell. Switching from a hot `Uncapped` session to `Quiet` therefore
quietens the fan within one tick (the fan itself then settles over ~5–15 s), not over the
~5-minute down-slew. Upward moves still slew. A Cooler-Boost-only override does not snap.

**Emergency** (sustained gate). The emergency response engages when either:

* `T ≥ critical_temp_c` (95 °C), immediately; or
* `T ≥ emergency_temp_c` (92 °C) has held continuously for `emergency_sustain_secs` (6 s). Any
  sample below 92 °C resets the timer.

Tiger Lake routinely spikes to 92 °C for a second or two under turbo. The sustained gate stops
those spikes from snapping `blend_t` to 1.0 and blasting the fans. While the timer runs, the reason
shows `hot 92°C for Ns (emergency after 6s)`. Set `emergency_sustain_secs = 0` to restore the
instant gate.

Once engaged: `blend_t = 1.0` immediately, writes are forced, and Shift is capped (`MaxBattery` under
`Quiet` when `quiet_allow_max_battery` is set, `Balanced` under `Uncapped`, otherwise `Silent`). Cooler Boost turns on under `Uncapped` or Bag Guard. At
`critical_temp_c`, Cooler Boost is forced on for every budget and cannot be overridden.

### 5a. Dual-fan (CPU + dGPU) boards

On boards whose profile has a `[gpu_fan]` bank, the engine also reads `gpu_temp_c` (from the EC
only, never NVML, so polling cannot wake an Optimus dGPU). Single-fan boards behave exactly as
described above.

**Sleeping dGPU.** A GPU temperature register reading `0x00` or `0xFF` is reported as `None`
(dGPU asleep). `None` contributes **zero** thermal pressure, never starts the GPU emergency timer,
and never holds Cooler Boost on.

**One shared `blend_t`.** MSI chassis share heatpipes between the CPU and dGPU, so both fans
follow a single blend factor:

```
cpu_pressure = pressure(T_cpu)                                       (section 2)
gpu_pressure = clamp((T_gpu − 50) / (80 − 50), 0, 1)                 (0 when T_gpu is None)
blend_t      = budget_target(max(cpu_pressure, gpu_pressure))        (then slew, caps, emergency)
```

CPU pressure alone still drives Shift capping (Shift is a CPU power limit). When the GPU is the
reason the blend rose, the reason string says `GPU 74°C drives fan blend (gpu pressure 0.80 >
cpu 0.31)`. The soft RPM clamp uses the louder of the two fans and yields once either chip runs
hot (`T_cpu ≥ high_perf_temp_ceil_c` or `T_gpu ≥ gpu_emergency_temp_c`).

**Per-fan curves.** On boards with separate GPU curve registers, the GPU fan writes
`blend(gpu_quiet_anchor, gpu_max_anchor, blend_t)` with its own dwell and deadband. Each GPU
anchor is optional in `config.toml` and falls back to its CPU counterpart (`gpu_quiet_anchor` →
`quiet_anchor`, `gpu_max_anchor` → `max_anchor`, `gpu_safe_fallback_curve` →
`safe_fallback_curve`), and is validated against the `[gpu_fan]` `min_speed..max_speed` range.
On **shared-curve** boards (a `[gpu_fan]` bank without curve registers) the EC drives the GPU fan
from the CPU curve; the daemon only reads GPU telemetry. Cooler Boost and Fan Mode are global
to both fans.

**GPU emergency.** The dGPU has its own thresholds with the same sustain filter as the CPU:

| Key | Default | Effect |
|---|---|---|
| `gpu_emergency_temp_c` | 84 °C | Held for `emergency_sustain_secs` → emergency response (`blend_t = 1.0`, forced writes, Shift cap). |
| `gpu_critical_temp_c` | 87 °C | Immediate emergency **and** Cooler Boost, for every budget, regardless of override. |

`DaemonConfig::validate` requires `gpu_emergency_temp_c < gpu_critical_temp_c`.

**Joint Cooler Boost release.** Once latched, Cooler Boost releases only when **both** chips have
cooled: `T_cpu ≤ emergency_temp_c − 6` **and** (`T_gpu` is `None` or `T_gpu ≤
gpu_emergency_temp_c − 6`). A hot dGPU with a cool CPU therefore cannot flap the latch off.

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
* Cooler Boost turns on at emergency. `os_power_hint = { epp: 100, boost: false, max_cpu: 50 }`.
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

Expiry returns control to Auto and forces a Shift re-evaluation (expiry is not an explicit user
change, so it does not snap `blend_t`; it slews). A shift override is still capped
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

## 10. `os_power_hint` (`PowrProf`)

When `os_power_hints_enabled = true` in `config.toml` (disabled by default), the daemon applies `OsPowerHint` (`epp_percent`, `boost_mode: 0..=6` taking precedence over `boost_enabled`) to the active Windows power scheme via `PowrProf`:

- **Policy budgets:** uses per-budget targets `os_epp_{quiet,balanced,uncapped}` (defaults `75`, `50`, `15`), `os_boost_{quiet,balanced,uncapped}` (default `2` — Aggressive, `0..=6`) and `os_max_cpu_pct_{quiet,balanced,uncapped}` (maximum processor state, `5..=100`, default `100` = no cap; validated by `DaemonConfig::validate`, omitted keys fall back to `100`).
- **Smooth shaping:** with `thermal_shaping_enabled = true` (default) the per-budget baselines are only ever *tightened* by the shaping ladder (EPP raised, boost cut, Max CPU lowered), never loosened. See [section 11](#11-smooth-predictive-thermal-shaping-clamshell--throttle-recovery).
- **Safety overrides:** `BagGuard` forces `epp_percent = 100, boost_mode = 0` (Off) and caps `max_cpu_pct = 50`; sustained `Emergency` and hardware-throttle recovery force `boost_mode = 0` (Off). With shaping on, the hint still carries the shaped EPP / Max CPU; with shaping off, it is turbo-off only and leaves the max processor state untouched.

### Settings written

| Setting | GUID | Notes |
| --- | --- | --- |
| `PERFEPP` | `36687f9e-e3a5-4dbf-b1dc-15eb381c6863` | Processor energy performance preference, `0` = max performance .. `100` = max efficiency. |
| `PERFEPP1` | `36687f9e-e3a5-4dbf-b1dc-15eb381c6864` | Same preference for processor power-efficiency class 1, i.e. the **E-cores** on hybrid CPUs (Intel 12th-gen+ P-cores + E-cores). Written with the same value as `PERFEPP` on a best-effort basis: older Windows builds or schemes that don't expose it don't fail the apply. Snapshotted and restored alongside `PERFEPP`. |
| `PERFBOOSTMODE` | `be337238-0d82-4146-a960-4f3749d470c7` | `0` = Disabled, `1` = Enabled, `2` = Aggressive, `3` = Efficient Enabled, `4` = Efficient Aggressive, `5`/`6` = Aggressive / Efficient Aggressive At Guaranteed. |
| `PROCTHROTTLEMAX` | `bc5038f7-23e0-4960-96da-33abaf5935ec` | Maximum processor state (`%`), from `OsPowerHint.max_cpu_pct` (`5..=100`). Reported back as `os_max_cpu_pct` in telemetry. |
| `PROCTHROTTLEMAX1` | `bc5038f7-23e0-4960-96da-33abaf5935ed` | Same cap for processor power-efficiency class 1 (the **E-cores** on hybrid CPUs). Written with the same value on a best-effort basis. |
| `PERFAUTONOMOUS` | `8baa4a8a-14c6-4451-8e8b-14bdbd197537` | **Read-only.** The daemon reports it as `os_autonomous_mode` in telemetry; it never writes it. |

`PROCTHROTTLEMAX` / `PROCTHROTTLEMAX1` are snapshotted and restored together with the EPP / boost indices.

### Autonomous CPPC (`PERFAUTONOMOUS`)

How Windows uses these indices depends on whether the active scheme has Autonomous CPPC enabled:

- **`PERFAUTONOMOUS = 1` (typical on modern Intel/AMD laptops):** the CPU firmware picks P-states itself and `PERFEPP` / `PERFEPP1` steer how aggressively it boosts. `PERFBOOSTMODE` only gates boost on or off: `0` disables it, and `1..=4` all behave the same, as Boost Enabled. Under autonomous mode, Enabled vs Aggressive (`1` vs `2`) makes no difference, so tune EPP instead.
- **`PERFAUTONOMOUS = 0`:** Windows ignores the `PERFEPP` / `PERFEPP1` writes, and `PERFBOOSTMODE` `1` (Enabled) vs `2` (Aggressive) becomes the main way to control boost aggressiveness.

`msi-ec status` adds `Autonomous on` or `Autonomous off (PERFEPP inactive)` to the `OS Power` row. `msi-ec doctor` reports a `[WARN] os_power_autonomous` check when autonomous mode is off. The tray shows the live state under **Settings → Advanced → Windows Power Mode Limits**.

The tray's **Boost Mode** dropdown adapts to this: with Autonomous CPPC enabled it offers only `0: Off`, `1: On`, `5: Aggr. Guar.` and `6: Eff. Aggr. Guar.` (and shows a stored `2..=4` as e.g. `On (stored: 2 Aggressive)` without changing it); otherwise it lists all of `0..=6` with numbered labels.

> **Windows 11 Settings → Power Mode overlays:** the *Best power efficiency* / *Balanced* / *Best performance* dropdown lives in **Settings (`Win + I`) → System → Power & battery → Power mode** (`ms-settings:powersleep`) — *not* in the legacy Control Panel → Power Options window, which on Modern Standby laptops only lists the base `Balanced` power plan. Non-*Balanced* selections layer an overlay scheme on top of `SCHEME_CURRENT`, which can override the `PERFEPP` / `PERFBOOSTMODE` / `PROCTHROTTLEMAX` values written to `SCHEME_CURRENT`. Leave both **Plugged in** and **On battery** on **Balanced** (no overlay) for predictable results. The daemon probes the effective overlay at runtime (`PowerGetEffectiveOverlayScheme`, falling back to `PowerGetActualOverlayScheme`, loaded dynamically from `powrprof.dll`) and reports it as `os_power_overlay` (`balanced`, `best_power_efficiency`, `best_performance` or `custom`). `msi-ec status` shows it as `Overlay <label>` (with `Max CPU <pct>%`) in the `OS Power` row, `msi-ec doctor` emits a `[WARN] os_power_overlay` check whenever it is not `balanced`, and the tray shows an amber warning in **Settings → Advanced**.

![Windows 11 Power Mode set to Balanced](assets/windows-power-mode-balanced.png)

### Automatic Balanced overlay (`os_power_auto_balanced_overlay`)

Set `os_power_auto_balanced_overlay = true` (default `false`; only takes effect while `os_power_hints_enabled = true`) to let the daemon switch the Power mode overlay to **Balanced** for you. On each tick it reads the effective overlay and, if it isn't `balanced`, calls `PowerSetActiveOverlayScheme` (resolved dynamically from `powrprof.dll`) with the all-zero Balanced overlay GUID. The overlay in effect before the first switch is snapshotted separately for AC and battery. The previous Power mode is restored automatically when the option is unchecked, when `os_power_hints_enabled` is turned off (`save_config` / `reload`), on revert, and on daemon shutdown. On Windows builds without the overlay exports the option is silently ignored. The tray exposes it as **Auto-switch Windows Power mode overlay to Balanced (reverts when disabled)** under **Settings → Advanced → Behaviour**.

```toml
os_power_hints_enabled = true
os_power_auto_balanced_overlay = true
```

> **Windows 11 Energy Saver:** keeping *Always use energy saver* **Off** and letting it activate automatically at a low battery threshold (for example, `30%`) works cleanly alongside Oxide EC. While Energy Saver is active, Windows layers an OS efficiency cap on top (pushing `PERFEPP` toward `100%`, throttling background apps, and dimming the display), while Oxide EC's fan curves and EC Shift modes continue working normally. Leaving *Always use energy saver* **On** while plugged in would fight Oxide EC's `Balanced` / `Uncapped` EPP targets, so **disable Settings → Power & battery → *Always use energy saver*** whenever Windows Power Mode sync (`os_power_hints_enabled`) is on. `os_power_auto_balanced_overlay` does not touch Energy Saver.

Original AC/DC power-scheme indices are snapshotted before the first write and restored automatically on daemon shutdown, `save_config` / `reload` when `os_power_hints_enabled` is turned off, or revert. See [`docs/diagnostics.md`](diagnostics.md) and [`docs/tray-gui.md`](tray-gui.md) for configuration and live UI readouts.

## 11. Smooth predictive thermal shaping, clamshell & throttle recovery

Flowcharts: [Chart 2](#chart-2-smooth-predictive-thermal-shaping-ladder) (shaping ladder) and
[Chart 3](#chart-3-hardware-throttle-recovery-and-clamshell) (throttle recovery and clamshell).

```toml
thermal_shaping_enabled     = true   # default; false = baselines only, no ladder / adaptive slew
clamshell_cool_bias         = 0.50   # default; minimum blend_t while docked, 0.0 disables
throttle_recovery_enabled   = true   # default
throttle_boost_sustain_secs = 15.0   # Stage 2 Cooler Boost delay (doubled under Quiet); 0..=300
throttle_cooldown_secs      = 30.0   # recovery held after the throttle clears; 0..=300
```

**Everything here works on battery (DC) too.** `os_power.rs` writes the AC and DC power-scheme
indices (and the Power mode overlay) independently, so shaping, throttle recovery and the WMI
fallbacks behave the same unplugged. Only the fast-charge offset is AC-only. The clamshell floor
also applies to lid-closed use with an external display on battery; only when the display is also
off does Bag Guard take over instead.

### Predictive temperature

The tracker runs on its own clock (shared with the zero-WMI fallback):

* `T_ema`: time-based EMA of the CPU temperature, `τ = 6 s`.
* `slope`: `T_ema` change against the newest history sample at least 4 s old, clamped to
  `0..=1.5 °C/s` (falling temperatures read 0).
* `env_offset`: `+4 °C` while docked in clamshell, `+2 °C` while fast charging on AC, capped at
  `+6 °C` and slewed at `1 °C/s`, so a display or charger flip never steps `T_pred` at once.
* `T_pred = T_ema + 5 s × slope + env_offset`.

A resume-sized gap (or time going backwards) re-seeds the EMA and clears the slope history.
The ladder **tightens** on `T_eff = max(T, T_pred)` and **relaxes** on
`T_rel = max(T, T_ema + env_offset)`. Hard limits (HP thermal latch, emergency, critical,
Cooler Boost) and `pressure` / `blend_t` stay strictly on the raw EC temperature `T`.

### Shaping ladder (OS levers)

The ladder's OS levers need `os_power_hints_enabled = true`; the user's per-budget baselines are
the floor and each lever only tightens (`EPP = max(base, ladder)`, `Max CPU = min(base, ladder)`,
boost `0` stays `0`).

| Budget | EPP floor | Turbo Boost off | `PROCTHROTTLEMAX` | Shift cut |
|---|---|---|---|---|
| `Quiet` | `85` at ≥ 70 °C, `100` at ≥ 74 °C | ≥ 80 °C | `90%` / `80%` / `70%` at ≥ 82 / 85 / 88 °C | — (Quiet's pressure caps already go lower) |
| `Balanced` | `70` / `85` / `100` at ≥ 72 / 78 / 84 °C (`60` while docked and cool) | ≥ 84 °C | `90%` / `80%` / `70%` at ≥ 86 / 88 / 90 °C | `Silent` at ≥ 88 °C |
| `Uncapped` | baseline | ≥ 90 °C | `90%` at ≥ 91 °C | — |

Release thresholds on `T_rel` (one step at a time):

| Budget | EPP | Turbo Boost back on | `PROCTHROTTLEMAX` | Silent cut |
|---|---|---|---|---|
| `Quiet` | `100 → 85` ≤ 70 °C, `85 → base` ≤ 66 °C | ≤ 74 °C | `70 → 80` ≤ 84, `80 → 90` ≤ 81, `90 → 100` ≤ 78 °C | — |
| `Balanced` | `100 → 85` ≤ 78, `85 → 70` ≤ 74, `70 → base` ≤ 68 °C | ≤ 78 °C | `70 → 80` ≤ 86, `80 → 90` ≤ 84, `90 → 100` ≤ 82 °C | ≤ 82 °C |
| `Uncapped` | — | ≤ 84 °C | `90 → 100` ≤ 87 °C | — |

Pacing: tighten immediately (as many steps as `T_eff` calls for); any tightening restarts a 30 s
hold; then relax at most one step per 30 s, most aggressive lever first (Max CPU, Silent cut,
Turbo Boost, EPP). A Turbo Boost cut is held for at least 20 s. Shift cuts are protective
step-downs (section 4).

### Fan shaping

Independent of `os_power_hints_enabled`:

* **Adaptive up-slew:** once `T_ema ≥ 74 °C` and rising, `slew_up_per_min` is scaled by up to
  `1 + 6 × min(slope, 1)`. A steady temperature (slope 0) keeps the configured slew exactly.
* **Snap-up:** when `T_pred ≥ 86 °C` and `slope ≥ 0.5 °C/s`, `blend_t` jumps straight to its
  target and the curve is written without waiting for the curve dwell.
* The down-slew is unchanged.

### Docked clamshell

Lid closed, display on, not Bag Guard (AC or battery):

* `blend_t` target floor `clamshell_cool_bias` (default `0.50`), applied **after** the `Quiet`
  ceiling; the soft RPM clamp never pushes below it.
* `env_offset` `+4 °C`, so the ladder shapes earlier than with the lid open.
* With shaping on, `HighPerformance` bursts are capped at `Balanced` (except `Uncapped`,
  emergency, or throttle recovery), because the choked intake turns a burst straight into a
  throttle. Under `Balanced`, EPP leans to `60` even when cool.

### Hardware-throttle recovery

**Detection** (daemon, `telemetry::is_cpu_hw_throttled`): `cpu_perf_pct < 25%` **or**
`cpu_freq_mhz < 600 MHz`, while `GetSystemTimes` busy ≥ 50 % and the OS max processor state is
unknown or ≥ 35 % (a lower cap explains the slow clock by itself). Zero / unknown readings never
count. `cpu_throttled` is reported after **2 consecutive** throttled samples at least 1 s apart.
This points at a firmware / EC clamp (lid-closed DPTF, EC BD PROCHOT).

**Stage 1** (immediately): `blend_t = 1.0`, bypassing the soft RPM clamp, the `Quiet` ceiling
and the curve dwell; Shift capped at `Silent` under `Quiet`, `Balanced` otherwise (a shift
override is also capped at `Balanced`); Turbo Boost off when OS power sync is on. An active fan
preview is aborted.

**Stage 2** (throttled continuously for `throttle_boost_sustain_secs`, 15 s, or 30 s under
`Quiet`): Cooler Boost on. An explicit Cooler Boost **off** override wins.

**Cooldown:** Stage 1 and, once engaged, Cooler Boost are held for `throttle_cooldown_secs`
(30 s) after the throttle clears. A brief DPTF flicker inside the tail neither flaps Cooler Boost
nor restarts the sustain timer; only a fully expired cooldown ends the episode, after which
`blend_t` returns through the normal down-slew.

### EC / WMI outage fallbacks

When the EC telemetry read fails (WMI timeout or fast-fail behind a stuck call), the engine cannot
tick, so the daemon keeps protecting without the EC:

* **Zero-WMI thermal shaping** (needs `os_power_hints_enabled` and `thermal_shaping_enabled`):
  the CPU temperature is estimated as the PDH thermal zone plus `tz_ec_offset_c`, an EMA
  (`α = 0.1`, bounded to ±15 °C) of `EC − thermal zone` learned on every healthy tick. A zone
  reading unchanged for more than 30 s counts as stale and is not used. The ladder may only
  **tighten** during the outage (an imprecise reading never loosens a cap); fans and Shift are
  untouched.
* **Cooler Boost fallback:** if the CPU stays hardware-throttled past the Stage 2 sustain, the
  daemon issues a single **uncancelled, write-only** Cooler Boost ON (no read that a stuck WMI
  worker could fast-fail; a timed-out write stays queued and still lands), holds it for the
  cooldown across later healthy ticks, and sends turbo-off when OS power sync is on. Skipped
  during an onboarding trial or when the user explicitly turned Cooler Boost off.
* `force_reapply` reconciles the full EC state on the next successful read.

### Write order

Each tick writes **Cooler Boost ON first** (so the fans already run flat out if a later write
times out), then Shift and the fan curve (only registers whose value changed are rewritten),
then **Cooler Boost OFF last** (so the fans never dip before the new curve lands), then the
`PowrProf` hint.

### `PolicyDecision.os_power_hint`

No longer limited to Bag Guard / emergency. It is:

* the Bag Guard hint (`EPP 100`, turbo off, Max CPU 50 %) under Bag Guard;
* a complete hint (EPP, boost, Max CPU) on every tick while `os_power_hints_enabled`: the
  per-budget baselines, tightened by the ladder when shaping is on, with turbo forced off during
  emergency or throttle recovery;
* a turbo-off-only hint during emergency or throttle recovery when OS power hints or shaping are
  off;
* otherwise `None`.

The daemon applies hints only while `os_power_hints_enabled = true`.
