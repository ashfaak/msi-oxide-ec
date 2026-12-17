using Microsoft.CommandPalette.Extensions;
using MsiOxideEc.CmdPal.Toolkit;

namespace MsiOxideEc.CmdPal;

/// <summary>
/// Command Palette provider: the "MSI Oxide EC" page (with a live status
/// subtitle) plus direct "MSI EC: …" quick commands for typing and hotkeys.
/// </summary>
public sealed partial class MsiOxideEcCommandsProvider : CommandProvider
{
    /// <summary>Background refresh of the top-level subtitle. get_status reads the EC, so keep it modest.</summary>
    public static readonly TimeSpan SubtitleRefreshInterval = TimeSpan.FromSeconds(15);

    private readonly MsiEcService _service;
    private readonly MsiOxideEcPage _page;
    private readonly CommandItem _pageItem;
    private readonly CommandItem[] _quickItems;
    private readonly Dictionary<string, ICommand> _commandsById;
    private readonly Timer _timer;
    private int _refreshing;

    public MsiOxideEcCommandsProvider()
        : this(new MsiEcService())
    {
    }

    public MsiOxideEcCommandsProvider(MsiEcService service)
    {
        _service = service;
        DisplayName = "MSI Oxide EC";
        Id = "MsiOxideEc";
        Icon = new IconInfo(EcCatalog.GlyphApp);

        _page = new MsiOxideEcPage(service);
        _pageItem = new CommandItem(_page)
        {
            Title = "MSI Oxide EC",
            Subtitle = service.Subtitle,
        };

        _quickItems = EcCatalog.TopLevelKeys
            .Select(EcCatalog.Get)
            .Select(d => new CommandItem(new EcCommand(service, d, EcCatalog.TopLevelId(d.Key), EcCatalog.TopLevelTitle(d), keepOpen: false))
            {
                Title = EcCatalog.TopLevelTitle(d),
                Subtitle = d.Subtitle,
            })
            .ToArray();

        _commandsById = new Dictionary<string, ICommand>(StringComparer.Ordinal) { [_page.Id] = _page };
        foreach (var item in _quickItems)
        {
            _commandsById[item.Command!.Id] = item.Command;
        }

        _service.StatusChanged += (_, _) => _pageItem.Subtitle = _service.Subtitle;
        _timer = new Timer(_ => RefreshInBackground(), null, TimeSpan.Zero, SubtitleRefreshInterval);
    }

    public override ICommandItem[] TopLevelCommands()
    {
        RefreshInBackground();
        return [_pageItem, .. _quickItems];
    }

    public override ICommand? GetCommand(string id) => _commandsById.GetValueOrDefault(id);

    public override void Dispose()
    {
        _timer.Dispose();
        base.Dispose();
    }

    private void RefreshInBackground()
    {
        if (Interlocked.Exchange(ref _refreshing, 1) == 1)
        {
            return;
        }

        _ = Task.Run(() =>
        {
            try
            {
                _service.RefreshStatus();
            }
            finally
            {
                Volatile.Write(ref _refreshing, 0);
            }
        });
    }
}
