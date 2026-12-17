// System.Text.Json mirror of crates/msi-ec-protocol/src/lib.rs.
// Wire spec: docs/ipc-protocol.md. Keep the two in lock-step.

using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;

namespace MsiOxideEc.CmdPal.Protocol;

/// <summary>Constants shared with the Rust <c>msi-ec-protocol</c> crate.</summary>
public static class ProtocolConstants
{
    /// <summary>Named Pipe served by the daemon.</summary>
    public const string PipeName = @"\\.\pipe\msi-oxide-ec";

    /// <summary>Maximum frame size in bytes, excluding the trailing <c>\n</c>.</summary>
    public const int MaxLineBytes = 64 * 1024;
}

// ---------------------------------------------------------------------------
// Enumerations (snake_case JSON strings)
// ---------------------------------------------------------------------------

[JsonConverter(typeof(SnakeCaseEnumConverter<ShiftMode>))]
public enum ShiftMode { MaxBattery, Silent, Balanced, HighPerformance }

[JsonConverter(typeof(SnakeCaseEnumConverter<FanMode>))]
public enum FanMode { Auto, Silent, Basic, Advanced }

[JsonConverter(typeof(SnakeCaseEnumConverter<NoiseBudget>))]
public enum NoiseBudget { Quiet, Balanced, Uncapped }

[JsonConverter(typeof(SnakeCaseEnumConverter<PresenceState>))]
public enum PresenceState { Active, IdlePresent, Away, Locked, BagGuard }

/// <summary>
/// Strict snake_case enum converter, like serde's <c>rename_all = "snake_case"</c>:
/// only the exact snake_case names are accepted (no integers, no PascalCase,
/// no case-insensitive matches, which <see cref="JsonStringEnumConverter{T}"/> would allow).
/// </summary>
public sealed class SnakeCaseEnumConverter<T> : JsonConverter<T>
    where T : struct, Enum
{
    private static readonly Dictionary<T, string> ToWire =
        Enum.GetValues<T>().ToDictionary(v => v, v => JsonNamingPolicy.SnakeCaseLower.ConvertName(v.ToString()));

    private static readonly Dictionary<string, T> FromWire =
        ToWire.ToDictionary(kv => kv.Value, kv => kv.Key, StringComparer.Ordinal);

    public override T Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options)
    {
        if (reader.TokenType != JsonTokenType.String)
        {
            throw new JsonException($"{typeof(T).Name} must be a JSON string");
        }

        var s = reader.GetString()!;
        return FromWire.TryGetValue(s, out var v) ? v : throw new JsonException($"unknown {typeof(T).Name} variant '{s}'");
    }

    public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options) =>
        writer.WriteStringValue(ToWire.TryGetValue(value, out var s) ? s : throw new JsonException($"undefined {typeof(T).Name} value {value}"));
}

// ---------------------------------------------------------------------------
// OverrideDuration: {"for_secs":n} | "until_idle" | "indefinite"
// ---------------------------------------------------------------------------

/// <summary>How long a manual override stays in force (externally tagged on the wire).</summary>
[JsonConverter(typeof(OverrideDurationConverter))]
public sealed record OverrideDuration
{
    public enum DurationKind { ForSecs, UntilIdle, Indefinite }

    private OverrideDuration(DurationKind kind, ulong seconds)
    {
        Kind = kind;
        Seconds = seconds;
    }

    public DurationKind Kind { get; }

    /// <summary>Seconds for <see cref="DurationKind.ForSecs"/>; 0 otherwise.</summary>
    public ulong Seconds { get; }

    public static OverrideDuration ForSecs(ulong seconds) => new(DurationKind.ForSecs, seconds);

    public static OverrideDuration ForMinutes(uint minutes) => ForSecs(minutes * 60UL);

    public static OverrideDuration UntilIdle { get; } = new(DurationKind.UntilIdle, 0);

    public static OverrideDuration Indefinite { get; } = new(DurationKind.Indefinite, 0);
}

