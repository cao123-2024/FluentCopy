[CmdletBinding()]
param(
  [string] $ArtifactRoot = '',
  [string] $AppPath = '',
  # A parent on another drive exercises Explorer's default drag-to-copy behavior.
  [string] $DestinationRoot = '',
  [switch] $StaticCheck
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($PSVersionTable.PSEdition -ne 'Core' -or $PSVersionTable.PSVersion.Major -lt 7) {
  throw 'This validation requires PowerShell 7 or newer.'
}

Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class FluentCopyDragE2E {
  public delegate bool EnumProc(IntPtr handle, IntPtr data);

  [StructLayout(LayoutKind.Sequential)]
  public struct POINT {
    public int X;
    public int Y;
  }

  [StructLayout(LayoutKind.Sequential)]
  public struct RECT {
    public int Left;
    public int Top;
    public int Right;
    public int Bottom;
  }

  [StructLayout(LayoutKind.Sequential)]
  public struct MOUSEINPUT {
    public int dx;
    public int dy;
    public uint mouseData;
    public uint dwFlags;
    public uint time;
    public UIntPtr dwExtraInfo;
  }

  [StructLayout(LayoutKind.Explicit)]
  public struct INPUTUNION {
    [FieldOffset(0)] public MOUSEINPUT mouse;
  }

  [StructLayout(LayoutKind.Sequential)]
  public struct INPUT {
    public uint type;
    public INPUTUNION data;
  }

  private const uint INPUT_MOUSE = 0;
  private const uint MOUSEEVENTF_MOVE = 0x0001;
  private const uint MOUSEEVENTF_LEFTDOWN = 0x0002;
  private const uint MOUSEEVENTF_LEFTUP = 0x0004;
  private const uint MOUSEEVENTF_ABSOLUTE = 0x8000;
  private const uint MOUSEEVENTF_VIRTUALDESK = 0x4000;
  private const int SM_XVIRTUALSCREEN = 76;
  private const int SM_YVIRTUALSCREEN = 77;
  private const int SM_CXVIRTUALSCREEN = 78;
  private const int SM_CYVIRTUALSCREEN = 79;

  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc callback, IntPtr data);
  [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr parent, EnumProc callback, IntPtr data);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr handle, out uint processId);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetClassName(IntPtr handle, StringBuilder value, int count);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(POINT point);
  [DllImport("user32.dll")] public static extern IntPtr GetAncestor(IntPtr handle, uint flags);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr handle);
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr handle);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr handle, int command);
  [DllImport("user32.dll")] public static extern IntPtr SetFocus(IntPtr handle);
  [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint first, uint second, bool attach);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr handle, uint message, IntPtr wParam, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr handle, IntPtr insertAfter, int x, int y, int width, int height, uint flags);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr handle, out RECT rect);
  [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr handle);
  [DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT point);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern short GetAsyncKeyState(int virtualKey);
  [DllImport("user32.dll")] private static extern int GetSystemMetrics(int index);
  [DllImport("user32.dll", SetLastError = true)] private static extern uint SendInput(uint count, INPUT[] inputs, int size);
  [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
  [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] public static extern IntPtr OpenEvent(uint access, bool inherit, string name);
  [DllImport("kernel32.dll")] public static extern bool CloseHandle(IntPtr handle);
  [DllImport("shcore.dll")] public static extern int SetProcessDpiAwareness(int awareness);
  [DllImport("user32.dll")] public static extern uint GetClipboardSequenceNumber();

  public static void SendAbsoluteMove(int x, int y) {
    int left = GetSystemMetrics(SM_XVIRTUALSCREEN);
    int top = GetSystemMetrics(SM_YVIRTUALSCREEN);
    int width = Math.Max(2, GetSystemMetrics(SM_CXVIRTUALSCREEN));
    int height = Math.Max(2, GetSystemMetrics(SM_CYVIRTUALSCREEN));
    int normalizedX = (int)Math.Round((x - left) * 65535.0 / (width - 1));
    int normalizedY = (int)Math.Round((y - top) * 65535.0 / (height - 1));
    SendMouse(normalizedX, normalizedY, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
  }

  public static void SendLeftDown() {
    SendMouse(0, 0, MOUSEEVENTF_LEFTDOWN);
  }

  public static void SendLeftUp() {
    SendMouse(0, 0, MOUSEEVENTF_LEFTUP);
  }

  private static void SendMouse(int x, int y, uint flags) {
    INPUT input = new INPUT {
      type = INPUT_MOUSE,
      data = new INPUTUNION {
        mouse = new MOUSEINPUT {
          dx = x,
          dy = y,
          mouseData = 0,
          dwFlags = flags,
          time = 0,
          dwExtraInfo = UIntPtr.Zero
        }
      }
    };
    if (SendInput(1, new[] { input }, Marshal.SizeOf<INPUT>()) != 1) {
      throw new Win32Exception(Marshal.GetLastWin32Error(), "SendInput failed");
    }
  }
}
'@

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

if ($StaticCheck) {
  Write-Output '[STATIC] PowerShell parsed and native/UI Automation bindings compiled.'
  return
}

if ([Threading.Thread]::CurrentThread.GetApartmentState() -ne [Threading.ApartmentState]::STA) {
  throw 'Explorer drag validation must run in an STA PowerShell process (pwsh.exe -Sta).'
}

# UI Automation reports screen coordinates. Make this process system-DPI-aware before
# using those coordinates with SendInput; failure only means the current host set it first.
try { [void][FluentCopyDragE2E]::SetProcessDpiAwareness(1) } catch {}

function Wait-Condition {
  param(
    [Parameter(Mandatory)] [scriptblock] $Condition,
    [Parameter(Mandatory)] [string] $Message,
    [int] $Seconds = 15,
    [int] $PollMilliseconds = 120
  )

  $deadline = [DateTime]::UtcNow.AddSeconds($Seconds)
  do {
    if (& $Condition) { return }
    Start-Sleep -Milliseconds $PollMilliseconds
  } while ([DateTime]::UtcNow -lt $deadline)
  throw $Message
}

function Resolve-FastCopyExecutable {
  $candidates = [Collections.Generic.List[string]]::new()
  if ($env:FLUENTCOPY_FASTCOPY_EXE) { [void]$candidates.Add($env:FLUENTCOPY_FASTCOPY_EXE) }
  if ($env:USERPROFILE) { [void]$candidates.Add((Join-Path $env:USERPROFILE 'FastCopy\FastCopy.exe')) }
  if ($env:ProgramFiles) { [void]$candidates.Add((Join-Path $env:ProgramFiles 'FastCopy\FastCopy.exe')) }
  if (${env:ProgramFiles(x86)}) { [void]$candidates.Add((Join-Path ${env:ProgramFiles(x86)} 'FastCopy\FastCopy.exe')) }
  foreach ($candidate in $candidates) {
    if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
      return [IO.Path]::GetFullPath($candidate)
    }
  }
  throw 'FastCopy.exe was not found. Set FLUENTCOPY_FASTCOPY_EXE before running this E2E test.'
}

