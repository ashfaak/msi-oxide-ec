using Microsoft.CommandPalette.Extensions;
using MsiOxideEc.CmdPal.Protocol;
using MsiOxideEc.CmdPal.Toolkit;

namespace MsiOxideEc.CmdPal;

/// <summary>A resolved daemon request plus the label used in the confirmation toast.</summary>
public sealed record EcAction(string Label, Request Request);

/// <summary>Thrown by an action builder when it cannot build a request (e.g. feature missing).</summary>
public sealed class EcActionUnavailableException(string message) : Exception(message);

/// <summary>
/// Talks to the daemon for the UI: caches the last status, raises
/// <see cref="StatusChanged"/>, and turns responses into Command Palette toasts.
/// </summary>
public sealed class MsiEcService
{
    private readonly object _gate = new();

    public MsiEcService(MsiEcPipeClient? client = null, MsiEcPipeClient? statusClient = null)
    {
        Client = client ?? new MsiEcPipeClient();

        // Status refreshes run on the UI path: fail fast rather than freeze the list.
        StatusClient = statusClient ?? new MsiEcPipeClient(Client.PipeName, callTimeout: TimeSpan.FromSeconds(3));
    }

    public event EventHandler? StatusChanged;

    public MsiEcPipeClient Client { get; }

    public MsiEcPipeClient StatusClient { get; }

    public StatusSnapshot? LastStatus { get; private set; }

    public Exception? LastError { get; private set; }

    /// <summary>Top-level subtitle for the current cached state.</summary>
    public string Subtitle
    {
        get
        {
            lock (_gate)
            {
                return LastStatus is { } s ? StatusFormatter.Subtitle(s)
                    : LastError is { } e ? StatusFormatter.Subtitle(e)
                    : "Loading…";
            }
        }
    }

    /// <summary>Fetches <c>get_status</c>, updating the cache. Never throws.</summary>
    public StatusSnapshot? RefreshStatus()
    {
        StatusSnapshot? status = null;
        Exception? error = null;
        try
        {
            status = FetchStatus(StatusClient);
        }
        catch (Exception e)
        {
            error = e;
        }

        bool changed;
        lock (_gate)
        {
            // Compare rendered text: StatusSnapshot holds lists, so record equality is by reference.
            changed = (status is null ? null : StatusFormatter.Details(status))
                    != (LastStatus is null ? null : StatusFormatter.Details(LastStatus))
                || error?.Message != LastError?.Message;
            LastStatus = status;
            LastError = error;
        }

        if (changed)
        {
            StatusChanged?.Invoke(this, EventArgs.Empty);
        }

        return status;
    }

    /// <summary><c>get_status</c> or throw (daemon error → <see cref="InvalidOperationException"/>).</summary>
    public StatusSnapshot FetchStatus() => FetchStatus(Client);

    private static StatusSnapshot FetchStatus(MsiEcPipeClient client) => client.Call(Request.GetStatus()) switch
    {
        StatusResponse s => s.Status,
        ErrorResponse e => throw new InvalidOperationException(StatusFormatter.Error("Get status", e.Error)),
        var other => throw MsiEcClientException.BadResponse($"expected status, got {other.GetType().Name}"),
    };

    /// <summary>
    /// Builds and sends an action, then returns a toast with the verified
    /// read-back (or the error). <paramref name="keepOpen"/> keeps the palette
    /// on the current page; otherwise it is dismissed after the toast.
    /// </summary>
    public CommandResult Execute(string fallbackLabel, Func<MsiEcService, EcAction> build, bool keepOpen)
    {
        string text;
        bool ok;
        try
        {
            var action = build(this);
            var response = Client.Call(action.Request);
            (text, ok) = StatusFormatter.Describe(action.Label, response);
        }
        catch (EcActionUnavailableException e)
        {
            (text, ok) = ($"✗ {fallbackLabel}: {e.Message}", false);
        }
        catch (InvalidOperationException e)
        {
            (text, ok) = (e.Message, false);
        }
        catch (Exception e)
        {
            (text, ok) = (StatusFormatter.Error(fallbackLabel, e), false);
        }

        ExtensionHost.LogMessage(text, ok ? MessageState.Success : MessageState.Error);

        // Reflect the new state in the subtitle/page without blocking the toast.
        _ = Task.Run(RefreshStatus);

        return CommandResult.ShowToast(new ToastArgs
        {
            Message = text,
            Result = keepOpen ? CommandResult.KeepOpen() : CommandResult.Dismiss(),
        });
    }
}

