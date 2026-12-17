using System.Globalization;
using System.Runtime.InteropServices;
using Microsoft.CommandPalette.Extensions;
using MsiOxideEc.CmdPal.Protocol;
using Shmuelie.WinRTServer;
using Shmuelie.WinRTServer.CsWinRT;

namespace MsiOxideEc.CmdPal;

public static partial class Program
{
    public const string ComServerArg = "-RegisterProcessAsComServer";
    public const string SelfTestArg = "--self-test-pipe";

    [MTAThread]
    public static int Main(string[] args)
    {
        if (args.Length > 0 && args[0] == ComServerArg)
        {
            RunComServer();
            return 0;
        }

        if (args.Length > 0 && args[0] == SelfTestArg)
        {
            return SelfTestPipe(args.Length > 1 ? args[1] : ProtocolConstants.PipeName);
        }

        Console.WriteLine("MSI Oxide EC - PowerToys Command Palette extension");
        Console.WriteLine();
        Console.WriteLine("This executable is started by Command Palette (COM activation). Usage:");
        Console.WriteLine($"  MsiOxideEc.CmdPal.exe {ComServerArg}    run as the Command Palette COM server");
        Console.WriteLine($"  MsiOxideEc.CmdPal.exe {SelfTestArg} [pipe]  ping + get_status against the daemon");
        return args.Length == 0 ? 0 : 2;
    }

    /// <summary>Serves <see cref="MsiOxideEcExtension"/> until the host disposes it.</summary>
    private static void RunComServer()
    {
        HideOwnConsole();

        using var extensionDisposedEvent = new ManualResetEvent(false);
        var extension = new MsiOxideEcExtension(extensionDisposedEvent);

        var server = new ComServer();
        try
        {
            server.RegisterClass<MsiOxideEcExtension, IExtension>(() => extension);
            server.Start();
            extensionDisposedEvent.WaitOne();
            server.Stop();
        }
        finally
        {
            // Objects may still be referenced by a host that just went away;
            // UnsafeDispose unregisters the class factory regardless.
            server.UnsafeDispose();
        }
    }

    /// <summary>
    /// Connects to the live daemon with the zero-admin access mask, runs
    /// <c>ping</c> + <c>get_status</c> and prints a summary. Exit code 0 on success.
    /// </summary>
    internal static int SelfTestPipe(string pipe)
    {
        var inv = CultureInfo.InvariantCulture;
        try
        {
            // Status text uses ° and ·; don't let a legacy console code page mangle them.
            Console.OutputEncoding = System.Text.Encoding.UTF8;
        }
        catch (IOException)
        {
            // Redirected/no console: encoding is irrelevant.
        }

        try
        {
            var client = new MsiEcPipeClient(pipe);
            Console.WriteLine($"Pipe:    {pipe}");
            Console.WriteLine(string.Create(inv, $"Access:  0x{MsiEcPipeClient.DesiredAccess:X8} (GENERIC_READ | FILE_WRITE_DATA)"));
            Console.WriteLine(string.Create(inv, $"Flags:   0x{MsiEcPipeClient.FlagsAndAttributes:X8} (SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION | FILE_FLAG_OVERLAPPED)"));

            switch (client.Call(Request.Ping()))
            {
                case PongResponse p:
                    Console.WriteLine($"ping:    pong, daemon protocol v{p.Version}");
                    break;
                case ErrorResponse e:
                    Console.Error.WriteLine($"ping:    error {e.Error}");
                    return 1;
                case var other:
                    Console.Error.WriteLine($"ping:    unexpected {other.GetType().Name}");
                    return 1;
            }

            switch (client.Call(Request.GetStatus()))
            {
                case StatusResponse s:
                    Console.WriteLine($"status:  {StatusFormatter.Subtitle(s.Status)}");
                    foreach (var line in StatusFormatter.Details(s.Status).Split('\n'))
                    {
                        Console.WriteLine($"         {line.TrimEnd()}");
                    }

                    break;
                case ErrorResponse e:
                    Console.Error.WriteLine($"status:  error {e.Error}");
                    return 1;
                case var other:
                    Console.Error.WriteLine($"status:  unexpected {other.GetType().Name}");
                    return 1;
            }

            Console.WriteLine("OK");
            return 0;
        }
        catch (MsiEcClientException e)
        {
            Console.Error.WriteLine($"error [{e.Code}]: {e.Message}");
            return e.Kind == ClientErrorKind.NotRunning ? 3 : 1;
        }
    }

    /// <summary>
    /// OutputType is Exe (so --self-test-pipe can print and return an exit code).
    /// When COM starts us there is no parent console, so Windows creates one;
    /// hide and detach it so Command Palette doesn't leave a window behind.
    /// </summary>
    private static void HideOwnConsole()
    {
        var hwnd = GetConsoleWindow();
        if (hwnd == IntPtr.Zero)
        {
            return;
        }

        Span<uint> pids = stackalloc uint[2];
        var count = GetConsoleProcessList(ref MemoryMarshal.GetReference(pids), (uint)pids.Length);
        if (count <= 1)
        {
            // We are the only process on this console: it was created for us.
            ShowWindow(hwnd, 0 /* SW_HIDE */);
            FreeConsole();
        }
    }

    [LibraryImport("kernel32.dll")]
    private static partial IntPtr GetConsoleWindow();

    [LibraryImport("kernel32.dll")]
    private static partial uint GetConsoleProcessList(ref uint lpdwProcessList, uint dwProcessCount);

    [LibraryImport("kernel32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static partial bool FreeConsole();

    [LibraryImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static partial bool ShowWindow(IntPtr hWnd, int nCmdShow);
}
