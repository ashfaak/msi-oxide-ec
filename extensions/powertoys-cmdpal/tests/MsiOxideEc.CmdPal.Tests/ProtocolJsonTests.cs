using System.Text.Json;
using System.Text.Json.Nodes;
using MsiOxideEc.CmdPal.Protocol;

namespace MsiOxideEc.CmdPal.Tests;

/// <summary>Wire-format tests mirroring crates/msi-ec-protocol/src/lib.rs.</summary>
public class ProtocolJsonTests
{
    internal const string SampleReceiptJson =
        """{"verified":true,"operations":[{"reg":210,"before":192,"expected":193,"actual":193,"retries":0},{"reg":152,"before":2,"expected":130,"actual":130,"retries":1}],"note":"line1\nline2 \"quoted\""}""";

    internal const string SampleTelemetryJson =
        """{"firmware":"14C4EMS1.116","cpu_temp_c":61,"fan_pct":42,"fan_rpm":3120,"shift_mode":"balanced","fan_mode":"auto","cooler_boost":false,"ac_online":true,"battery_pct":87,"charge_rate_mw":-12345,"cpu_util_pct":17.25,"charge_limit_pct":60,"keyboard_backlight":0,"fn_swapped":false}""";

    internal static readonly string SampleStatusJson =
        $$"""{"type":"status","telemetry":{{SampleTelemetryJson}},"auto_mode_enabled":true,"noise_budget":"balanced","presence":"idle_present","blend_t":0.375,"active_override_remaining_secs":120,"reason":"idle, quiet budget","last_receipt":{{SampleReceiptJson}},"top_up_active":true,"top_up_revert_pct":60}""";

    // ------------------------------------------------------------------
    // Requests
    // ------------------------------------------------------------------

    public static TheoryData<Request, string> RequestWireCases() => new()
    {
        { Request.Ping(), """{"type":"ping"}""" },
        { Request.GetStatus(), """{"type":"get_status"}""" },
        { Request.SetAutoMode(), """{"type":"set_auto_mode"}""" },
        { Request.SetShiftMode(ShiftMode.Silent), """{"type":"set_shift_mode","mode":"silent"}""" },
        { Request.SetShiftMode(ShiftMode.Silent, OverrideDuration.UntilIdle), """{"type":"set_shift_mode","mode":"silent","duration":"until_idle"}""" },
        { Request.SetShiftMode(ShiftMode.HighPerformance, OverrideDuration.ForSecs(600)), """{"type":"set_shift_mode","mode":"high_performance","duration":{"for_secs":600}}""" },
        { Request.SetShiftMode(ShiftMode.MaxBattery, OverrideDuration.Indefinite), """{"type":"set_shift_mode","mode":"max_battery","duration":"indefinite"}""" },
        { Request.SetShiftMode(ShiftMode.Balanced), """{"type":"set_shift_mode","mode":"balanced"}""" },
        { Request.SetNoiseBudget(NoiseBudget.Quiet), """{"type":"set_noise_budget","budget":"quiet"}""" },
        { Request.SetNoiseBudget(NoiseBudget.Quiet, OverrideDuration.ForSecs(60)), """{"type":"set_noise_budget","budget":"quiet","duration":{"for_secs":60}}""" },
        { Request.SetNoiseBudget(NoiseBudget.Uncapped, OverrideDuration.ForMinutes(30)), """{"type":"set_noise_budget","budget":"uncapped","duration":{"for_secs":1800}}""" },
        { Request.SetNoiseBudget(NoiseBudget.Balanced, OverrideDuration.UntilIdle), """{"type":"set_noise_budget","budget":"balanced","duration":"until_idle"}""" },
        { Request.SetCoolerBoost(true, OverrideDuration.ForSecs(120)), """{"type":"set_cooler_boost","enabled":true,"duration":{"for_secs":120}}""" },
        { Request.SetCoolerBoost(true, OverrideDuration.UntilIdle), """{"type":"set_cooler_boost","enabled":true,"duration":"until_idle"}""" },
        { Request.SetCoolerBoost(false), """{"type":"set_cooler_boost","enabled":false}""" },
        { Request.VerifyState(), """{"type":"verify_state"}""" },
        { Request.ReloadConfig(), """{"type":"reload_config"}""" },
        { Request.SetChargeLimit(80), """{"type":"set_charge_limit","percent":80}""" },
        { Request.StartTopUp(60), """{"type":"start_top_up","revert_pct":60}""" },
        { Request.StartTopUp(), """{"type":"start_top_up"}""" },
        { Request.CancelTopUp(), """{"type":"cancel_top_up"}""" },
        { Request.SetKeyboardBacklight(2), """{"type":"set_keyboard_backlight","level":2}""" },
        { Request.SetFnSwap(true), """{"type":"set_fn_swap","swapped":true}""" },
        { new PushContextHintRequest { Source = "session-agent", BudgetOverride = NoiseBudget.Quiet, TtlSecs = 900 }, """{"type":"push_context_hint","source":"session-agent","budget_override":"quiet","ttl_secs":900}""" },
        { new PushContextHintRequest { Source = "agent", TtlSecs = 5 }, """{"type":"push_context_hint","source":"agent","budget_override":null,"ttl_secs":5}""" },
    };

