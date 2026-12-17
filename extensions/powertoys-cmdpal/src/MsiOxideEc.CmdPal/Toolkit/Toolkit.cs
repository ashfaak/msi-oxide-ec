// Minimal net9 equivalents of Microsoft.CommandPalette.Extensions.Toolkit (0.12).
//
// The official Toolkit.dll in Microsoft.CommandPalette.Extensions 0.12.260812002
// is compiled for .NET 10, so it cannot be loaded by this net9 extension. These
// classes implement the same WinRT interfaces (projected locally by C#/WinRT from
// the package's Microsoft.CommandPalette.Extensions.winmd) with the same names
// and shapes, so the code reads exactly like a Toolkit-based extension.
//
// All classes are `partial` so the C#/WinRT AOT source generator can emit their
// CCW vtables.

using Microsoft.CommandPalette.Extensions;
using Windows.Foundation;
using Windows.Storage.Streams;

namespace MsiOxideEc.CmdPal.Toolkit;

public partial class PropChangedEventArgs(string propertyName) : IPropChangedEventArgs
{
    public string PropertyName { get; } = propertyName;
}

public partial class ItemsChangedEventArgs(int totalItems = -1) : IItemsChangedEventArgs
{
    public int TotalItems { get; } = totalItems;
}

/// <summary>Base for objects that raise <see cref="INotifyPropChanged.PropChanged"/>.</summary>
public partial class BaseObservable : INotifyPropChanged
{
    public event TypedEventHandler<object, IPropChangedEventArgs>? PropChanged;

    protected void OnPropertyChanged(string propertyName)
    {
        try
        {
            PropChanged?.Invoke(this, new PropChangedEventArgs(propertyName));
        }
        catch
        {
            // The host may have gone away (RPC_E_DISCONNECTED); never crash the extension.
        }
    }

    protected bool SetProperty<T>(ref T field, T value, string propertyName)
    {
        if (EqualityComparer<T>.Default.Equals(field, value))
        {
            return false;
        }

        field = value;
        OnPropertyChanged(propertyName);
        return true;
    }
}

public partial class IconData : IIconData
{
    public IconData(string icon) => Icon = icon;

    public string Icon { get; }

    public IRandomAccessStreamReference? Data => null;
}

/// <summary>An icon: a Segoe Fluent glyph, an emoji, a file path or an ms-appx URI.</summary>
public partial class IconInfo : IIconInfo
{
    public IconInfo(string icon)
        : this(new IconData(icon), new IconData(icon))
    {
    }

    public IconInfo(IconData light, IconData dark)
    {
        Light = light;
        Dark = dark;
    }

    public IIconData Light { get; }

    public IIconData Dark { get; }
}

public partial class Tag : ITag
{
    public Tag(string text) => Text = text;

    public OptionalColor Background { get; set; }

    public OptionalColor Foreground { get; set; }

    public IIconInfo? Icon { get; set; }

    public string Text { get; set; }

    public string ToolTip { get; set; } = string.Empty;
}

public partial class Details : IDetails
{
    public string Body { get; set; } = string.Empty;

    public IIconInfo? HeroImage { get; set; }

    public IDetailsElement[] Metadata { get; set; } = [];

    public string Title { get; set; } = string.Empty;
}

public partial class Command : BaseObservable, ICommand
{
    private string _name = string.Empty;
    private IIconInfo? _icon;

    public virtual string Id { get; set; } = string.Empty;

    public virtual string Name
    {
        get => _name;
        set => SetProperty(ref _name, value, nameof(Name));
    }

    public virtual IIconInfo? Icon
    {
        get => _icon;
        set => SetProperty(ref _icon, value, nameof(Icon));
    }
}

public abstract partial class InvokableCommand : Command, IInvokableCommand
{
    public abstract CommandResult Invoke();

    ICommandResult IInvokableCommand.Invoke(object sender) => Invoke();
}

/// <summary>Runs a delegate; handy for simple actions.</summary>
public partial class AnonymousCommand(Func<CommandResult> action) : InvokableCommand
{
    public override CommandResult Invoke() => action();
}