public sealed class OverrideDurationConverter : JsonConverter<OverrideDuration>
{
    public override OverrideDuration Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options)
    {
        switch (reader.TokenType)
        {
            case JsonTokenType.String:
                return reader.GetString() switch
                {
                    "until_idle" => OverrideDuration.UntilIdle,
                    "indefinite" => OverrideDuration.Indefinite,
                    var s => throw new JsonException($"unknown OverrideDuration variant '{s}'"),
                };
            case JsonTokenType.StartObject:
                reader.Read();
                if (reader.TokenType != JsonTokenType.PropertyName || reader.GetString() != "for_secs")
                {
                    throw new JsonException("expected {\"for_secs\": <u64>}");
                }

                reader.Read();
                if (reader.TokenType != JsonTokenType.Number || !reader.TryGetUInt64(out var secs))
                {
                    throw new JsonException("for_secs must be an unsigned 64-bit integer");
                }

                reader.Read();
                if (reader.TokenType != JsonTokenType.EndObject)
                {
                    throw new JsonException("OverrideDuration object must have exactly one key");
                }

                return OverrideDuration.ForSecs(secs);
            default:
                throw new JsonException($"unexpected token {reader.TokenType} for OverrideDuration");
        }
    }

    public override void Write(Utf8JsonWriter writer, OverrideDuration value, JsonSerializerOptions options)
    {
        switch (value.Kind)
        {
            case OverrideDuration.DurationKind.ForSecs:
                writer.WriteStartObject();
                writer.WriteNumber("for_secs", value.Seconds);
                writer.WriteEndObject();
                break;
            case OverrideDuration.DurationKind.UntilIdle:
                writer.WriteStringValue("until_idle");
                break;
            default:
                writer.WriteStringValue("indefinite");
                break;
        }
    }
}

// ---------------------------------------------------------------------------
// Structured payloads
// ---------------------------------------------------------------------------

/// <summary>Evidence for one register write.</summary>
public sealed record RegisterVerification
{
    [JsonRequired] public byte Reg { get; init; }

    [JsonRequired] public byte Before { get; init; }

    [JsonRequired] public byte Expected { get; init; }

    [JsonRequired] public byte Actual { get; init; }

    [JsonRequired] public byte Retries { get; init; }

    [JsonIgnore] public bool IsOk => Expected == Actual;
}

/// <summary>Read-back proof for one logical operation.</summary>
public sealed record VerificationReceipt
{
    [JsonRequired] public bool Verified { get; init; }

    [JsonRequired] public IReadOnlyList<RegisterVerification> Operations { get; init; } = [];

    public string? Note { get; init; }
}

/// <summary>Raw hardware + OS telemetry at one instant.</summary>
public sealed record TelemetrySnapshot
{
    [JsonRequired] public string Firmware { get; init; } = string.Empty;

    [JsonRequired] public byte CpuTempC { get; init; }

    [JsonRequired] public byte FanPct { get; init; }

    [JsonRequired] public ushort FanRpm { get; init; }

    [JsonRequired] public ShiftMode ShiftMode { get; init; }

    [JsonRequired] public FanMode FanMode { get; init; }

    [JsonRequired] public bool CoolerBoost { get; init; }

    [JsonRequired] public bool AcOnline { get; init; }

    [JsonRequired] public byte BatteryPct { get; init; }

    /// <summary>Positive while charging, negative while discharging (mW).</summary>
    [JsonRequired] public int ChargeRateMw { get; init; }

    [JsonRequired] public float CpuUtilPct { get; init; }

    public byte? ChargeLimitPct { get; init; }

    public byte? KeyboardBacklight { get; init; }

    public bool? FnSwapped { get; init; }
}

/// <summary>Full daemon status: telemetry plus policy state.</summary>
public sealed record StatusSnapshot
{
    [JsonRequired] public TelemetrySnapshot Telemetry { get; init; } = new();

    [JsonRequired] public bool AutoModeEnabled { get; init; }

    [JsonRequired] public NoiseBudget NoiseBudget { get; init; }

    [JsonRequired] public PresenceState Presence { get; init; }

    [JsonRequired] public float BlendT { get; init; }

    public ulong? ActiveOverrideRemainingSecs { get; init; }

    [JsonRequired] public string Reason { get; init; } = string.Empty;

    public VerificationReceipt? LastReceipt { get; init; }

    public bool TopUpActive { get; init; }

    public byte? TopUpRevertPct { get; init; }
}

/// <summary>Machine-readable daemon error.</summary>
public sealed record ProtocolError
{
    [JsonRequired] public string Code { get; init; } = string.Empty;

    [JsonRequired] public string Message { get; init; } = string.Empty;

    public override string ToString() => $"{Code}: {Message}";
}

/// <summary>Well-known <see cref="ProtocolError.Code"/> values.</summary>
public static class ErrorCodes
{
    public const string BadRequest = "bad_request";
    public const string LineTooLong = "line_too_long";
    public const string Backend = "backend";
    public const string VerificationFailed = "verification_failed";
    public const string UnsupportedFirmware = "unsupported_firmware";
    public const string Unsupported = "unsupported";
    public const string Internal = "internal";
    public const string InvalidConfig = "invalid_config";
    public const string InvalidArgument = "invalid_argument";
    public const string PreconditionFailed = "precondition_failed";
}

// ---------------------------------------------------------------------------
// Requests (internally tagged on "type"; "type" is always written first)
// ---------------------------------------------------------------------------