    [Theory]
    [MemberData(nameof(RequestWireCases))]
    public void Request_serialises_to_exact_wire_json(Request request, string expected)
    {
        Assert.Equal(expected, ProtocolJson.Serialize(request));
    }

    [Theory]
    [MemberData(nameof(RequestWireCases))]
    public void Request_roundtrips(Request request, string wire)
    {
        Assert.Equal(request, ProtocolJson.DecodeRequest(wire));
        Assert.Equal(request, ProtocolJson.DecodeRequest(ProtocolJson.EncodeLine(request)));
    }

    [Theory]
    [MemberData(nameof(RequestWireCases))]
    public void EncodeLine_is_exactly_one_frame(Request request, string wire)
    {
        var line = ProtocolJson.EncodeLine(request);
        Assert.Equal(wire + "\n", line);
        Assert.Single(line, c => c == '\n');
    }

    [Fact]
    public void Every_request_type_is_covered()
    {
        var covered = RequestWireCases().Select(row => (string)row[1]).Select(j => JsonNode.Parse(j)!["type"]!.GetValue<string>()).ToHashSet();
        string[] expected =
        [
            "ping", "get_status", "set_auto_mode", "set_shift_mode", "set_noise_budget", "set_cooler_boost",
            "verify_state", "push_context_hint", "reload_config", "set_charge_limit", "start_top_up",
            "cancel_top_up", "set_keyboard_backlight", "set_fn_swap",
        ];
        Assert.Equal(expected.Order(), covered.Order());
    }

    [Fact]
    public void Request_type_tag_may_appear_anywhere_when_decoding()
    {
        var r = ProtocolJson.DecodeRequest("""{"percent":55,"type":"set_charge_limit"}""");
        Assert.Equal(Request.SetChargeLimit(55), r);
    }

    [Fact]
    public void Newlines_in_strings_are_escaped_so_a_frame_is_one_line()
    {
        var line = ProtocolJson.EncodeLine(new PushContextHintRequest { Source = "a\nb\r\nc", TtlSecs = 1 });
        Assert.Single(line, c => c == '\n');
        Assert.EndsWith("\n", line);
    }

    // ------------------------------------------------------------------
    // Enumerations / OverrideDuration
    // ------------------------------------------------------------------

    [Theory]
    [InlineData(ShiftMode.MaxBattery, "max_battery")]
    [InlineData(ShiftMode.Silent, "silent")]
    [InlineData(ShiftMode.Balanced, "balanced")]
    [InlineData(ShiftMode.HighPerformance, "high_performance")]
    public void ShiftMode_uses_snake_case(ShiftMode mode, string wire) => AssertEnum(mode, wire);

    [Theory]
    [InlineData(FanMode.Auto, "auto")]
    [InlineData(FanMode.Silent, "silent")]
    [InlineData(FanMode.Basic, "basic")]
    [InlineData(FanMode.Advanced, "advanced")]
    public void FanMode_uses_snake_case(FanMode mode, string wire) => AssertEnum(mode, wire);

