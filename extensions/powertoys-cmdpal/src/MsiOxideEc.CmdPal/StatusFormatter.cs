using System.Globalization;
using System.Text;
using MsiOxideEc.CmdPal.Protocol;

namespace MsiOxideEc.CmdPal;

/// <summary>Human-readable text for status, receipts and errors. Pure functions (unit-tested).</summary>
public static class StatusFormatter
{
    public const string NotRunningSubtitle = "Daemon not running";

    private static readonly CultureInfo Inv = CultureInfo.InvariantCulture;

    public static string ShiftName(ShiftMode m) => m switch
    {
        ShiftMode.MaxBattery => "Max Battery",
        ShiftMode.Silent => "Silent",
        ShiftMode.Balanced => "Balanced",
        ShiftMode.HighPerformance => "High Performance",
        _ => m.ToString(),
    };

    public static string BudgetName(NoiseBudget b) => b switch
    {
        NoiseBudget.Quiet => "Quiet",
        NoiseBudget.Balanced => "Balanced",
        NoiseBudget.Uncapped => "Uncapped",
        _ => b.ToString(),
    };

    public static string BacklightName(byte level) => level switch
    {
        0 => "Off",
        1 => "Low",
        2 => "Medium",
        3 => "High",
        _ => string.Create(Inv, $"Level {level}"),
    };

    /// <summary>
    /// One-line live summary used as the top-level subtitle:
    /// <c>CPU 61 °C · 3120 RPM · Balanced · Quiet budget · Charge 87%</c>.
    /// </summary>
    public static string Subtitle(StatusSnapshot s)
    {
        var t = s.Telemetry;
        var sb = new StringBuilder();
        sb.Append(Inv, $"CPU {t.CpuTempC} °C · {t.FanRpm} RPM · {ShiftName(t.ShiftMode)} · {BudgetName(s.NoiseBudget)} budget · Charge {t.BatteryPct}%");
        if (t.ChargeLimitPct is byte limit)
        {
            sb.Append(Inv, $" (limit {limit}%)");
        }

        return sb.ToString();
    }

    /// <summary>Subtitle for a failed status fetch.</summary>
    public static string Subtitle(Exception error) => error switch
    {
        MsiEcClientException { Kind: ClientErrorKind.NotRunning } => NotRunningSubtitle,
        MsiEcClientException { Kind: ClientErrorKind.InvalidPipeName } => NotRunningSubtitle,
        MsiEcClientException e => $"Daemon unreachable: {e.Code}",
        _ => "Daemon unreachable",
    };

    /// <summary>Policy line: <c>Auto-Mode · idle, quiet budget</c> or <c>Manual override (12m left) · …</c>.</summary>
    public static string PolicyLine(StatusSnapshot s)
    {
        string head;
        if (s.ActiveOverrideRemainingSecs is ulong secs)
        {
            head = $"Manual override ({FormatDuration(secs)} left)";
        }
        else
        {
            head = s.AutoModeEnabled ? "Auto-Mode" : "Manual override";
        }

        return string.IsNullOrWhiteSpace(s.Reason) ? head : $"{head} · {s.Reason}";
    }

    /// <summary>Multi-line details for the status list item.</summary>
    public static string Details(StatusSnapshot s)
    {
        var t = s.Telemetry;
        var sb = new StringBuilder();
        sb.AppendLine(Inv, $"Firmware: {t.Firmware}");
        sb.AppendLine(Inv, $"CPU: {t.CpuTempC} °C, {t.CpuUtilPct:0.#}% load");
        sb.AppendLine(Inv, $"Fan: {t.FanRpm} RPM ({t.FanPct}%), mode {t.FanMode.ToString().ToLowerInvariant()}, Cooler Boost {(t.CoolerBoost ? "ON" : "off")}");
        sb.AppendLine(Inv, $"Shift mode: {ShiftName(t.ShiftMode)} · Noise budget: {BudgetName(s.NoiseBudget)}");
        sb.AppendLine(Inv, $"Policy: {PolicyLine(s)}");
        sb.AppendLine(Inv, $"Battery: {t.BatteryPct}% {(t.AcOnline ? "on AC" : "on battery")}, {FormatRate(t.ChargeRateMw)}");
        sb.AppendLine(Inv, $"Charge limit: {(t.ChargeLimitPct is byte l ? $"{l}%" : "n/a")}{(s.TopUpActive ? $" · top-up active (reverts to {(s.TopUpRevertPct is byte r ? $"{r}%" : "previous limit")})" : string.Empty)}");
        sb.AppendLine(Inv, $"Keyboard backlight: {(t.KeyboardBacklight is byte k ? BacklightName(k) : "n/a")} · Win/Fn swap: {(t.FnSwapped is bool f ? (f ? "swapped" : "normal") : "n/a")}");
        return sb.ToString().TrimEnd();
    }

