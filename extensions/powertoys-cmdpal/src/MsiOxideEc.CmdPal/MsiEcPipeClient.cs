// Zero-admin Named Pipe client; C# port of crates/msi-ec-cli/src/client.rs.
//
// The daemon's pipe DACL grants interactive/authenticated users exactly
// 0x0012008B = FILE_GENERIC_READ | FILE_WRITE_DATA. We therefore must NOT use
// NamedPipeClientStream(PipeDirection.InOut): .NET asks for GENERIC_WRITE,
// which maps to FILE_GENERIC_WRITE and includes FILE_APPEND_DATA
// (== FILE_CREATE_PIPE_INSTANCE on a pipe). The DACL rightly refuses that to
// non-admins, so the open would fail with ERROR_ACCESS_DENIED. Instead we call
// CreateFileW ourselves with GENERIC_READ | FILE_WRITE_DATA, like the Rust CLI.

using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;
using MsiOxideEc.CmdPal.Protocol;

namespace MsiOxideEc.CmdPal;

/// <summary>Machine-readable client failure kinds (same codes as the Rust CLI's <c>--json</c>).</summary>
public enum ClientErrorKind
{
    InvalidPipeName,
    NotRunning,
    AccessDenied,
    Busy,
    Disconnected,
    ResponseTooLong,
    BadResponse,
    Timeout,
    Io,
}

/// <summary>Everything that can go wrong talking to the daemon, with a friendly message.</summary>
public sealed class MsiEcClientException : Exception
{
    public MsiEcClientException(ClientErrorKind kind, string message, Exception? inner = null)
        : base(message, inner)
    {
        Kind = kind;
    }

    public ClientErrorKind Kind { get; }

    /// <summary>Stable code, identical to <c>ClientError::code()</c> in the Rust CLI.</summary>
    public string Code => Kind switch
    {
        ClientErrorKind.InvalidPipeName => "invalid_pipe_name",
        ClientErrorKind.NotRunning => "daemon_not_running",
        ClientErrorKind.AccessDenied => "access_denied",
        ClientErrorKind.Busy => "pipe_busy",
        ClientErrorKind.Disconnected => "disconnected",
        ClientErrorKind.ResponseTooLong => "response_too_long",
        ClientErrorKind.BadResponse => "bad_response",
        ClientErrorKind.Timeout => "timeout",
        _ => "io",
    };

    internal static MsiEcClientException InvalidPipeName(string pipe) =>
        new(ClientErrorKind.InvalidPipeName, $"invalid pipe name '{pipe}': it must start with {MsiEcPipeClient.PipePrefix}");

    internal static MsiEcClientException NotRunning(string pipe) =>
        new(
            ClientErrorKind.NotRunning,
            $"The msi-oxide-ec daemon is not running (nothing is listening on {pipe}). "
            + "Start the installed `msi-oxide-ec` Windows service (Start-Service msi-oxide-ec) "
            + "or run `msi-ec-daemon --console`, then try again.");

    internal static MsiEcClientException AccessDenied(string pipe) =>
        new(
            ClientErrorKind.AccessDenied,
            $"Access denied opening {pipe}. The daemon's pipe admits interactive and authenticated users; "
            + "make sure you are connecting to the real msi-oxide-ec daemon and not from a restricted context "
            + "(e.g. a network logon or a sandboxed process).");

    internal static MsiEcClientException Busy(string pipe, TimeSpan timeout) =>
        new(
            ClientErrorKind.Busy,
            string.Create(
                System.Globalization.CultureInfo.InvariantCulture,
                $"The daemon is busy: no free instance of {pipe} within {timeout.TotalSeconds:0.0}s. Try again."));

    internal static MsiEcClientException Disconnected() =>
        new(ClientErrorKind.Disconnected, "The daemon closed the connection without answering.");

    internal static MsiEcClientException ResponseTooLong() =>
        new(ClientErrorKind.ResponseTooLong, $"The daemon's response exceeded {ProtocolConstants.MaxLineBytes} bytes.");

    internal static MsiEcClientException BadResponse(string detail, Exception? inner = null) =>
        new(ClientErrorKind.BadResponse, $"Could not parse the daemon's response: {detail}", inner);

    internal static MsiEcClientException Timeout(TimeSpan t) =>
        new(
            ClientErrorKind.Timeout,
            string.Create(
                System.Globalization.CultureInfo.InvariantCulture,
                $"The daemon did not answer within {t.TotalSeconds:0.0}s."));
}

/// <summary>
/// One-shot request/response client for <c>\\.\pipe\msi-oxide-ec</c>.
/// Each <see cref="CallAsync"/> opens a fresh connection, writes one request
/// line and reads exactly one response line (max 64 KiB).
/// </summary>
public sealed partial class MsiEcPipeClient
{
    /// <summary>Required prefix of a local Named Pipe path.</summary>
    public const string PipePrefix = @"\\.\pipe\";

