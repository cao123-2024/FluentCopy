[CmdletBinding()]
param(
  [string] $ArtifactRoot = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($PSVersionTable.PSEdition -ne 'Core' -or $PSVersionTable.PSVersion.Major -lt 7) {
  throw 'This validation requires PowerShell 7 or newer.'
}

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class FluentCopyUiSwitchE2E {
  [StructLayout(LayoutKind.Sequential)]
  public struct POINT { public int X; public int Y; }

  [DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT point);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr handle);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr handle, int command);
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr handle);
  [DllImport("user32.dll")] public static extern IntPtr SetFocus(IntPtr handle);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr handle, out uint processId);
  [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint first, uint second, bool attach);
  [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
  [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr handle);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr handle, uint message, IntPtr wParam, IntPtr lParam);
  [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extraInfo);

  public static void ActivateForInput(IntPtr handle) {
    uint processId;
    uint targetThread = GetWindowThreadProcessId(handle, out processId);
    uint currentThread = GetCurrentThreadId();
    bool attached = targetThread != 0 && targetThread != currentThread && AttachThreadInput(currentThread, targetThread, true);
    try {
      ShowWindow(handle, 9);
      BringWindowToTop(handle);
      SetForegroundWindow(handle);
      SetFocus(handle);
    } finally {
      if (attached) AttachThreadInput(currentThread, targetThread, false);
    }
  }

  public static void ClickAt(int x, int y) {
    if (!SetCursorPos(x, y)) throw new InvalidOperationException("SetCursorPos failed");
    mouse_event(0x0002, 0, 0, 0, UIntPtr.Zero);
    mouse_event(0x0004, 0, 0, 0, UIntPtr.Zero);
  }
}
'@

$repositoryRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$releaseVersion = (Get-Content -Raw -LiteralPath (Join-Path $repositoryRoot 'fluent-app\src-tauri\tauri.conf.json') | ConvertFrom-Json).version
if (-not $releaseVersion) { throw 'Could not read the release version from tauri.conf.json.' }
if (-not $ArtifactRoot) {
  $ArtifactRoot = Join-Path $repositoryRoot "artifacts\v$releaseVersion"
}
$ArtifactRoot = [IO.Path]::GetFullPath($ArtifactRoot)
$portableRoot = Join-Path $ArtifactRoot "FluentCopy-$releaseVersion-portable"
$appPath = Join-Path $portableRoot 'FluentCopy.exe'
$injectorPath = Join-Path $portableRoot 'resources\fluent-injector.exe'
$hookPath = [IO.Path]::GetFullPath((Join-Path $portableRoot 'resources\fluent_hook.dll'))
$validationRoot = [IO.Path]::GetFullPath((Join-Path $ArtifactRoot 'validation-ui-switch'))
$profileRoot = Join-Path $validationRoot 'profile\Roaming'
$configDirectory = Join-Path $profileRoot 'FluentCopy'
$configPath = Join-Path $configDirectory 'config.json'

foreach ($required in @($appPath, $injectorPath, $hookPath)) {
  if (-not (Test-Path -LiteralPath $required -PathType Leaf)) { throw "Required artifact is missing: $required" }
}
if (-not ($validationRoot.StartsWith($ArtifactRoot, [StringComparison]::OrdinalIgnoreCase))) {
  throw "Validation root escaped artifact root: $validationRoot"
}

function Resolve-FastCopyExecutable {
  foreach ($candidate in @(
    (Join-Path $HOME 'FastCopy\FastCopy.exe'),
    (Join-Path $env:ProgramFiles 'FastCopy\FastCopy.exe'),
    (Join-Path ${env:ProgramFiles(x86)} 'FastCopy\FastCopy.exe')
  )) {
    if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) { return [IO.Path]::GetFullPath($candidate) }
  }
  throw 'FastCopy.exe is required for this end-to-end switch validation.'
}