[JsonPolymorphic(TypeDiscriminatorPropertyName = "type", UnknownDerivedTypeHandling = JsonUnknownDerivedTypeHandling.FailSerialization)]
[JsonDerivedType(typeof(PingRequest), "ping")]
[JsonDerivedType(typeof(GetStatusRequest), "get_status")]
[JsonDerivedType(typeof(SetAutoModeRequest), "set_auto_mode")]
[JsonDerivedType(typeof(SetShiftModeRequest), "set_shift_mode")]
[JsonDerivedType(typeof(SetNoiseBudgetRequest), "set_noise_budget")]
[JsonDerivedType(typeof(SetCoolerBoostRequest), "set_cooler_boost")]
[JsonDerivedType(typeof(VerifyStateRequest), "verify_state")]
[JsonDerivedType(typeof(PushContextHintRequest), "push_context_hint")]
[JsonDerivedType(typeof(ReloadConfigRequest), "reload_config")]
[JsonDerivedType(typeof(SetChargeLimitRequest), "set_charge_limit")]
[JsonDerivedType(typeof(StartTopUpRequest), "start_top_up")]
[JsonDerivedType(typeof(CancelTopUpRequest), "cancel_top_up")]
[JsonDerivedType(typeof(SetKeyboardBacklightRequest), "set_keyboard_backlight")]
[JsonDerivedType(typeof(SetFnSwapRequest), "set_fn_swap")]
public abstract record Request
{
    // Typed helpers -------------------------------------------------------
    public static Request Ping() => new PingRequest();

    public static Request GetStatus() => new GetStatusRequest();

    public static Request SetAutoMode() => new SetAutoModeRequest();

    public static Request SetShiftMode(ShiftMode mode, OverrideDuration? duration = null) =>
        new SetShiftModeRequest { Mode = mode, Duration = duration };

    public static Request SetNoiseBudget(NoiseBudget budget, OverrideDuration? duration = null) =>
        new SetNoiseBudgetRequest { Budget = budget, Duration = duration };

    public static Request SetCoolerBoost(bool enabled, OverrideDuration? duration = null) =>
        new SetCoolerBoostRequest { Enabled = enabled, Duration = duration };

    public static Request VerifyState() => new VerifyStateRequest();

    public static Request ReloadConfig() => new ReloadConfigRequest();

    public static Request SetChargeLimit(byte percent) => new SetChargeLimitRequest { Percent = percent };

    public static Request StartTopUp(byte? revertPct = null) => new StartTopUpRequest { RevertPct = revertPct };

    public static Request CancelTopUp() => new CancelTopUpRequest();

    public static Request SetKeyboardBacklight(byte level) => new SetKeyboardBacklightRequest { Level = level };

    public static Request SetFnSwap(bool swapped) => new SetFnSwapRequest { Swapped = swapped };
}

public sealed record PingRequest : Request;

public sealed record GetStatusRequest : Request;

public sealed record SetAutoModeRequest : Request;

public sealed record SetShiftModeRequest : Request
{
    [JsonRequired] public ShiftMode Mode { get; init; }

    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public OverrideDuration? Duration { get; init; }
}

public sealed record SetNoiseBudgetRequest : Request
{
    [JsonRequired] public NoiseBudget Budget { get; init; }

    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public OverrideDuration? Duration { get; init; }
}

public sealed record SetCoolerBoostRequest : Request
{
    [JsonRequired] public bool Enabled { get; init; }

    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public OverrideDuration? Duration { get; init; }
}

public sealed record VerifyStateRequest : Request;

/// <summary>Advisory hint (extension seam). Fields sit next to "type".</summary>
public sealed record PushContextHintRequest : Request
{
    [JsonRequired] public string Source { get; init; } = string.Empty;

    public NoiseBudget? BudgetOverride { get; init; }

    [JsonRequired] public ulong TtlSecs { get; init; }
}

public sealed record ReloadConfigRequest : Request;

public sealed record SetChargeLimitRequest : Request
{
    [JsonRequired] public byte Percent { get; init; }
}

public sealed record StartTopUpRequest : Request
{
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public byte? RevertPct { get; init; }
}

public sealed record CancelTopUpRequest : Request;

public sealed record SetKeyboardBacklightRequest : Request
{
    [JsonRequired] public byte Level { get; init; }
}

public sealed record SetFnSwapRequest : Request
{
    [JsonRequired] public bool Swapped { get; init; }
}

// ---------------------------------------------------------------------------
// Responses (internally tagged; payload fields are flattened next to "type")
// ---------------------------------------------------------------------------

[JsonConverter(typeof(ResponseConverter))]
public abstract record Response;

public sealed record PongResponse(string Version) : Response;

public sealed record StatusResponse(StatusSnapshot Status) : Response;