    [Theory]
    [InlineData(NoiseBudget.Quiet, "quiet")]
    [InlineData(NoiseBudget.Balanced, "balanced")]
    [InlineData(NoiseBudget.Uncapped, "uncapped")]
    public void NoiseBudget_uses_snake_case(NoiseBudget b, string wire) => AssertEnum(b, wire);

    [Theory]
    [InlineData(PresenceState.Active, "active")]
    [InlineData(PresenceState.IdlePresent, "idle_present")]
    [InlineData(PresenceState.Away, "away")]
    [InlineData(PresenceState.Locked, "locked")]
    [InlineData(PresenceState.BagGuard, "bag_guard")]
    public void PresenceState_uses_snake_case(PresenceState p, string wire) => AssertEnum(p, wire);

    [Fact]
    public void Unknown_or_numeric_enum_values_are_rejected()
    {
        Assert.ThrowsAny<JsonException>(() => JsonSerializer.Deserialize<ShiftMode>("\"turbo\"", ProtocolJson.Options));
        Assert.ThrowsAny<JsonException>(() => JsonSerializer.Deserialize<ShiftMode>("1", ProtocolJson.Options));
        Assert.ThrowsAny<JsonException>(() => JsonSerializer.Deserialize<ShiftMode>("\"MaxBattery\"", ProtocolJson.Options));
    }

    [Theory]
    [InlineData("""{"for_secs":300}""")]
    [InlineData("""{"for_secs":18446744073709551615}""")]
    [InlineData("\"until_idle\"")]
    [InlineData("\"indefinite\"")]
    public void OverrideDuration_wire_forms_roundtrip(string wire)
    {
        var d = JsonSerializer.Deserialize<OverrideDuration>(wire, ProtocolJson.Options)!;
        Assert.Equal(wire, JsonSerializer.Serialize(d, ProtocolJson.Options));
    }

    [Fact]
    public void OverrideDuration_values()
    {
        Assert.Equal(OverrideDuration.ForSecs(ulong.MaxValue), JsonSerializer.Deserialize<OverrideDuration>("""{"for_secs":18446744073709551615}""", ProtocolJson.Options));
        Assert.Equal(OverrideDuration.UntilIdle, JsonSerializer.Deserialize<OverrideDuration>("\"until_idle\"", ProtocolJson.Options));
        Assert.Equal(OverrideDuration.ForSecs(1800), OverrideDuration.ForMinutes(30));
    }

    [Theory]
    [InlineData("\"forever\"")]
    [InlineData("""{"for_mins":3}""")]
    [InlineData("""{"for_secs":-1}""")]
    [InlineData("""{"for_secs":1,"extra":2}""")]
    [InlineData("42")]
    public void OverrideDuration_rejects_invalid_forms(string wire)
    {
        Assert.ThrowsAny<JsonException>(() => JsonSerializer.Deserialize<OverrideDuration>(wire, ProtocolJson.Options));
    }

    // ------------------------------------------------------------------
    // Responses
    // ------------------------------------------------------------------

    [Fact]
    public void Pong_parses()
    {
        var r = Assert.IsType<PongResponse>(ProtocolJson.DecodeResponse("""{"type":"pong","version":"0.1.0"}"""));
        Assert.Equal("0.1.0", r.Version);
    }

    [Fact]
    public void Full_status_parses_every_field()
    {
        var s = Assert.IsType<StatusResponse>(ProtocolJson.DecodeResponse(SampleStatusJson)).Status;
        var t = s.Telemetry;
        Assert.Equal("14C4EMS1.116", t.Firmware);
        Assert.Equal(61, t.CpuTempC);
        Assert.Equal(42, t.FanPct);
        Assert.Equal(3120, t.FanRpm);
        Assert.Equal(ShiftMode.Balanced, t.ShiftMode);
        Assert.Equal(FanMode.Auto, t.FanMode);
        Assert.False(t.CoolerBoost);
        Assert.True(t.AcOnline);
        Assert.Equal(87, t.BatteryPct);
        Assert.Equal(-12345, t.ChargeRateMw);
        Assert.Equal(17.25f, t.CpuUtilPct);
        Assert.Equal((byte)60, t.ChargeLimitPct);
        Assert.Equal((byte)0, t.KeyboardBacklight);
        Assert.False(t.FnSwapped);

        Assert.True(s.AutoModeEnabled);
        Assert.Equal(NoiseBudget.Balanced, s.NoiseBudget);
        Assert.Equal(PresenceState.IdlePresent, s.Presence);
        Assert.Equal(0.375f, s.BlendT);
        Assert.Equal(120UL, s.ActiveOverrideRemainingSecs);
        Assert.Equal("idle, quiet budget", s.Reason);
        Assert.True(s.TopUpActive);
        Assert.Equal((byte)60, s.TopUpRevertPct);

        var receipt = s.LastReceipt!;
        Assert.True(receipt.Verified);
        Assert.Equal(2, receipt.Operations.Count);
        Assert.Equal(new RegisterVerification { Reg = 0xD2, Before = 0xC0, Expected = 0xC1, Actual = 0xC1, Retries = 0 }, receipt.Operations[0]);
        Assert.Equal(1, receipt.Operations[1].Retries);
        Assert.Equal("line1\nline2 \"quoted\"", receipt.Note);
    }