function Get-HookInventory {
  $items = [Collections.Generic.List[object]]::new()
  foreach ($process in Get-Process explorer -ErrorAction SilentlyContinue) {
    try {
      foreach ($module in $process.Modules) {
        if ([IO.Path]::GetFullPath($module.FileName) -ieq $hookPath) {
          [void]$items.Add([pscustomobject]@{ ProcessId = $process.Id; Path = $module.FileName })
        }
      }
    } catch {
      throw "Could not inspect Explorer PID $($process.Id): $($_.Exception.Message)"
    }
  }
  return @($items)
}

function Wait-Condition([scriptblock] $Condition, [string] $Message, [int] $Seconds = 20) {
  $deadline = [DateTime]::UtcNow.AddSeconds($Seconds)
  do {
    if (& $Condition) { return }
    Start-Sleep -Milliseconds 120
  } while ([DateTime]::UtcNow -lt $deadline)
  throw $Message
}

function Get-Config {
  Get-Content -LiteralPath $configPath -Raw | ConvertFrom-Json
}

function Get-AppRoot([Diagnostics.Process] $Process) {
  $Process.Refresh()
  if ($Process.HasExited -or $Process.MainWindowHandle -eq 0) { return $null }
  [Windows.Automation.AutomationElement]::FromHandle($Process.MainWindowHandle)
}

function Find-ElementById([Windows.Automation.AutomationElement] $Root, [string] $AutomationId) {
  $condition = [Windows.Automation.PropertyCondition]::new(
    [Windows.Automation.AutomationElement]::AutomationIdProperty,
    $AutomationId
  )
  $Root.FindFirst([Windows.Automation.TreeScope]::Descendants, $condition)
}

function Find-ButtonByName([Windows.Automation.AutomationElement] $Root, [string] $Pattern) {
  $buttons = $Root.FindAll(
    [Windows.Automation.TreeScope]::Descendants,
    [Windows.Automation.PropertyCondition]::new(
      [Windows.Automation.AutomationElement]::ControlTypeProperty,
      [Windows.Automation.ControlType]::Button
    )
  )
  foreach ($button in $buttons) {
    if ($button.Current.Name -match $Pattern) { return $button }
  }
  return $null
}

function Click-Element([Diagnostics.Process] $Process, [Windows.Automation.AutomationElement] $Element) {
  [FluentCopyUiSwitchE2E]::ActivateForInput($Process.MainWindowHandle)
  Start-Sleep -Milliseconds 120
  if (-not $Element.Current.IsEnabled) {
    throw "Element is still disabled: $($Element.Current.Name)"
  }
  $rectangle = $Element.Current.BoundingRectangle
  if ($rectangle.IsEmpty -or $rectangle.Width -lt 2 -or $rectangle.Height -lt 2) {
    throw "Element has no usable screen bounds: $($Element.Current.Name)"
  }
  [FluentCopyUiSwitchE2E]::ClickAt(
    [int][Math]::Round($rectangle.Left + ($rectangle.Width / 2)),
    [int][Math]::Round($rectangle.Top + ($rectangle.Height / 2))
  )
}

function Wait-Element([Diagnostics.Process] $Process, [string] $AutomationId, [int] $Seconds = 15) {
  $deadline = [DateTime]::UtcNow.AddSeconds($Seconds)
  do {
    $root = Get-AppRoot $Process
    if ($root) {
      $result = Find-ElementById $root $AutomationId
      if ($result -and $result.Current.IsEnabled) { return $result }
    }
    Start-Sleep -Milliseconds 120
  } while ([DateTime]::UtcNow -lt $deadline)
  throw "UI element '$AutomationId' did not become available."
}

$originalCursor = [FluentCopyUiSwitchE2E+POINT]::new()
if (-not [FluentCopyUiSwitchE2E]::GetCursorPos([ref]$originalCursor)) { throw 'Could not preserve cursor position.' }
$originalForeground = [FluentCopyUiSwitchE2E]::GetForegroundWindow()
$app = $null
$testSucceeded = $false
$normalShutdownComplete = $false

