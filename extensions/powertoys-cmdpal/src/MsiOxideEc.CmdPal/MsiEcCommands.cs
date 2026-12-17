using Microsoft.CommandPalette.Extensions;
using MsiOxideEc.CmdPal.Protocol;
using MsiOxideEc.CmdPal.Toolkit;

namespace MsiOxideEc.CmdPal;

/// <summary>
/// Talks to the daemon for the UI: caches the last status, raises
/// <see cref="StatusChanged"/>, and turns responses into Command Palette toasts.
/// </summary>
public sealed class MsiEcService : IEcStatusSource
{
    private readonly object _gate = new();

    public MsiEcService(MsiEcPipeClient? client = null, MsiEcPipeClient? statusClient = null)
    {
        Client = client ?? new MsiEcPipeClient();

        // Status refreshes run on the UI path: fail fast rather than freeze the list.
        StatusClient = statusClient ?? new MsiEcPipeClient(Client.PipeName, callTimeout: TimeSpan.FromSeconds(3));
    }

    public event EventHandler? StatusChanged;

    public MsiEcPipeClient Client { get; }

    public MsiEcPipeClient StatusClient { get; }

    public StatusSnapshot? LastStatus { get; private set; }

    public Exception? LastError { get; private set; }

    /// <summary>Top-level subtitle for the current cached state.</summary>
    public string Subtitle
    {
        get
        {
            lock (_gate)
            {
                return LastStatus is { } s ? StatusFormatter.Subtitle(s)
                    : LastError is { } e ? StatusFormatter.Subtitle(e)
                    : "Loading…";
            }
        }
    }

    /// <summary>Fetches <c>get_status</c>, updating the cache. Never throws.</summary>
    public StatusSnapshot? RefreshStatus()
    {
        StatusSnapshot? status = null;
        Exception? error = null;
        try
        {
            status = FetchStatus(StatusClient);
        }
        catch (Exception e)
        {
            error = e;
        }

        bool changed;
        lock (_gate)
        {
            // Compare rendered text: StatusSnapshot holds lists, so record equality is by reference.
            changed = (status is null ? null : StatusFormatter.Details(status))
                    != (LastStatus is null ? null : StatusFormatter.Details(LastStatus))
                || error?.Message != LastError?.Message;
            LastStatus = status;
            LastError = error;
        }

        if (changed)
        {
            StatusChanged?.Invoke(this, EventArgs.Empty);
        }

        return status;
    }

    /// <summary><c>get_status</c> or throw (daemon error → <see cref="InvalidOperationException"/>).</summary>
    public StatusSnapshot FetchStatus() => FetchStatus(Client);

    private static StatusSnapshot FetchStatus(MsiEcPipeClient client) => client.Call(Request.GetStatus()) switch
    {
        StatusResponse s => s.Status,
        ErrorResponse e => throw new InvalidOperationException(StatusFormatter.Error("Get status", e.Error)),
        var other => throw MsiEcClientException.BadResponse($"expected status, got {other.GetType().Name}"),
    };

    /// <summary>
    /// Builds and sends an action and returns the short toast and the detailed
    /// log text (or the error in both). Never throws.
    /// </summary>
    public (string Toast, string Log, bool Success) Run(string fallbackLabel, Func<IEcStatusSource, EcAction> build)
    {
        try
        {
            var action = build(this);
            var response = Client.Call(action.Request);
            return StatusFormatter.Describe(action.Label, response, action.SettleHint);
        }
        catch (EcActionUnavailableException e)
        {
            var text = $"✗ {fallbackLabel}: {e.Message}";
            return (text, text, false);
        }
        catch (InvalidOperationException e)
        {
            return (e.Message, e.Message, false);
        }
        catch (Exception e)
        {
            var text = StatusFormatter.Error(fallbackLabel, e);
            return (text, text, false);
        }
    }

    /// <summary>
    /// Runs an action, logs the detailed receipt and returns a short toast.
    /// <paramref name="keepOpen"/> keeps the palette on the current page;
    /// otherwise it is dismissed after the toast.
    /// </summary>
    public CommandResult Execute(string fallbackLabel, Func<IEcStatusSource, EcAction> build, bool keepOpen)
    {
        var (toast, log, ok) = Run(fallbackLabel, build);

        ExtensionHost.LogMessage(log, ok ? MessageState.Success : MessageState.Error);

        // Reflect the new state in the subtitle/page without blocking the toast.
        _ = Task.Run(RefreshStatus);

        return CommandResult.ShowToast(new ToastArgs
        {
            Message = toast,
            Result = keepOpen ? CommandResult.KeepOpen() : CommandResult.Dismiss(),
        });
    }
}

/// <summary>Invokes an <see cref="EcActionDefinition"/> against the daemon.</summary>
public sealed partial class EcCommand : InvokableCommand
{
    private readonly MsiEcService _service;
    private readonly EcActionDefinition _definition;
    private readonly bool _keepOpen;

    public EcCommand(MsiEcService service, EcActionDefinition definition, string id, string name, bool keepOpen)
    {
        _service = service;
        _definition = definition;
        _keepOpen = keepOpen;
        Id = id;
        Name = name;
        Icon = new IconInfo(definition.Glyph);
    }

    public override CommandResult Invoke() => _service.Execute(_definition.Title, _definition.BuildAction, _keepOpen);
}
