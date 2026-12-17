using Microsoft.CommandPalette.Extensions;
using MsiOxideEc.CmdPal.Protocol;
using MsiOxideEc.CmdPal.Toolkit;

namespace MsiOxideEc.CmdPal;

/// <summary>Re-reads <c>get_status</c> and stays on the page.</summary>
internal sealed partial class RefreshStatusCommand : InvokableCommand
{
    private readonly MsiEcService _service;

    public RefreshStatusCommand(MsiEcService service)
    {
        _service = service;
        Id = EcCatalog.IdPrefix + "Page.Refresh";
        Name = "Refresh";
        Icon = new IconInfo(EcCatalog.GlyphReload);
    }

    public override CommandResult Invoke()
    {
        var status = _service.RefreshStatus();
        var msg = status is not null
            ? new ToastStatusMessage("Status refreshed · " + StatusFormatter.Subtitle(status), MessageState.Success)
            : new ToastStatusMessage(_service.LastError is { } e ? StatusFormatter.Error("Refresh", e) : "Refresh failed", MessageState.Error);
        msg.Show();
        return CommandResult.KeepOpen();
    }
}

/// <summary>The "Oxide EC" list page: live status + every daemon action.</summary>
public sealed partial class MsiOxideEcPage : ListPage
{
    private readonly MsiEcService _service;
    private readonly RefreshStatusCommand _refresh;
    private readonly ListItem[] _actionItems;
    private readonly EcActionDefinition[] _definitions;

    public MsiOxideEcPage(MsiEcService service)
    {
        _service = service;
        _refresh = new RefreshStatusCommand(service);
        Id = EcCatalog.IdPrefix + "Page";
        Name = "Open";
        Title = "Oxide EC";
        Icon = new IconInfo(EcCatalog.GlyphApp);
        PlaceholderText = "Search Oxide EC actions (fan, noise, profile, charge, backlight…)";
        ShowDetails = true;

        _definitions = [.. EcCatalog.All];
        _actionItems = _definitions
            .Select(d => new ListItem(new EcCommand(service, d, EcCatalog.PageItemId(d.Key), d.Title, keepOpen: true))
            {
                Title = d.Title,
                Subtitle = d.Subtitle,
                Section = d.Section,
                MoreCommands = [new CommandContextItem(_refresh)],
            })
            .ToArray();

        // Background refreshes (timer, post-command) reload the list. A refresh
        // started by GetItems itself must not, or drifting telemetry would make
        // GetItems -> ItemsChanged -> GetItems loop forever.
        _service.StatusChanged += (_, _) =>
        {
            if (!_inGetItems)
            {
                RaiseItemsChanged();
            }
        };
    }

    [ThreadStatic]
    private static bool _inGetItems;

    public override IListItem[] GetItems()
    {
        IsLoading = true;
        try
        {
            StatusSnapshot? status;
            _inGetItems = true;
            try
            {
                status = _service.RefreshStatus();
            }
            finally
            {
                _inGetItems = false;
            }

            UpdateActionTags(status);
            return [BuildStatusItem(status), .. _actionItems];
        }
        finally
        {
            IsLoading = false;
        }
    }

    private ListItem BuildStatusItem(StatusSnapshot? status)
    {
        if (status is null)
        {
            var err = _service.LastError;
            var notRunning = err is MsiEcClientException { Kind: ClientErrorKind.NotRunning };
            return new ListItem(_refresh)
            {
                Title = notRunning ? StatusFormatter.NotRunningSubtitle : "Daemon unreachable",
                Subtitle = err?.Message ?? "No status yet",
                Section = "Status",
                Icon = new IconInfo(EcCatalog.GlyphInfo),
                Details = new Details
                {
                    Title = notRunning ? StatusFormatter.NotRunningSubtitle : "Daemon unreachable",
                    Body = (err?.Message ?? string.Empty)
                        + "\n\nStart the `msi-oxide-ec` service (or run `msi-ec-daemon --console`), then choose Refresh.",
                },
            };
        }

        return new ListItem(_refresh)
        {
            Title = StatusFormatter.Subtitle(status),
            Subtitle = StatusFormatter.PolicyLine(status) + " · Enter to refresh",
            Section = "Status",
            Icon = new IconInfo(EcCatalog.GlyphInfo),
            Tags = [new Tag(StatusFormatter.IsOverrideActive(status) ? "Override" : "Auto")],
            Details = new Details
            {
                Title = "Oxide EC status",
                Body = StatusFormatter.Details(status).Replace("\n", "  \n", StringComparison.Ordinal),
            },
        };
    }

    private void UpdateActionTags(StatusSnapshot? status)
    {
        for (var i = 0; i < _definitions.Length; i++)
        {
            var current = status is not null && _definitions[i].IsCurrent?.Invoke(status) == true;
            _actionItems[i].Tags = current ? [new Tag("Current")] : [];
            _actionItems[i].Subtitle = _definitions[i].SubtitleFor(status);
        }
    }
}
