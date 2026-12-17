# Onboarding a New MSI Laptop & Calibrating Curves

## 1. Probe an unsupported MSI laptop

If your MSI laptop's firmware is not yet built into `msi-oxide-ec`, run the standalone probe from an **Administrator** PowerShell prompt (it reads SMBIOS + `MSI_ACPI` without installing the service):

```powershell
msi-ec-daemon.exe probe --out-toml my-board.toml --out-md report.md
```

- By default `probe` is **read-only**. It inspects the CPU and GPU/second fan banks, detects whether down-thresholds are `offset` (hysteresis delta) or `absolute` (°C), and reads standard control registers (`0xD2`, `0xD4`, `0x98`, `0xD7`, `0xD3`, `0xE8`).
- Add `--verify-writes` if you also want a reversible write + read-back check on `0xD2` (Shift) and `0x78` (top curve point). A drop guard restores the original bytes even on error.
- If the daemon is already running on a supported board, you can run `msi-ec probe` without admin rights.

## 2. Test the draft board profile locally

Copy your generated file into `C:\ProgramData\msi-oxide-ec\boards\`:

```powershell
New-Item -ItemType Directory -Path "C:\ProgramData\msi-oxide-ec\boards" -Force | Out-Null
Copy-Item my-board.toml "C:\ProgramData\msi-oxide-ec\boards\"
```

Files in `C:\ProgramData\msi-oxide-ec\boards\*.toml` take precedence over embedded profiles, so you can test and tweak your board map without recompiling.

### Dual-fan (CPU + dGPU) laptops

When `probe` finds a second fan bank it emits a `[gpu_fan]` table. Check two things before testing:

- **Shared vs. separate GPU curve.** Many MSI gaming boards drive both fans from the one CPU curve. For those, keep `[gpu_fan]` **without** the three curve register arrays (`up_threshold_regs`, `down_threshold_regs`, `curve_speed_regs`). They must be all present or all absent. A shared-curve bank gives GPU temp / fan % / RPM telemetry, and its GPU pressure still raises the shared `blend_t`, but the daemon never writes GPU curve registers and `get_capabilities` reports `gpu_curve_writable: false`. Only add the arrays if the board really has separate GPU curve registers. If the firmware then ignores the writes, the daemon downgrades to read-only after 3 consecutive failed verifications.
- **`rpm_formula`.** RPM decoding is set per bank (top level for the CPU fan, inside `[gpu_fan]` for the GPU fan): `period_divisor` (default, `rpm = rpm_multiplier / raw`) for tach-period registers, or `linear_factor` (`rpm = raw × rpm_multiplier`) for scaled-speed registers. If `msi-ec status` shows an RPM that falls as the fan audibly speeds up, switch the formula.

`[gpu_fan]` `min_speed` / `max_speed` (default `0` / `150`) bound GPU curve speeds and appear as `gpu_speed_range` in `msi-ec capabilities`.

## 3. Calibrate fan noise & anchors (`msi-ec tune`)

Once the daemon is running, measure your laptop's idle thermal floor and PWM → RPM curve:

```powershell
msi-ec tune --sweep --out tuned.toml
```

- `--sweep` tests four safe fan duties (`25%`, `40%`, `55%`, `70%`) using `preview_curve` with a hard `85 °C → 100%` / `90 °C → 130%` thermal safety backstop and a 10-second TTL, then restores Auto-Mode automatically.
- Use `--dry-run` to sample only the current idle baseline without writing any test curves.
- Merge the printed `quiet_max_rpm`, `balanced_max_rpm`, `[quiet_anchor]`, and `[max_anchor]` block into `C:\ProgramData\msi-oxide-ec\config.toml`, then apply live:

```powershell
msi-ec reload
```

## 4. Contribute your board profile

The easiest path is the **Submit `msi-ec probe` report** issue form ([`.github/ISSUE_TEMPLATE/board-probe.yml`](../.github/ISSUE_TEMPLATE/board-probe.yml)). It asks for your laptop model, the EC firmware string, fan count, the full `report.md`, the draft `boards/<board_id>.toml`, and whether you ran `--verify-writes`. A maintainer reviews it and adds the verified profile to `boards/`.

You can also open a pull request adding `boards/<board_id>.toml` directly and paste the generated `report.md` summary into the PR description.