    [Fact]
    public void Pre_phase6_status_without_optional_fields_parses()
    {
        var node = JsonNode.Parse(SampleStatusJson)!.AsObject();
        node.Remove("top_up_active");
        node.Remove("top_up_revert_pct");
        node.Remove("active_override_remaining_secs");
        node.Remove("last_receipt");
        var t = node["telemetry"]!.AsObject();
        t.Remove("charge_limit_pct");
        t.Remove("keyboard_backlight");
        t.Remove("fn_swapped");

        var s = Assert.IsType<StatusResponse>(ProtocolJson.DecodeResponse(node.ToJsonString())).Status;
        Assert.False(s.TopUpActive);
        Assert.Null(s.TopUpRevertPct);
        Assert.Null(s.ActiveOverrideRemainingSecs);
        Assert.Null(s.LastReceipt);
        Assert.Null(s.Telemetry.ChargeLimitPct);
        Assert.Null(s.Telemetry.KeyboardBacklight);
        Assert.Null(s.Telemetry.FnSwapped);
    }

    [Fact]
    public void Explicit_nulls_for_optional_fields_parse()
    {
        var json = SampleStatusJson
            .Replace("\"charge_limit_pct\":60", "\"charge_limit_pct\":null", StringComparison.Ordinal)
            .Replace("\"top_up_revert_pct\":60", "\"top_up_revert_pct\":null", StringComparison.Ordinal);
        var s = Assert.IsType<StatusResponse>(ProtocolJson.DecodeResponse(json)).Status;
        Assert.Null(s.Telemetry.ChargeLimitPct);
        Assert.Null(s.TopUpRevertPct);
    }

    [Fact]
    public void Status_with_type_tag_last_and_crlf_parses()
    {
        var node = JsonNode.Parse(SampleStatusJson)!.AsObject();
        node.Remove("type");
        node["type"] = "status";
        Assert.IsType<StatusResponse>(ProtocolJson.DecodeResponse("  " + node.ToJsonString() + "\r\n"));
    }

    [Theory]
    [InlineData("applied")]
    [InlineData("verified")]
    public void Receipt_responses_parse(string type)
    {
        var r = ProtocolJson.DecodeResponse($$"""{"type":"{{type}}","verified":false,"operations":[{"reg":215,"before":188,"expected":206,"actual":188,"retries":1}],"note":"1 register(s) differ from expected state"}""");
        var receipt = type == "applied" ? Assert.IsType<AppliedResponse>(r).Receipt : Assert.IsType<VerifiedResponse>(r).Receipt;
        Assert.False(receipt.Verified);
        Assert.False(receipt.Operations[0].IsOk);
        Assert.Equal(0xD7, receipt.Operations[0].Reg);
        Assert.Equal("1 register(s) differ from expected state", receipt.Note);
    }

    [Fact]
    public void Applied_with_no_operations_and_null_note_parses()
    {
        var a = Assert.IsType<AppliedResponse>(ProtocolJson.DecodeResponse("""{"type":"applied","verified":true,"operations":[],"note":null}"""));
        Assert.True(a.Receipt.Verified);
        Assert.Empty(a.Receipt.Operations);
        Assert.Null(a.Receipt.Note);
    }

