using MsiOxideEc.CmdPal.Protocol;

namespace MsiOxideEc.CmdPal.Tests;

public class StatusFormatterTests
{
    private static StatusSnapshot Sample() =>
        Assert.IsType<StatusResponse>(ProtocolJson.DecodeResponse(ProtocolJsonTests.SampleStatusJson)).Status;

    [Fact]
    public void Subtitle_labels_profile_noise_and_battery()
    {
        Assert.Equal(
            "CPU 61 °C · 3120 RPM · Profile Balanced · Noise Balanced · Battery 87% (limit 60%)",
            StatusFormatter.Subtitle(Sample()));
    }

    [Fact]
    public void Subtitle_omits_limit_when_board_has_none()
    {
        var s = Sample() with
        {
            NoiseBudget = NoiseBudget.Quiet,
            Telemetry = Sample().Telemetry with { ShiftMode = ShiftMode.HighPerformance, ChargeLimitPct = null, CpuTempC = 95, FanRpm = 5200, BatteryPct = 100 },
        };
        Assert.Equal("CPU 95 °C · 5200 RPM · Profile High Performance · Noise Quiet · Battery 100%", StatusFormatter.Subtitle(s));
    }

    [Fact]
    public void Subtitle_is_culture_invariant()
    {
        var prev = Thread.CurrentThread.CurrentCulture;
        try
        {
            Thread.CurrentThread.CurrentCulture = new System.Globalization.CultureInfo("de-DE");
            Assert.Contains("3120 RPM", StatusFormatter.Subtitle(Sample()));
            Assert.Contains("discharging 12.3 W", StatusFormatter.Details(Sample()));
        }
        finally
        {
            Thread.CurrentThread.CurrentCulture = prev;
        }
    }

    [Fact]
    public void Unreachable_daemon_subtitle()
    {
        Assert.Equal("Daemon not running", StatusFormatter.Subtitle(MsiEcClientException.NotRunning(ProtocolConstants.PipeName)));
        Assert.Equal("Daemon unreachable: pipe_busy", StatusFormatter.Subtitle(MsiEcClientException.Busy("p", TimeSpan.FromSeconds(2))));
        Assert.Equal("Daemon unreachable", StatusFormatter.Subtitle(new IOException("x")));
    }

    [Theory]
    [InlineData(ShiftMode.MaxBattery, "Max Battery")]
    [InlineData(ShiftMode.Silent, "Silent")]
    [InlineData(ShiftMode.Balanced, "Balanced")]
    [InlineData(ShiftMode.HighPerformance, "High Performance")]
    public void Shift_names(ShiftMode m, string name) => Assert.Equal(name, StatusFormatter.ShiftName(m));

    [Theory]
    [InlineData(0UL, "0s")]
    [InlineData(45UL, "45s")]
    [InlineData(900UL, "15m")]
    [InlineData(5_400UL, "1h30m")]
    [InlineData(7_205UL, "2h5s")]
    [InlineData(93_600UL, "1d2h")]
    public void Durations_match_cli_format(ulong secs, string text) => Assert.Equal(text, StatusFormatter.FormatDuration(secs));

    [Fact]
    public void Policy_line_shows_override_time_left()
    {
        Assert.Equal("Override active (2m left) · idle, quiet budget", StatusFormatter.PolicyLine(Sample()));
        Assert.Equal("Auto Fan & Power · idle, quiet budget", StatusFormatter.PolicyLine(Sample() with { ActiveOverrideRemainingSecs = null }));
        Assert.True(StatusFormatter.IsOverrideActive(Sample()));
        Assert.False(StatusFormatter.IsOverrideActive(Sample() with { ActiveOverrideRemainingSecs = null }));
    }

    [Fact]
    public void Details_cover_phase6_fields()
    {
        var d = StatusFormatter.Details(Sample());
        Assert.Contains("Firmware: 14C4EMS1.116", d);
        Assert.Contains("Charge limit: 60% · top-up active (reverts to 60%)", d);
        Assert.Contains("Keyboard backlight: Off · Win/Fn swap: normal", d);
        Assert.Contains("discharging 12.3 W", d);
    }

