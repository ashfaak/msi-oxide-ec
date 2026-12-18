# Installation, Upgrades & Release Verification

Every tagged release on the [GitHub Releases page](https://github.com/Ashfaak/msi-oxide-ec/releases) ships three assets:

| Asset | Contents |
|---|---|
| `msi-oxide-ec-<version>-x64-setup.exe` | Inno Setup installer (recommended) |
| `msi-oxide-ec-v<version>-x86_64-pc-windows-msvc.zip` | Portable zip: `msi-ec-daemon.exe`, `msi-ec.exe`, `msi-ec-tray.exe`, `boards/`, README, licenses |
| `SHA256SUMS.txt` | SHA-256 checksums for the installer and the zip |

Requirements: 64-bit Windows 10 1809+ / Windows 11 on an MSI laptop with `MSI_ACPI` present in `root\WMI` (see the main [README](../README.md#verified-hardware)). If your laptop's EC firmware is not yet in `boards\`, the service starts safely in read-only **Standby Mode** so you can run the guided onboarding workflow ([`docs/onboarding.md`](onboarding.md)).

## Option A — Installer (recommended)

Run `msi-oxide-ec-<version>-x64-setup.exe` and accept the UAC prompt (the installer needs admin rights once to register the Windows service; nothing afterwards needs elevation).

The installer:

1. Copies the three executables, `boards\*.toml`, README and licenses to `C:\Program Files\msi-oxide-ec`.
2. Runs `msi-ec-daemon.exe install` (registers the `msi-oxide-ec` `LocalSystem` service with auto-start and SCM failure recovery, and hardens `%ProgramData%\msi-oxide-ec`, `boards\`, and `boards\drafts\` with a protected DACL while restricting `state\` — `state.json`, `onboarding.json` — to `SYSTEM` and `Administrators` only) and starts it.
3. Optional tasks:
   - **Start Oxide EC tray minimized when Windows starts** — runs `msi-ec-tray.exe --enable-startup` *as the user who launched Setup* (not the elevated admin account), writing `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\OxideEC`. This is the same entry the tray's **Settings → Start with Windows** toggle manages.
   - **Add msi-ec CLI to the system PATH** — appends the install folder to the machine `Path` (no duplicates, `REG_EXPAND_SZ` type preserved). Open a new terminal afterwards.
4. Adds Start-menu shortcuts (`Oxide EC`, `Uninstall Oxide EC`) and offers to launch the tray on the final page.

Silent install (e.g. for scripting): `msi-oxide-ec-<version>-x64-setup.exe /VERYSILENT /SUPPRESSMSGBOXES /TASKS="startup,addtopath"`.

## Option B — Portable zip

Extract the zip anywhere stable (the service runs the daemon from that path), then from an **elevated** PowerShell in that folder:

```powershell
.\msi-ec-daemon.exe install
Start-Service msi-oxide-ec
.\msi-ec-tray.exe --enable-startup   # optional: start the tray at login (run from a normal, non-elevated shell)
.\msi-ec-tray.exe --minimized
```

To remove a portable install: `.\msi-ec-tray.exe --quit`, then elevated `.\msi-ec-daemon.exe uninstall` and `.\msi-ec-daemon.exe reset-ec`, then delete the folder. Turn off **Start with Windows** in the tray first (or delete the `OxideEC` value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`).

Don't mix the two: if you switch from the zip to the installer, uninstall the portable service first (or simply run the installer — `msi-ec-daemon install` repoints the existing service at the new path).

## Upgrades

Run the newer installer over the existing one (the same `AppId`, so it upgrades in place and remembers your folder and tasks). Before copying files, Setup:

1. Asks the running tray to exit (`msi-ec-tray.exe --quit`, which waits up to 1.5 s), then `taskkill /F /IM msi-ec-tray.exe` for any remaining instance (other sessions, older builds).
2. Stops the service (`sc stop msi-oxide-ec`) and waits up to 15 s for `STOPPED`. If it hangs, SCM recovery is cleared and `msi-ec-daemon.exe` is force-killed so the old binary cannot be restarted mid-copy.
3. After copying, re-runs `msi-ec-daemon.exe install` (updates binary path, recovery actions and dependencies in place) and starts the service again.

Your settings are **not touched**: `%ProgramData%\msi-oxide-ec\config.toml`, `state\` (`state.json`, `onboarding.json`), `logs\`, user `boards\`, and `boards\drafts\`, plus the tray's `%LOCALAPPDATA%\msi-oxide-ec\tray-rules.toml`.

## Uninstall

Use **Settings → Apps → Installed apps → MSI Oxide EC → Uninstall** (or the Start-menu shortcut, or `winget uninstall Ashfaak.MsiOxideEc`). The uninstaller:

1. Quits the tray (`--quit`, then `taskkill /F`).
2. Runs `msi-ec-daemon.exe uninstall` (stops and deletes the service).
3. Runs `msi-ec-daemon.exe reset-ec`: reverts any active one-shot top-up, removes `state.json`, and returns the fan to firmware `Auto` so the laptop is left in a clean, MSI-default state.
4. Removes the `OxideEC` Run value for the account running the uninstaller (best effort — on shared machines other users' stale entries simply point at a missing exe), removes the install folder from the system `Path`, and deletes `C:\Program Files\msi-oxide-ec`.

`%ProgramData%\msi-oxide-ec` (including `config.toml`) is **preserved**, so a later reinstall picks up your curves. Delete that folder manually for a full wipe.

Note that the battery charge cap is stored in the EC/firmware and is **not** reset by `reset-ec` (only an in-progress top-up is reverted). Set it to `100` with `msi-ec charge-limit 100` before uninstalling if you don't want a cap to remain.

## SmartScreen warning (unsigned binaries)

Releases are **not yet code-signed**. On first run Windows SmartScreen may show *"Windows protected your PC"*. Click **More info → Run anyway** after verifying the download as below. Browsers may also flag the installer as uncommon. See [Code signing roadmap](#code-signing-roadmap).

## Verifying a download

### Checksums

```powershell
# In the folder containing the downloads:
Get-FileHash .\msi-oxide-ec-0.1.0-x64-setup.exe -Algorithm SHA256
Get-Content .\SHA256SUMS.txt
```

The hashes must match (case-insensitive). On Linux/macOS/WSL: `sha256sum -c --ignore-missing SHA256SUMS.txt`.

### Build provenance (GitHub artifact attestations)

Both the installer and the zip are attested with [`actions/attest-build-provenance`](https://github.com/actions/attest-build-provenance) by the release workflow. With the [GitHub CLI](https://cli.github.com/):

```powershell
gh attestation verify .\msi-oxide-ec-0.1.0-x64-setup.exe --repo Ashfaak/msi-oxide-ec
gh attestation verify .\msi-oxide-ec-v0.1.0-x86_64-pc-windows-msvc.zip --repo Ashfaak/msi-oxide-ec
```

A successful verification proves the file was built by this repository's `.github/workflows/release.yml` from the tagged commit, and has not been modified since.

## winget

Manifests live in [`packaging/winget/`](../packaging/winget/) (`ManifestVersion: 1.9.0`, `PackageIdentifier: Ashfaak.MsiOxideEc`, `InstallerType: inno`, machine scope). Once published:

```powershell
winget install Ashfaak.MsiOxideEc
winget upgrade Ashfaak.MsiOxideEc
```

### Maintainer submission checklist

1. Tag the release (`git tag v0.2.0 && git push origin v0.2.0`) and wait for the **Release** workflow to publish the installer, zip and `SHA256SUMS.txt`.
2. Verify the published installer: `gh attestation verify` and an install / upgrade / uninstall pass on a real machine.
3. Update the manifests from the published checksums:
   ```powershell
   gh release download v0.2.0 -p SHA256SUMS.txt -D $env:TEMP\oxide-sums
   .\scripts\update-winget-manifest.ps1 -Version 0.2.0 -SumsFile $env:TEMP\oxide-sums\SHA256SUMS.txt
   ```
   (or `-Sha256 <hash>`). The script rewrites `PackageVersion`, `InstallerUrl`, `InstallerSha256` and `ReleaseNotesUrl` and runs `winget validate --manifest packaging/winget`.
4. Optional local test (admin shell, once: `winget settings --enable LocalManifestFiles`): `winget install --manifest packaging/winget`, then confirm **Apps & Features** shows `MSI Oxide EC` with ProductCode `{B5E7D2A1-4F3C-4E9B-8A12-7C9D3F1E5B24}_is1`.
5. Copy the three YAML files to `manifests/a/Ashfaak/MsiOxideEc/<version>/` in a fork of [`microsoft/winget-pkgs`](https://github.com/microsoft/winget-pkgs) (or use `wingetcreate update Ashfaak.MsiOxideEc --version <v> --urls <installer-url> --submit` for later versions) and open a PR.
6. Expect the validation pipeline to flag unsigned / low-reputation binaries on first submission; respond to moderator comments on the PR.
7. Commit the updated `packaging/winget/` manifests back to this repo.

## Code signing roadmap

The plan is to apply for free open-source code signing through the [SignPath Foundation](https://signpath.org/):

- [ ] Meet the program requirements (OSI license ✔, public repo ✔, reproducible GitHub Actions builds ✔, documented release process ✔, MFA on maintainer accounts).
- [ ] Apply and add the SignPath GitHub Action to `release.yml`, signing `msi-ec-daemon.exe`, `msi-ec.exe`, `msi-ec-tray.exe` **before** packaging, then the Inno Setup installer itself.
- [ ] Generate `SHA256SUMS.txt` and attestations from the signed artifacts.
- [ ] Update this page and the winget manifest once signed releases ship (SmartScreen reputation still builds up over time, even with a certificate).

Until then, rely on `SHA256SUMS.txt` and `gh attestation verify` above.