/// <summary>One action of the catalog, usable as a top-level command or a page item.</summary>
public sealed record EcActionDefinition(
    string Key,
    string Title,
    string Subtitle,
    string Section,
    string Glyph,
    Func<MsiEcService, EcAction> Build,
    Func<StatusSnapshot, bool>? IsCurrent = null);

/// <summary>Invokes an <see cref="EcActionDefinition"/> against the daemon.</summary>
public sealed partial class EcCommand : InvokableCommand
{
    private readonly MsiEcService _service;
    private readonly EcActionDefinition _definition;
    private readonly bool _keepOpen;

    public EcCommand(MsiEcService service, EcActionDefinition definition, string id, string name, bool keepOpen)
    {
        _service = service;
        _definition = definition;
        _keepOpen = keepOpen;
        Id = id;
        Name = name;
        Icon = new IconInfo(definition.Glyph);
    }

    public override CommandResult Invoke() => _service.Execute(_definition.Title, _definition.Build, _keepOpen);
}

/// <summary>The full set of actions, shared by the provider and the page.</summary>
public static class EcCatalog
{
    public const string IdPrefix = "MsiOxideEc.";

    public const string SectionMode = "Mode & Budget";
    public const string SectionCooling = "Cooling";
    public const string SectionBattery = "Battery Charge Limit";
    public const string SectionKeyboard = "Keyboard";
    public const string SectionMaintenance = "Maintenance";

    // Segoe Fluent Icons glyphs.
    public const string GlyphApp = "";       // Processing (chip)
    public const string GlyphAuto = "";      // Shuffle / automatic
    public const string GlyphQuiet = "";     // Volume
    public const string GlyphBalanced = "";  // Equalizer
    public const string GlyphUncapped = "";  // Lightning bolt
    public const string GlyphSilent = "";    // Mute
    public const string GlyphPerf = "";      // Speed high
    public const string GlyphBatterySaver = ""; // Battery saver
    public const string GlyphCool = "";      // Frigid
    public const string GlyphBattery = "";   // Battery
    public const string GlyphCharging = "";  // Battery charging
    public const string GlyphCancel = "";    // Cancel
    public const string GlyphKeyboard = "";  // Keyboard
    public const string GlyphLight = "";     // Brightness
    public const string GlyphVerify = "";    // Check list
    public const string GlyphReload = "";    // Refresh
    public const string GlyphInfo = "";      // Diagnostic

    private static EcAction A(string label, Request r) => new(label, r);

