using MsiOxideEc.CmdPal.Protocol;

namespace MsiOxideEc.CmdPal;

// UI-free (no WinRT/Toolkit types) so the test project can compile it directly.

/// <summary>
/// A resolved daemon request plus the label used in the confirmation toast and an
/// optional settle/effect-time hint (e.g. <c>fan settles in ~5–15s</c>) appended to
/// it when the EC confirmed a change.
/// </summary>
public sealed record EcAction(string Label, Request Request, string? SettleHint = null);

/// <summary>Thrown by an action builder when it cannot build a request (e.g. feature missing).</summary>
public sealed class EcActionUnavailableException(string message) : Exception(message);

/// <summary>Live status source for action builders that need the current state (toggles).</summary>
public interface IEcStatusSource
{
    /// <summary><c>get_status</c> or throw.</summary>
    StatusSnapshot FetchStatus();
}

/// <summary>One action of the catalog, usable as a top-level command or a page item.</summary>
public sealed record EcActionDefinition(
    string Key,
    string Title,
    string Subtitle,
    string Section,
    string Glyph,
    Func<IEcStatusSource, EcAction> Build,
    Func<StatusSnapshot, bool>? IsCurrent = null,
    Func<StatusSnapshot, string?>? LiveSubtitle = null,
    string? SettleHint = null)
{
    /// <summary>Page subtitle for the current state: the live variant when available, else <see cref="Subtitle"/>.</summary>
    public string SubtitleFor(StatusSnapshot? status) =>
        status is not null && LiveSubtitle?.Invoke(status) is { } live ? live : Subtitle;

    /// <summary><see cref="Build"/> with this definition's <see cref="SettleHint"/> attached.</summary>
    public EcAction BuildAction(IEcStatusSource source) => Build(source) with { SettleHint = SettleHint };
}

/// <summary>The full set of actions, shared by the provider and the page.</summary>
public static class EcCatalog
{
    public const string IdPrefix = "MsiOxideEc.";

    public const string SectionFanNoise = "Fan & Noise";
    public const string SectionForceProfile = "Force a Profile";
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

    private const string AutoModeSubtitle = "Clears fan & profile overrides · charge limit, backlight & keys unchanged";
    private const string ManualOverrideSubtitle = "Manual override · bypasses auto";

    // Settle/effect-time hints shown after "EC confirmed" when a register changed.
    public const string SettleImmediate = "immediate";
    public const string SettleCoolerBoost = "fan ramps in ~5s";
    public const string SettleFanQuieter = "fan settles in ~5–15s";
    public const string SettleFanRamp = "fan ramps in ~10–20s";

    private static EcAction A(string label, Request r) => new(label, r);

