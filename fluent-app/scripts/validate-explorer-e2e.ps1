param(
  [string] $ArtifactRoot = '',
  [switch] $Diagnostics
)

$ErrorActionPreference = 'Stop'

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class FluentCopyE2E {
  public delegate bool EnumProc(IntPtr h, IntPtr p);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc c, IntPtr p);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint p);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
  [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] public static extern IntPtr OpenEvent(uint access, bool inherit, string name);
  [DllImport("kernel32.dll", SetLastError=true)] public static extern bool CloseHandle(IntPtr handle);
  [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool attach);
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int command);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern IntPtr SetFocus(IntPtr h);
  [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr p, EnumProc c, IntPtr d);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint flags);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint x, uint y, uint data, UIntPtr extra);
  [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int attribute, out RECT rect, int size);
}
'@

$repositoryRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$releaseVersion = (Get-Content -Raw -LiteralPath (Join-Path $repositoryRoot 'fluent-app\src-tauri\tauri.conf.json') | ConvertFrom-Json).version
if (-not $releaseVersion) { throw 'Could not read the release version from tauri.conf.json.' }
if (-not $ArtifactRoot) {
  $ArtifactRoot = Join-Path $repositoryRoot "artifacts\v$releaseVersion"
}
$ArtifactRoot = [IO.Path]::GetFullPath($ArtifactRoot)
$validation = Join-Path $ArtifactRoot 'validation-explorer'
$profile = Join-Path $ArtifactRoot 'validation-profile'
$portableRoot = Join-Path $ArtifactRoot "FluentCopy-$releaseVersion-portable"
$appPath = Join-Path $portableRoot 'FluentCopy.exe'
$injector = Join-Path $portableRoot 'resources\fluent-injector.exe'
$hookPath = Join-Path $portableRoot 'resources\fluent_hook.dll'
$copySource = Join-Path $validation 'copy-source\copy-e2e.txt'
$copyDestination = Join-Path $validation 'copy-destination'
$copyResult = Join-Path $copyDestination 'copy-e2e.txt'
$batchSourceDirectory = Join-Path $validation 'batch-source'
$batchDestination = Join-Path $validation 'batch-destination'
$batchFileCount = 196
$moveSource = Join-Path $validation 'move-source\move-e2e.txt'
$moveDestination = Join-Path $validation 'move-destination'
$moveResult = Join-Path $moveDestination 'move-e2e.txt'
$cRootFolderName = "FluentCopy-E2E-C-Root-$([Guid]::NewGuid().ToString('N'))"
$cRootSourceParent = Join-Path $validation 'c-root-source'
$cRootSource = Join-Path $cRootSourceParent $cRootFolderName
$cRootPayload = Join-Path $cRootSource 'nested\payload.bin'
$cRootResult = Join-Path 'C:\' $cRootFolderName
$cRootResultPayload = Join-Path $cRootResult 'nested\payload.bin'
$screenshot = Join-Path $validation 'task-evidence.png'
$diagnosticMarker = Join-Path $env:TEMP 'fluentcopy-hook-diagnostics.enabled'
$diagnosticLog = Join-Path $env:TEMP 'fluentcopy-hook.log'
$appVersion = [Diagnostics.FileVersionInfo]::GetVersionInfo($appPath).ProductVersion
if (-not $appVersion) { throw "Could not determine the FluentCopy product version from $appPath" }

function Resolve-FastCopyExecutable {
  $candidates = [Collections.Generic.List[string]]::new()
  if ($env:FLUENTCOPY_FASTCOPY_EXE) { [void]$candidates.Add($env:FLUENTCOPY_FASTCOPY_EXE) }
  if ($env:USERPROFILE) { [void]$candidates.Add((Join-Path $env:USERPROFILE 'FastCopy\FastCopy.exe')) }
  if ($env:ProgramFiles) { [void]$candidates.Add((Join-Path $env:ProgramFiles 'FastCopy\FastCopy.exe')) }
  if (${env:ProgramFiles(x86)}) { [void]$candidates.Add((Join-Path ${env:ProgramFiles(x86)} 'FastCopy\FastCopy.exe')) }
  foreach ($candidate in $candidates) {
    if (Test-Path -LiteralPath $candidate -PathType Leaf) { return [IO.Path]::GetFullPath($candidate) }
  }
  throw 'FastCopy.exe was not found. Set FLUENTCOPY_FASTCOPY_EXE before running this E2E test.'
}