public sealed record AppliedResponse(VerificationReceipt Receipt) : Response;

public sealed record VerifiedResponse(VerificationReceipt Receipt) : Response;

public sealed record HintAcceptedResponse : Response;

public sealed record ConfigReloadedResponse(string? Note) : Response;

public sealed record ErrorResponse(ProtocolError Error) : Response;

/// <summary>
/// Reads/writes <see cref="Response"/>: dispatches on "type" (wherever it sits in
/// the object) and (de)serialises the flattened payload with the same options.
/// Unknown "type" values are rejected, like serde.
/// </summary>
public sealed class ResponseConverter : JsonConverter<Response>
{
    public override Response Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options)
    {
        using var doc = JsonDocument.ParseValue(ref reader);
        var root = doc.RootElement;
        if (root.ValueKind != JsonValueKind.Object)
        {
            throw new JsonException("response must be a JSON object");
        }

        if (!root.TryGetProperty("type", out var typeProp) || typeProp.ValueKind != JsonValueKind.String)
        {
            throw new JsonException("response is missing its \"type\" tag");
        }

        T Payload<T>() => root.Deserialize<T>(options) ?? throw new JsonException($"empty {typeof(T).Name}");

        return typeProp.GetString() switch
        {
            "pong" => new PongResponse(
                root.TryGetProperty("version", out var v) && v.ValueKind == JsonValueKind.String
                    ? v.GetString()!
                    : throw new JsonException("pong is missing \"version\"")),
            "status" => new StatusResponse(Payload<StatusSnapshot>()),
            "applied" => new AppliedResponse(Payload<VerificationReceipt>()),
            "verified" => new VerifiedResponse(Payload<VerificationReceipt>()),
            "hint_accepted" => new HintAcceptedResponse(),
            "config_reloaded" => new ConfigReloadedResponse(
                root.TryGetProperty("note", out var n) && n.ValueKind == JsonValueKind.String ? n.GetString() : null),
            "error" => new ErrorResponse(Payload<ProtocolError>()),
            var other => throw new JsonException($"unknown response type '{other}'"),
        };
    }

    public override void Write(Utf8JsonWriter writer, Response value, JsonSerializerOptions options)
    {
        (string tag, object? payload) = value switch
        {
            PongResponse p => ("pong", (object?)new { version = p.Version }),
            StatusResponse s => ("status", s.Status),
            AppliedResponse a => ("applied", a.Receipt),
            VerifiedResponse v => ("verified", v.Receipt),
            HintAcceptedResponse => ("hint_accepted", null),
            ConfigReloadedResponse c => ("config_reloaded", new { note = c.Note }),
            ErrorResponse e => ("error", e.Error),
            _ => throw new JsonException($"cannot serialise {value.GetType().Name}"),
        };

        var obj = new JsonObject { ["type"] = tag };
        if (payload is not null && JsonSerializer.SerializeToNode(payload, payload.GetType(), options) is JsonObject fields)
        {
            foreach (var (k, node) in fields.ToList())
            {
                fields.Remove(k);
                obj[k] = node;
            }
        }

        obj.WriteTo(writer, options);
    }
}

// ---------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------

/// <summary>Newline-delimited JSON framing, equivalent to <c>encode_line</c>/<c>decode_line</c>.</summary>
public static class ProtocolJson
{
    public static JsonSerializerOptions Options { get; } = CreateOptions();

    private static JsonSerializerOptions CreateOptions()
    {
        var o = new JsonSerializerOptions
        {
            PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
            WriteIndented = false,
            AllowOutOfOrderMetadataProperties = true,
            NumberHandling = JsonNumberHandling.Strict,
        };
        o.MakeReadOnly(populateMissingResolver: true);
        return o;
    }

    /// <summary>Compact JSON for one message, without the trailing newline.</summary>
    public static string Serialize(Request request) => JsonSerializer.Serialize(request, Options);

    /// <summary>Compact JSON for one response (used by tests and tooling).</summary>
    public static string Serialize(Response response) => JsonSerializer.Serialize(response, Options);

    /// <summary>One frame: compact JSON followed by exactly one <c>\n</c>.</summary>
    public static string EncodeLine(Request request) => Serialize(request) + "\n";

    /// <summary>Parses one response frame; surrounding whitespace / <c>\r\n</c> is ignored.</summary>
    public static Response DecodeResponse(string line) =>
        JsonSerializer.Deserialize<Response>(line.Trim(), Options)
        ?? throw new JsonException("response is null");

    /// <summary>Parses one request frame (used by tests and fake servers).</summary>
    public static Request DecodeRequest(string line) =>
        JsonSerializer.Deserialize<Request>(line.Trim(), Options)
        ?? throw new JsonException("request is null");
}