    /// <summary>How long to wait for a free pipe instance when the daemon is busy.</summary>
    public static readonly TimeSpan DefaultBusyTimeout = TimeSpan.FromMilliseconds(2000);

    /// <summary>Upper bound for one complete request/response exchange.</summary>
    public static readonly TimeSpan DefaultCallTimeout = TimeSpan.FromSeconds(10);

    // Win32 constants (exact values; see docs/ipc-protocol.md and client.rs).
    internal const uint GENERIC_READ = 0x80000000u;
    internal const uint FILE_WRITE_DATA = 0x00000002u;
    internal const uint DesiredAccess = GENERIC_READ | FILE_WRITE_DATA;

    internal const uint SECURITY_SQOS_PRESENT = 0x00100000u;
    internal const uint SECURITY_IDENTIFICATION = 0x00010000u;

    // Overlapped I/O only lets us cancel a hung read (CancelIoEx via
    // CancellationToken). It does not change the requested access rights.
    internal const uint FILE_FLAG_OVERLAPPED = 0x40000000u;
    internal const uint FlagsAndAttributes = SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION | FILE_FLAG_OVERLAPPED;

    private const uint FILE_SHARE_NONE = 0;
    private const uint OPEN_EXISTING = 3;

    private const int ERROR_FILE_NOT_FOUND = 2;
    private const int ERROR_PATH_NOT_FOUND = 3;
    private const int ERROR_ACCESS_DENIED = 5;
    private const int ERROR_BROKEN_PIPE = 109;
    private const int ERROR_PIPE_BUSY = 231;
    private const int ERROR_PIPE_NOT_CONNECTED = 233;

    public MsiEcPipeClient(string pipeName = ProtocolConstants.PipeName, TimeSpan? busyTimeout = null, TimeSpan? callTimeout = null)
    {
        ValidatePipeName(pipeName);
        PipeName = pipeName;
        BusyTimeout = busyTimeout ?? DefaultBusyTimeout;
        CallTimeout = callTimeout ?? DefaultCallTimeout;
    }

    public string PipeName { get; }

    public TimeSpan BusyTimeout { get; }

    public TimeSpan CallTimeout { get; }

    /// <summary>
    /// True for a local <c>\\.\pipe\name</c> path (case-insensitive prefix, non-empty
    /// name, no NUL). Rejects files and remote <c>\\host\pipe\...</c> servers.
    /// </summary>
    public static bool IsValidPipeName(string? name) =>
        name is not null
        && name.Length > PipePrefix.Length
        && name.StartsWith(PipePrefix, StringComparison.OrdinalIgnoreCase)
        && !name.AsSpan(PipePrefix.Length).Contains('\0');

    /// <summary>Throws <see cref="ClientErrorKind.InvalidPipeName"/> unless <see cref="IsValidPipeName"/>.</summary>
    public static void ValidatePipeName(string? name)
    {
        if (!IsValidPipeName(name))
        {
            throw MsiEcClientException.InvalidPipeName(name ?? string.Empty);
        }
    }