function Get-ExplorerProcesses {
  $currentSession = (Get-Process -Id $PID).SessionId
  return @(Get-Process explorer -ErrorAction SilentlyContinue | Where-Object SessionId -eq $currentSession)
}

function Get-HookInventory {
  param([switch] $RequireInspectable)

  $hooks = [Collections.Generic.List[object]]::new()
  $failures = [Collections.Generic.List[string]]::new()
  foreach ($process in Get-ExplorerProcesses) {
    try {
      $process.Refresh()
      foreach ($module in $process.Modules | Where-Object ModuleName -eq 'fluent_hook.dll') {
        [void]$hooks.Add([pscustomobject]@{
          ProcessId = $process.Id
          Path = $module.FileName
        })
      }
    } catch {
      [void]$failures.Add("PID $($process.Id): $($_.Exception.Message)")
    }
  }
  if ($RequireInspectable -and $failures.Count) {
    throw "Could not inspect every Explorer process: $($failures -join '; ')"
  }
  return @($hooks)
}

function Test-HookReadyEvent {
  param(
    [Parameter(Mandatory)] [uint32] $ProcessId,
    [Parameter(Mandatory)] [string] $Version
  )

  $handle = [FluentCopyDragE2E]::OpenEvent(0x00100000, $false, "Local\FluentCopyHookReady-$Version-$ProcessId")
  if ($handle -eq [IntPtr]::Zero) { return $false }
  try { return $true } finally { [void][FluentCopyDragE2E]::CloseHandle($handle) }
}

function Get-WindowProcessId {
  param([Parameter(Mandatory)] [IntPtr] $Handle)
  $windowPid = [uint32]0
  [void][FluentCopyDragE2E]::GetWindowThreadProcessId($Handle, [ref]$windowPid)
  return $windowPid
}

function Focus-Window {
  param([Parameter(Mandatory)] [IntPtr] $Handle)

  $currentThread = [FluentCopyDragE2E]::GetCurrentThreadId()
  $unused = [uint32]0
  $targetThread = [FluentCopyDragE2E]::GetWindowThreadProcessId($Handle, [ref]$unused)
  $foreground = [FluentCopyDragE2E]::GetForegroundWindow()
  $foregroundThread = if ($foreground -ne [IntPtr]::Zero) {
    [FluentCopyDragE2E]::GetWindowThreadProcessId($foreground, [ref]$unused)
  } else { 0 }
  $targetAttached = $false
  $foregroundAttached = $false
  try {
    if ($targetThread -and $targetThread -ne $currentThread) {
      $targetAttached = [FluentCopyDragE2E]::AttachThreadInput($currentThread, $targetThread, $true)
    }
    if ($foregroundThread -and $foregroundThread -ne $currentThread -and $foregroundThread -ne $targetThread) {
      $foregroundAttached = [FluentCopyDragE2E]::AttachThreadInput($currentThread, $foregroundThread, $true)
    }
    [void][FluentCopyDragE2E]::ShowWindow($Handle, 5)
    [void][FluentCopyDragE2E]::BringWindowToTop($Handle)
    [void][FluentCopyDragE2E]::SetForegroundWindow($Handle)
    [void][FluentCopyDragE2E]::SetFocus($Handle)
  } finally {
    if ($foregroundAttached) { [void][FluentCopyDragE2E]::AttachThreadInput($currentThread, $foregroundThread, $false) }
    if ($targetAttached) { [void][FluentCopyDragE2E]::AttachThreadInput($currentThread, $targetThread, $false) }
  }
  Wait-Condition { [FluentCopyDragE2E]::GetForegroundWindow() -eq $Handle } "Window $Handle did not become foreground" 4
}

