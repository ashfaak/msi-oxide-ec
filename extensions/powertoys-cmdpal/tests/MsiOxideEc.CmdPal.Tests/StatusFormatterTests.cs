using MsiOxideEc.CmdPal.Protocol;

namespace MsiOxideEc.CmdPal.Tests;

public class StatusFormatterTests
{
    private static StatusSnapshot Sample() =>
        Assert.IsType<StatusResponse>(ProtocolJson.DecodeResponse(ProtocolJsonTests.SampleStatusJson)).Status;

    [Fact]
    public void Subtitle_shows_cpu_rpm_shift_budget_and_charge()
    {
        Assert.Equal(
            "CPU 61 °C · 3120 RPM · Balanced · Balanced budget · Charge 87% (limit 60%)",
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
        Assert.Equal("CPU 95 °C · 5200 RPM · High Performance · Quiet budget · Charge 100%", StatusFormatter.Subtitle(s));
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
        Assert.Equal("Manual override (2m left) · idle, quiet budget", StatusFormatter.PolicyLine(Sample()));
        Assert.Equal("Auto-Mode · idle, quiet budget", StatusFormatter.PolicyLine(Sample() with { ActiveOverrideRemainingSecs = null }));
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
    public void Verified_receipt_lists_registers()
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
    public void Unverified_receipt_is_flagged_with_actual_value_and_note()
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

    [Fact]
    public void Describe_maps_every_response_kind()
    {
        Assert.Equal((("✓ Ping: daemon v0.1.0"), true), StatusFormatter.Describe("Ping", new PongResponse("0.1.0")));
        Assert.True(StatusFormatter.Describe("Reload config", new ConfigReloadedResponse("reloaded x")).Success);
        Assert.Equal("✓ Reload config: configuration reloaded", StatusFormatter.Describe("Reload config", new ConfigReloadedResponse(null)).Text);

        var (text, ok) = StatusFormatter.Describe("Charge limit 40%", new ErrorResponse(new ProtocolError { Code = ErrorCodes.InvalidArgument, Message = "40 is outside 50..=100" }));
        Assert.False(ok);
        Assert.Equal("✗ Charge limit 40% failed (value out of range for this board): 40 is outside 50..=100", text);

        var unknown = StatusFormatter.Describe("X", new ErrorResponse(new ProtocolError { Code = "brand_new_code", Message = "m" }));
        Assert.Equal("✗ X failed (brand_new_code): m", unknown.Text);
    }

    [Fact]
    public void Client_errors_are_friendly()
    {
        var text = StatusFormatter.Error("Auto-Mode", MsiEcClientException.NotRunning(ProtocolConstants.PipeName));
        Assert.StartsWith("✗ Auto-Mode: The msi-oxide-ec daemon is not running", text);
    }
}