    /// <summary>Connects, sends <paramref name="request"/>, and returns the daemon's single response line.</summary>
    public async Task<Response> CallAsync(Request request, CancellationToken cancellationToken = default)
    {
        using var timeout = new CancellationTokenSource(CallTimeout);
        using var linked = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken, timeout.Token);
        try
        {
            await using var stream = await Task.Run(() => Connect(PipeName, BusyTimeout), linked.Token).ConfigureAwait(false);
            return await ExchangeAsync(stream, request, linked.Token).ConfigureAwait(false);
        }
        catch (OperationCanceledException) when (timeout.IsCancellationRequested && !cancellationToken.IsCancellationRequested)
        {
            throw MsiEcClientException.Timeout(CallTimeout);
        }
    }

    /// <summary>Synchronous convenience wrapper (Command Palette's Invoke is synchronous).</summary>
    public Response Call(Request request) => Task.Run(() => CallAsync(request)).GetAwaiter().GetResult();

    /// <summary>
    /// Opens the pipe with <c>GENERIC_READ | FILE_WRITE_DATA</c> and
    /// <c>SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION</c> (a pipe squatter could
    /// identify us but never impersonate us). On <c>ERROR_PIPE_BUSY</c> waits with
    /// <c>WaitNamedPipeW</c> until <paramref name="busyTimeout"/> elapses.
    /// </summary>
    public static FileStream Connect(string pipe, TimeSpan busyTimeout)
    {
        ValidatePipeName(pipe);
        var deadline = Environment.TickCount64 + (long)busyTimeout.TotalMilliseconds;
        while (true)
        {
            var handle = CreateFileW(pipe, DesiredAccess, FILE_SHARE_NONE, IntPtr.Zero, OPEN_EXISTING, FlagsAndAttributes, IntPtr.Zero);
            if (!handle.IsInvalid)
            {
                // bufferSize 0: no FileStream buffering, every write goes straight to the pipe.
                return new FileStream(handle, FileAccess.ReadWrite, bufferSize: 0, isAsync: true);
            }

            var err = Marshal.GetLastPInvokeError();
            handle.Dispose();
            switch (err)
            {
                case ERROR_PIPE_BUSY:
                    var left = deadline - Environment.TickCount64;
                    if (left <= 0)
                    {
                        throw MsiEcClientException.Busy(pipe, busyTimeout);
                    }

                    // Whatever the outcome (free instance, timeout, server gone),
                    // retry CreateFileW, which reports the precise state.
                    _ = WaitNamedPipeW(pipe, (uint)Math.Max(1, Math.Min(left, uint.MaxValue)));
                    break;
                case ERROR_FILE_NOT_FOUND:
                case ERROR_PATH_NOT_FOUND:
                    throw MsiEcClientException.NotRunning(pipe);
                case ERROR_ACCESS_DENIED:
                    throw MsiEcClientException.AccessDenied(pipe);
                default:
                    throw new MsiEcClientException(
                        ClientErrorKind.Io,
                        $"Pipe I/O error opening {pipe}: {new Win32Exception(err).Message} (Win32 error {err}).",
                        new Win32Exception(err));
            }
        }
    }

    /// <summary>Writes one request line and reads exactly one response line from <paramref name="stream"/>.</summary>
    public static async Task<Response> ExchangeAsync(Stream stream, Request request, CancellationToken cancellationToken = default)
    {
        var bytes = Encoding.UTF8.GetBytes(ProtocolJson.EncodeLine(request));
        try
        {
            await stream.WriteAsync(bytes, cancellationToken).ConfigureAwait(false);
            await stream.FlushAsync(cancellationToken).ConfigureAwait(false);
        }
        catch (IOException e) when (IsBrokenPipe(e))
        {
            throw MsiEcClientException.Disconnected();
        }

        var line = await ReadLineAsync(stream, cancellationToken).ConfigureAwait(false);
        string text;
        try
        {
            text = new UTF8Encoding(encoderShouldEmitUTF8Identifier: false, throwOnInvalidBytes: true).GetString(line);
        }
        catch (DecoderFallbackException e)
        {
            throw MsiEcClientException.BadResponse($"invalid UTF-8 ({e.Message})", e);
        }

        try
        {
            return ProtocolJson.DecodeResponse(text);
        }
        catch (System.Text.Json.JsonException e)
        {
            throw MsiEcClientException.BadResponse(e.Message, e);
        }
    }

    /// <summary>
    /// Reads up to (not including) the next <c>\n</c>, refusing lines over
    /// <see cref="ProtocolConstants.MaxLineBytes"/>. Bytes after the newline are
    /// discarded; safe because we never pipeline requests on one connection.
    /// </summary>
    internal static async Task<byte[]> ReadLineAsync(Stream stream, CancellationToken cancellationToken)
    {
        var buf = new MemoryStream(1024);
        var chunk = new byte[4096];
        while (true)
        {
            int n;
            try
            {
                n = await stream.ReadAsync(chunk, cancellationToken).ConfigureAwait(false);
            }
            catch (IOException e) when (IsBrokenPipe(e))
            {
                throw MsiEcClientException.Disconnected();
            }

            if (n == 0)
            {
                throw MsiEcClientException.Disconnected();
            }

            var nl = Array.IndexOf(chunk, (byte)'\n', 0, n);
            if (nl >= 0)
            {
                buf.Write(chunk, 0, nl);
                if (buf.Length > ProtocolConstants.MaxLineBytes)
                {
                    throw MsiEcClientException.ResponseTooLong();
                }

                return buf.ToArray();
            }

            buf.Write(chunk, 0, n);
            if (buf.Length > ProtocolConstants.MaxLineBytes)
            {
                throw MsiEcClientException.ResponseTooLong();
            }
        }
    }

    private static bool IsBrokenPipe(IOException e)
    {
        var code = e.HResult & 0xFFFF;
        return code is ERROR_BROKEN_PIPE or ERROR_PIPE_NOT_CONNECTED;
    }

    [LibraryImport("kernel32.dll", EntryPoint = "CreateFileW", SetLastError = true, StringMarshalling = StringMarshalling.Utf16)]
    private static partial SafeFileHandle CreateFileW(
        string lpFileName,
        uint dwDesiredAccess,
        uint dwShareMode,
        IntPtr lpSecurityAttributes,
        uint dwCreationDisposition,
        uint dwFlagsAndAttributes,
        IntPtr hTemplateFile);

    [LibraryImport("kernel32.dll", EntryPoint = "WaitNamedPipeW", SetLastError = true, StringMarshalling = StringMarshalling.Utf16)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static partial bool WaitNamedPipeW(string lpNamedPipeName, uint nTimeOut);
}
