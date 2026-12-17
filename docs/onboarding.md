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

Open a pull request adding `boards/<board_id>.toml` and paste the generated `report.md` summary into the PR description.
