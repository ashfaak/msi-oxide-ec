using MsiOxideEc.CmdPal.Protocol;

namespace MsiOxideEc.CmdPal.Tests;

public class EcCatalogTests
{
    private static StatusSnapshot Sample() =>
        Assert.IsType<StatusResponse>(ProtocolJson.DecodeResponse(ProtocolJsonTests.SampleStatusJson)).Status;

    [Fact]
    public void Top_level_has_exactly_the_six_quick_commands()
    {
        Assert.Equal(
            ["AutoMode", "BudgetQuiet", "BudgetBalanced", "BudgetUncapped30m", "CoolerBoostToggle", "TopUpOnce"],
            EcCatalog.TopLevelKeys);
        Assert.DoesNotContain("ChargeLimit60", EcCatalog.TopLevelKeys);
        Assert.DoesNotContain("ChargeLimit78", EcCatalog.TopLevelKeys);
        Assert.DoesNotContain("ChargeLimit100", EcCatalog.TopLevelKeys);
        Assert.All(EcCatalog.TopLevelKeys, k => Assert.Contains(EcCatalog.All, d => d.Key == k));
    }

    [Fact]
    public void Command_keys_are_stable_for_hotkey_bindings()
    {
        string[] expected =
        [
            "AutoMode", "BudgetQuiet", "BudgetBalanced", "BudgetUncapped30m", "BudgetUncappedUntilIdle",
            "CoolerBoostToggle", "ShiftSilent", "ShiftHighPerformance30m", "ShiftMaxBattery",
            "ChargeLimit60", "ChargeLimit78", "ChargeLimit100", "TopUpOnce", "CancelTopUp",
            "BacklightOff", "BacklightLow", "BacklightMedium", "BacklightHigh",
            "FnSwapToggle", "VerifyState", "ReloadConfig",
        ];
        Assert.Equal(expected.Order(), EcCatalog.All.Select(d => d.Key).Order());
        Assert.Equal("MsiOxideEc.BudgetQuiet", EcCatalog.TopLevelId("BudgetQuiet"));
        Assert.Equal("Oxide EC: Quiet", EcCatalog.TopLevelTitle(EcCatalog.Get("BudgetQuiet")));
    }

    [Theory]
    [InlineData("AutoMode", EcCatalog.SectionFanNoise)]
    [InlineData("BudgetUncappedUntilIdle", EcCatalog.SectionFanNoise)]
    [InlineData("CoolerBoostToggle", EcCatalog.SectionFanNoise)]
    [InlineData("ShiftSilent", EcCatalog.SectionForceProfile)]
    [InlineData("ShiftHighPerformance30m", EcCatalog.SectionForceProfile)]
    [InlineData("ShiftMaxBattery", EcCatalog.SectionForceProfile)]
    [InlineData("ChargeLimit78", EcCatalog.SectionBattery)]
    [InlineData("FnSwapToggle", EcCatalog.SectionKeyboard)]
    [InlineData("VerifyState", EcCatalog.SectionMaintenance)]
    public void Actions_are_in_the_expected_section(string key, string section) =>
        Assert.Equal(section, EcCatalog.Get(key).Section);

    [Fact]
    public void Top_up_once_lets_the_daemon_pick_the_revert_limit()
    {
        var action = EcCatalog.Get("TopUpOnce").Build(null!);
        var req = Assert.IsType<StartTopUpRequest>(action.Request);
        Assert.Null(req.RevertPct);
        Assert.Equal("""{"type":"start_top_up"}""", ProtocolJson.Serialize(req));
        Assert.Equal("Charge to 100% Once", EcCatalog.Get("TopUpOnce").Title);
    }

    [Fact]
    public void Charge_limit_78_is_kept()
    {
        var req = Assert.IsType<SetChargeLimitRequest>(EcCatalog.Get("ChargeLimit78").Build(null!).Request);
        Assert.Equal(78, req.Percent);
    }

    [Fact]
    public void Live_subtitles_reflect_current_state()
    {
        var s = Sample();
        var boost = EcCatalog.Get("CoolerBoostToggle");
        Assert.Equal("Off now · max fans until turned off", boost.SubtitleFor(s with { Telemetry = s.Telemetry with { CoolerBoost = false } }));
        Assert.Equal("On now · max fans until turned off", boost.SubtitleFor(s with { Telemetry = s.Telemetry with { CoolerBoost = true } }));
        Assert.Equal("Max fans until turned off", boost.SubtitleFor(null));

        var fn = EcCatalog.Get("FnSwapToggle");
        Assert.Equal("Swapped now · toggle Windows and Fn keys", fn.SubtitleFor(s with { Telemetry = s.Telemetry with { FnSwapped = true } }));
        Assert.Equal("Normal now · toggle Windows and Fn keys", fn.SubtitleFor(s with { Telemetry = s.Telemetry with { FnSwapped = false } }));
        Assert.Equal("Toggle swapped Windows and Fn keys", fn.SubtitleFor(s with { Telemetry = s.Telemetry with { FnSwapped = null } }));

        var auto = EcCatalog.Get("AutoMode");
        Assert.Equal("Override active · clears fan & profile overrides", auto.SubtitleFor(s));
        Assert.Equal("Clears fan & profile overrides · charge limit, backlight & keys unchanged", auto.SubtitleFor(s with { ActiveOverrideRemainingSecs = null }));
    }
}