public partial class ToastArgs : IToastArgs
{
    public string Message { get; set; } = string.Empty;

    public ICommandResult Result { get; set; } = CommandResult.Dismiss();
}

public partial class CommandResult : ICommandResult
{
    public ICommandResultArgs? Args { get; private set; }

    public CommandResultKind Kind { get; private set; } = CommandResultKind.Dismiss;

    public static CommandResult Dismiss() => new() { Kind = CommandResultKind.Dismiss };

    public static CommandResult GoHome() => new() { Kind = CommandResultKind.GoHome };

    public static CommandResult GoBack() => new() { Kind = CommandResultKind.GoBack };

    public static CommandResult Hide() => new() { Kind = CommandResultKind.Hide };

    public static CommandResult KeepOpen() => new() { Kind = CommandResultKind.KeepOpen };

    public static CommandResult ShowToast(ToastArgs args) => new() { Kind = CommandResultKind.ShowToast, Args = args };

    public static CommandResult ShowToast(string message) => ShowToast(new ToastArgs { Message = message });
}

public partial class CommandItem : BaseObservable, ICommandItem
{
    private string _title = string.Empty;
    private string _subtitle = string.Empty;
    private IIconInfo? _icon;
    private ICommand? _command;
    private IContextItem[] _moreCommands = [];

    public CommandItem()
    {
    }

    public CommandItem(ICommand command)
    {
        _command = command;
        _title = command.Name;
        _icon = command.Icon;
    }

    public virtual string Title
    {
        get => _title;
        set => SetProperty(ref _title, value, nameof(Title));
    }

    public virtual string Subtitle
    {
        get => _subtitle;
        set => SetProperty(ref _subtitle, value, nameof(Subtitle));
    }

    public virtual IIconInfo? Icon
    {
        get => _icon ?? _command?.Icon;
        set => SetProperty(ref _icon, value, nameof(Icon));
    }

    public virtual ICommand? Command
    {
        get => _command;
        set => SetProperty(ref _command, value, nameof(Command));
    }

    public virtual IContextItem[] MoreCommands
    {
        get => _moreCommands;
        set => SetProperty(ref _moreCommands, value, nameof(MoreCommands));
    }
}

public partial class CommandContextItem : CommandItem, ICommandContextItem
{
    public CommandContextItem(ICommand command)
        : base(command)
    {
    }

    public bool IsCritical { get; set; }

    public KeyChord RequestedShortcut { get; set; }
}

public partial class ListItem : CommandItem, IListItem
{
    private IDetails? _details;
    private string _section = string.Empty;
    private ITag[] _tags = [];

    public ListItem(ICommand command)
        : base(command)
    {
    }

    public virtual IDetails? Details
    {
        get => _details;
        set => SetProperty(ref _details, value, nameof(Details));
    }

    public virtual string Section
    {
        get => _section;
        set => SetProperty(ref _section, value, nameof(Section));
    }

    public virtual ITag[] Tags
    {
        get => _tags;
        set => SetProperty(ref _tags, value, nameof(Tags));
    }

    public virtual string TextToSuggest { get; set; } = string.Empty;
}

public partial class Page : Command, IPage
{
    private string _title = string.Empty;
    private bool _isLoading;

    public virtual string Title
    {
        get => _title;
        set => SetProperty(ref _title, value, nameof(Title));
    }

    public virtual bool IsLoading
    {
        get => _isLoading;
        set => SetProperty(ref _isLoading, value, nameof(IsLoading));
    }

    public virtual OptionalColor AccentColor { get; set; }
}

public abstract partial class ListPage : Page, IListPage
{
    private string _placeholderText = string.Empty;

    public event TypedEventHandler<object, IItemsChangedEventArgs>? ItemsChanged;

    public virtual string PlaceholderText
    {
        get => _placeholderText;
        set => SetProperty(ref _placeholderText, value, nameof(PlaceholderText));
    }

    public virtual string SearchText => string.Empty;

