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
    /// <c>CPU 61 °C · 3120 RPM · Profile Balanced · Noise Quiet · Battery 87% (limit 60%)</c>.
    /// </summary>
    public static string Subtitle(StatusSnapshot s)
    {
        var t = s.Telemetry;
        var sb = new StringBuilder();
        sb.Append(Inv, $"CPU {t.CpuTempC} °C · {t.FanRpm} RPM · Profile {ShiftName(t.ShiftMode)} · Noise {BudgetName(s.NoiseBudget)} · Battery {t.BatteryPct}%");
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

    /// <summary>True when a manual fan/profile override is in effect (i.e. not fully automatic).</summary>
    public static bool IsOverrideActive(StatusSnapshot s) =>
        !s.AutoModeEnabled || s.ActiveOverrideRemainingSecs is not null;

    /// <summary>Policy line: <c>Auto Fan &amp; Power · idle, quiet budget</c> or <c>Override active (12m left) · …</c>.</summary>
    public static string PolicyLine(StatusSnapshot s)
    {
        string head;
        if (s.ActiveOverrideRemainingSecs is ulong secs)
        {
            head = $"Override active ({FormatDuration(secs)} left)";
        }
        else
        {
            head = s.AutoModeEnabled ? "Auto Fan & Power" : "Override active";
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
        sb.AppendLine(Inv, $"Profile: {ShiftName(t.ShiftMode)} · Noise budget: {BudgetName(s.NoiseBudget)}");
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

    /// <summary>
    /// Daemon note segments that explain a safety-policy decision overriding the
    /// request (e.g. <c>requested Silent but safety policy holds Balanced (…)</c>,
    /// <c>effective budget is Balanced</c>, <c>cooler boost held on by thermal safety (…)</c>).
    /// Routine notes ("wrote N register(s)…", "charge limit set to…") are ignored.
    /// </summary>
    public static string? SafetyNote(string? note)
    {
        if (string.IsNullOrWhiteSpace(note))
        {
            return null;
        }

        var safety = note.Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries)
            .Where(seg => seg.Contains("safety", StringComparison.OrdinalIgnoreCase)
                || seg.StartsWith("effective budget is", StringComparison.OrdinalIgnoreCase))
            .ToList();
        return safety.Count == 0 ? null : string.Join(" · ", safety);
    }

    /// <summary><c>0x98 read 0x02, expected 0x82 (+2 more)</c> for the first mismatched register.</summary>
    private static string MismatchSummary(IReadOnlyList<RegisterVerification> bad)
    {
        var first = bad[0];
        var s = string.Create(Inv, $"0x{first.Reg:X2} read 0x{first.Actual:X2}, expected 0x{first.Expected:X2}");
        if (bad.Count > 1)
        {
            s += string.Create(Inv, $" (+{bad.Count - 1} more)");
        }

        return s;
    }

    /// <summary><c> (fan settles in ~5–15s)</c>, or empty when there is no hint.</summary>
    private static string SettleSuffix(string? settleHint) =>
        string.IsNullOrWhiteSpace(settleHint) ? string.Empty : $" ({settleHint})";

    /// <summary>
    /// Short user-facing toast for an <c>applied</c> receipt. <paramref name="settleHint"/>
    /// (e.g. <c>fan settles in ~5–15s</c>) is appended only when a register actually changed.
    /// </summary>
    public static string AppliedToast(string action, VerificationReceipt r, string? settleHint = null)
    {
        if (!r.Verified)
        {
            var bad = r.Operations.Where(o => !o.IsOk).ToList();
            return bad.Count == 0
                ? $"⚠ {action} not confirmed · run Check EC State"
                : $"⚠ {action} not confirmed: {MismatchSummary(bad)} · run Check EC State";
        }

        if (SafetyNote(r.Note) is { } safety)
        {
            return $"✓ {action} · {safety}";
        }

        return r.Operations.All(o => o.Before == o.Expected)
            ? $"✓ Already {action} · EC confirmed"
            : $"✓ {action} · EC confirmed{SettleSuffix(settleHint)}";
    }

    /// <summary>Short user-facing toast for a <c>verify_state</c> receipt.</summary>
    public static string VerifyToast(VerificationReceipt r)
    {
        var n = r.Operations.Count;
        if (r.Verified)
        {
            return string.Create(Inv, $"✓ EC matches config ({n} register{(n == 1 ? string.Empty : "s")})");
        }

        var bad = r.Operations.Where(o => !o.IsOk).ToList();
        return bad.Count == 0
            ? string.Create(Inv, $"⚠ EC mismatch ({n} registers)")
            : string.Create(Inv, $"⚠ EC mismatch ({bad.Count} of {n}): {MismatchSummary(bad)}");
    }

    /// <summary>Detailed log text for an <c>applied</c>/<c>verified</c> receipt (every register op + daemon note).</summary>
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

    /// <summary>
    /// Summarises any response: a short <c>Toast</c> for the user, a detailed
    /// <c>Log</c> line (register ops, retries, daemon note) and the success flag.
    /// <paramref name="settleHint"/> is added to confirmed-change toasts only.
    /// </summary>
    public static (string Toast, string Log, bool Success) Describe(string action, Response response, string? settleHint = null)
    {
        switch (response)
        {
            case AppliedResponse a:
                return (AppliedToast(action, a.Receipt, settleHint), Receipt(action, a.Receipt), a.Receipt.Verified);
            case VerifiedResponse v:
                return (VerifyToast(v.Receipt), Receipt(action, v.Receipt), v.Receipt.Verified);
            case ConfigReloadedResponse c:
                return ($"✓ Config reloaded{SettleSuffix(settleHint)}", $"✓ {action}: {c.Note ?? "configuration reloaded"}", true);
            default:
                var (text, ok) = response switch
                {
                    PongResponse p => ($"✓ {action}: daemon v{p.Version}", true),
                    StatusResponse s => ($"✓ {Subtitle(s.Status)}", true),
                    HintAcceptedResponse => ($"✓ {action}: hint accepted", true),
                    ErrorResponse e => (Error(action, e.Error), false),
                    _ => ($"? {action}: unexpected response {response.GetType().Name}", false),
                };
                return (text, text, ok);
        }
    }
}
