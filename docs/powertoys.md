# PowerToys integration

`msi-oxide-ec` integrates with [PowerToys](https://learn.microsoft.com/windows/powertoys/) in two ways:

1. **Command Palette (CmdPal) extension**: a searchable "Oxide EC" page with a live status
   line, plus direct `Oxide EC: …` commands you can type or bind to hotkeys. Every action shows
   a short toast confirming the **EC read-back**.
2. **Keyboard Manager shortcuts**: global hotkeys that run the zero-admin `msi-ec.exe` CLI in
   a hidden window. No UAC prompt and no extension needed.

Both talk to the daemon over `\\.\pipe\msi-oxide-ec` with **no admin rights**. They need the
`msi-oxide-ec` service (or `msi-ec-daemon --console`) to be running with an **active or
onboarded board profile** (if the daemon is in read-only Standby Mode on an unrecognized
laptop, complete [`docs/onboarding.md`](onboarding.md) first).

---

## 1. Command Palette extension

Source: [`extensions/powertoys-cmdpal/`](../extensions/powertoys-cmdpal/)

### What you get

Top-level commands (type `Oxide` after opening Command Palette with `Win + Alt + Space`).
There are 7: the page plus 6 quick commands.

| Command | Daemon request |
|---|---|
| **Oxide EC** (page; subtitle shows `CPU 61 °C · 3120 RPM · Profile Balanced · Noise Quiet · Battery 87% (limit 60%)`, or `Daemon not running`) | `get_status` |
| `Oxide EC: Auto Fan & Power` | `set_auto_mode` (clears fan and profile overrides; charge limit, backlight and keys are left alone) |
| `Oxide EC: Quiet` | `set_noise_budget` `quiet` (daemon default duration) |
| `Oxide EC: Balanced` | `set_noise_budget` `balanced` (daemon default duration) |
| `Oxide EC: Uncapped · 30 min` | `set_noise_budget` `uncapped`, `{"for_secs":1800}` |
| `Oxide EC: Cooler Boost` | `get_status`, then `set_cooler_boost` with the opposite state |
| `Oxide EC: Charge to 100% Once` | `start_top_up` with no `revert_pct`: the daemon goes back to whatever charge limit was set before |

Inside the **Oxide EC** page:

* **Status**: live telemetry and policy (`Auto Fan & Power · …` or `Override active (12m left) · …`).
  The details pane shows firmware, fan mode, battery rate, charge limit and top-up, backlight
  and Win/Fn swap. Press `Enter` (or use the context menu on any item) to refresh.
* **Fan & Noise**: Auto Fan & Power, Quiet, Balanced, Uncapped · 30 min, Uncapped until idle,
  Cooler Boost. The *noise budget* items cap fan noise and let the automatic policy pick
  everything else.
* **Force a Profile**: Force Silent profile, Force High Performance · 30 min, Force Max Battery
  profile. These are manual overrides that bypass the automatic policy (safety limits still apply).
* **Battery Charge Limit**: Charge Limit 60% / 78% / 100%, Charge to 100% Once, Cancel Top-Up.
* **Keyboard**: Keyboard Backlight Off / Low / Medium / High, Swap Win/Fn Keys.
* **Maintenance**: Check EC State (`verify_state`, read-only), Reload Config.

Items that match the current EC state are tagged **Current**. Some subtitles show live state:
Cooler Boost reads `On now · …` / `Off now · …`, Swap Win/Fn Keys reads `Swapped now · …` /
`Normal now · …`, and Auto Fan & Power reads `Override active · …` while an override is in effect.

Every command shows a short toast. When the EC confirms a change, the toast also says how soon
you will notice it:

| Commands | Suffix |
|---|---|
| Charge limits, Charge to 100% Once, Cancel Top-Up, keyboard backlight, Swap Win/Fn Keys, Reload Config | `(immediate)` |
| Cooler Boost | `(fan ramps in ~5s)` |
| Auto Fan & Power, Quiet, Balanced, Force Silent, Force Max Battery | `(fan settles in ~5–15s)` |
| Uncapped · 30 min, Uncapped until idle, Force High Performance · 30 min | `(fan ramps in ~10–20s)` |

The suffix is left off when nothing changed (`✓ Already …`), on safety-policy notes, on
mismatches and on errors. For example:

```
✓ Quiet · EC confirmed (fan settles in ~5–15s)
✓ Charge limit 78% · EC confirmed (immediate)
✓ Cooler Boost on · EC confirmed (fan ramps in ~5s)
✓ Uncapped · 30 min · EC confirmed (fan ramps in ~10–20s)
✓ Already Quiet · EC confirmed
✓ Already Charge limit 60% · EC confirmed
✓ Silent profile · requested Silent but safety policy holds Balanced (cpu hot)
⚠ Cooler Boost on not confirmed: 0x98 read 0x02, expected 0x82 · run Check EC State
✓ EC matches config (25 registers)
⚠ EC mismatch (1 of 25): 0xD7 read 0x3C, expected 0xBC
✓ Config reloaded (immediate)
✗ Charge to 100% once failed (cannot run right now): top-up needs AC power (it ends as soon as AC is unplugged)
✗ Auto Fan & Power: The msi-oxide-ec daemon is not running (nothing is listening on \\.\pipe\msi-oxide-ec) …
```

The full receipt (every register with before → expected values, retries, and the daemon's note)
goes to the Command Palette extension log instead of the toast.

Page actions keep the palette open so you can chain them. Top-level `Oxide EC: …` commands
dismiss the palette and still show the toast.

### Requirements

* Windows 10 19041+ / Windows 11, x64
* PowerToys with Command Palette enabled
* [.NET 9 SDK](https://dotnet.microsoft.com/download/dotnet/9.0) to build, and the .NET 9 runtime
  to run (the extension is framework-dependent)
* **Developer Mode** on (Settings → System → For developers) to register the unsigned dev package

### Register (dev install)

```powershell
cd extensions\powertoys-cmdpal
.\register-dev.ps1            # Release build; -Configuration Debug also works
```

The script:

1. stops a running `MsiOxideEc.CmdPal.exe`;
2. runs `dotnet build -c Release -r win-x64`;
3. copies `AppxManifest.xml`, `Assets\*.png` and an empty `Public\` folder next to
   `MsiOxideEc.CmdPal.exe` in `src\MsiOxideEc.CmdPal\bin\Release\net9.0-windows10.0.22621.0\win-x64\`;
4. runs `Add-AppxPackage -Register` on that `AppxManifest.xml`.

Then open Command Palette (`Win + Alt + Space`), run **Reload** (reloads Command Palette
extensions), and type `Oxide`.

Re-run `register-dev.ps1` after any code change. It stops the old extension process first,
because Command Palette keeps it running.

### Unregister

```powershell
.\unregister-dev.ps1          # Remove-AppxPackage MsiOxideEc.CmdPal
```

Then run **Reload** in Command Palette.

### Hotkeys and aliases

Command Palette can bind any top-level command to a global hotkey or an alias:

1. Open Command Palette settings (PowerToys Settings → Command Palette → *Open Command
   Palette settings*, or the settings command inside the palette).
2. Go to **Extensions → Oxide EC**. Every top-level command is listed there: the page and
   each `Oxide EC: …` quick command.
3. Select a command and set a **Hotkey** (for example `Win + Ctrl + Q` for
   **Oxide EC: Quiet**) and/or an **Alias**. Aliases such as `ec` → **Oxide EC** or
   `quiet` → **Oxide EC: Quiet** let you jump straight to a command by typing the alias.

The command IDs are stable (`MsiOxideEc.AutoMode`, `MsiOxideEc.BudgetQuiet`,
`MsiOxideEc.TopUpOnce`, …, and `MsiOxideEc.Page` for the page). They did not change when the
titles were renamed, so bindings survive rebuilds, re-registration and updates. The charge-limit
presets (60 / 78 / 100 %) are now only on the page.

### Troubleshooting

* **Check the pipe without Command Palette.** The extension exe has a self-test that uses the
  same client code:

  ```powershell
  & .\src\MsiOxideEc.CmdPal\bin\Release\net9.0-windows10.0.22621.0\win-x64\MsiOxideEc.CmdPal.exe --self-test-pipe
  ```

  It prints the access mask and flags it requests, then the `ping` and `get_status` results.
  Exit code `0` = OK, `3` = daemon not running, `1` = any other error.
* **"Daemon not running"**: `Start-Service msi-oxide-ec` (or `msi-ec-daemon --console`).
* **The extension does not appear**: check that `Get-AppxPackage MsiOxideEc.CmdPal` returns
  the package, then run **Reload** in Command Palette.
* **`Add-AppxPackage` fails with 0x80073CFF / "developer license"**: turn on Developer Mode.

### Design notes

* **Pipe access (SDDL).** The daemon's DACL grants interactive and authenticated users only
  `0x0012008B` (`FILE_GENERIC_READ | FILE_WRITE_DATA`). The extension does **not** use
  `NamedPipeClientStream(PipeDirection.InOut)`: that requests `GENERIC_WRITE`, which includes
  `FILE_APPEND_DATA`, the same bit as `FILE_CREATE_PIPE_INSTANCE`. The DACL refuses that bit, so
  the open would fail. Like the Rust CLI, the extension calls `CreateFileW` with
  `GENERIC_READ | FILE_WRITE_DATA` (`0x80000002`) and
  `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION` (a process squatting the pipe name can
  identify the client but never impersonate it). On `ERROR_PIPE_BUSY` it retries via
  `WaitNamedPipeW` for up to 2 s. It also sets `FILE_FLAG_OVERLAPPED` so a hung daemon can be
  cancelled by a timeout. That flag does not change the requested rights.
* **Framing.** One compact UTF-8 JSON request per connection, terminated by `\n`. One response
  line, capped at 64 KiB (`MAX_LINE_BYTES`). Unknown response types, unknown enum values and
  missing required fields are rejected, matching serde. Unknown extra fields are ignored, so
  newer daemons that add optional fields keep working.
* **SDK and .NET version.** `Microsoft.CommandPalette.Extensions` 0.12.260812002 provides the
  WinRT contract (`Microsoft.CommandPalette.Extensions.winmd`). Its bundled `Toolkit.dll` is
  compiled for **.NET 10**, so this net9 extension excludes it. C#/WinRT generates the
  projection from the same winmd, and `Toolkit/Toolkit.cs` re-implements the few helpers used
  (`CommandProvider`, `ListPage`, `ListItem`, `InvokableCommand`, `CommandResult`,
  `ToastStatusMessage`, …) under the same names. If no Windows SDK is installed, C#/WinRT reads
  Windows metadata from `%WINDIR%\System32\WinMetadata`.
* **Status refresh.** `get_status` reads the EC live. So the top-level subtitle refreshes when
  Command Palette asks for the top-level commands, after every action, and otherwise every 15 s.
  The page refreshes when opened and when a background refresh sees a change.

### Tests

```powershell
dotnet test  extensions\powertoys-cmdpal\MsiOxideEc.CmdPal.sln
dotnet build extensions\powertoys-cmdpal\MsiOxideEc.CmdPal.sln -c Release -r win-x64
```

The tests cover the wire JSON of every request and response (using the same vectors as
`crates/msi-ec-protocol`), strict enum and duration parsing, pipe-name validation, the
access-mask constants, 64 KiB framing, subtitle formatting, short toasts (including settle-time
hints) versus detailed log receipts, and the command catalog (stable keys, sections, top-level
list, live subtitles, settle hints). They also run a real
Named Pipe round-trip through the restricted `CreateFileW` handle, with timeout and disconnect
cases.

---

## 2. PowerToys Keyboard Manager shortcuts (zero UAC)

Keyboard Manager can run a program on a shortcut. `msi-ec.exe` needs no elevation, so these
hotkeys work from any app without a UAC prompt.

### Set up one shortcut

1. Open **PowerToys Settings → Keyboard Manager**. Turn it on, then choose **Remap a shortcut**.
2. Click **Add shortcut remapping**.
3. **Select**: press the hotkey, for example `Ctrl + Alt + Shift + Q`.
4. **To send**: choose **Run Program**, then fill in:
   * **App**: `C:\Program Files\msi-oxide-ec\msi-ec.exe`
   * **Args**: `budget quiet`
   * **Start in**: `C:\Program Files\msi-oxide-ec`
   * **Elevation**: `Normal` (never Elevated: the pipe is designed for unelevated clients)
   * **If running**: `Start another`
   * **Visibility**: `Hidden` (no console window flashes)
5. Leave **Target app** empty so the shortcut is global. Click **OK**.

### Recommended hotkey table

`Ctrl + Alt + Shift` is rarely used by apps, so it makes a safe prefix.

| Hotkey | Args for `msi-ec.exe` | Effect |
|---|---|---|
| `Ctrl + Alt + Shift + A` | `mode auto` | Back to Auto-Mode (cancels overrides) |
| `Ctrl + Alt + Shift + Q` | `budget quiet` | Quiet noise budget |
| `Ctrl + Alt + Shift + B` | `budget balanced` | Balanced noise budget |
| `Ctrl + Alt + Shift + U` | `budget uncapped --for 30m` | Uncapped for 30 minutes |
| `Ctrl + Alt + Shift + I` | `budget uncapped --until-idle` | Uncapped until you go idle |
| `Ctrl + Alt + Shift + S` | `mode silent` | Silent shift mode |
| `Ctrl + Alt + Shift + P` | `mode high-perf --for 30m` | High Performance for 30 minutes |
| `Ctrl + Alt + Shift + C` | `boost toggle` | Toggle Cooler Boost |
| `Ctrl + Alt + Shift + 6` | `charge-limit 60` | Charge limit 60 % |
| `Ctrl + Alt + Shift + 7` | `charge-limit 78` | Charge limit 78 % |
| `Ctrl + Alt + Shift + 0` | `charge-limit 100` | Charge limit 100 % |
| `Ctrl + Alt + Shift + T` | `charge-limit top-up --revert 60` | Charge to 100 % once (or pass e.g. `top-up 75`), then back to 60 % |
| `Ctrl + Alt + Shift + K` | `kbd off` | Keyboard backlight off |
| `Ctrl + Alt + Shift + L` | `kbd high` | Keyboard backlight high |

`fn-swap toggle` is deliberately left out of the table. Toggling the Win/Fn swap with a
keyboard shortcut is easy to trigger by accident, and that changes which key you need to undo
it. Use the Command Palette item or `msi-ec fn-swap toggle` from a terminal instead.

### Feedback when the window is hidden

Hidden shortcuts give no visual feedback. To confirm what happened:

* open the Command Palette **Oxide EC** page. Its status line and the **Current** tags
  show the live EC state;
* or run `msi-ec status` (shows the last verification receipt) or `msi-ec verify`;
* `msi-ec` exit codes: `0` ok, `1` daemon error or unverified write, `2` usage error,
  `3` daemon unreachable.

### Keyboard Manager or Command Palette hotkeys?

| | Keyboard Manager → `msi-ec.exe` | Command Palette hotkey |
|---|---|---|
| Works without CmdPal running | ✓ | ✗ |
| Shows a verified read-back toast | ✗ (hidden) | ✓ |
| Any CLI argument (custom durations, `--revert`) | ✓ | Fixed set of commands |
| Startup cost per press | New process (tens of ms) | Already-running extension |

Many people use both: Keyboard Manager for one or two muscle-memory keys (Quiet, Cooler
Boost), and Command Palette for everything else.