function Find-ExplorerWindow {
  param(
    [Parameter(Mandatory)] [object] $Shell,
    [Parameter(Mandatory)] [string] $Path
  )

  $target = [IO.Path]::GetFullPath($Path).TrimEnd('\')
  $script:matchedExplorerWindow = $null
  Wait-Condition {
    foreach ($window in $Shell.Windows()) {
      try {
        $localPath = [Uri]::UnescapeDataString(([Uri]$window.LocationURL).LocalPath).TrimEnd('\')
        if ($localPath.Equals($target, [StringComparison]::OrdinalIgnoreCase)) {
          $script:matchedExplorerWindow = $window
          return $true
        }
      } catch {}
    }
    return $false
  } "Explorer did not open $Path" 12
  return $script:matchedExplorerWindow
}

function Open-ExplorerWindow {
  param(
    [Parameter(Mandatory)] [object] $Shell,
    [Parameter(Mandatory)] [string] $Path
  )

  Start-Process explorer.exe -ArgumentList ([IO.Path]::GetFullPath($Path))
  return Find-ExplorerWindow $Shell $Path
}

function Set-TestWindowLayout {
  param(
    [Parameter(Mandatory)] [IntPtr] $SourceHandle,
    [Parameter(Mandatory)] [IntPtr] $DestinationHandle,
    [Parameter(Mandatory)] [FluentCopyDragE2E+POINT] $OriginalCursor
  )

  $screenPoint = [Drawing.Point]::new($OriginalCursor.X, $OriginalCursor.Y)
  $working = [Windows.Forms.Screen]::FromPoint($screenPoint).WorkingArea
  $gap = 18
  $width = [Math]::Floor(($working.Width - $gap) / 2)
  if ($width -lt 520 -or $working.Height -lt 520) {
    throw "The active display work area is too small for deterministic Explorer drag testing: $($working.Width)x$($working.Height)"
  }
  $height = [Math]::Min(760, $working.Height)
  $top = $working.Top + [Math]::Max(0, [Math]::Floor(($working.Height - $height) / 2))
  if (-not [FluentCopyDragE2E]::SetWindowPos($SourceHandle, [IntPtr]::Zero, $working.Left, $top, $width, $height, 0x0044)) {
    throw 'Could not position the source Explorer window.'
  }
  if (-not [FluentCopyDragE2E]::SetWindowPos($DestinationHandle, [IntPtr]::Zero, $working.Left + $width + $gap, $top, $width, $height, 0x0044)) {
    throw 'Could not position the destination Explorer window.'
  }
  Start-Sleep -Milliseconds 400
}

function Get-ShellViewRectangle {
  param([Parameter(Mandatory)] [IntPtr] $WindowHandle)

  $script:shellViewHandle = [IntPtr]::Zero
  $callback = [FluentCopyDragE2E+EnumProc]{
    param($handle, $unused)
    $className = [Text.StringBuilder]::new(128)
    [void][FluentCopyDragE2E]::GetClassName($handle, $className, $className.Capacity)
    if ($className.ToString() -eq 'SHELLDLL_DefView') {
      $script:shellViewHandle = $handle
      return $false
    }
    return $true
  }
  [void][FluentCopyDragE2E]::EnumChildWindows($WindowHandle, $callback, [IntPtr]::Zero)
  if ($script:shellViewHandle -eq [IntPtr]::Zero) { throw 'Explorer Shell view was not found.' }
  $rectangle = [FluentCopyDragE2E+RECT]::new()
  if (-not [FluentCopyDragE2E]::GetWindowRect($script:shellViewHandle, [ref]$rectangle)) {
    throw 'Could not obtain the destination Shell view screen rectangle.'
  }
  if (($rectangle.Right - $rectangle.Left) -lt 100 -or ($rectangle.Bottom - $rectangle.Top) -lt 100) {
    throw 'Destination Shell view has an invalid screen rectangle.'
  }
  return $rectangle
}

function Get-SourceItemPoint {
  param(
    [Parameter(Mandatory)] [object] $ExplorerWindow,
    [Parameter(Mandatory)] [string] $SourcePath
  )

  $fileName = [IO.Path]::GetFileName($SourcePath)
  $baseName = [IO.Path]::GetFileNameWithoutExtension($SourcePath)
  $folderItem = $ExplorerWindow.Document.Folder.ParseName($fileName)
  if (-not $folderItem) { throw "Explorer could not resolve the source item $fileName." }
  # SVSI_SELECT | SVSI_DESELECTOTHERS | SVSI_ENSUREVISIBLE | SVSI_FOCUSED.
  $ExplorerWindow.Document.SelectItem($folderItem, 29)
  Focus-Window ([IntPtr]$ExplorerWindow.HWND)
  Start-Sleep -Milliseconds 250

  $root = [Windows.Automation.AutomationElement]::FromHandle([IntPtr]$ExplorerWindow.HWND)
  $condition = [Windows.Automation.PropertyCondition]::new(
    [Windows.Automation.AutomationElement]::ControlTypeProperty,
    [Windows.Automation.ControlType]::ListItem
  )
  $items = $root.FindAll([Windows.Automation.TreeScope]::Descendants, $condition)
  $match = $null
  for ($index = 0; $index -lt $items.Count; $index++) {
    $candidate = $items.Item($index)
    $candidateName = $candidate.Current.Name
    if ($candidateName.Equals($fileName, [StringComparison]::OrdinalIgnoreCase) -or
        $candidateName.Equals($baseName, [StringComparison]::OrdinalIgnoreCase)) {
      $match = $candidate
      break
    }
  }
  if (-not $match) {
    for ($index = 0; $index -lt $items.Count; $index++) {
      $candidate = $items.Item($index)
      $pattern = $null
      if ($candidate.TryGetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern, [ref]$pattern) -and
          ([Windows.Automation.SelectionItemPattern]$pattern).Current.IsSelected) {
        $match = $candidate
        break
      }
    }
  }
  if (-not $match) { throw "UI Automation could not locate the selected source ListItem $fileName." }

  $scrollPattern = $null
  if ($match.TryGetCurrentPattern([Windows.Automation.ScrollItemPattern]::Pattern, [ref]$scrollPattern)) {
    ([Windows.Automation.ScrollItemPattern]$scrollPattern).ScrollIntoView()
    Start-Sleep -Milliseconds 150
  }
  $bounds = $match.Current.BoundingRectangle
  if ($match.Current.IsOffscreen -or $bounds.Width -lt 8 -or $bounds.Height -lt 8) {
    throw "Source ListItem $fileName is not visible or has invalid UI Automation bounds."
  }
  return [FluentCopyDragE2E+POINT]@{
    X = [int][Math]::Round($bounds.Left + [Math]::Min(32.0, $bounds.Width / 2.0))
    Y = [int][Math]::Round($bounds.Top + ($bounds.Height / 2.0))
  }
}

function Assert-NoDragModifiers {
  foreach ($entry in @(
    @{ Key = 1; Name = 'left mouse button' },
    @{ Key = 16; Name = 'Shift' },
    @{ Key = 17; Name = 'Ctrl' },
    @{ Key = 18; Name = 'Alt' }
  )) {
    if (([FluentCopyDragE2E]::GetAsyncKeyState($entry.Key) -band 0x8000) -ne 0) {
      throw "Cannot start deterministic drag while $($entry.Name) is held."
    }
  }
}

function Wait-DragPointOnWindow {
  param(
    [Parameter(Mandatory)] [FluentCopyDragE2E+POINT] $Point,
    [Parameter(Mandatory)] [IntPtr] $ExpectedWindow,
    [Parameter(Mandatory)] [string] $Role
  )

  Wait-Condition {
    $hit = [FluentCopyDragE2E]::WindowFromPoint($Point)
    $hit -ne [IntPtr]::Zero -and
      [FluentCopyDragE2E]::GetAncestor($hit, 2) -eq $ExpectedWindow # GA_ROOT
  } "The $Role drag point ($($Point.X), $($Point.Y)) is covered or outside its intended Explorer window." 4
}

function Invoke-SegmentedMouseDrag {
  param(
    [Parameter(Mandatory)] [FluentCopyDragE2E+POINT] $Start,
    [Parameter(Mandatory)] [FluentCopyDragE2E+POINT] $End
  )

  Assert-NoDragModifiers
  [FluentCopyDragE2E]::SendAbsoluteMove($Start.X, $Start.Y)
  Start-Sleep -Milliseconds 180
  [FluentCopyDragE2E]::SendLeftDown()
  $script:leftButtonDown = $true
  Start-Sleep -Milliseconds 120
  $segments = 36
  for ($step = 1; $step -le $segments; $step++) {
    $ratio = $step / [double]$segments
    $x = [int][Math]::Round($Start.X + (($End.X - $Start.X) * $ratio))
    $y = [int][Math]::Round($Start.Y + (($End.Y - $Start.Y) * $ratio))
    [FluentCopyDragE2E]::SendAbsoluteMove($x, $y)
    Start-Sleep -Milliseconds 22
  }
  Start-Sleep -Milliseconds 260
  [FluentCopyDragE2E]::SendLeftUp()
  $script:leftButtonDown = $false
}

function Read-DiagnosticLog {
  param([Parameter(Mandatory)] [string] $Path)
  if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return '' }
  $stream = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
  try {
    $reader = [IO.StreamReader]::new($stream, [Text.Encoding]::UTF8, $true, 4096, $true)
    try { return $reader.ReadToEnd() } finally { $reader.Dispose() }
  } finally {
    $stream.Dispose()
  }
}

