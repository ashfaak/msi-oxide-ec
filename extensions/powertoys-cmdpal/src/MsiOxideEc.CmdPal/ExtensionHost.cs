using System.Runtime.InteropServices;
using Microsoft.CommandPalette.Extensions;

namespace MsiOxideEc.CmdPal;

/// <summary>
/// The COM object Command Palette activates (CLSID must match
/// <c>AppxManifest.xml</c>: <c>com:Class Id</c> and <c>CreateInstance ClassId</c>).
/// </summary>
[ComVisible(true)]
[Guid(ClsidString)]
[ComDefaultInterface(typeof(IExtension))]
public sealed partial class MsiOxideEcExtension : IExtension, IDisposable
{
    public const string ClsidString = "7E3C1A52-9B4D-4F6E-A8C1-3D5B92E0F4A7";

    private readonly ManualResetEvent _extensionDisposedEvent;
    private readonly Lazy<MsiOxideEcCommandsProvider> _provider = new(() => new MsiOxideEcCommandsProvider());

    public MsiOxideEcExtension(ManualResetEvent extensionDisposedEvent)
    {
        _extensionDisposedEvent = extensionDisposedEvent;
    }

    public object? GetProvider(ProviderType providerType) => providerType switch
    {
        ProviderType.Commands => _provider.Value,
        _ => null,
    };

    /// <summary>Called by the host when it releases the extension; lets <c>Main</c> exit.</summary>
    public void Dispose()
    {
        if (_provider.IsValueCreated)
        {
            _provider.Value.Dispose();
        }

        _extensionDisposedEvent.Set();
    }
}