    [Fact]
    public void Verified_log_receipt_lists_registers()
    {
        var r = new VerificationReceipt
        {
            Verified = true,
            Operations = [new RegisterVerification { Reg = 0xD7, Before = 0xBC, Expected = 0xCE, Actual = 0xCE, Retries = 0 }],
        };
        Assert.Equal("✓ Charge limit 78%: verified by EC read-back (1 register) · 0xD7: 0xBC → 0xCE ✓", StatusFormatter.Receipt("Charge limit 78%", r));
    }

    [Fact]
    public void Empty_receipt_says_no_change_needed()
    {
        var r = new VerificationReceipt { Verified = true, Operations = [] };
        Assert.Equal("✓ Cancel Top-Up: no register change needed", StatusFormatter.Receipt("Cancel Top-Up", r));
    }

    [Fact]
    public void Unverified_log_receipt_is_flagged_with_actual_value_and_note()
    {
        var r = new VerificationReceipt
        {
            Verified = false,
            Operations =
            [
                new RegisterVerification { Reg = 0xD2, Before = 0xC0, Expected = 0xC1, Actual = 0xC1, Retries = 0 },
                new RegisterVerification { Reg = 0x98, Before = 0x02, Expected = 0x82, Actual = 0x02, Retries = 1 },
            ],
            Note = "1 register(s) differ from expected state",
        };
        var text = StatusFormatter.Receipt("Verify EC registers", r);
        Assert.StartsWith("⚠ Verify EC registers: NOT verified (1 of 2 registers differ)", text);
        Assert.Contains("0x98: 0x02 → 0x82 ✗ read 0x02 (1 retry)", text);
        Assert.EndsWith("1 register(s) differ from expected state", text);
    }

    private static RegisterVerification Op(byte reg, byte before, byte expected, byte actual, byte retries = 0) =>
        new() { Reg = reg, Before = before, Expected = expected, Actual = actual, Retries = retries };

    [Fact]
    public void Applied_toast_is_short_and_says_ec_confirmed()
    {
        var r = new VerificationReceipt
        {
            Verified = true,
            Operations = [Op(0xD7, 0xBC, 0xCE, 0xCE), Op(0xD2, 0xC1, 0xC1, 0xC1)],
            Note = "charge limit set to 78%",
        };
        var (toast, log, ok) = StatusFormatter.Describe("Charge limit 78%", new AppliedResponse(r));
        Assert.True(ok);
        Assert.Equal("✓ Charge limit 78% · EC confirmed", toast);

        // The log keeps every register op and the daemon note.
        Assert.Equal("✓ Charge limit 78%: verified by EC read-back (2 registers) · 0xD7: 0xBC → 0xCE ✓ · 0xD2: 0xC1 → 0xC1 ✓ · charge limit set to 78%", log);
    }

    [Theory]
    [InlineData("Charge Limit 78%", EcCatalog.SettleImmediate, "✓ Charge Limit 78% · EC confirmed (immediate)")]
    [InlineData("Cooler Boost on", EcCatalog.SettleCoolerBoost, "✓ Cooler Boost on · EC confirmed (fan ramps in ~5s)")]
    [InlineData("Quiet", EcCatalog.SettleFanQuieter, "✓ Quiet · EC confirmed (fan settles in ~5–15s)")]
    [InlineData("Uncapped · 30 min", EcCatalog.SettleFanRamp, "✓ Uncapped · 30 min · EC confirmed (fan ramps in ~10–20s)")]
    [InlineData("Quiet", null, "✓ Quiet · EC confirmed")]
    public void Applied_toast_appends_settle_hint_when_a_register_changed(string action, string? hint, string expected)
    {
        var r = new VerificationReceipt { Verified = true, Operations = [Op(0xD2, 0xC0, 0xC1, 0xC1)], Note = "wrote 1 register(s), audited 0 more" };
        var (toast, log, ok) = StatusFormatter.Describe(action, new AppliedResponse(r), hint);
        Assert.True(ok);
        Assert.Equal(expected, toast);
        // The detailed log is unchanged by the hint and keeps the hex registers.
        Assert.Equal(StatusFormatter.Receipt(action, r), log);
        Assert.Contains("0xD2: 0xC0 → 0xC1 ✓", log);
    }