    public static IReadOnlyList<EcActionDefinition> All { get; } =
    [
        // Fan & noise --------------------------------------------------------
        new("AutoMode", "Auto Fan & Power", AutoModeSubtitle, SectionFanNoise, GlyphAuto,
            _ => A("Auto Fan & Power", Request.SetAutoMode()),
            s => !StatusFormatter.IsOverrideActive(s),
            s => StatusFormatter.IsOverrideActive(s) ? "Override active · clears fan & profile overrides" : null,
            SettleFanQuieter),
        new("BudgetQuiet", "Quiet", "Noise budget · keeps fans low, cuts power first", SectionFanNoise, GlyphQuiet,
            _ => A("Quiet", Request.SetNoiseBudget(NoiseBudget.Quiet)),
            s => s.NoiseBudget == NoiseBudget.Quiet,
            SettleHint: SettleFanQuieter),
        new("BudgetBalanced", "Balanced", "Noise budget · balances fan speed and performance", SectionFanNoise, GlyphBalanced,
            _ => A("Balanced", Request.SetNoiseBudget(NoiseBudget.Balanced)),
            s => s.NoiseBudget == NoiseBudget.Balanced,
            SettleHint: SettleFanQuieter),
        new("BudgetUncapped30m", "Uncapped · 30 min", "Noise budget · full fans & boost for 30 min, then auto", SectionFanNoise, GlyphUncapped,
            _ => A("Uncapped · 30 min", Request.SetNoiseBudget(NoiseBudget.Uncapped, OverrideDuration.ForMinutes(30))),
            s => s.NoiseBudget == NoiseBudget.Uncapped,
            SettleHint: SettleFanRamp),
        new("BudgetUncappedUntilIdle", "Uncapped until idle", "Noise budget · lifts when you step away", SectionFanNoise, GlyphUncapped,
            _ => A("Uncapped until idle", Request.SetNoiseBudget(NoiseBudget.Uncapped, OverrideDuration.UntilIdle)),
            SettleHint: SettleFanRamp),
        new("CoolerBoostToggle", "Cooler Boost", "Max fans until turned off", SectionFanNoise, GlyphCool,
            svc =>
            {
                var on = !svc.FetchStatus().Telemetry.CoolerBoost;
                return A($"Cooler Boost {(on ? "on" : "off")}", Request.SetCoolerBoost(on));
            },
            s => s.Telemetry.CoolerBoost,
            s => (s.Telemetry.CoolerBoost ? "On now" : "Off now") + " · max fans until turned off",
            SettleCoolerBoost),

        // Force a profile ----------------------------------------------------
        new("ShiftSilent", "Force Silent profile", ManualOverrideSubtitle, SectionForceProfile, GlyphSilent,
            _ => A("Silent profile", Request.SetShiftMode(ShiftMode.Silent)),
            s => s.Telemetry.ShiftMode == ShiftMode.Silent,
            SettleHint: SettleFanQuieter),
        new("ShiftHighPerformance30m", "Force High Performance · 30 min", ManualOverrideSubtitle, SectionForceProfile, GlyphPerf,
            _ => A("High Performance · 30 min", Request.SetShiftMode(ShiftMode.HighPerformance, OverrideDuration.ForMinutes(30))),
            s => s.Telemetry.ShiftMode == ShiftMode.HighPerformance,
            SettleHint: SettleFanRamp),
        new("ShiftMaxBattery", "Force Max Battery profile", ManualOverrideSubtitle, SectionForceProfile, GlyphBatterySaver,
            _ => A("Max Battery profile", Request.SetShiftMode(ShiftMode.MaxBattery)),
            s => s.Telemetry.ShiftMode == ShiftMode.MaxBattery,
            SettleHint: SettleFanQuieter),

        // Battery ------------------------------------------------------------
        ChargeLimit(60, "Best for battery longevity when mostly plugged in"),
        ChargeLimit(78, "Balanced longevity and runtime"),
        ChargeLimit(100, "Full capacity (cancels any top-up)"),

        // No revert_pct: the daemon restores whatever limit was active before.
        new("TopUpOnce", "Charge to 100% Once", "For travel · reverts to your current charge limit", SectionBattery, GlyphCharging,
            _ => A("Charge to 100% once", Request.StartTopUp(null)),
            s => s.TopUpActive,
            SettleHint: SettleImmediate),
        new("CancelTopUp", "Cancel Top-Up", "Restore your previous charge limit now", SectionBattery, GlyphCancel,
            _ => A("Cancel Top-Up", Request.CancelTopUp()),
            SettleHint: SettleImmediate),

        // Keyboard -----------------------------------------------------------
        Backlight(0),
        Backlight(1),
        Backlight(2),
        Backlight(3),
        new("FnSwapToggle", "Swap Win/Fn Keys", "Toggle swapped Windows and Fn keys", SectionKeyboard, GlyphKeyboard,
            svc =>
            {
                var current = svc.FetchStatus().Telemetry.FnSwapped
                    ?? throw new EcActionUnavailableException("Win/Fn swap is not supported on this board");
                var next = !current;
                return A($"Win/Fn keys {(next ? "swapped" : "normal")}", Request.SetFnSwap(next));
            },
            s => s.Telemetry.FnSwapped == true,
            s => s.Telemetry.FnSwapped is bool f
                ? (f ? "Swapped now" : "Normal now") + " · toggle Windows and Fn keys"
                : null,
            SettleImmediate),

        // Maintenance --------------------------------------------------------
        new("VerifyState", "Check EC State", "Compare live EC registers against daemon state", SectionMaintenance, GlyphVerify,
            _ => A("Check EC State", Request.VerifyState())),
        new("ReloadConfig", "Reload Config", "Apply edits to config.toml without restarting the service", SectionMaintenance, GlyphReload,
            _ => A("Reload Config", Request.ReloadConfig()),
            SettleHint: SettleImmediate),
    ];

    /// <summary>
    /// Keys of the quick actions exposed directly as top-level "Oxide EC: …"
    /// commands (the "Oxide EC" page is the 7th top-level item).
    /// </summary>
    public static IReadOnlyList<string> TopLevelKeys { get; } =
    [
        "AutoMode",
        "BudgetQuiet",
        "BudgetBalanced",
        "BudgetUncapped30m",
        "CoolerBoostToggle",
        "TopUpOnce",
    ];

    public static EcActionDefinition Get(string key) => All.First(d => d.Key == key);

    public static string TopLevelId(string key) => IdPrefix + key;

    public static string PageItemId(string key) => IdPrefix + "Page." + key;

    public static string TopLevelTitle(EcActionDefinition d) => "Oxide EC: " + d.Title;

    private static EcActionDefinition ChargeLimit(byte pct, string subtitle) =>
        new($"ChargeLimit{pct}", $"Charge Limit {pct}%", subtitle, SectionBattery, GlyphBattery,
            _ => A($"Charge limit {pct}%", Request.SetChargeLimit(pct)),
            s => s.Telemetry.ChargeLimitPct == pct && !s.TopUpActive,
            SettleHint: SettleImmediate);

    private static EcActionDefinition Backlight(byte level) =>
        new($"Backlight{StatusFormatter.BacklightName(level)}", $"Keyboard Backlight {StatusFormatter.BacklightName(level)}",
            $"Set the keyboard backlight to level {level} of 3", SectionKeyboard, GlyphLight,
            _ => A($"Keyboard backlight {StatusFormatter.BacklightName(level)}", Request.SetKeyboardBacklight(level)),
            s => s.Telemetry.KeyboardBacklight == level,
            SettleHint: SettleImmediate);
}
