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
and this project is driver-free by design. Load and thermal state come from four cheap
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
| `blend_t` slew | moves toward target by ≤ `slew_up_per_min·Δt/60` going up and ≤ `slew_down_per_min·Δt/60` going down (Δt capped at 30 s). Down-slew takes ~5 min from 1.0 to 0.0. | 0.30 / 0.20 per min | sustained emergency → jump to 1.0; explicit budget/mode/Auto change → snap *down* to the new target |
| Curve dwell | no curve write within `min_curve_dwell_secs` of the last one | 25 s | emergency, Bag Guard transition, override set/cleared (budget or mode), config reload |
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
- **Safety overrides:** `BagGuard` forces `epp_percent = 100, boost_mode = 0` (Off) and caps `max_cpu_pct = 50`; sustained `Emergency` forces `boost_mode = 0` (Off) and leaves the max processor state untouched.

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