function Get-AcceptedBatchCount {
  param([Parameter(Mandatory)] [string] $Path)
  $content = Read-DiagnosticLog $Path
  return ([regex]::Matches($content, '(?m)^IFileOperation batch accepted:')).Count
}

function Get-DragFixtureHash {
  param([Parameter(Mandatory)] [string] $Path)

  $elapsed = [Diagnostics.Stopwatch]::StartNew()
  while ($true) {
    try {
      return (Get-FileHash -LiteralPath $Path -Algorithm SHA256 -ErrorAction Stop).Hash
    } catch [IO.IOException] {
      # Explorer or a scanner can briefly keep a handle after a committed copy.
      # Still require a full hash, and propagate anything except a sharing/lock violation.
      $code = $_.Exception.HResult -band 0xffff
      if ($code -notin 32, 33 -or $elapsed.ElapsedMilliseconds -ge 5000) { throw }
      Start-Sleep -Milliseconds 100
    }
  }
}

function Test-CompletedDragRecord {
  param(
    [Parameter(Mandatory)] [string] $JournalPath,
    [Parameter(Mandatory)] [string] $Command,
    [Parameter(Mandatory)] [string] $Source,
    [Parameter(Mandatory)] [string] $Destination
  )

  $lastMatchingState = ''
  foreach ($line in ((Read-DiagnosticLog $JournalPath) -split '\r?\n')) {
    if ([string]::IsNullOrWhiteSpace($line)) { continue }
    try { $envelope = ConvertFrom-Json -InputObject $line -AsHashtable -ErrorAction Stop }
    catch { continue } # The writer may still be appending the last line.
    foreach ($record in (@($envelope['record']) + @($envelope['records']))) {
      if ($record -and $record['command'] -eq $Command) {
        foreach ($item in $record['items']) {
          if ($item['original_path'] -eq $Source -and $item['current_path'] -eq $Destination) {
            $lastMatchingState = $record['state']
          }
        }
      }
    }
  }
  return $lastMatchingState -eq 'completed'
}