    [Fact]
    public void Settle_hint_is_omitted_for_already_mismatch_safety_and_errors()
    {
        const string Hint = EcCatalog.SettleFanQuieter;
        var unchanged = new VerificationReceipt { Verified = true, Operations = [Op(0xD2, 0xC1, 0xC1, 0xC1)] };
        Assert.Equal("✓ Already Quiet · EC confirmed", StatusFormatter.Describe("Quiet", new AppliedResponse(unchanged), Hint).Toast);

        var mismatch = new VerificationReceipt { Verified = false, Operations = [Op(0x98, 0x02, 0x82, 0x02)] };
        Assert.Equal("⚠ Quiet not confirmed: 0x98 read 0x02, expected 0x82 · run Check EC State", StatusFormatter.Describe("Quiet", new AppliedResponse(mismatch), Hint).Toast);

        var safety = new VerificationReceipt { Verified = true, Operations = [Op(0xD2, 0xC0, 0xC1, 0xC1)], Note = "effective budget is Balanced" };
        Assert.Equal("✓ Quiet · effective budget is Balanced", StatusFormatter.Describe("Quiet", new AppliedResponse(safety), Hint).Toast);

        var error = StatusFormatter.Describe("Quiet", new ErrorResponse(new ProtocolError { Code = ErrorCodes.Backend, Message = "m" }), Hint);
        Assert.Equal("✗ Quiet failed (EC/WMI access failed): m", error.Toast);

        var verify = new VerificationReceipt { Verified = true, Operations = [Op(0xD2, 0xC1, 0xC1, 0xC1)] };
        Assert.Equal("✓ EC matches config (1 register)", StatusFormatter.Describe("Check EC State", new VerifiedResponse(verify), Hint).Toast);
    }

    [Fact]
    public void Applied_toast_says_already_when_nothing_changed()
    {
        var unchanged = new VerificationReceipt
        {
            Verified = true,
            Operations = [Op(0xD2, 0xC1, 0xC1, 0xC1, retries: 1)],
            Note = "wrote 1 register(s), audited 0 more",
        };
        Assert.Equal("✓ Already Quiet · EC confirmed", StatusFormatter.Describe("Quiet", new AppliedResponse(unchanged)).Toast);
        Assert.Contains("(1 retry)", StatusFormatter.Describe("Quiet", new AppliedResponse(unchanged)).Log);

        var empty = new VerificationReceipt { Verified = true, Operations = [], Note = "no top-up was active" };
        Assert.Equal("✓ Already Cancel Top-Up · EC confirmed", StatusFormatter.AppliedToast("Cancel Top-Up", empty));
        Assert.Equal("✓ Cancel Top-Up: no register change needed · no top-up was active", StatusFormatter.Receipt("Cancel Top-Up", empty));
    }

    [Theory]
    [InlineData("wrote 2 register(s), audited 23 more; requested Silent but safety policy holds Balanced (cpu hot)",
        "✓ Silent profile · requested Silent but safety policy holds Balanced (cpu hot)")]
    [InlineData("wrote 3 register(s), audited 22 more; effective budget is Balanced",
        "✓ Quiet · effective budget is Balanced")]
    [InlineData("wrote 1 register(s), audited 0 more; cooler boost held on by thermal safety (critical temp)",
        "✓ Quiet · cooler boost held on by thermal safety (critical temp)")]
    public void Applied_toast_passes_safety_note_through(string note, string expected)
    {
        var action = expected.Contains("Silent", StringComparison.Ordinal) ? "Silent profile" : "Quiet";
        var r = new VerificationReceipt { Verified = true, Operations = [Op(0xD2, 0xC0, 0xC1, 0xC1)], Note = note };
        Assert.Equal(expected, StatusFormatter.Describe(action, new AppliedResponse(r)).Toast);
    }

    [Theory]
    [InlineData(null)]
    [InlineData("wrote 5 register(s), audited 20 more")]
    [InlineData("charge limit set to 60%; top-up cancelled (would have reverted to 60%)")]
    [InlineData("keyboard backlight set to level 2")]
    [InlineData("Win/Fn keys swapped")]
    [InlineData("top-up started: charge limit 100%; auto-reverts to 60% when the battery reaches 98% or AC is unplugged")]
    public void Routine_notes_are_not_safety_notes(string? note) => Assert.Null(StatusFormatter.SafetyNote(note));