    public static IReadOnlyList<EcActionDefinition> All { get; } =
    [
        // Mode & budget ------------------------------------------------------
        new("AutoMode", "Auto-Mode", "Cancel overrides; hand control back to the automatic policy", SectionMode, GlyphAuto,
            _ => A("Auto-Mode", Request.SetAutoMode()),
            s => s.AutoModeEnabled && s.ActiveOverrideRemainingSecs is null),
        new("BudgetQuiet", "Budget Quiet", "Noise budget: quiet (daemon default duration)", SectionMode, GlyphQuiet,
            _ => A("Budget Quiet", Request.SetNoiseBudget(NoiseBudget.Quiet)),
            s => s.NoiseBudget == NoiseBudget.Quiet),
        new("BudgetBalanced", "Budget Balanced", "Noise budget: balanced (daemon default duration)", SectionMode, GlyphBalanced,
            _ => A("Budget Balanced", Request.SetNoiseBudget(NoiseBudget.Balanced)),
            s => s.NoiseBudget == NoiseBudget.Balanced),
        new("BudgetUncapped30m", "Budget Uncapped (30m)", "Noise budget: uncapped for 30 minutes", SectionMode, GlyphUncapped,
            _ => A("Budget Uncapped (30m)", Request.SetNoiseBudget(NoiseBudget.Uncapped, OverrideDuration.ForMinutes(30))),
            s => s.NoiseBudget == NoiseBudget.Uncapped),
        new("BudgetUncappedUntilIdle", "Budget Uncapped until idle", "Noise budget: uncapped until you go idle or away", SectionMode, GlyphUncapped,
            _ => A("Budget Uncapped until idle", Request.SetNoiseBudget(NoiseBudget.Uncapped, OverrideDuration.UntilIdle))),
        new("ShiftSilent", "Silent", "Shift mode: silent (daemon default duration)", SectionMode, GlyphSilent,
            _ => A("Silent", Request.SetShiftMode(ShiftMode.Silent)),
            s => s.Telemetry.ShiftMode == ShiftMode.Silent),
        new("ShiftHighPerformance30m", "High Performance (30m)", "Shift mode: high performance for 30 minutes", SectionMode, GlyphPerf,
            _ => A("High Performance (30m)", Request.SetShiftMode(ShiftMode.HighPerformance, OverrideDuration.ForMinutes(30))),
            s => s.Telemetry.ShiftMode == ShiftMode.HighPerformance),
        new("ShiftMaxBattery", "Max Battery", "Shift mode: max battery (daemon default duration)", SectionMode, GlyphBatterySaver,
            _ => A("Max Battery", Request.SetShiftMode(ShiftMode.MaxBattery)),
            s => s.Telemetry.ShiftMode == ShiftMode.MaxBattery),

        // Cooling ------------------------------------------------------------
        new("CoolerBoostToggle", "Cooler Boost Toggle", "Flip Cooler Boost (full fan) on/off", SectionCooling, GlyphCool,
            svc =>
            {
                var on = !svc.FetchStatus().Telemetry.CoolerBoost;
                return A($"Cooler Boost {(on ? "ON" : "OFF")}", Request.SetCoolerBoost(on));
            },
            s => s.Telemetry.CoolerBoost),

        // Battery ------------------------------------------------------------
        ChargeLimit(60, "Best for battery longevity when mostly plugged in"),
        ChargeLimit(78, "Balanced longevity / runtime"),
        ChargeLimit(100, "Full capacity (cancels any top-up)"),
        new("TopUpOnce", "Top-Up Battery Once (100% -> 60%)", "Charge to 100% once, then restore a 60% limit", SectionBattery, GlyphCharging,
            _ => A("Top-Up once (→ 60%)", Request.StartTopUp(60)),
            s => s.TopUpActive),
        new("CancelTopUp", "Cancel Top-Up", "Stop a running top-up and restore its limit now", SectionBattery, GlyphCancel,
            _ => A("Cancel Top-Up", Request.CancelTopUp())),

        // Keyboard -----------------------------------------------------------
        Backlight(0),
        Backlight(1),
        Backlight(2),
        Backlight(3),
        new("FnSwapToggle", "Win/Fn Key Swap Toggle", "Swap the Win and Fn keys (read-modify-write of one bit)", SectionKeyboard, GlyphKeyboard,
            svc =>
            {
                var current = svc.FetchStatus().Telemetry.FnSwapped
                    ?? throw new EcActionUnavailableException("Win/Fn swap is not supported on this board");
                var next = !current;
                return A($"Win/Fn swap {(next ? "ON (swapped)" : "OFF (normal)")}", Request.SetFnSwap(next));
            },
            s => s.Telemetry.FnSwapped == true),

        // Maintenance --------------------------------------------------------
        new("VerifyState", "Verify All EC Registers", "Re-read the EC and compare it with the intended state (never writes)", SectionMaintenance, GlyphVerify,
            _ => A("Verify EC registers", Request.VerifyState())),
        new("ReloadConfig", "Reload Config", "Re-read %ProgramData%\\msi-oxide-ec\\config.toml and apply it atomically", SectionMaintenance, GlyphReload,
            _ => A("Reload config", Request.ReloadConfig())),
    ];

    /// <summary>Keys of the actions exposed directly as top-level "Oxide EC: …" commands.</summary>
    public static IReadOnlyList<string> TopLevelKeys { get; } =
    [
        "AutoMode",
        "BudgetQuiet",
        "BudgetBalanced",
        "BudgetUncapped30m",
        "CoolerBoostToggle",
        "ChargeLimit60",
        "ChargeLimit78",
        "ChargeLimit100",
        "TopUpOnce",
    ];

    public static EcActionDefinition Get(string key) => All.First(d => d.Key == key);

    public static string TopLevelId(string key) => IdPrefix + key;

    public static string PageItemId(string key) => IdPrefix + "Page." + key;

    public static string TopLevelTitle(EcActionDefinition d) => "Oxide EC: " + d.Title;

    private static EcActionDefinition ChargeLimit(byte pct, string subtitle) =>
        new($"ChargeLimit{pct}", $"Charge Limit {pct}%", subtitle, SectionBattery, GlyphBattery,
            _ => A($"Charge limit {pct}%", Request.SetChargeLimit(pct)),
            s => s.Telemetry.ChargeLimitPct == pct && !s.TopUpActive);

    private static EcActionDefinition Backlight(byte level) =>
        new($"Backlight{StatusFormatter.BacklightName(level)}", $"Keyboard Backlight {StatusFormatter.BacklightName(level)}",
            $"Set the keyboard backlight to level {level} of 3", SectionKeyboard, GlyphLight,
            _ => A($"Keyboard backlight {StatusFormatter.BacklightName(level)}", Request.SetKeyboardBacklight(level)),
            s => s.Telemetry.KeyboardBacklight == level);
}