try {
  if (@(Get-Process FluentCopy -ErrorAction SilentlyContinue).Count) { throw 'FluentCopy was already running before UI switch E2E.' }
  if (@(Get-HookInventory).Count) { throw 'Explorer was not clean before UI switch E2E.' }
  if (Test-Path -LiteralPath $validationRoot) { Remove-Item -LiteralPath $validationRoot -Recurse -Force }
  New-Item -ItemType Directory -Path $configDirectory -Force | Out-Null

  $config = [ordered]@{
    app_enabled = $true
    engine_mode = 'fast_copy'
    fastcopy_exe = Resolve-FastCopyExecutable
    fastcopy_options = [ordered]@{
      bufsize = 0; autosize = $true; estimate = $false; disk_mode = 'auto'; speed_mode = 'full'
      low_io = $false; verify = $false; no_ui = $true; close = $true; force_close = $true
      overwrite = 'true'; acl = $false; stream = $true; reparse = $true; errlog = $null; filelog = $null
    }
    path_rules = [ordered]@{ blacklist = @(); whitelist = @(); small_file_threshold = 0 }
    intercept_copy_enabled = $true; intercept_move_enabled = $true; explorer_paste_enabled = $true
    explorer_shell_hook_enabled = $true; destination_preflight_enabled = $true
    shell_refresh_enabled = $true; exact_progress_enabled = $false
    close_to_tray = $false; start_minimized = $false; show_progress_window = $false
    progress_completion_policy = 'immediate'; progress_completion_delay_seconds = 1
    theme_mode = 'system'; accent_color = '#0078D4'; auto_inject = $false
    experimental_legacy_hook = $false; autostart = $false; log_level = 'warn'
  }
  [IO.File]::WriteAllText($configPath, ($config | ConvertTo-Json -Depth 8), [Text.UTF8Encoding]::new($false))

  $app = Start-Process -FilePath $appPath -Environment @{ APPDATA = $profileRoot } -PassThru
  Write-Output '[UI SWITCH E2E] Waiting for the interactive control panel.'
  [void](Wait-Element $app 'master-enabled' 25)
  Wait-Condition { @(Get-HookInventory).Count -gt 0 } 'Hook did not become ready before UI switch validation.' 20

  Write-Output '[UI SWITCH E2E] Disabling the master switch with a physical mouse click.'
  $master = Wait-Element $app 'master-enabled'
  $masterBounds = $master.Current.BoundingRectangle
  Click-Element $app $master
  Wait-Condition {
    $current = Get-Config
    (-not $current.app_enabled) -and @(Get-HookInventory).Count -eq 0
  } 'Master switch did not persist disabled state and unload every Hook module.' 20
  $masterDisabledVerified = $true

  Write-Output '[UI SWITCH E2E] Re-enabling the master switch after its busy state clears.'
  Start-Sleep -Milliseconds 1800
  [FluentCopyUiSwitchE2E]::ActivateForInput($app.MainWindowHandle)
  [FluentCopyUiSwitchE2E]::ClickAt(
    [int][Math]::Round($masterBounds.Left + ($masterBounds.Width / 2)),
    [int][Math]::Round($masterBounds.Top + ($masterBounds.Height / 2))
  )
  Wait-Condition {
    $current = Get-Config
    $current.app_enabled -and @(Get-HookInventory).Count -gt 0
  } 'Master switch did not persist enabled state and restore the Hook.' 20
  $masterEnabledVerified = $true

  Write-Output '[UI SWITCH E2E] Switching to the Windows-native engine.'
  $root = Get-AppRoot $app
  $engineNavigation = Find-ButtonByName $root '^复制引擎'
  if (-not $engineNavigation) { throw 'Copy-engine navigation button was not found.' }
  Click-Element $app $engineNavigation
  $nativeEngine = Wait-Element $app 'engine-native'
  Click-Element $app $nativeEngine
  Wait-Condition {
    $current = Get-Config
    $current.engine_mode -eq 'windows_native' -and @(Get-HookInventory).Count -eq 0
  } 'Windows-native engine selection did not unload the Hook.' 20
  $nativeEngineVerified = $true

  Write-Output '[UI SWITCH E2E] Switching back to the FastCopy engine.'
  $fastCopyEngine = Wait-Element $app 'engine-fastcopy'
  Click-Element $app $fastCopyEngine
  Wait-Condition {
    $current = Get-Config
    $current.engine_mode -eq 'fast_copy' -and @(Get-HookInventory).Count -gt 0
  } 'FastCopy engine selection did not restore the Hook.' 20
  $fastCopyEngineVerified = $true

  Write-Output '[UI SWITCH E2E] Exercising settings search with keyboard input.'
  $search = Wait-Element $app 'settings-search'
  Click-Element $app $search
  [Windows.Forms.SendKeys]::SendWait('copy')
  # Search results deliberately use listbox/option accessibility semantics, so
  # they are not exposed as ControlType.Button even though the DOM element is a
  # button.  Resolve the stable AutomationId and verify the accessible name
  # instead of coupling this E2E check to the wrong UIA control type.
  $firstSearchResult = Wait-Element $app 'settings-search-option-0' 10
  if ($firstSearchResult.Current.Name -notmatch '复制接管') {
    throw "Settings search returned an unexpected first result: $($firstSearchResult.Current.Name)"
  }
  Click-Element $app $firstSearchResult
  $copySwitch = Wait-Element $app 'copy-enabled'
  $copyBounds = $copySwitch.Current.BoundingRectangle
  if ($copyBounds.IsEmpty -or $copyBounds.Width -lt 2 -or $copyBounds.Height -lt 2) {
    throw 'Settings search did not navigate to and reveal the copy switch.'
  }
  $searchNavigationVerified = $true

  [void][FluentCopyUiSwitchE2E]::PostMessage($app.MainWindowHandle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
  Wait-Condition { $app.Refresh(); $app.HasExited } 'FluentCopy did not exit normally after WM_CLOSE.' 20
  Wait-Condition { @(Get-HookInventory).Count -eq 0 } 'Hook remained loaded after normal UI switch E2E shutdown.' 20
  $normalShutdownComplete = $true
  $testSucceeded = $true

  [pscustomobject]@{
    MasterDisablePersistedAndUnloaded = $masterDisabledVerified
    MasterEnablePersistedAndReloaded = $masterEnabledVerified
    NativeEnginePersistedAndUnloaded = $nativeEngineVerified
    FastCopyEnginePersistedAndReloaded = $fastCopyEngineVerified
    SearchKeyboardNavigationVerified = $searchNavigationVerified
    FinalHookModules = @(Get-HookInventory).Count
    NormalShutdownVerified = $normalShutdownComplete
  } | Format-List
} finally {
  if ($app) {
    try { $app.Refresh() } catch {}
    if (-not $app.HasExited) {
      if ($app.MainWindowHandle -ne 0) {
        [void][FluentCopyUiSwitchE2E]::PostMessage($app.MainWindowHandle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
        try { Wait-Process -Id $app.Id -Timeout 8 -ErrorAction Stop } catch {}
      }
      try { $app.Refresh() } catch {}
      if (-not $app.HasExited -and -not $testSucceeded) { Stop-Process -Id $app.Id -Force -ErrorAction SilentlyContinue }
    }
  }
  if (-not $testSucceeded -and @(Get-HookInventory).Count) {
    Write-Warning '[UI SWITCH E2E][FAILURE CLEANUP] Emergency eject is cleanup only and cannot turn this run into a pass.'
    & $injectorPath --eject --all --dll $hookPath | Out-Null
  }
  [void][FluentCopyUiSwitchE2E]::SetCursorPos($originalCursor.X, $originalCursor.Y)
  if ($originalForeground -ne [IntPtr]::Zero -and [FluentCopyUiSwitchE2E]::IsWindow($originalForeground)) {
    [void][FluentCopyUiSwitchE2E]::SetForegroundWindow($originalForeground)
  }
}

if (-not $normalShutdownComplete) { throw 'Normal FluentCopy shutdown was not verified.' }