    [Fact]
    public void Unconfirmed_applied_toast_shows_first_mismatch()
    {
        var r = new VerificationReceipt
        {
            Verified = false,
            Operations = [Op(0xD2, 0xC0, 0xC1, 0xC1), Op(0x98, 0x02, 0x82, 0x02, retries: 1), Op(0xF4, 0x00, 0x0D, 0x00)],
            Note = "wrote 3 register(s), audited 0 more; 2 register(s) differ from expected state",
        };
        var (toast, log, ok) = StatusFormatter.Describe("Cooler Boost on", new AppliedResponse(r));
        Assert.False(ok);
        Assert.Equal("⚠ Cooler Boost on not confirmed: 0x98 read 0x02, expected 0x82 (+1 more) · run Check EC State", toast);
        Assert.StartsWith("⚠ Cooler Boost on: NOT verified (2 of 3 registers differ)", log);
        Assert.Contains("0x98: 0x02 → 0x82 ✗ read 0x02 (1 retry)", log);
        Assert.EndsWith("2 register(s) differ from expected state", log);

        var single = r with { Operations = [Op(0x98, 0x02, 0x82, 0x02)] };
        Assert.Equal("⚠ Quiet not confirmed: 0x98 read 0x02, expected 0x82 · run Check EC State", StatusFormatter.AppliedToast("Quiet", single));
    }

    [Fact]
    public void Check_ec_state_toast_pass_and_mismatch()
    {
        var pass = new VerificationReceipt { Verified = true, Operations = [Op(0xD2, 0xC1, 0xC1, 0xC1), Op(0xD7, 0xBC, 0xBC, 0xBC)] };
        var (toast, log, ok) = StatusFormatter.Describe("Check EC State", new VerifiedResponse(pass));
        Assert.True(ok);
        Assert.Equal("✓ EC matches config (2 registers)", toast);
        Assert.StartsWith("✓ Check EC State: verified by EC read-back (2 registers) · 0xD2", log);

        var fail = new VerificationReceipt
        {
            Verified = false,
            Operations = [Op(0xD2, 0xC1, 0xC1, 0xC1), Op(0x98, 0x82, 0x82, 0x02), Op(0xD7, 0xBC, 0xBC, 0x3C), Op(0xF4, 0x0D, 0x0D, 0x0D)],
            Note = "2 register(s) differ from expected state",
        };
        var mismatch = StatusFormatter.Describe("Check EC State", new VerifiedResponse(fail));
        Assert.False(mismatch.Success);
        Assert.Equal("⚠ EC mismatch (2 of 4): 0x98 read 0x02, expected 0x82 (+1 more)", mismatch.Toast);
        Assert.Contains("0xD7: 0xBC → 0xBC ✗ read 0x3C", mismatch.Log);
    }

    [Fact]
    public void Describe_maps_every_response_kind()
    {
        Assert.Equal(("✓ Ping: daemon v0.1.0", "✓ Ping: daemon v0.1.0", true), StatusFormatter.Describe("Ping", new PongResponse("0.1.0")));

        var reload = StatusFormatter.Describe("Reload Config", new ConfigReloadedResponse("reloaded C:\\ProgramData\\msi-oxide-ec\\config.toml"));
        Assert.True(reload.Success);
        Assert.Equal("✓ Config reloaded", reload.Toast);
        Assert.Equal("✓ Reload Config: reloaded C:\\ProgramData\\msi-oxide-ec\\config.toml", reload.Log);
        Assert.Equal("✓ Reload Config: configuration reloaded", StatusFormatter.Describe("Reload Config", new ConfigReloadedResponse(null)).Log);
        Assert.Equal("✓ Config reloaded (immediate)", StatusFormatter.Describe("Reload Config", new ConfigReloadedResponse(null), EcCatalog.SettleImmediate).Toast);

        var (toast, log, ok) = StatusFormatter.Describe("Charge limit 40%", new ErrorResponse(new ProtocolError { Code = ErrorCodes.InvalidArgument, Message = "40 is outside 50..=100" }));
        Assert.False(ok);
        Assert.Equal("✗ Charge limit 40% failed (value out of range for this board): 40 is outside 50..=100", toast);
        Assert.Equal(toast, log);

        var unknown = StatusFormatter.Describe("X", new ErrorResponse(new ProtocolError { Code = "brand_new_code", Message = "m" }));
        Assert.Equal("✗ X failed (brand_new_code): m", unknown.Toast);
    }

    [Fact]
    public void Client_errors_are_friendly()
    {
        var text = StatusFormatter.Error("Auto Fan & Power", MsiEcClientException.NotRunning(ProtocolConstants.PipeName));
        Assert.StartsWith("✗ Auto Fan & Power: The msi-oxide-ec daemon is not running", text);
    }
}