    public static string FormatRate(int mw)
    {
        if (mw == 0)
        {
            return "idle";
        }

        var w = Math.Abs(mw) / 1000.0;
        return string.Create(Inv, $"{(mw > 0 ? "charging" : "discharging")} {w:0.0} W");
    }

    /// <summary>Same shape as the CLI: <c>45s</c>, <c>15m</c>, <c>1h30m</c>, <c>1d2h</c>.</summary>
    public static string FormatDuration(ulong secs)
    {
        if (secs == 0)
        {
            return "0s";
        }

        var sb = new StringBuilder();
        var d = secs / 86_400;
        var h = secs % 86_400 / 3_600;
        var m = secs % 3_600 / 60;
        var s = secs % 60;
        if (d > 0)
        {
            sb.Append(Inv, $"{d}d");
        }

        if (h > 0)
        {
            sb.Append(Inv, $"{h}h");
        }

        if (m > 0)
        {
            sb.Append(Inv, $"{m}m");
        }

        if (s > 0)
        {
            sb.Append(Inv, $"{s}s");
        }

        return sb.ToString();
    }

    /// <summary><c>0xD2: 0xC0 → 0xC1 ✓</c> (or <c>✗ read 0xC0</c> on mismatch).</summary>
    public static string FormatOperation(RegisterVerification op)
    {
        var s = string.Create(Inv, $"0x{op.Reg:X2}: 0x{op.Before:X2} → 0x{op.Expected:X2} ");
        s += op.IsOk ? "✓" : string.Create(Inv, $"✗ read 0x{op.Actual:X2}");
        if (op.Retries > 0)
        {
            s += string.Create(Inv, $" ({op.Retries} retry)");
        }

        return s;
    }

    /// <summary>Toast text for an <c>applied</c>/<c>verified</c> receipt.</summary>
    public static string Receipt(string action, VerificationReceipt r)
    {
        var n = r.Operations.Count;
        string head;
        if (r.Verified)
        {
            head = n == 0
                ? $"✓ {action}: no register change needed"
                : string.Create(Inv, $"✓ {action}: verified by EC read-back ({n} register{(n == 1 ? string.Empty : "s")})");
        }
        else
        {
            var bad = r.Operations.Count(o => !o.IsOk);
            head = string.Create(Inv, $"⚠ {action}: NOT verified ({bad} of {n} register{(n == 1 ? string.Empty : "s")} differ)");
        }

        var parts = new List<string> { head };
        const int MaxOps = 4;
        parts.AddRange(r.Operations.Take(MaxOps).Select(FormatOperation));
        if (n > MaxOps)
        {
            parts.Add(string.Create(Inv, $"+{n - MaxOps} more"));
        }

        if (!string.IsNullOrWhiteSpace(r.Note))
        {
            parts.Add(r.Note!);
        }

        return string.Join(" · ", parts);
    }

    /// <summary>Friendly text for a daemon <c>error</c> response.</summary>
    public static string Error(string action, ProtocolError e)
    {
        var hint = e.Code switch
        {
            ErrorCodes.Unsupported => "not supported on this board",
            ErrorCodes.InvalidArgument => "value out of range for this board",
            ErrorCodes.PreconditionFailed => "cannot run right now",
            ErrorCodes.VerificationFailed => "EC read-back did not match",
            ErrorCodes.InvalidConfig => "config.toml rejected; running config unchanged",
            ErrorCodes.UnsupportedFirmware => "EC firmware does not match the board profile",
            ErrorCodes.Backend => "EC/WMI access failed",
            _ => e.Code,
        };
        return $"✗ {action} failed ({hint}): {e.Message}";
    }

    /// <summary>Friendly text for any exception from the client.</summary>
    public static string Error(string action, Exception e) => e switch
    {
        MsiEcClientException { Kind: ClientErrorKind.NotRunning } c => $"✗ {action}: {c.Message}",
        MsiEcClientException c => $"✗ {action} failed: {c.Message}",
        _ => $"✗ {action} failed: {e.Message}",
    };

    /// <summary>Summarises any response for a toast; returns (text, success).</summary>
    public static (string Text, bool Success) Describe(string action, Response response) => response switch
    {
        AppliedResponse a => (Receipt(action, a.Receipt), a.Receipt.Verified),
        VerifiedResponse v => (Receipt(action, v.Receipt), v.Receipt.Verified),
        ConfigReloadedResponse c => ($"✓ {action}: {c.Note ?? "configuration reloaded"}", true),
        PongResponse p => ($"✓ {action}: daemon v{p.Version}", true),
        StatusResponse s => ($"✓ {Subtitle(s.Status)}", true),
        HintAcceptedResponse => ($"✓ {action}: hint accepted", true),
        ErrorResponse e => (Error(action, e.Error), false),
        _ => ($"? {action}: unexpected response {response.GetType().Name}", false),
    };
}