    [Fact]
    public void Hint_accepted_parses()
    {
        Assert.IsType<HintAcceptedResponse>(ProtocolJson.DecodeResponse("""{"type":"hint_accepted"}"""));
    }

    [Theory]
    [InlineData("""{"type":"config_reloaded","note":"reloaded C:\\ProgramData\\msi-oxide-ec\\config.toml; applied immediately (20 register write(s))"}""", @"reloaded C:\ProgramData\msi-oxide-ec\config.toml; applied immediately (20 register write(s))")]
    [InlineData("""{"type":"config_reloaded","note":null}""", null)]
    [InlineData("""{"type":"config_reloaded"}""", null)]
    public void Config_reloaded_parses(string wire, string? note)
    {
        Assert.Equal(note, Assert.IsType<ConfigReloadedResponse>(ProtocolJson.DecodeResponse(wire)).Note);
    }

    [Fact]
    public void Error_parses()
    {
        var e = Assert.IsType<ErrorResponse>(ProtocolJson.DecodeResponse("""{"type":"error","code":"verification_failed","message":"reg 0xD2: expected 0xC1, read back 0xC0"}""")).Error;
        Assert.Equal(ErrorCodes.VerificationFailed, e.Code);
        Assert.Equal("verification_failed: reg 0xD2: expected 0xC1, read back 0xC0", e.ToString());
    }

    [Theory]
    [InlineData("""{"type":"nope"}""")]
    [InlineData("""{"version":"0.1.0"}""")]
    [InlineData("""{"type":"pong"}""")]
    [InlineData("""{"type":"error","code":"x"}""")]
    [InlineData("""{"type":"applied","verified":true}""")]
    [InlineData("""{"type":"applied","verified":true,"operations":[{"reg":256,"before":0,"expected":0,"actual":0,"retries":0}]}""")]
    [InlineData("""{"type":"status"}""")]
    [InlineData("[1,2]")]
    [InlineData("not json")]
    public void Malformed_responses_are_rejected(string wire)
    {
        Assert.ThrowsAny<JsonException>(() => ProtocolJson.DecodeResponse(wire));
    }

    [Fact]
    public void Status_with_unknown_presence_is_rejected()
    {
        Assert.ThrowsAny<JsonException>(() => ProtocolJson.DecodeResponse(SampleStatusJson.Replace("idle_present", "sleeping", StringComparison.Ordinal)));
    }

    [Fact]
    public void Unknown_extra_fields_are_ignored_for_forward_compatibility()
    {
        var node = JsonNode.Parse(SampleStatusJson)!.AsObject();
        node["future_field"] = 1;
        node["telemetry"]!.AsObject()["gpu_temp_c"] = 50;
        Assert.IsType<StatusResponse>(ProtocolJson.DecodeResponse(node.ToJsonString()));
    }

    public static TheoryData<string> ResponseWireCases() => new()
    {
        """{"type":"pong","version":"0.1.0"}""",
        SampleStatusJson,
        """{"type":"applied",""" + SampleReceiptJson[1..],
        """{"type":"verified",""" + SampleReceiptJson[1..],
        """{"type":"hint_accepted"}""",
        """{"type":"config_reloaded","note":null}""",
        """{"type":"config_reloaded","note":"default_noise_budget: balanced -> quiet"}""",
        """{"type":"error","code":"backend","message":"WMI call failed"}""",
        """{"type":"error","code":"invalid_config","message":"expected `=`"}""",
    };

    [Theory]
    [MemberData(nameof(ResponseWireCases))]
    public void Every_response_variant_roundtrips_to_identical_json(string wire)
    {
        var parsed = ProtocolJson.DecodeResponse(wire);
        var again = ProtocolJson.Serialize(parsed);
        Assert.True(JsonNode.DeepEquals(JsonNode.Parse(wire), JsonNode.Parse(again)), $"{wire}\n!=\n{again}");
        Assert.StartsWith("{\"type\":", again);
    }

    private static void AssertEnum<T>(T value, string wire)
        where T : struct, Enum
    {
        Assert.Equal($"\"{wire}\"", JsonSerializer.Serialize(value, ProtocolJson.Options));
        Assert.Equal(value, JsonSerializer.Deserialize<T>($"\"{wire}\"", ProtocolJson.Options));
    }
}