$fastCopyPath = Resolve-FastCopyExecutable
foreach ($requiredPath in @($appPath, $injector, $hookPath, $fastCopyPath)) {
  if (-not (Test-Path -LiteralPath $requiredPath -PathType Leaf)) { throw "Required release file is missing: $requiredPath" }
}

if ([IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($cRootResult)) -ne 'C:\') {
  throw "Refusing unsafe C-root E2E target: $cRootResult"
}
if (Test-Path -LiteralPath $cRootResult) {
  throw "Refusing to overwrite an existing C-root E2E target: $cRootResult"
}
foreach ($isolatedRoot in @($validation, $profile)) {
  $resolvedRoot = [IO.Path]::GetFullPath($isolatedRoot)
  $artifactPrefix = $ArtifactRoot.TrimEnd('\') + '\'
  if (-not $resolvedRoot.StartsWith($artifactPrefix, [StringComparison]::OrdinalIgnoreCase)) {
    throw "Refusing to reset an E2E directory outside the artifact root: $resolvedRoot"
  }
  if (Test-Path -LiteralPath $resolvedRoot) {
    Remove-Item -LiteralPath $resolvedRoot -Recurse -Force
  }
}
New-Item -ItemType Directory -Path (Split-Path $copySource), $copyDestination, $batchSourceDirectory, $batchDestination, (Split-Path $moveSource), $moveDestination, (Split-Path $cRootPayload) -Force | Out-Null
$expectedCopyText = "FluentCopy Explorer copy end-to-end validation $releaseVersion"
$expectedMoveText = "FluentCopy Explorer move end-to-end validation $releaseVersion"
[IO.File]::WriteAllText($copySource, $expectedCopyText)
[IO.File]::WriteAllText($moveSource, $expectedMoveText)
[IO.File]::WriteAllBytes($cRootPayload, [byte[]](0..255))
$batchSourcePaths = for ($index = 0; $index -lt $batchFileCount; $index++) {
  $path = Join-Path $batchSourceDirectory ('batch-{0:D3}.txt' -f $index)
  [IO.File]::WriteAllText($path, "FluentCopy Explorer batch item $index / $releaseVersion")
  $path
}
Remove-Item -LiteralPath $copyResult, $moveResult -Force -ErrorAction SilentlyContinue
$originalAppData = $env:APPDATA
$env:APPDATA = Join-Path $profile 'Roaming'
$configDirectory = Join-Path $env:APPDATA 'FluentCopy'
$configPath = Join-Path $configDirectory 'config.json'
$clipboardHadFiles = [Windows.Forms.Clipboard]::ContainsFileDropList()
$originalClipboardFiles = [Collections.Specialized.StringCollection]::new()
if ($clipboardHadFiles) {
  $originalClipboardFiles.AddRange([string[]]@([Windows.Forms.Clipboard]::GetFileDropList()))
}
$clipboardHadText = [Windows.Forms.Clipboard]::ContainsText()
$originalClipboardText = if ($clipboardHadText) { [Windows.Forms.Clipboard]::GetText() } else { $null }
$clipboardRestored = $false
$app = $null
$testWindows = [Collections.Generic.List[object]]::new()
$markerExisted = Test-Path -LiteralPath $diagnosticMarker
$normalShutdownComplete = $false
$testSucceeded = $false

function Get-Hooks([switch] $RequireInspectable) {
  $hooks = [Collections.Generic.List[object]]::new()
  foreach ($process in Get-Process explorer -ErrorAction SilentlyContinue) {
    try {
      $process.Refresh()
      foreach ($module in $process.Modules | Where-Object ModuleName -eq 'fluent_hook.dll') {
        $hooks.Add([pscustomobject]@{ ProcessId = $process.Id; Path = $module.FileName })
      }
    } catch {
      if ($RequireInspectable) { throw "Could not inspect Explorer PID $($process.Id) modules: $($_.Exception.Message)" }
    }
  }
  return @($hooks)
}

function Test-HookReadyEvent([uint32] $processId) {
  $handle = [FluentCopyE2E]::OpenEvent(0x00100000, $false, "Local\FluentCopyHookReady-$appVersion-$processId")
  if ($handle -eq [IntPtr]::Zero) { return $false }
  try { return $true } finally { [void][FluentCopyE2E]::CloseHandle($handle) }
}

function Get-AcceptedBatchCount {
  if (-not (Test-Path -LiteralPath $diagnosticLog -PathType Leaf)) { return 0 }
  $stream = [IO.File]::Open($diagnosticLog, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
  try {
    $reader = [IO.StreamReader]::new($stream, [Text.Encoding]::UTF8, $true, 4096, $true)
    try { $content = $reader.ReadToEnd() } finally { $reader.Dispose() }
  } finally { $stream.Dispose() }
  return ([regex]::Matches($content, '(?m)^IFileOperation batch accepted:')).Count
}

function Test-HookLoadedForWindow([object] $window) {
  $windowPid = [uint32]0
  [void][FluentCopyE2E]::GetWindowThreadProcessId([IntPtr]$window.HWND, [ref]$windowPid)
  return (Test-HookReadyEvent $windowPid)
}

function Wait-Condition([scriptblock] $condition, [string] $message, [int] $seconds = 15) {
  $deadline = [DateTime]::UtcNow.AddSeconds($seconds)
  do {
    if (& $condition) { return }
    Start-Sleep -Milliseconds 120
  } while ([DateTime]::UtcNow -lt $deadline)
  throw $message
}

function Focus-Window([IntPtr] $handle) {
  $foreground = [FluentCopyE2E]::GetForegroundWindow()
  $unused = [uint32]0
  $foregroundThread = [FluentCopyE2E]::GetWindowThreadProcessId($foreground, [ref]$unused)
  $currentThread = [FluentCopyE2E]::GetCurrentThreadId()
  $attached = $false
  try {
    if ($foregroundThread -and $foregroundThread -ne $currentThread) {
      $attached = [FluentCopyE2E]::AttachThreadInput($currentThread, $foregroundThread, $true)
    }
    [void][FluentCopyE2E]::ShowWindow($handle, 5)
    [void][FluentCopyE2E]::BringWindowToTop($handle)
    [void][FluentCopyE2E]::SetForegroundWindow($handle)
  } finally {
    if ($attached) { [void][FluentCopyE2E]::AttachThreadInput($currentThread, $foregroundThread, $false) }
  }
  Wait-Condition { [FluentCopyE2E]::GetForegroundWindow() -eq $handle } "Window $handle did not become foreground" 3
}

function Find-ExplorerWindow([string] $path) {
  $target = [IO.Path]::GetFullPath($path).TrimEnd('\')
  $found = $null
  Wait-Condition {
    foreach ($window in $script:shell.Windows()) {
      try {
        $local = [Uri]::UnescapeDataString(([Uri]$window.LocationURL).LocalPath).TrimEnd('\')
        if ($local.Equals($target, [StringComparison]::OrdinalIgnoreCase)) { $script:found = $window; return $true }
      } catch {}
    }
    return $false
  } "Explorer did not open $path" 10
  return $script:found
}

function Open-ExplorerWindow([string] $path) {
  Start-Process explorer.exe -ArgumentList ([IO.Path]::GetFullPath($path))
  $window = Find-ExplorerWindow $path
  [void]$script:testWindows.Add($window)
  return $window
}

function Test-ClipboardContainsPaths([string[]] $paths) {
  try {
    if (-not [Windows.Forms.Clipboard]::ContainsFileDropList()) { return $false }
    $items = @([Windows.Forms.Clipboard]::GetFileDropList() | ForEach-Object { [IO.Path]::GetFullPath($_).ToUpperInvariant() } | Sort-Object)
    $expected = @($paths | ForEach-Object { [IO.Path]::GetFullPath($_).ToUpperInvariant() } | Sort-Object)
    return $items.Count -eq $expected.Count -and -not (Compare-Object -ReferenceObject $expected -DifferenceObject $items)
  } catch {
    return $false
  }
}

function Focus-ExplorerShellView([object] $window) {
  Focus-Window ([IntPtr]$window.HWND)
  $script:shellView = [IntPtr]::Zero
  $viewCallback = [FluentCopyE2E+EnumProc]{
    param($handle, $unused)
    $class = New-Object Text.StringBuilder 100
    [void][FluentCopyE2E]::GetClassName($handle, $class, 100)
    if ($class.ToString() -eq 'SHELLDLL_DefView') { $script:shellView = $handle; return $false }
    return $true
  }
  [void][FluentCopyE2E]::EnumChildWindows([IntPtr]$window.HWND, $viewCallback, [IntPtr]::Zero)
  if ($script:shellView -eq [IntPtr]::Zero) { throw 'Explorer Shell view was not found' }
  $foreground = [FluentCopyE2E]::GetForegroundWindow()
  $unused = [uint32]0
  $foregroundThread = [FluentCopyE2E]::GetWindowThreadProcessId($foreground, [ref]$unused)
  $currentThread = [FluentCopyE2E]::GetCurrentThreadId()
  $attached = $false
  try {
    if ($foregroundThread -and $foregroundThread -ne $currentThread) {
      $attached = [FluentCopyE2E]::AttachThreadInput($currentThread, $foregroundThread, $true)
    }
    [void][FluentCopyE2E]::SetFocus($script:shellView)
  } finally {
    if ($attached) { [void][FluentCopyE2E]::AttachThreadInput($currentThread, $foregroundThread, $false) }
  }
}

function Put-ExplorerItemOnClipboard([object] $window, [string] $path, [bool] $move) {
  $name = [IO.Path]::GetFileName($path)
  $item = $window.Document.Folder.ParseName($name)
  if (-not $item) { throw "Explorer could not resolve $name in the source view" }
  # SVSI_SELECT | SVSI_DESELECTOTHERS | SVSI_ENSUREVISIBLE | SVSI_FOCUSED.
  $window.Document.SelectItem($item, 29)
  Focus-ExplorerShellView $window
  Start-Sleep -Milliseconds 180
  # A stale Shell data object can make ContainsFileDropList return true even
  # when Explorer never handled this Ctrl+C/Ctrl+X.  Clear it first and require
  # the exact selected path before continuing to Paste.
  [Windows.Forms.Clipboard]::Clear()
  [Windows.Forms.SendKeys]::SendWait($(if ($move) { '^x' } else { '^c' }))
  Wait-Condition { Test-ClipboardContainsPaths @($path) } "Explorer did not publish the selected path to the Shell clipboard: $path" 3
}

function Put-AllExplorerItemsOnClipboard([object] $window, [string[]] $paths) {
  Focus-ExplorerShellView $window
  [Windows.Forms.Clipboard]::Clear()
  [Windows.Forms.SendKeys]::SendWait('^a')
  Start-Sleep -Milliseconds 180
  [Windows.Forms.SendKeys]::SendWait('^c')
  Wait-Condition { Test-ClipboardContainsPaths $paths } "Explorer did not publish the exact $($paths.Count)-item selection to the Shell clipboard" 5
}

function Find-TauriPanel([uint32] $processId) {
  $script:panel = [IntPtr]::Zero
  $callback = [FluentCopyE2E+EnumProc]{
    param($handle, $unused)
    $windowPid = [uint32]0
    [void][FluentCopyE2E]::GetWindowThreadProcessId($handle, [ref]$windowPid)
    if ($windowPid -eq $processId) {
      $class = New-Object Text.StringBuilder 100
      [void][FluentCopyE2E]::GetClassName($handle, $class, 100)
      if ($class.ToString() -eq 'Tauri Window') { $script:panel = $handle }
    }
    return $true
  }
  Wait-Condition { [void][FluentCopyE2E]::EnumWindows($callback, [IntPtr]::Zero); $script:panel -ne [IntPtr]::Zero } 'Tauri panel was not created' 10
  return $script:panel
}

function Capture-Window([IntPtr] $handle, [string] $path) {
  $rect = New-Object FluentCopyE2E+RECT
  $result = [FluentCopyE2E]::DwmGetWindowAttribute($handle, 9, [ref]$rect, [Runtime.InteropServices.Marshal]::SizeOf($rect))
  if ($result -ne 0) { throw "DWM bounds failed: $result" }
  $bitmap = New-Object Drawing.Bitmap ($rect.Right - $rect.Left), ($rect.Bottom - $rect.Top)
  $graphics = [Drawing.Graphics]::FromImage($bitmap)
  $dc = $graphics.GetHdc()
  try { if (-not [FluentCopyE2E]::PrintWindow($handle, $dc, 2)) { throw 'PrintWindow failed' } }
  finally { $graphics.ReleaseHdc($dc); $graphics.Dispose() }
  try { $bitmap.Save($path, [Drawing.Imaging.ImageFormat]::Png) } finally { $bitmap.Dispose() }
}

function Stop-FluentCopyNormally([Diagnostics.Process] $process) {
  if ($process.HasExited) { throw 'FluentCopy exited before the normal shutdown check.' }
  $panel = Find-TauriPanel ([uint32]$process.Id)
  if (-not [FluentCopyE2E]::PostMessage($panel, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)) {
    throw 'Could not post WM_CLOSE to the FluentCopy control panel.'
  }
  Wait-Condition { $process.Refresh(); $process.HasExited } 'FluentCopy did not exit through its normal window lifecycle.' 18
}

try {
  New-Item -ItemType Directory -Path $configDirectory -Force | Out-Null
  $config = [ordered]@{
    app_enabled = $true
    engine_mode = 'fast_copy'
    fastcopy_exe = $fastCopyPath
    fastcopy_options = [ordered]@{
      bufsize = 0; autosize = $true; estimate = $false; disk_mode = 'auto'; speed_mode = 'full'; low_io = $false
      verify = $false; no_ui = $true; close = $true; force_close = $true; overwrite = 'true'
      acl = $false; stream = $true; reparse = $true; errlog = $null; filelog = $null
    }
    path_rules = [ordered]@{ blacklist = @(); whitelist = @(); small_file_threshold = 0 }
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
  if (-not $markerExisted) { New-Item -ItemType File -Path $diagnosticMarker -Force | Out-Null }
  $acceptedBefore = Get-AcceptedBatchCount
  Write-Output '[E2E] Starting isolated FluentCopy runtime'
  if (@(Get-Hooks -RequireInspectable).Count) { throw 'Explorer was not clean before E2E test' }
  $app = Start-Process -FilePath $appPath -ArgumentList '--background' -PassThru
  Wait-Condition {
    $explorerPids = @(Get-Process explorer -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id -Unique)
    if (-not $explorerPids.Count) { return $false }
    foreach ($explorerPid in $explorerPids) {
      if (-not (Test-HookReadyEvent ([uint32]$explorerPid))) { return $false }
    }
    return $true
  } 'Not every Explorer PID published the versioned Hook ready event.' 18
  $script:shell = New-Object -ComObject Shell.Application

  Write-Output '[E2E] Submitting Explorer copy paste'
  $copySourceWindow = Open-ExplorerWindow (Split-Path $copySource)
  $copyDestinationWindow = Open-ExplorerWindow $copyDestination
  Wait-Condition { Test-HookLoadedForWindow $copyDestinationWindow } 'Hook did not become ready in the copy destination Explorer process' 12
  Put-ExplorerItemOnClipboard $copySourceWindow $copySource $false
  Focus-Window ([IntPtr]$copyDestinationWindow.HWND)
  [Windows.Forms.SendKeys]::SendWait('^v')
  Wait-Condition { (Get-AcceptedBatchCount) -gt $acceptedBefore } 'Copy completed without a newly accepted FluentCopy Hook batch.' 12
  Wait-Condition { Test-Path -LiteralPath $copyResult } 'Explorer copy did not create its target'
  if ([IO.File]::ReadAllText($copyResult) -ne [IO.File]::ReadAllText($copySource)) { throw 'Copy contents differ' }
  $acceptedAfterCopy = Get-AcceptedBatchCount

  Write-Output "[E2E] Submitting a $batchFileCount-item Explorer copy batch"
  $batchSourceWindow = Open-ExplorerWindow $batchSourceDirectory
  $batchDestinationWindow = Open-ExplorerWindow $batchDestination
  Wait-Condition { Test-HookLoadedForWindow $batchDestinationWindow } 'Hook did not become ready in the batch destination Explorer process' 12
  Put-AllExplorerItemsOnClipboard $batchSourceWindow $batchSourcePaths
  Focus-Window ([IntPtr]$batchDestinationWindow.HWND)
  [Windows.Forms.SendKeys]::SendWait('^v')
  Wait-Condition { (Get-AcceptedBatchCount) -gt $acceptedAfterCopy } "The $batchFileCount-item batch completed without one newly accepted FluentCopy Hook batch." 12
  Wait-Condition { @(Get-ChildItem -LiteralPath $batchDestination -File).Count -eq $batchFileCount } "The $batchFileCount-item Explorer batch did not create every target." 20
  foreach ($sourcePath in $batchSourcePaths) {
    $targetPath = Join-Path $batchDestination ([IO.Path]::GetFileName($sourcePath))
    if (-not (Test-Path -LiteralPath $targetPath -PathType Leaf) -or
        [IO.File]::ReadAllText($targetPath) -ne [IO.File]::ReadAllText($sourcePath)) {
      throw "Batch target content differs: $targetPath"
    }
  }
  $acceptedAfterBatch = Get-AcceptedBatchCount

  Write-Output '[E2E] Submitting real G-drive folder copy to the C-drive root'
  $cRootSourceWindow = Open-ExplorerWindow $cRootSourceParent
  $cRootDestinationWindow = Open-ExplorerWindow 'C:\'
  Wait-Condition { Test-HookLoadedForWindow $cRootDestinationWindow } 'Hook did not become ready in the C-root Explorer process' 12
  Put-ExplorerItemOnClipboard $cRootSourceWindow $cRootSource $false
  Focus-Window ([IntPtr]$cRootDestinationWindow.HWND)
  [Windows.Forms.SendKeys]::SendWait('^v')
  Wait-Condition { (Get-AcceptedBatchCount) -gt $acceptedAfterBatch } 'The C-root folder copy fell back without a newly accepted FluentCopy Hook batch.' 12
  Wait-Condition { Test-Path -LiteralPath $cRootResultPayload -PathType Leaf } 'FluentCopy did not create the copied folder under C:\.' 20
  if (-not ((Get-FileHash -LiteralPath $cRootPayload -Algorithm SHA256).Hash -eq (Get-FileHash -LiteralPath $cRootResultPayload -Algorithm SHA256).Hash)) {
    throw 'The C-root folder copy payload hash differs.'
  }
  $acceptedAfterRootCopy = Get-AcceptedBatchCount

  Write-Output '[E2E] Submitting Explorer cut/move paste'
  $moveSourceWindow = Open-ExplorerWindow (Split-Path $moveSource)
  $moveDestinationWindow = Open-ExplorerWindow $moveDestination
  Wait-Condition { Test-HookLoadedForWindow $moveDestinationWindow } 'Hook did not become ready in the move destination Explorer process' 12
  Put-ExplorerItemOnClipboard $moveSourceWindow $moveSource $true
  Focus-Window ([IntPtr]$moveDestinationWindow.HWND)
  [Windows.Forms.SendKeys]::SendWait('^v')
  Wait-Condition { (Get-AcceptedBatchCount) -gt $acceptedAfterRootCopy } 'Move completed without a newly accepted FluentCopy Hook batch.' 12
  Wait-Condition { (Test-Path -LiteralPath $moveResult) -and -not (Test-Path -LiteralPath $moveSource) } 'Explorer move did not finish'
  if ([IO.File]::ReadAllText($moveResult) -ne $expectedMoveText) { throw 'Move contents differ' }
  $acceptedAfterMove = Get-AcceptedBatchCount

  Write-Output '[E2E] Opening task history for evidence'
  $secondInstance = Start-Process -FilePath $appPath -PassThru
  Wait-Condition { $secondInstance.Refresh(); $secondInstance.HasExited } 'The second FluentCopy instance did not hand off to the existing control panel.' 10
  $app.Refresh()
  if ($app.HasExited) { throw 'The primary FluentCopy process exited during single-instance handoff.' }
  $panel = Find-TauriPanel ([uint32]$app.Id)
  Focus-Window $panel
  Start-Sleep -Milliseconds 900
  $rect = New-Object FluentCopyE2E+RECT
  [void][FluentCopyE2E]::DwmGetWindowAttribute($panel, 9, [ref]$rect, [Runtime.InteropServices.Marshal]::SizeOf($rect))
  # Task history button in the fixed Win11 sidebar, using DWM physical coordinates.
  [void][FluentCopyE2E]::SetCursorPos($rect.Left + 95, $rect.Top + 450)
  [FluentCopyE2E]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)
  [FluentCopyE2E]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
  Start-Sleep -Milliseconds 700
  Capture-Window $panel $screenshot
  $hookProcessesDuringTest = @((Get-Hooks) | Select-Object -ExpandProperty ProcessId -Unique).Count

  Write-Output '[E2E] Requesting normal application shutdown'
  Stop-FluentCopyNormally $app
  Wait-Condition { @(Get-Hooks -RequireInspectable).Count -eq 0 } 'Hook DLLs remained loaded after normal FluentCopy shutdown.' 18
  $normalShutdownComplete = $true
  $testSucceeded = $true

  [pscustomobject]@{
    CopyCreated = Test-Path -LiteralPath $copyResult
    CopyContentsVerified = $true
    BatchItemsCreated = @(Get-ChildItem -LiteralPath $batchDestination -File).Count
    BatchContentsVerified = $true
    CRootFolderCreated = Test-Path -LiteralPath $cRootResult
    CRootPayloadHashVerified = $true
    MoveCreated = Test-Path -LiteralPath $moveResult
    MoveSourceRemoved = -not (Test-Path -LiteralPath $moveSource)
    AcceptedBatchDelta = $acceptedAfterMove - $acceptedBefore
    HookProcessesDuringTest = $hookProcessesDuringTest
    NormalShutdownVerified = $normalShutdownComplete
    TaskEvidence = $screenshot
  } | Format-List
} finally {
  foreach ($window in $testWindows) {
    try { [void][FluentCopyE2E]::PostMessage([IntPtr]$window.HWND, 0x10, [IntPtr]::Zero, [IntPtr]::Zero) } catch {}
  }
  foreach ($window in $testWindows) {
    try { [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($window) } catch {}
  }
  $testWindows.Clear()
  if ($script:shell) {
    try { [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($script:shell) } catch {}
    $script:shell = $null
  }
  [GC]::Collect()
  [GC]::WaitForPendingFinalizers()
  if ($clipboardHadFiles) {
    [Windows.Forms.Clipboard]::SetFileDropList($originalClipboardFiles)
    $restoredItems = @([Windows.Forms.Clipboard]::GetFileDropList())
    $clipboardRestored = $restoredItems.Count -eq $originalClipboardFiles.Count -and
      -not (Compare-Object -ReferenceObject @($originalClipboardFiles) -DifferenceObject $restoredItems)
  } elseif ($clipboardHadText) {
    [Windows.Forms.Clipboard]::SetText($originalClipboardText)
    $clipboardRestored = [Windows.Forms.Clipboard]::ContainsText() -and
      [Windows.Forms.Clipboard]::GetText() -eq $originalClipboardText
  } else {
    [Windows.Forms.Clipboard]::Clear()
    $clipboardRestored = -not [Windows.Forms.Clipboard]::ContainsFileDropList() -and
      -not [Windows.Forms.Clipboard]::ContainsText()
  }
  if ($app -and -not $app.HasExited) {
    try { Stop-FluentCopyNormally $app } catch {
      if ($testSucceeded) { throw }
      Write-Warning "[E2E][FAILURE CLEANUP] Normal shutdown failed: $($_.Exception.Message)"
    }
  }
  if ($app -and -not $app.HasExited -and -not $testSucceeded) {
    Write-Warning '[E2E][FAILURE CLEANUP] Force-stopping the already-failed test runtime.'
    Stop-Process -Id $app.Id -Force
  }
  if (@(Get-Hooks).Count -and -not $testSucceeded) {
    Write-Warning '[E2E][FAILURE CLEANUP] Emergency eject is cleanup only and cannot turn this run into a pass.'
    & $injector --eject --all --dll $hookPath | Out-Null
  }
  $resolvedCRootResult = [IO.Path]::GetFullPath($cRootResult)
  if ((Test-Path -LiteralPath $resolvedCRootResult) -and
      $resolvedCRootResult.StartsWith('C:\FluentCopy-E2E-C-Root-', [StringComparison]::OrdinalIgnoreCase) -and
      [IO.Path]::GetDirectoryName($resolvedCRootResult) -eq 'C:\') {
    Remove-Item -LiteralPath $resolvedCRootResult -Recurse -Force
  }
  if (-not $markerExisted) { Remove-Item -LiteralPath $diagnosticMarker -Force -ErrorAction SilentlyContinue }
  $env:APPDATA = $originalAppData
}

Start-Sleep -Milliseconds 500
$after = @(Get-Hooks -RequireInspectable).Count
$explorers = @(Get-Process explorer -ErrorAction SilentlyContinue)
[pscustomobject]@{
  HookAfterExit = $after
  ExplorerProcesses = $explorers.Count
  ExplorerHandles = ($explorers | Measure-Object HandleCount -Sum).Sum
  ExplorerThreads = ($explorers | ForEach-Object { $_.Threads.Count } | Measure-Object -Sum).Sum
  ClipboardRestored = $clipboardRestored
  NormalShutdownVerified = $normalShutdownComplete
} | Format-List
if ($after) {
  $remaining = (Get-Hooks | ForEach-Object { "PID $($_.ProcessId): $($_.Path)" }) -join '; '
  throw "Hook remained loaded after E2E test: $remaining"
}
if (-not $clipboardRestored) { throw 'The clipboard was not restored after the Explorer E2E test.' }
if ($Diagnostics) {
  Write-Output '[E2E] Hook diagnostics'
  if (Test-Path -LiteralPath $diagnosticLog) { Get-Content -LiteralPath $diagnosticLog -Tail 200 }
  else { Write-Output 'No diagnostic log was created.' }
}
if (-not $normalShutdownComplete) { throw 'Normal FluentCopy shutdown was not verified.' }