function Find-TauriPanel {
  param([Parameter(Mandatory)] [uint32] $ProcessId)
  $script:tauriPanel = [IntPtr]::Zero
  $callback = [FluentCopyDragE2E+EnumProc]{
    param($handle, $unused)
    $windowPid = [uint32]0
    [void][FluentCopyDragE2E]::GetWindowThreadProcessId($handle, [ref]$windowPid)
    if ($windowPid -eq $ProcessId) {
      $className = [Text.StringBuilder]::new(128)
      [void][FluentCopyDragE2E]::GetClassName($handle, $className, $className.Capacity)
      if ($className.ToString() -eq 'Tauri Window') {
        $script:tauriPanel = $handle
        return $false
      }
    }
    return $true
  }
  Wait-Condition {
    [void][FluentCopyDragE2E]::EnumWindows($callback, [IntPtr]::Zero)
    $script:tauriPanel -ne [IntPtr]::Zero
  } 'The FluentCopy control panel was not created for graceful shutdown.' 10
  return $script:tauriPanel
}

function Stop-FluentCopyNormally {
  param(
    [Parameter(Mandatory)] [Diagnostics.Process] $Process,
    [Parameter(Mandatory)] [string] $Executable
  )

  if ($Process.HasExited) { throw 'FluentCopy exited before the normal shutdown lifecycle check.' }
  $activator = Start-Process -FilePath $Executable -PassThru
  try {
    $panel = Find-TauriPanel ([uint32]$Process.Id)
    Wait-Condition {
      $activator.Refresh()
      $activator.HasExited
    } 'The single-instance activator did not hand off and exit before primary shutdown.' 10
    if (-not [FluentCopyDragE2E]::PostMessage($panel, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)) {
      throw 'Could not post WM_CLOSE to the FluentCopy control panel.'
    }
    Wait-Condition { $Process.Refresh(); $Process.HasExited } 'FluentCopy did not exit through its normal window lifecycle.' 18
  } finally {
    try {
      $activator.Refresh()
      if (-not $activator.HasExited) {
        throw 'The single-instance activator remained alive after its bounded handoff.'
      }
    } catch {}
  }
}

