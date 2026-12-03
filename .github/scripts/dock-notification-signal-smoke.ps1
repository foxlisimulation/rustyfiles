param(
    [string]$Exe = 'target/release/rustyfiles.exe',
    [string]$OutputDir = 'dock-notification-smoke',
    [switch]$RequireInteractive,
    [switch]$RequireFlash,
    [switch]$ObserveSuppressedSignals
)

$ErrorActionPreference = 'Stop'
$Exe = (Resolve-Path -LiteralPath $Exe).Path
$OutputDir = (New-Item -ItemType Directory -Path $OutputDir -Force).FullName

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class DockSmokeNative {
    public struct Rect {
        public int Left, Top, Right, Bottom;
        public int Width { get { return Right - Left; } }
        public int Height { get { return Bottom - Top; } }
    }
    public sealed class WindowInfo {
        public long Handle;
        public uint Dpi;
        public Rect Bounds, Client;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct FlashInfo {
        public uint Size;
        public IntPtr Window;
        public uint Flags, Count, Timeout;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct Message {
        public IntPtr Window;
        public uint Id;
        public UIntPtr WParam;
        public IntPtr LParam;
        public uint Time;
        public int X, Y;
        public uint Private;
    }
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
    struct NotifyIconData {
        public uint Size;
        public IntPtr Window;
        public uint Id, Flags, Callback;
        public IntPtr Icon;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst=128)] public string Tip;
        public uint State, StateMask;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst=256)] public string Info;
        public uint TimeoutOrVersion;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst=64)] public string Title;
        public uint InfoFlags;
        public Guid Guid;
        public IntPtr BalloonIcon;
    }

    delegate bool EnumProc(IntPtr window, IntPtr data);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc callback, IntPtr data);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint pid);
    [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr window);
    [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr window, out Rect rect);
    [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr window, out Rect rect);
    [DllImport("user32.dll")] static extern bool SystemParametersInfoW(uint action, uint arg, out Rect rect, uint flags);
    [DllImport("user32.dll")] static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint access);
    [DllImport("user32.dll")] static extern bool CloseDesktop(IntPtr desktop);
    [DllImport("user32.dll", CharSet=CharSet.Unicode, ExactSpelling=true)]
    static extern bool GetUserObjectInformationW(IntPtr obj, int index, StringBuilder value, uint bytes, out uint needed);
    [DllImport("user32.dll", CharSet=CharSet.Unicode, ExactSpelling=true)]
    static extern IntPtr CreateWindowExW(uint exStyle, string cls, string title, uint style, int x, int y, int w, int h,
                                        IntPtr owner, IntPtr menu, IntPtr module, IntPtr param);
    [DllImport("user32.dll")] public static extern bool DestroyWindow(IntPtr window);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern bool ShowWindow(IntPtr window, int command);
    [DllImport("user32.dll")] static extern bool FlashWindowEx(ref FlashInfo info);
    [DllImport("user32.dll")] static extern IntPtr LoadIconW(IntPtr module, IntPtr iconName);
    [DllImport("user32.dll")] static extern bool PeekMessageW(out Message msg, IntPtr window, uint min, uint max, uint remove);
    [DllImport("user32.dll")] static extern bool TranslateMessage(ref Message msg);
    [DllImport("user32.dll")] static extern IntPtr DispatchMessageW(ref Message msg);
    [DllImport("shell32.dll")] static extern int SHQueryUserNotificationState(out uint state);
    [DllImport("shell32.dll", CharSet=CharSet.Unicode, ExactSpelling=true)]
    static extern bool Shell_NotifyIconW(uint message, ref NotifyIconData data);

    public static string InputDesktopName() {
        IntPtr desktop = OpenInputDesktop(0, false, 1);
        if (desktop == IntPtr.Zero) return "";
        try {
            var name = new StringBuilder(128);
            uint needed;
            return GetUserObjectInformationW(desktop, 2, name, 256, out needed) ? name.ToString() : "";
        } finally { CloseDesktop(desktop); }
    }

    public static Rect PrimaryWorkArea() {
        SetThreadDpiAwarenessContext(new IntPtr(-4));
        Rect rect;
        return SystemParametersInfoW(0x0030, 0, out rect, 0) ? rect : new Rect();
    }

    public static WindowInfo[] VisibleWindows(uint processId) {
        SetThreadDpiAwarenessContext(new IntPtr(-4));
        var result = new List<WindowInfo>();
        EnumWindows((window, unused) => {
            uint pid;
            GetWindowThreadProcessId(window, out pid);
            Rect bounds, client;
            if (pid == processId && IsWindowVisible(window) && GetWindowRect(window, out bounds) && GetClientRect(window, out client)) {
                result.Add(new WindowInfo { Handle = window.ToInt64(), Dpi = GetDpiForWindow(window), Bounds = bounds, Client = client });
            }
            return true;
        }, IntPtr.Zero);
        return result.ToArray();
    }

    public static int NotificationState() {
        uint state;
        return SHQueryUserNotificationState(out state) == 0 ? (int)state : -1;
    }

    public static IntPtr MakeBackgroundFixture(Rect work) {
        IntPtr window = CreateWindowExW(0x00040000, "STATIC", "RustyFiles Dock smoke fixture", 0x00CF0000,
                                       work.Left + 32, work.Top + 96, 320, 160, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
        if (window != IntPtr.Zero) ShowWindow(window, 4);
        return window;
    }

    public static IntPtr MakeTrayFixture(Rect work, bool visible) {
        if (visible) return MakeBackgroundFixture(work);
        return CreateWindowExW(0x00000080, "STATIC", "RustyFiles hidden tray smoke fixture", 0x80000000,
                               work.Left + 32, work.Top + 96, 320, 160, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
    }

    public static bool TrayIcon(IntPtr window, uint message) {
        var data = new NotifyIconData {
            Size = (uint)Marshal.SizeOf<NotifyIconData>(), Window = window, Id = 1,
            Tip = "RustyFiles smoke test", Info = "Synthetic notification from a Windows CI fixture.",
            Title = "RustyFiles smoke test", InfoFlags = 0x81 // NIIF_INFO | NIIF_RESPECT_QUIET_TIME
        };
        if (message == 0) {
            data.Flags = 0x7; // NIF_MESSAGE | NIF_ICON | NIF_TIP
            data.Callback = 0x802A;
            data.Icon = LoadIconW(IntPtr.Zero, new IntPtr(32512));
        } else if (message == 1) {
            data.Flags = 0x10; // NIF_INFO
        }
        return Shell_NotifyIconW(message, ref data);
    }

    public static bool FlashBackgroundFixture(IntPtr window) {
        if (window == IntPtr.Zero || !IsWindowVisible(window) || window == GetForegroundWindow()) return false;
        var info = new FlashInfo { Size = (uint)Marshal.SizeOf<FlashInfo>(), Window = window, Flags = 2, Count = 4 };
        // The return value is the preceding caption state. The shell event is the observable result.
        FlashWindowEx(ref info);
        return true;
    }

    public static void PumpMessages() {
        Message msg;
        while (PeekMessageW(out msg, IntPtr.Zero, 0, 0, 1)) {
            TranslateMessage(ref msg);
            DispatchMessageW(ref msg);
        }
    }
}
'@

function Get-DockPipes {
    foreach ($path in [IO.Directory]::GetFiles('\\.\pipe\')) {
        $name = [IO.Path]::GetFileName($path)
        if ($name -like 'rustyfiles-dock-*') { $name }
    }
}

function Send-DockCommand([string]$Pipe, [string]$Command) {
    $client = [IO.Pipes.NamedPipeClientStream]::new('.', $Pipe, [IO.Pipes.PipeDirection]::Out)
    try {
        $client.Connect(1500)
        $bytes = [Text.Encoding]::UTF8.GetBytes("$Command`n")
        $client.Write($bytes, 0, $bytes.Length)
        $client.Flush()
    } finally {
        $client.Dispose()
    }
}

function Wait-For([int]$Seconds, [scriptblock]$Probe) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {
        [DockSmokeNative]::PumpMessages()
        $value = & $Probe
        if ($value) { return $value }
        Start-Sleep -Milliseconds 75
    } while ($clock.Elapsed.TotalSeconds -lt $Seconds)
}

function Find-Banner([uint32]$ProcessId, [long[]]$Existing, $WorkArea) {
    foreach ($window in [DockSmokeNative]::VisibleWindows($ProcessId)) {
        if ($window.Handle -in $Existing -or $window.Dpi -eq 0) { continue }
        $scale = $window.Dpi / 96.0
        $gap = [Math]::Round(12 * $scale)
        $width = [Math]::Min([Math]::Round(312 * $scale), $WorkArea.Width - 2 * $gap)
        $height = [Math]::Min([Math]::Round(64 * $scale), $WorkArea.Height - 2 * $gap)
        $bounds = $window.Bounds
        $tolerance = [Math]::Max(4, [Math]::Round(4 * $scale))
        $sizeMatches = [Math]::Abs($window.Client.Width - $width) -le $tolerance -and
                       [Math]::Abs($window.Client.Height - $height) -le $tolerance
        $placementMatches = [Math]::Abs($bounds.Right - ($WorkArea.Right - $gap)) -le $tolerance -and
                            [Math]::Abs($bounds.Top - ($WorkArea.Top + $gap)) -le $tolerance
        if ($sizeMatches -and $placementMatches) {
            return [ordered]@{
                hwnd = $window.Handle
                dpi = $window.Dpi
                x = $bounds.Left
                y = $bounds.Top
                width = $window.Client.Width
                height = $window.Client.Height
            }
        }
    }
}

function Get-BannerLogCount([string]$Event, [string]$Source) {
    if (-not (Test-Path -LiteralPath $log)) { return 0 }
    $text = Get-Content -LiteralPath $log -Raw
    $pattern = '(?m)dock banner: ' + [regex]::Escape("$Event $Source") + '\s*$'
    [regex]::Matches([string]$text, $pattern).Count
}

function Get-BannerSuppressionStates([string]$Source) {
    if (-not (Test-Path -LiteralPath $log)) { return }
    $text = Get-Content -LiteralPath $log -Raw
    $pattern = '(?m)dock banner: Windows suppressed ' + [regex]::Escape($Source) + ' \(state (\d+)\)\s*$'
    foreach ($entry in [regex]::Matches([string]$text, $pattern)) { [int]$entry.Groups[1].Value }
}

function Observe-SuppressedSignal([string]$Source, [int]$ReceivedBefore, [int]$SuppressedBefore, [int]$ShownBefore) {
    $evidence = Wait-For 8 {
        if ((Get-BannerLogCount 'shown' $Source) -gt $ShownBefore -or (Find-Banner $dock.Id $usualWindows $work)) {
            throw "The Dock showed a $Source banner during the suppression check."
        }
        $received = (Get-BannerLogCount 'received' $Source) - $ReceivedBefore
        $states = @(Get-BannerSuppressionStates $Source)
        if ($received -gt 0 -and $states.Count -gt $SuppressedBefore) {
            [ordered]@{ status = 'received-and-suppressed'; received = $received; windowsState = $states[-1] }
        }
    }
    if ($evidence) { return $evidence }
    $received = (Get-BannerLogCount 'received' $Source) - $ReceivedBefore
    if ($received -gt 0) {
        return [ordered]@{ status = 'received-without-windows-suppression-evidence'; received = $received; windowsState = $null }
    }
    [ordered]@{ status = 'signal-not-observed'; received = 0; windowsState = $null }
}

function Wait-ForBanner([string]$Source, [int]$ShownBefore) {
    Wait-For 8 {
        $banner = Find-Banner $dock.Id $usualWindows $work
        if ($banner -and (Get-BannerLogCount 'shown' $Source) -gt $ShownBefore) { $banner }
    }
}

function Wait-ForBannerClose($Banner) {
    $closed = Wait-For 9 {
        -not (@([DockSmokeNative]::VisibleWindows($dock.Id) | ForEach-Object { $_.Handle }) -contains $Banner.hwnd)
    }
    if (-not $closed) { throw 'A Dock notification stayed visible past its timeout.' }
}

function Invoke-TrayBalloon([bool]$Visible) {
    $source = 'TrayBalloon'
    $outcome = [ordered]@{ status = 'not-started'; ownerVisible = $Visible; banner = $null; suppression = $null }
    $state = [DockSmokeNative]::NotificationState()
    $observeSuppression = $ObserveSuppressedSignals -and $state -ne 5
    if ($state -ne 5 -and -not $observeSuppression) {
        $outcome.status = "suppressed-by-windows-state-$state"
        return $outcome
    }
    $owner = [DockSmokeNative]::MakeTrayFixture($work, $Visible)
    if ($owner -eq [IntPtr]::Zero) {
        $outcome.status = 'fixture-unavailable'
        return $outcome
    }
    try {
        if (-not [DockSmokeNative]::TrayIcon($owner, 0)) {
            $outcome.status = 'shell-declined-add'
            return $outcome
        }
        Start-Sleep -Milliseconds 350
        [DockSmokeNative]::PumpMessages()
        $shownBefore = Get-BannerLogCount 'shown' $source
        $receivedBefore = Get-BannerLogCount 'received' $source
        $suppressedBefore = @(Get-BannerSuppressionStates $source).Count
        if (-not [DockSmokeNative]::TrayIcon($owner, 1)) {
            $outcome.status = 'shell-declined-balloon'
            return $outcome
        }
        if ($observeSuppression) {
            $outcome.suppression = Observe-SuppressedSignal $source $receivedBefore $suppressedBefore $shownBefore
            $outcome.status = $outcome.suppression.status
            return $outcome
        }
        $outcome.banner = Wait-ForBanner $source $shownBefore
        if (-not $outcome.banner) {
            if ((Get-BannerLogCount 'received' $source) -gt $receivedBefore) {
                throw "The Dock received TrayBalloon (owner visible=$Visible), but no matching banner window was observed."
            }
            $outcome.status = 'tray-signal-not-observed'
            return $outcome
        }
        $outcome.status = 'passed'
        Wait-ForBannerClose $outcome.banner
        return $outcome
    } finally {
        [void][DockSmokeNative]::TrayIcon($owner, 2)
        [void][DockSmokeNative]::DestroyWindow($owner)
    }
}

$session = (Get-Process -Id $PID).SessionId
$desktop = [DockSmokeNative]::InputDesktopName()
$work = [DockSmokeNative]::PrimaryWorkArea()
$report = [ordered]@{
    status = 'running'
    session = $session
    interactive = [Environment]::UserInteractive
    inputDesktop = $desktop
    workArea = @{ left = $work.Left; top = $work.Top; right = $work.Right; bottom = $work.Bottom }
    notificationState = [DockSmokeNative]::NotificationState()
    observeSuppressedSignals = [bool]$ObserveSuppressedSignals
    preview = $null
    flashStatus = 'pending'
    flash = $null
    flashSuppression = $null
    trayHidden = $null
    trayVisible = $null
}
$dock = $null
$pipe = $null
$fixture = [IntPtr]::Zero
$config = Join-Path $OutputDir ('config-' + [Guid]::NewGuid().ToString('N'))
$log = Join-Path $config 'rustyfiles.log'
$envNames = @('RUSTYFILES_CONFIG_DIR', 'RUSTYFILES_DOCK_TEST', 'RUSTYFILES_TOASTS_FAKE', 'RUSTYFILES_TRAY_NO_START_BROADCAST', 'RUST_LOG')
$oldEnv = @{}
foreach ($name in $envNames) { $oldEnv[$name] = [Environment]::GetEnvironmentVariable($name) }

try {
    if ($session -eq 0 -or -not $report.interactive -or $desktop -ne 'Default' -or $work.Width -lt 400 -or $work.Height -lt 200) {
        $report.status = 'skipped-no-interactive-desktop'
        $message = "Dock GUI smoke needs an unlocked interactive desktop. Session=$session, desktop='$desktop', work area=$($work.Width)x$($work.Height)."
        if ($RequireInteractive -or $RequireFlash) { throw $message }
        Write-Warning $message
        return
    }

    New-Item -ItemType Directory -Path $config | Out-Null
    @'
dock_enabled = true
dock_one_switch = true
dock_reserve = false
dock_autohide = false
dock_all_monitors = false
shell_desktop_cover = false
shell_win_key = false
shell_own_switcher = false
shell_hide_taskbar = false
shell_tray_host = true
'@ | Set-Content -LiteralPath (Join-Path $config 'settings.toml') -Encoding utf8

    $env:RUSTYFILES_CONFIG_DIR = $config
    $env:RUSTYFILES_DOCK_TEST = '1'
    $env:RUSTYFILES_TOASTS_FAKE = 'empty'
    $env:RUSTYFILES_TRAY_NO_START_BROADCAST = '1'
    $env:RUST_LOG = 'info,rf_win::dock::attention=debug,rf_app::dock::attention_popup=debug'

    $oldPipes = @(Get-DockPipes)
    $dock = Start-Process -FilePath $Exe -ArgumentList '--dock' -PassThru
    $pipe = Wait-For 20 {
        if ($dock.HasExited) { throw "Dock exited during startup with code $($dock.ExitCode)." }
        $newPipes = @(Get-DockPipes | Where-Object { $_ -notin $oldPipes })
        if ($newPipes.Count -gt 1) { throw 'More than one new Dock pipe appeared during startup.' }
        if ($newPipes.Count -eq 1) { $newPipes[0] }
    }
    if (-not $pipe) { throw 'Dock command pipe did not become available.' }
    $islands = Wait-For 20 { @([DockSmokeNative]::VisibleWindows($dock.Id)) | Select-Object -First 1 }
    if (-not $islands) { throw 'Dock did not show a visible window.' }
    Start-Sleep -Milliseconds 300
    [long[]]$usualWindows = @([DockSmokeNative]::VisibleWindows($dock.Id) | ForEach-Object { $_.Handle })

    $shownBefore = Get-BannerLogCount 'shown' 'Preview'
    Send-DockCommand $pipe 'notification-preview'
    $report.preview = Wait-ForBanner 'Preview' $shownBefore
    if (-not $report.preview) {
        $report['previewWindows'] = @([DockSmokeNative]::VisibleWindows($dock.Id))
        throw 'The notification-preview command did not show an upper-right Dock banner with the expected DPI-scaled client size.'
    }
    Write-Host "Dock preview appeared at $($report.preview.x),$($report.preview.y), client $($report.preview.width)x$($report.preview.height)."
    Wait-ForBannerClose $report.preview

    $report.notificationState = [DockSmokeNative]::NotificationState()
    $observeFlashSuppression = $ObserveSuppressedSignals -and $report.notificationState -ne 5
    if ($report.notificationState -eq 5 -or $observeFlashSuppression) {
        $fixture = [DockSmokeNative]::MakeBackgroundFixture($work)
        [DockSmokeNative]::PumpMessages()
        $shownBefore = Get-BannerLogCount 'shown' 'Flash'
        $receivedBefore = Get-BannerLogCount 'received' 'Flash'
        $suppressedBefore = @(Get-BannerSuppressionStates 'Flash').Count
        if ([DockSmokeNative]::FlashBackgroundFixture($fixture)) {
            if ($observeFlashSuppression) {
                $report.flashSuppression = Observe-SuppressedSignal 'Flash' $receivedBefore $suppressedBefore $shownBefore
                $report.flashStatus = $report.flashSuppression.status
            } else {
                $report.flash = Wait-ForBanner 'Flash' $shownBefore
                $report.flashStatus = if ($report.flash) { 'passed' } else { 'banner-not-observed' }
            }
        } else {
            $report.flashStatus = 'fixture-unavailable'
        }
    } else {
        $report.flashStatus = 'suppressed-by-windows-state'
    }
    if ($report.flash) {
        Write-Host 'A real background-window FlashWindowEx signal displayed a Dock banner.'
        Wait-ForBannerClose $report.flash
    } elseif ($report.flashStatus -eq 'received-and-suppressed') {
        Write-Host "The Dock received FlashWindowEx and respected Windows notification state $($report.flashSuppression.windowsState)."
    } else {
        $message = "FlashWindowEx result: $($report.flashStatus). Notification state=$($report.notificationState), fixture HWND=$($fixture.ToInt64())."
        if ($RequireFlash) { throw $message }
        Write-Warning $message
    }
    if ($fixture -ne [IntPtr]::Zero) {
        [void][DockSmokeNative]::DestroyWindow($fixture)
        $fixture = [IntPtr]::Zero
    }

    $report.trayHidden = Invoke-TrayBalloon $false
    $report.trayVisible = Invoke-TrayBalloon $true
    Write-Host "TrayBalloon smoke status (hidden, visible): $($report.trayHidden.status), $($report.trayVisible.status)."
    $report.status = 'passed'
} catch {
    $report.status = 'failed'
    $report['error'] = $_.Exception.Message
    throw
} finally {
    if ($fixture -ne [IntPtr]::Zero) { [void][DockSmokeNative]::DestroyWindow($fixture) }
    if ($dock -and -not $dock.HasExited) {
        if ($pipe) {
            try { Send-DockCommand $pipe 'stop' } catch { Write-Warning "Could not stop Dock through its pipe: $_" }
        }
        if (-not $dock.WaitForExit(3000)) { Stop-Process -Id $dock.Id -Force -ErrorAction SilentlyContinue }
    }
    if (Test-Path -LiteralPath $log) {
        Copy-Item -LiteralPath $log -Destination (Join-Path $OutputDir 'rustyfiles.log') -Force
    }
    $report | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $OutputDir 'result.json') -Encoding utf8
    foreach ($name in $envNames) { [Environment]::SetEnvironmentVariable($name, $oldEnv[$name]) }
}
