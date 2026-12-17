using System.IO.Pipes;
using System.Text;
using MsiOxideEc.CmdPal.Protocol;

namespace MsiOxideEc.CmdPal.Tests;

public class PipeClientTests
{
    // ------------------------------------------------------------------
    // Pipe-name validation (same cases as client.rs)
    // ------------------------------------------------------------------

    [Theory]
    [InlineData(@"\\.\pipe\msi-oxide-ec")]
    [InlineData(@"\\.\PIPE\other")]
    [InlineData(@"\\.\Pipe\a")]
    public void Valid_pipe_names(string name)
    {
        Assert.True(MsiEcPipeClient.IsValidPipeName(name));
        MsiEcPipeClient.ValidatePipeName(name);
    }

    [Theory]
    [InlineData("")]
    [InlineData(@"\\.\pipe\")]
    [InlineData(@"C:\Windows\win.ini")]
    [InlineData(@"\\server\pipe\msi-oxide-ec")]
    [InlineData("msi-oxide-ec")]
    [InlineData("\\\\.\\pipe\\a\0b")]
    [InlineData(@"\\?\C:\file")]
    [InlineData(null)]
    public void Invalid_pipe_names_are_rejected(string? name)
    {
        Assert.False(MsiEcPipeClient.IsValidPipeName(name));
        var e = Assert.Throws<MsiEcClientException>(() => MsiEcPipeClient.ValidatePipeName(name));
        Assert.Equal(ClientErrorKind.InvalidPipeName, e.Kind);
        Assert.Equal("invalid_pipe_name", e.Code);
        Assert.Throws<MsiEcClientException>(() => new MsiEcPipeClient(name!));
    }

    [Fact]
    public void Default_pipe_name_matches_protocol()
    {
        Assert.Equal(@"\\.\pipe\msi-oxide-ec", ProtocolConstants.PipeName);
        Assert.Equal(@"\\.\pipe\msi-oxide-ec", new MsiEcPipeClient().PipeName);
        Assert.Equal(65536, ProtocolConstants.MaxLineBytes);
    }

    // ------------------------------------------------------------------
    // Access mask / flags: must stay inside the daemon's 0x0012008B grant
    // ------------------------------------------------------------------

    [Fact]
    public void Requested_access_is_generic_read_plus_file_write_data_only()
    {
        Assert.Equal(0x80000002u, MsiEcPipeClient.DesiredAccess);

        // GENERIC_READ maps to FILE_GENERIC_READ (0x00120089) on files/pipes.
        const uint fileGenericRead = 0x00120089u;
        const uint fileWriteData = 0x00000002u;
        const uint daemonGrant = 0x0012008Bu;
        Assert.Equal(daemonGrant, fileGenericRead | fileWriteData);

        // FILE_APPEND_DATA == FILE_CREATE_PIPE_INSTANCE (0x4) must never be requested,
        // and GENERIC_WRITE (0x40000000) would imply it.
        Assert.Equal(0u, MsiEcPipeClient.DesiredAccess & 0x00000004u);
        Assert.Equal(0u, MsiEcPipeClient.DesiredAccess & 0x40000000u);
    }

    [Fact]
    public void Flags_request_identification_level_sqos()
    {
        Assert.Equal(0x00110000u, MsiEcPipeClient.FlagsAndAttributes & 0x00FF0000u);
        Assert.Equal(0x00100000u, MsiEcPipeClient.FlagsAndAttributes & 0x00100000u); // SECURITY_SQOS_PRESENT
        Assert.Equal(0x00010000u, MsiEcPipeClient.FlagsAndAttributes & 0x00030000u); // SECURITY_IDENTIFICATION, not impersonation/delegation
    }

    // ------------------------------------------------------------------
    // Framing over an in-memory duplex
    // ------------------------------------------------------------------

    /// <summary>Reads from canned input (optionally in tiny chunks), records writes.</summary>
    private sealed class FakeDuplex(byte[] input, int maxRead = int.MaxValue) : Stream
    {
        private readonly MemoryStream _in = new(input);

        public MemoryStream Written { get; } = new();

        public override bool CanRead => true;

        public override bool CanSeek => false;

        public override bool CanWrite => true;

        public override long Length => throw new NotSupportedException();

        public override long Position { get => throw new NotSupportedException(); set => throw new NotSupportedException(); }

        public override void Flush()
        {
        }

        public override int Read(byte[] buffer, int offset, int count) => _in.Read(buffer, offset, Math.Min(count, maxRead));

        public override long Seek(long offset, SeekOrigin origin) => throw new NotSupportedException();

        public override void SetLength(long value) => throw new NotSupportedException();

        public override void Write(byte[] buffer, int offset, int count) => Written.Write(buffer, offset, count);
    }

    private static FakeDuplex Fake(string s, int maxRead = int.MaxValue) => new(Encoding.UTF8.GetBytes(s), maxRead);

    [Fact]
    public async Task Exchange_writes_one_line_and_reads_one_response()
    {
        var s = Fake("{\"type\":\"pong\",\"version\":\"0.1.0\"}\n{\"type\":\"pong\",\"version\":\"ignored\"}\n");
        var r = await MsiEcPipeClient.ExchangeAsync(s, Request.Ping());
        Assert.Equal(new PongResponse("0.1.0"), r);
        Assert.Equal("{\"type\":\"ping\"}\n", Encoding.UTF8.GetString(s.Written.ToArray()));
    }

    [Fact]
    public async Task Exchange_handles_fragmented_reads_and_crlf()
    {
        var s = Fake("{\"type\":\"error\",\"code\":\"backend\",\"message\":\"x\"}\r\n", maxRead: 3);
        var r = await MsiEcPipeClient.ExchangeAsync(s, Request.GetStatus());
        Assert.Equal(new ErrorResponse(new ProtocolError { Code = "backend", Message = "x" }), r);
    }

    [Theory]
    [InlineData("")]
    [InlineData("{\"type\":")]
    public async Task Eof_before_newline_is_disconnected(string input)
    {
        var e = await Assert.ThrowsAsync<MsiEcClientException>(() => MsiEcPipeClient.ExchangeAsync(Fake(input), Request.Ping()));
        Assert.Equal(ClientErrorKind.Disconnected, e.Kind);
    }

    [Fact]
    public async Task Line_of_exactly_max_bytes_is_accepted_by_the_reader()
    {
        var payload = new byte[ProtocolConstants.MaxLineBytes + 1];
        Array.Fill(payload, (byte)'x');
        payload[^1] = (byte)'\n';
        var line = await MsiEcPipeClient.ReadLineAsync(new FakeDuplex(payload, 1000), CancellationToken.None);
        Assert.Equal(ProtocolConstants.MaxLineBytes, line.Length);
    }

    [Fact]
    public async Task Line_over_max_bytes_is_rejected()
    {
        var big = new byte[ProtocolConstants.MaxLineBytes + 2];
        Array.Fill(big, (byte)'x');
        big[^1] = (byte)'\n';
        var e = await Assert.ThrowsAsync<MsiEcClientException>(() => MsiEcPipeClient.ExchangeAsync(new FakeDuplex(big), Request.Ping()));
        Assert.Equal(ClientErrorKind.ResponseTooLong, e.Kind);
    }

    [Fact]
    public async Task Unterminated_huge_line_stops_reading_at_the_limit()
    {
        var endless = new byte[ProtocolConstants.MaxLineBytes * 3];
        Array.Fill(endless, (byte)'x');
        var e = await Assert.ThrowsAsync<MsiEcClientException>(() => MsiEcPipeClient.ExchangeAsync(new FakeDuplex(endless), Request.Ping()));
        Assert.Equal(ClientErrorKind.ResponseTooLong, e.Kind);
    }

    [Fact]
    public async Task Bad_json_and_bad_utf8_are_bad_response()
    {
        var e1 = await Assert.ThrowsAsync<MsiEcClientException>(() => MsiEcPipeClient.ExchangeAsync(Fake("{\"type\":\"nope\"}\n"), Request.Ping()));
        Assert.Equal(ClientErrorKind.BadResponse, e1.Kind);
        var e2 = await Assert.ThrowsAsync<MsiEcClientException>(() => MsiEcPipeClient.ExchangeAsync(new FakeDuplex([0xFF, 0xFE, (byte)'\n']), Request.Ping()));
        Assert.Equal(ClientErrorKind.BadResponse, e2.Kind);
    }

    [Fact]
    public void Friendly_error_messages()
    {
        var nr = MsiEcClientException.NotRunning(ProtocolConstants.PipeName);
        Assert.Contains(@"\\.\pipe\msi-oxide-ec", nr.Message);
        Assert.Contains("msi-ec-daemon", nr.Message);
        Assert.Contains("not running", nr.Message);
        Assert.Equal("daemon_not_running", nr.Code);
        Assert.Contains("access denied", MsiEcClientException.AccessDenied("p").Message, StringComparison.OrdinalIgnoreCase);
        Assert.Contains("2.0s", MsiEcClientException.Busy("p", TimeSpan.FromSeconds(2)).Message);
    }

    // ------------------------------------------------------------------
    // Real Win32 Named Pipe
    // ------------------------------------------------------------------

    private static string UniquePipe() => $@"\\.\pipe\msi-oxide-ec-cmdpal-test-{Environment.ProcessId}-{Guid.NewGuid():N}";

    [Fact]
    public async Task Missing_pipe_is_not_running()
    {
        var name = UniquePipe();
        var client = new MsiEcPipeClient(name, TimeSpan.FromMilliseconds(100));
        var e = await Assert.ThrowsAsync<MsiEcClientException>(() => client.CallAsync(Request.Ping()));
        Assert.Equal(ClientErrorKind.NotRunning, e.Kind);
        Assert.Contains(name, e.Message);
    }

    [Fact]
    public async Task Real_pipe_roundtrip_with_restricted_access_mask()
    {
        var name = UniquePipe();
        var shortName = name[MsiEcPipeClient.PipePrefix.Length..];
        await using var server = new NamedPipeServerStream(shortName, PipeDirection.InOut, 1, PipeTransmissionMode.Byte, PipeOptions.Asynchronous);

        var serverTask = Task.Run(async () =>
        {
            await server.WaitForConnectionAsync();
            using var reader = new StreamReader(server, new UTF8Encoding(false), false, 1024, leaveOpen: true);
            var line = await reader.ReadLineAsync();
            var req = ProtocolJson.DecodeRequest(line!);
            var resp = req is GetStatusRequest
                ? ProtocolJson.Serialize(ProtocolJson.DecodeResponse(ProtocolJsonTests.SampleStatusJson))
                : """{"type":"error","code":"bad_request","message":"unexpected"}""";
            var bytes = Encoding.UTF8.GetBytes(resp + "\n");
            await server.WriteAsync(bytes);
            await server.FlushAsync();
            return line;
        });

        var client = new MsiEcPipeClient(name, TimeSpan.FromSeconds(2), TimeSpan.FromSeconds(10));
        var r = await client.CallAsync(Request.GetStatus());

        var status = Assert.IsType<StatusResponse>(r).Status;
        Assert.Equal(61, status.Telemetry.CpuTempC);
        Assert.Equal("{\"type\":\"get_status\"}", await serverTask);
    }

    [Fact]
    public async Task Server_that_never_answers_times_out()
    {
        var name = UniquePipe();
        await using var server = new NamedPipeServerStream(name[MsiEcPipeClient.PipePrefix.Length..], PipeDirection.InOut, 1, PipeTransmissionMode.Byte, PipeOptions.Asynchronous);
        var accept = server.WaitForConnectionAsync();

        var client = new MsiEcPipeClient(name, TimeSpan.FromSeconds(1), TimeSpan.FromMilliseconds(500));
        var e = await Assert.ThrowsAsync<MsiEcClientException>(() => client.CallAsync(Request.Ping()));
        Assert.Equal(ClientErrorKind.Timeout, e.Kind);
        await accept;
    }

    [Fact]
    public async Task Server_that_hangs_up_is_disconnected()
    {
        var name = UniquePipe();
        var server = new NamedPipeServerStream(name[MsiEcPipeClient.PipePrefix.Length..], PipeDirection.InOut, 1, PipeTransmissionMode.Byte, PipeOptions.Asynchronous);
        var serverTask = Task.Run(async () =>
        {
            await server.WaitForConnectionAsync();
            var buf = new byte[64];
            _ = await server.ReadAsync(buf);
            server.Disconnect();
            await server.DisposeAsync();
        });

        var client = new MsiEcPipeClient(name, TimeSpan.FromSeconds(1), TimeSpan.FromSeconds(5));
        var e = await Assert.ThrowsAsync<MsiEcClientException>(() => client.CallAsync(Request.Ping()));
        Assert.Equal(ClientErrorKind.Disconnected, e.Kind);
        await serverTask;
    }
}