    public virtual bool ShowDetails { get; set; }

    public virtual IFilters? Filters => null;

    public virtual IGridProperties? GridProperties => null;

    public virtual bool HasMoreItems => false;

    public virtual ICommandItem? EmptyContent { get; set; }

    public abstract IListItem[] GetItems();

    public virtual void LoadMore()
    {
    }

    protected void RaiseItemsChanged(int totalItems = -1)
    {
        try
        {
            ItemsChanged?.Invoke(this, new ItemsChangedEventArgs(totalItems));
        }
        catch
        {
            // Host disconnected; ignore.
        }
    }
}

public abstract partial class CommandProvider : ICommandProvider
{
    public event TypedEventHandler<object, IItemsChangedEventArgs>? ItemsChanged;

    public virtual string Id { get; protected set; } = string.Empty;

    public virtual string DisplayName { get; protected set; } = string.Empty;

    public virtual IIconInfo? Icon { get; protected set; }

    public virtual ICommandSettings? Settings => null;

    public virtual bool Frozen { get; protected set; } = true;

    public abstract ICommandItem[] TopLevelCommands();

    public virtual IFallbackCommandItem[]? FallbackCommands() => null;

    public virtual ICommand? GetCommand(string id) => null;

    public virtual void InitializeWithHost(IExtensionHost host) => ExtensionHost.Initialize(host);

    public virtual void Dispose()
    {
        GC.SuppressFinalize(this);
    }

    protected void RaiseItemsChanged(int totalItems = -1)
    {
        try
        {
            ItemsChanged?.Invoke(this, new ItemsChangedEventArgs(totalItems));
        }
        catch
        {
            // Host disconnected; ignore.
        }
    }
}

public partial class ProgressState : BaseObservable, IProgressState
{
    public bool IsIndeterminate { get; set; }

    public uint ProgressPercent { get; set; }
}

public partial class StatusMessage : BaseObservable, IStatusMessage
{
    private string _message = string.Empty;
    private MessageState _state = MessageState.Info;

    public string Message
    {
        get => _message;
        set => SetProperty(ref _message, value, nameof(Message));
    }

    public MessageState State
    {
        get => _state;
        set => SetProperty(ref _state, value, nameof(State));
    }

    public IProgressState? Progress { get; set; }
}

public partial class LogMessage(string message, MessageState state = MessageState.Info) : ILogMessage
{
    public string Message { get; } = message;

    public MessageState State { get; } = state;
}

/// <summary>Holds the host handed to <see cref="ICommandProvider.InitializeWithHost"/>.</summary>
public static class ExtensionHost
{
    private static IExtensionHost? _host;

    public static IExtensionHost? Host => _host;

    public static void Initialize(IExtensionHost host) => _host = host;

    public static void ShowStatus(IStatusMessage message, StatusContext context)
    {
        try
        {
            _ = _host?.ShowStatus(message, context);
        }
        catch
        {
            // Host gone; status is best-effort.
        }
    }

    public static void HideStatus(IStatusMessage message)
    {
        try
        {
            _ = _host?.HideStatus(message);
        }
        catch
        {
        }
    }

    public static void LogMessage(string message, MessageState state = MessageState.Info)
    {
        try
        {
            _ = _host?.LogMessage(new LogMessage(message, state));
        }
        catch
        {
        }
    }
}

/// <summary>A transient status message in the Command Palette, hidden after <see cref="Duration"/>.</summary>
public partial class ToastStatusMessage
{
    public ToastStatusMessage(string message, MessageState state = MessageState.Info)
    {
        Message = new StatusMessage { Message = message, State = state };
    }

    public StatusMessage Message { get; }

    public TimeSpan Duration { get; set; } = TimeSpan.FromSeconds(2.5);

    public void Show()
    {
        ExtensionHost.ShowStatus(Message, StatusContext.Extension);
        _ = Task.Delay(Duration).ContinueWith(_ => ExtensionHost.HideStatus(Message), TaskScheduler.Default);
    }
}