function Close-TestExplorerWindows {
  param([Parameter(Mandatory)] [AllowEmptyCollection()] [Collections.Generic.List[object]] $Windows)
  foreach ($window in $Windows) {
    try {
      $handle = [IntPtr]$window.HWND
      if ([FluentCopyDragE2E]::IsWindow($handle)) {
        [void][FluentCopyDragE2E]::PostMessage($handle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
      }
    } catch {}
  }
}

$repositoryRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$releaseVersion = (Get-Content -Raw -LiteralPath (Join-Path $repositoryRoot 'fluent-app\src-tauri\tauri.conf.json') | ConvertFrom-Json).version
if (-not $releaseVersion) { throw 'Could not read the release version from tauri.conf.json.' }
if (-not $ArtifactRoot) {
  $ArtifactRoot = Join-Path $repositoryRoot "artifacts\v$releaseVersion"
}
$ArtifactRoot = [IO.Path]::GetFullPath($ArtifactRoot)
if (-not $AppPath) {
  $portableDirectories = @(Get-ChildItem -LiteralPath $ArtifactRoot -Directory -Filter 'FluentCopy-*-portable' -ErrorAction SilentlyContinue | Sort-Object Name -Descending)
  if (-not $portableDirectories.Count) { throw "No portable FluentCopy directory was found in $ArtifactRoot." }
  $AppPath = Join-Path $portableDirectories[0].FullName 'FluentCopy.exe'
}
$AppPath = [IO.Path]::GetFullPath($AppPath)
$portableRoot = Split-Path -Parent $AppPath
$injectorPath = Join-Path $portableRoot 'resources\fluent-injector.exe'
$hookPath = Join-Path $portableRoot 'resources\fluent_hook.dll'
$fastCopyPath = Resolve-FastCopyExecutable
foreach ($requiredPath in @($AppPath, $injectorPath, $hookPath, $fastCopyPath)) {
  if (-not (Test-Path -LiteralPath $requiredPath -PathType Leaf)) { throw "Required executable or DLL is missing: $requiredPath" }
}
$appVersion = [Diagnostics.FileVersionInfo]::GetVersionInfo($AppPath).ProductVersion
if (-not $appVersion) { throw "Could not determine the FluentCopy product version from $AppPath." }

$runId = '{0}-{1}' -f (Get-Date -Format 'yyyyMMdd-HHmmss'), ([Guid]::NewGuid().ToString('N').Substring(0, 8))
$validationRoot = [IO.Path]::GetFullPath((Join-Path $ArtifactRoot "validation-explorer-drag\$runId"))
$artifactPrefix = $ArtifactRoot.TrimEnd('\') + '\'
if (-not $validationRoot.StartsWith($artifactPrefix, [StringComparison]::OrdinalIgnoreCase)) {
  throw "Resolved validation directory escaped the artifact root: $validationRoot"
}
$sourceDirectory = Join-Path $validationRoot 'source'
$destinationDirectory = if ($DestinationRoot) {
  $targetParent = [IO.Path]::GetFullPath($DestinationRoot)
  if (-not (Test-Path -LiteralPath $targetParent -PathType Container)) {
    throw "DestinationRoot must be an existing directory: $targetParent"
  }
  $targetFixture = Join-Path $targetParent "FluentCopy-Drag-$runId"
  if (Test-Path -LiteralPath $targetFixture) {
    throw "The isolated destination already exists: $targetFixture"
  }
  $targetFixture
} else {
  Join-Path $validationRoot 'destination'
}
$expectedCopy = [IO.Path]::GetPathRoot($sourceDirectory) -ne [IO.Path]::GetPathRoot($destinationDirectory)
$expectedCommand = if ($expectedCopy) { 'copy' } else { 'move' }
$fileName = "fluentcopy-drag-$runId.bin"
$sourcePath = Join-Path $sourceDirectory $fileName
$destinationPath = Join-Path $destinationDirectory $fileName
$profileRoot = Join-Path $validationRoot 'profile\Roaming'
$configDirectory = Join-Path $profileRoot 'FluentCopy'
$configPath = Join-Path $configDirectory 'config.json'
$journalPath = Join-Path $configDirectory 'operations.jsonl'
$diagnosticMarker = Join-Path $env:TEMP 'fluentcopy-hook-diagnostics.enabled'
$diagnosticLog = Join-Path $env:TEMP 'fluentcopy-hook.log'

$originalAppData = $env:APPDATA
$originalForeground = [FluentCopyDragE2E]::GetForegroundWindow()
$originalCursor = [FluentCopyDragE2E+POINT]::new()
if (-not [FluentCopyDragE2E]::GetCursorPos([ref]$originalCursor)) { throw 'Could not preserve the user cursor position.' }
$clipboardSequenceBefore = [FluentCopyDragE2E]::GetClipboardSequenceNumber()
$markerExisted = Test-Path -LiteralPath $diagnosticMarker
$leftButtonDown = $false
$app = $null
$shell = $null
$testWindows = [Collections.Generic.List[object]]::new()
$testError = $null
$cleanupErrors = [Collections.Generic.List[string]]::new()
$normalShutdownComplete = $false
$clipboardRestored = $false
$cursorRestored = $false
$result = $null

try {
  New-Item -ItemType Directory -Path $sourceDirectory, $destinationDirectory, $configDirectory -Force | Out-Null
  $stream = [IO.File]::Open($sourcePath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
  try {
    $buffer = [byte[]]::new(1024 * 1024)
    for ($index = 0; $index -lt $buffer.Length; $index++) { $buffer[$index] = [byte](($index * 31 + 17) % 251) }
    for ($block = 0; $block -lt 8; $block++) { $stream.Write($buffer, 0, $buffer.Length) }
    $stream.Flush($true)
  } finally {
    $stream.Dispose()
  }
  $sourceHash = (Get-FileHash -LiteralPath $sourcePath -Algorithm SHA256).Hash
  $config = [ordered]@{
    app_enabled = $true
    engine_mode = 'fast_copy'
    fastcopy_exe = $fastCopyPath
    fastcopy_options = [ordered]@{
      bufsize = 0; autosize = $true; estimate = $false; disk_mode = 'auto'; speed_mode = 'full'; low_io = $false
      verify = $false; no_ui = $true; close = $true; force_close = $true; overwrite = 'true'
      acl = $false; stream = $true; reparse = $true; errlog = $null; filelog = $null
    }
    path_rules = [ordered]@{ blacklist = @(); whitelist = @($sourceDirectory, $destinationDirectory); small_file_threshold = 0 }
    intercept_copy_enabled = $true
    intercept_move_enabled = $true
    explorer_paste_enabled = $true
    explorer_shell_hook_enabled = $true
    destination_preflight_enabled = $true
    shell_refresh_enabled = $true
    exact_progress_enabled = $false
    close_to_tray = $false
    start_minimized = $true
    show_progress_window = $false
    progress_completion_policy = 'immediate'
    progress_completion_delay_seconds = 1
    theme_mode = 'system'
    accent_color = '#0078D4'
    auto_inject = $false
    experimental_legacy_hook = $false
    autostart = $false
    log_level = 'warn'
  }
  [IO.File]::WriteAllText($configPath, ($config | ConvertTo-Json -Depth 8), [Text.UTF8Encoding]::new($false))
  $env:APPDATA = $profileRoot

  $explorerPidsBefore = @(Get-ExplorerProcesses | Select-Object -ExpandProperty Id | Sort-Object -Unique)
  if (-not $explorerPidsBefore.Count) { throw 'No Explorer process exists in the current Windows session.' }
  if (@(Get-HookInventory -RequireInspectable).Count) { throw 'Explorer was not clean before the drag E2E test.' }
  if (-not $markerExisted) { New-Item -ItemType File -Path $diagnosticMarker -Force | Out-Null }

  Write-Output '[DRAG E2E] Starting the isolated FluentCopy runtime.'
  $app = Start-Process -FilePath $AppPath -ArgumentList '--background' -WindowStyle Hidden -PassThru
  Wait-Condition {
    $processes = @(Get-ExplorerProcesses)
    if (-not $processes.Count) { return $false }
    foreach ($process in $processes) {
      if (-not (Test-HookReadyEvent ([uint32]$process.Id) $appVersion)) { return $false }
    }
    return $true
  } 'Not every Explorer PID published the versioned Hook ready event.' 18

  $shell = New-Object -ComObject Shell.Application
  $sourceWindow = Open-ExplorerWindow $shell $sourceDirectory
  [void]$testWindows.Add($sourceWindow)
  $destinationWindow = Open-ExplorerWindow $shell $destinationDirectory
  [void]$testWindows.Add($destinationWindow)
  Set-TestWindowLayout ([IntPtr]$sourceWindow.HWND) ([IntPtr]$destinationWindow.HWND) $originalCursor

  $destinationPid = Get-WindowProcessId ([IntPtr]$destinationWindow.HWND)
  Wait-Condition { Test-HookReadyEvent $destinationPid $appVersion } "Destination Explorer PID $destinationPid did not publish the Hook ready event." 15
  $explorerPidsDuring = @(Get-ExplorerProcesses | Select-Object -ExpandProperty Id | Sort-Object -Unique)
  Wait-Condition {
    foreach ($explorerPid in $explorerPidsDuring) {
      if (-not (Test-HookReadyEvent ([uint32]$explorerPid) $appVersion)) { return $false }
    }
    return $true
  } 'A current-session Explorer PID was not Hook-ready before the drag.' 15

  $sourcePoint = Get-SourceItemPoint $sourceWindow $sourcePath
  $destinationView = Get-ShellViewRectangle ([IntPtr]$destinationWindow.HWND)
  $destinationPoint = [FluentCopyDragE2E+POINT]@{
    X = [int][Math]::Round($destinationView.Left + (($destinationView.Right - $destinationView.Left) * 0.62))
    Y = [int][Math]::Round($destinationView.Top + (($destinationView.Bottom - $destinationView.Top) * 0.58))
  }
  Wait-DragPointOnWindow $sourcePoint ([IntPtr]$sourceWindow.HWND) 'source'
  Wait-DragPointOnWindow $destinationPoint ([IntPtr]$destinationWindow.HWND) 'destination'
  $acceptedBefore = Get-AcceptedBatchCount $diagnosticLog

  Write-Output "[DRAG E2E] Dragging $fileName from Explorer PID $(Get-WindowProcessId ([IntPtr]$sourceWindow.HWND)) to PID $destinationPid."
  Invoke-SegmentedMouseDrag $sourcePoint $destinationPoint
  Wait-Condition { (Get-AcceptedBatchCount $diagnosticLog) -gt $acceptedBefore } 'Hook diagnostics did not record a newly accepted Explorer drag batch.' 12
  Wait-Condition {
    (Test-Path -LiteralPath $destinationPath -PathType Leaf) -and
      ((Test-Path -LiteralPath $sourcePath -PathType Leaf) -eq $expectedCopy)
  } "The Explorer drag did not produce the expected $expectedCommand result." 30
  Wait-Condition {
    Test-CompletedDragRecord $journalPath $expectedCommand $sourcePath $destinationPath
  } "The operation journal did not confirm this fixture's $expectedCommand." 15
  $acceptedAfter = Get-AcceptedBatchCount $diagnosticLog
  if ($acceptedAfter -le $acceptedBefore) { throw 'Hook accepted-batch count did not increase after the drag.' }
  $destinationHash = Get-DragFixtureHash $destinationPath
  if ($destinationHash -ne $sourceHash) { throw 'The dragged file content hash differs from the source hash.' }
  if ($expectedCopy -and (Get-DragFixtureHash $sourcePath) -ne $sourceHash) {
    throw 'The cross-volume copy changed the original file.'
  }

  Close-TestExplorerWindows $testWindows
  Write-Output '[DRAG E2E] Requesting normal FluentCopy shutdown; emergency eject is not used on this path.'
  Stop-FluentCopyNormally $app $AppPath
  $normalShutdownComplete = $true
  Wait-Condition { @(Get-HookInventory -RequireInspectable).Count -eq 0 } 'fluent_hook.dll remained loaded in at least one Explorer PID after normal application exit.' 18
  $explorerPidsAfter = @(Get-ExplorerProcesses | Select-Object -ExpandProperty Id | Sort-Object -Unique)

  $result = [pscustomobject]@{
    ValidationRoot = $validationRoot
    Operation = if ($expectedCopy) { 'cross-volume Explorer mouse drag copy' } else { 'same-volume Explorer mouse drag move' }
    DestinationDirectory = $destinationDirectory
    MatchingJournalRecord = $true
    SourceRemoved = -not (Test-Path -LiteralPath $sourcePath)
    DestinationCreated = Test-Path -LiteralPath $destinationPath -PathType Leaf
    SHA256Verified = $true
    AcceptedBatchesBefore = $acceptedBefore
    AcceptedBatchesAfter = $acceptedAfter
    AcceptedBatchDelta = $acceptedAfter - $acceptedBefore
    ExplorerPidsBefore = $explorerPidsBefore -join ', '
    ExplorerPidsDuring = $explorerPidsDuring -join ', '
    DestinationExplorerPid = $destinationPid
    DestinationHookReady = $true
    ExplorerPidsAfter = $explorerPidsAfter -join ', '
    HookModulesAfterNormalExit = 0
    NormalShutdownVerified = $true
  }
} catch {
  $testError = $_
} finally {
  if ($leftButtonDown) {
    try { [FluentCopyDragE2E]::SendLeftUp(); $leftButtonDown = $false } catch { [void]$cleanupErrors.Add("release mouse button: $($_.Exception.Message)") }
  }
  Close-TestExplorerWindows $testWindows
  foreach ($window in $testWindows) {
    try { [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($window) } catch {}
  }
  $testWindows.Clear()
  if ($shell) {
    try { [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($shell) } catch {}
    $shell = $null
  }
  [GC]::Collect()
  [GC]::WaitForPendingFinalizers()

  if ($app) {
    try { $app.Refresh() } catch {}
    if (-not $app.HasExited) {
      try { Stop-FluentCopyNormally $app $AppPath } catch {
        if ($testError) {
          Write-Warning '[DRAG E2E][FAILURE CLEANUP] Normal shutdown failed; force-stopping the already-failed test runtime.'
          try { Stop-Process -Id $app.Id -Force -ErrorAction Stop } catch { [void]$cleanupErrors.Add("stop app: $($_.Exception.Message)") }
        } else {
          [void]$cleanupErrors.Add("normal app shutdown: $($_.Exception.Message)")
        }
      }
    }
  }

  if ($testError) {
    try {
      $remainingHooks = @(Get-HookInventory)
      if ($remainingHooks.Count) {
        Write-Warning '[DRAG E2E][FAILURE CLEANUP] Ejecting DLLs only because the E2E assertion already failed; this can never turn the test into a pass.'
        & $injectorPath --eject --all --dll $hookPath | Out-Null
      }
    } catch { [void]$cleanupErrors.Add("emergency hook eject: $($_.Exception.Message)") }
  }

  if (-not $markerExisted) {
    try { Remove-Item -LiteralPath $diagnosticMarker -Force -ErrorAction Stop } catch { [void]$cleanupErrors.Add("remove diagnostic marker: $($_.Exception.Message)") }
  }
  # A mouse drag must never read or replace the clipboard. Comparing the native
  # sequence number proves this test left the user's delayed-rendering Shell data
  # object untouched and avoids trying to resurrect an Explorer-owned COM object
  # after its source window has closed.
  $clipboardRestored = [FluentCopyDragE2E]::GetClipboardSequenceNumber() -eq $clipboardSequenceBefore
  try {
    if (-not [FluentCopyDragE2E]::SetCursorPos($originalCursor.X, $originalCursor.Y)) { throw 'SetCursorPos returned false.' }
    $cursorRestored = $true
  } catch { [void]$cleanupErrors.Add("restore cursor: $($_.Exception.Message)") }
  if ($originalForeground -ne [IntPtr]::Zero -and [FluentCopyDragE2E]::IsWindow($originalForeground)) {
    try { [void][FluentCopyDragE2E]::SetForegroundWindow($originalForeground) } catch {}
  }
  if ($null -eq $originalAppData) { Remove-Item Env:APPDATA -ErrorAction SilentlyContinue }
  else { $env:APPDATA = $originalAppData }
}

if ($testError) {
  if ($cleanupErrors.Count) { Write-Warning "Cleanup also reported: $($cleanupErrors -join '; ')" }
  throw $testError
}
if (-not $normalShutdownComplete) { throw 'Normal FluentCopy shutdown was not verified.' }
if ($cleanupErrors.Count) { throw "E2E assertions passed, but user-state cleanup failed: $($cleanupErrors -join '; ')" }
if (-not $clipboardRestored -or -not $cursorRestored) { throw 'Clipboard or cursor restoration was not confirmed.' }

$result | Add-Member -NotePropertyName ClipboardRestored -NotePropertyValue $clipboardRestored
$result | Add-Member -NotePropertyName CursorRestored -NotePropertyValue $cursorRestored
$result | Add-Member -NotePropertyName ExplorerHostReferencesReleased -NotePropertyValue $true
$result | Format-List
