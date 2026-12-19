#requires -Version 7.0

<#
.SYNOPSIS
Runs a controlled FastCopy-versus-Robocopy file transfer benchmark.

.DESCRIPTION
The script creates a unique, marker-protected run directory below the supplied
benchmark roots. It never deletes the supplied roots or any pre-existing files.
"Windows-Robocopy" is a Windows file API baseline and is not presented as an
exact measurement of the Explorer transfer dialog.
#>

[CmdletBinding()]
param(
  [string]$BenchmarkRoot,

  [string]$DestinationBenchmarkRoot,

  [ValidateSet('SmallFiles', 'LargeFile', 'Both')]
  [string]$Scenario = 'Both',

  [ValidateSet('Windows', 'FastCopy', 'Both', 'WindowsMT16', 'All')]
  [string]$Engines = 'Both',

  [ValidateRange(1, 1000000)]
  [int]$SmallFileCount = 1000,

  [ValidateRange(1, 1024)]
  [int]$SmallFileSizeKiB = 4,

  [ValidateRange(1, 16384)]
  [int]$LargeFileSizeMiB = 128,

  [ValidateRange(3, 20)]
  [int]$Trials = 3,

  [ValidateRange(1, 5)]
  [int]$WarmupRuns = 1,

  [ValidateSet('Sample', 'Full')]
  [string]$VerificationMode = 'Sample',

  [ValidateRange(1, 4096)]
  [int]$HashSampleSize = 32,

  [ValidateRange(30, 7200)]
  [int]$TimeoutSeconds = 600,

  [string]$FastCopyPath,

  [switch]$KeepData,

  [switch]$DryRun,

  [switch]$PassThru
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$script:OwnerMarkerName = '.fluentcopy-benchmark-owner.json'
$script:WindowsBaselineName = 'Windows-Robocopy (Windows file API baseline; not Explorer)'
$script:WindowsMt16BaselineName = 'Windows-Robocopy-MT16 (Robocopy /MT:16; not Explorer)'

function Get-NormalizedFullPath {
  param([Parameter(Mandatory)][string]$Path)

  return [IO.Path]::GetFullPath($Path).TrimEnd(
    [IO.Path]::DirectorySeparatorChar,
    [IO.Path]::AltDirectorySeparatorChar
  )
}

function Test-PathWithinRoot {
  param(
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][string]$Candidate,
    [switch]$AllowRoot
  )

  $normalizedRoot = Get-NormalizedFullPath $Root
  $normalizedCandidate = Get-NormalizedFullPath $Candidate
  if ($normalizedCandidate.Equals($normalizedRoot, [StringComparison]::OrdinalIgnoreCase)) {
    return $AllowRoot.IsPresent
  }

  $prefix = "$normalizedRoot$([IO.Path]::DirectorySeparatorChar)"
  return $normalizedCandidate.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)
}

function Assert-NoReparsePointInExistingPath {
  param([Parameter(Mandatory)][string]$Path)

  $cursor = Get-NormalizedFullPath $Path
  while ($cursor) {
    if (Test-Path -LiteralPath $cursor) {
      $item = Get-Item -LiteralPath $cursor -Force
      if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Benchmark paths cannot pass through a reparse point: $cursor"
      }
    }

    $parent = Split-Path -Parent $cursor
    if (-not $parent -or $parent.Equals($cursor, [StringComparison]::OrdinalIgnoreCase)) {
      break
    }
    $cursor = $parent
  }
}

function Initialize-OwnedRunRoot {
  param(
    [Parameter(Mandatory)][string]$RunRoot,
    [Parameter(Mandatory)][string]$RunId
  )

  $normalized = Get-NormalizedFullPath $RunRoot
  if (Test-Path -LiteralPath $normalized) {
    throw "The unique benchmark run directory already exists: $normalized"
  }

  Assert-NoReparsePointInExistingPath (Split-Path -Parent $normalized)
  [void](New-Item -ItemType Directory -Path $normalized -Force:$false)
  Assert-NoReparsePointInExistingPath $normalized

  $markerPath = Join-Path $normalized $script:OwnerMarkerName
  $marker = [ordered]@{
    kind = 'FluentCopyTransferBenchmark'
    run_id = $RunId
    created_utc = [DateTime]::UtcNow.ToString('o')
  }
  [IO.File]::WriteAllText(
    $markerPath,
    ($marker | ConvertTo-Json -Depth 3),
    [Text.UTF8Encoding]::new($false)
  )
  return $normalized
}

function Assert-OwnedPath {
  param(
    [Parameter(Mandatory)][string]$RunRoot,
    [Parameter(Mandatory)][string]$Candidate,
    [Parameter(Mandatory)][string]$RunId
  )

  $normalizedRoot = Get-NormalizedFullPath $RunRoot
  $normalizedCandidate = Get-NormalizedFullPath $Candidate
  if (-not (Test-PathWithinRoot -Root $normalizedRoot -Candidate $normalizedCandidate)) {
    throw "Refusing to access a path outside the owned run root: $normalizedCandidate"
  }

  $markerPath = Join-Path $normalizedRoot $script:OwnerMarkerName
  if (-not (Test-Path -LiteralPath $markerPath -PathType Leaf)) {
    throw "Refusing destructive cleanup because the ownership marker is missing: $markerPath"
  }

  $marker = Get-Content -Raw -LiteralPath $markerPath | ConvertFrom-Json
  if ($marker.kind -ne 'FluentCopyTransferBenchmark' -or $marker.run_id -ne $RunId) {
    throw "Refusing destructive cleanup because the ownership marker does not match this run."
  }

  Assert-NoReparsePointInExistingPath $normalizedCandidate
  return $normalizedCandidate
}

function Remove-OwnedTree {
  param(
    [Parameter(Mandatory)][string]$RunRoot,
    [Parameter(Mandatory)][string]$Candidate,
    [Parameter(Mandatory)][string]$RunId
  )

  if (-not (Test-Path -LiteralPath $Candidate)) {
    return
  }
  $safePath = Assert-OwnedPath -RunRoot $RunRoot -Candidate $Candidate -RunId $RunId
  Remove-Item -LiteralPath $safePath -Recurse -Force
}

function Resolve-FastCopyExecutable {
  param([string]$RequestedPath)

  if ($RequestedPath) {
    $resolved = Get-NormalizedFullPath $RequestedPath
    if (-not (Test-Path -LiteralPath $resolved -PathType Leaf)) {
      throw "The explicitly requested FastCopy executable does not exist: $resolved"
    }
    return $resolved
  }

  $candidates = [Collections.Generic.List[string]]::new()
  if ($env:FLUENTCOPY_FASTCOPY_EXE) {
    $candidates.Add($env:FLUENTCOPY_FASTCOPY_EXE)
  }
  if ($env:USERPROFILE) {
    $candidates.Add((Join-Path $env:USERPROFILE 'FastCopy\FastCopy.exe'))
  }
  if ($env:LOCALAPPDATA) {
    $candidates.Add((Join-Path $env:LOCALAPPDATA 'Programs\FastCopy\FastCopy.exe'))
  }
  if ($env:ProgramFiles) {
    $candidates.Add((Join-Path $env:ProgramFiles 'FastCopy\FastCopy.exe'))
  }
  if (${env:ProgramFiles(x86)}) {
    $candidates.Add((Join-Path ${env:ProgramFiles(x86)} 'FastCopy\FastCopy.exe'))
  }
  $candidates.Add('C:\FastCopy\FastCopy.exe')
  $candidates.Add('D:\FastCopy\FastCopy.exe')

  $fromPath = Get-Command 'FastCopy.exe' -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
  if ($fromPath) {
    $candidates.Insert(0, $fromPath.Source)
  }

  foreach ($candidate in $candidates) {
    if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
      return Get-NormalizedFullPath $candidate
    }
  }
  return $null
}

function Get-FastCopyCommandPath {
  param([Parameter(Mandatory)][string]$ExecutablePath)

  if ([IO.Path]::GetFileName($ExecutablePath).Equals('fcp.exe', [StringComparison]::OrdinalIgnoreCase)) {
    return $ExecutablePath
  }
  $consolePath = Join-Path (Split-Path -Parent $ExecutablePath) 'fcp.exe'
  if (Test-Path -LiteralPath $consolePath -PathType Leaf) {
    return Get-NormalizedFullPath $consolePath
  }
  return $ExecutablePath
}

function New-SmallFilesDataset {
  param(
    [Parameter(Mandatory)][string]$DatasetPath,
    [Parameter(Mandatory)][int]$Count,
    [Parameter(Mandatory)][int]$SizeKiB
  )

  [void](New-Item -ItemType Directory -Path $DatasetPath -Force:$false)
  $buffer = [byte[]]::new($SizeKiB * 1KB)
  [Random]::new(20260822).NextBytes($buffer)
  $currentDirectory = $null

  for ($index = 0; $index -lt $Count; $index++) {
    $directoryName = 'group-{0:D5}' -f [int][Math]::Floor($index / 100)
    $directoryPath = Join-Path $DatasetPath $directoryName
    if ($directoryPath -ne $currentDirectory) {
      [void](New-Item -ItemType Directory -Path $directoryPath -Force:$true)
      $currentDirectory = $directoryPath
    }
    $filePath = Join-Path $directoryPath ('file-{0:D8}.bin' -f $index)
    [IO.File]::WriteAllBytes($filePath, $buffer)
  }
}

function New-LargeFileDataset {
  param(
    [Parameter(Mandatory)][string]$DatasetPath,
    [Parameter(Mandatory)][int]$SizeMiB
  )

  [void](New-Item -ItemType Directory -Path $DatasetPath -Force:$false)
  $filePath = Join-Path $DatasetPath 'payload.bin'
  $buffer = [byte[]]::new(1MB)
  [Random]::new(20260822).NextBytes($buffer)
  $stream = [IO.File]::Open($filePath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
  try {
    for ($index = 0; $index -lt $SizeMiB; $index++) {
      $stream.Write($buffer, 0, $buffer.Length)
    }
    $stream.Flush($true)
  }
  finally {
    $stream.Dispose()
  }
}

function Get-FileInventory {
  param([Parameter(Mandatory)][string]$Root)

  $files = @(Get-ChildItem -LiteralPath $Root -File -Recurse -Force | Sort-Object FullName)
  $bytes = [long]0
  foreach ($file in $files) {
    $bytes += $file.Length
  }
  return [ordered]@{
    count = $files.Count
    bytes = $bytes
    files = $files
  }
}

function Select-VerificationFiles {
  param(
    [Parameter(Mandatory)][object[]]$Files,
    [Parameter(Mandatory)][string]$Mode,
    [Parameter(Mandatory)][int]$SampleSize
  )

  if ($Mode -eq 'Full' -or $Files.Count -le $SampleSize) {
    return @($Files)
  }

  $selected = [Collections.Generic.List[object]]::new()
  $seen = [Collections.Generic.HashSet[int]]::new()
  for ($sample = 0; $sample -lt $SampleSize; $sample++) {
    $position = [int][Math]::Round(($sample * ($Files.Count - 1)) / [Math]::Max(1, $SampleSize - 1))
    if ($seen.Add($position)) {
      $selected.Add($Files[$position])
    }
  }
  return @($selected)
}

function New-ReferenceManifest {
  param(
    [Parameter(Mandatory)][string]$DatasetPath,
    [Parameter(Mandatory)][string]$Mode,
    [Parameter(Mandatory)][int]$SampleSize
  )

  $inventory = Get-FileInventory $DatasetPath
  $hashes = [Collections.Generic.List[object]]::new()
  $selected = Select-VerificationFiles -Files $inventory.files -Mode $Mode -SampleSize $SampleSize
  foreach ($file in $selected) {
    $hashes.Add([ordered]@{
      relative_path = [IO.Path]::GetRelativePath($DatasetPath, $file.FullName)
      length = [long]$file.Length
      sha256 = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash
    })
  }

  return [ordered]@{
    count = $inventory.count
    bytes = $inventory.bytes
    hashes = @($hashes)
  }
}

function Test-CopiedDataset {
  param(
    [Parameter(Mandatory)][string]$DestinationPath,
    [Parameter(Mandatory)]$Manifest
  )

  if (-not (Test-Path -LiteralPath $DestinationPath -PathType Container)) {
    return [ordered]@{
      passed = $false
      file_count_match = $false
      byte_count_match = $false
      hashes_checked = 0
      hash_mismatches = @('destination directory is missing')
    }
  }

  $inventory = Get-FileInventory $DestinationPath
  $mismatches = [Collections.Generic.List[string]]::new()
  foreach ($reference in $Manifest.hashes) {
    $destinationFile = Join-Path $DestinationPath $reference.relative_path
    if (-not (Test-Path -LiteralPath $destinationFile -PathType Leaf)) {
      $mismatches.Add("missing: $($reference.relative_path)")
      continue
    }
    $item = Get-Item -LiteralPath $destinationFile -Force
    if ([long]$item.Length -ne [long]$reference.length) {
      $mismatches.Add("length mismatch: $($reference.relative_path)")
      continue
    }
    $actualHash = (Get-FileHash -LiteralPath $destinationFile -Algorithm SHA256).Hash
    if ($actualHash -ne $reference.sha256) {
      $mismatches.Add("SHA-256 mismatch: $($reference.relative_path)")
    }
  }

  $countMatches = [long]$inventory.count -eq [long]$Manifest.count
  $bytesMatch = [long]$inventory.bytes -eq [long]$Manifest.bytes
  return [ordered]@{
    passed = $countMatches -and $bytesMatch -and $mismatches.Count -eq 0
    file_count_match = $countMatches
    byte_count_match = $bytesMatch
    hashes_checked = $Manifest.hashes.Count
    hash_mismatches = @($mismatches)
  }
}

function Wait-ForExpectedShape {
  param(
    [Parameter(Mandatory)][string]$DestinationPath,
    [Parameter(Mandatory)]$Manifest,
    [Parameter(Mandatory)][int]$Timeout
  )

  $deadline = [DateTime]::UtcNow.AddSeconds($Timeout)
  do {
    if (Test-Path -LiteralPath $DestinationPath -PathType Container) {
      $inventory = Get-FileInventory $DestinationPath
      if ([long]$inventory.count -eq [long]$Manifest.count -and [long]$inventory.bytes -eq [long]$Manifest.bytes) {
        return
      }
    }
    Start-Sleep -Milliseconds 50
  } while ([DateTime]::UtcNow -lt $deadline)

  throw "Timed out waiting for the destination shape: $DestinationPath"
}

function Write-CommandOutputLog {
  param(
    [Parameter(Mandatory)][string]$LogPath,
    $Output
  )

  $text = if ($null -eq $Output) { '' } else { ($Output | Out-String) }
  [IO.File]::WriteAllText($LogPath, $text, [Text.UTF8Encoding]::new($false))
}

function Invoke-WindowsBaselineCopy {
  param(
    [Parameter(Mandatory)][string]$SourcePath,
    [Parameter(Mandatory)][string]$DestinationPath,
    [Parameter(Mandatory)][string]$LogPath,
    [switch]$MultiThreaded
  )

  $robocopy = Get-Command 'robocopy.exe' -CommandType Application -ErrorAction Stop | Select-Object -First 1
  $arguments = @(
    $SourcePath,
    $DestinationPath,
    '/E',
    '/R:0',
    '/W:0',
    '/COPY:DAT',
    '/DCOPY:T',
    '/XJ',
    '/NFL',
    '/NDL',
    '/NJH',
    '/NJS',
    '/NP'
  )
  if ($MultiThreaded) { $arguments += '/MT:16' }

  $stopwatch = [Diagnostics.Stopwatch]::StartNew()
  $output = & $robocopy.Source @arguments 2>&1
  $exitCode = $LASTEXITCODE
  $stopwatch.Stop()
  Write-CommandOutputLog -LogPath $LogPath -Output $output
  if ($exitCode -ge 8) {
    throw "Robocopy failed with exit code $exitCode. See $LogPath"
  }
  return $stopwatch.Elapsed.TotalSeconds
}

function Invoke-FastCopyCopy {
  param(
    [Parameter(Mandatory)][string]$CommandPath,
    [Parameter(Mandatory)][string]$SourcePath,
    [Parameter(Mandatory)][string]$DestinationContainer,
    [Parameter(Mandatory)][string]$ExpectedDestination,
    [Parameter(Mandatory)]$Manifest,
    [Parameter(Mandatory)][string]$LogPath,
    [Parameter(Mandatory)][int]$Timeout
  )

  $destinationArgument = $DestinationContainer
  if (-not $destinationArgument.EndsWith([IO.Path]::DirectorySeparatorChar)) {
    $destinationArgument += [IO.Path]::DirectorySeparatorChar
  }
  $fastCopyLog = [IO.Path]::ChangeExtension($LogPath, '.fastcopy.log')
  $arguments = @(
    '/cmd=force_copy',
    '/estimate=FALSE',
    '/disk_mode=auto',
    '/speed=full',
    '/low_io=FALSE',
    '/verify=FALSE',
    '/no_ui',
    '/balloon=FALSE',
    '/auto_close',
    '/acl=FALSE',
    '/stream=FALSE',
    '/reparse=FALSE',
    '/log',
    "/logfile=$fastCopyLog",
    $SourcePath,
    "/to=$destinationArgument"
  )

  $stopwatch = [Diagnostics.Stopwatch]::StartNew()
  $output = & $CommandPath @arguments 2>&1
  $exitCode = $LASTEXITCODE
  if ($exitCode -ne 0) {
    $stopwatch.Stop()
    Write-CommandOutputLog -LogPath $LogPath -Output $output
    throw "FastCopy failed with exit code $exitCode. See $LogPath"
  }

  Wait-ForExpectedShape -DestinationPath $ExpectedDestination -Manifest $Manifest -Timeout $Timeout
  $stopwatch.Stop()
  Write-CommandOutputLog -LogPath $LogPath -Output $output
  return $stopwatch.Elapsed.TotalSeconds
}

function Get-Median {
  param([Parameter(Mandatory)][double[]]$Values)

  $sorted = @($Values | Sort-Object)
  if ($sorted.Count % 2 -eq 1) {
    return [double]$sorted[[Math]::Floor($sorted.Count / 2)]
  }
  $upper = [int]($sorted.Count / 2)
  return ([double]$sorted[$upper - 1] + [double]$sorted[$upper]) / 2
}

function Get-AlternatingEngineOrder {
  param(
    [Parameter(Mandatory)][AllowEmptyCollection()][string[]]$AvailableEngines,
    [Parameter(Mandatory)][int]$Iteration
  )

  $order = [string[]]$AvailableEngines.Clone()
  if ($order.Count -eq 3) {
    # Give each engine each position once per three trials. Reverse the next block.
    $offset = ($Iteration - 1) % 3
    if ([Math]::Floor(($Iteration - 1) / 3) % 2 -eq 1) { [Array]::Reverse($order) }
    return @(for ($index = 0; $index -lt 3; $index++) { $order[($index + $offset) % 3] })
  }
  if ($Iteration % 2 -eq 0) {
    [Array]::Reverse($order)
  }
  return $order
}

function Get-VolumeDetails {
  param([Parameter(Mandatory)][string]$Path)

  $root = [IO.Path]::GetPathRoot((Get-NormalizedFullPath $Path))
  $driveLetter = $root.TrimEnd('\').TrimEnd(':')
  if ($driveLetter.Length -ne 1) {
    return [ordered]@{ path_root = $root; details = 'Volume details unavailable for this path type.' }
  }

  $driveInfo = [IO.DriveInfo]::new($root)
  $details = [ordered]@{
    path_root = $root
    drive_letter = $driveLetter
    file_system = $driveInfo.DriveFormat
    volume_label = $driveInfo.VolumeLabel
    size_bytes = [long]$driveInfo.TotalSize
    free_bytes = [long]$driveInfo.AvailableFreeSpace
    drive_type = [string]$driveInfo.DriveType
    disk_number = $null
    disk_model = $null
    bus_type = $null
    media_type = $null
    query_source = 'System.IO.DriveInfo'
  }

  try {
    $volume = Get-Volume -DriveLetter $driveLetter -ErrorAction Stop
    $partition = Get-Partition -DriveLetter $driveLetter -ErrorAction Stop
    $disk = $partition | Get-Disk -ErrorAction Stop
    $details.file_system = $volume.FileSystem
    $details.volume_label = $volume.FileSystemLabel
    $details.size_bytes = [long]$volume.Size
    $details.free_bytes = [long]$volume.SizeRemaining
    $details.disk_number = $disk.Number
    $details.disk_model = $disk.Model
    $details.bus_type = [string]$disk.BusType
    $details.media_type = [string]$disk.MediaType
    $details.query_source = 'Storage module'
  }
  catch {
    $details.storage_query_error = $_.Exception.Message
    try {
      $logicalDisk = Get-CimInstance Win32_LogicalDisk -Filter "DeviceID='$driveLetter`:'" -ErrorAction Stop
      $partition = Get-CimAssociatedInstance -InputObject $logicalDisk -Association Win32_LogicalDiskToPartition -ResultClassName Win32_DiskPartition -ErrorAction Stop | Select-Object -First 1
      $disk = if ($partition) {
        Get-CimAssociatedInstance -InputObject $partition -Association Win32_DiskDriveToDiskPartition -ResultClassName Win32_DiskDrive -ErrorAction Stop | Select-Object -First 1
      }
      else {
        $null
      }
      if ($disk) {
        $details.disk_number = $disk.Index
        $details.disk_model = $disk.Model
        $details.media_type = $disk.MediaType
        $details.bus_type = $disk.InterfaceType
        $details.query_source = 'System.IO.DriveInfo + CIM fallback'
      }
    }
    catch {
      $details.cim_query_error = $_.Exception.Message
    }
  }
  return $details
}

function Get-SystemDetails {
  $details = [ordered]@{
    captured_utc = [DateTime]::UtcNow.ToString('o')
    powershell = $PSVersionTable.PSVersion.ToString()
    os = [Environment]::OSVersion.VersionString
    processor = $null
    physical_memory_bytes = $null
  }
  try {
    $os = Get-CimInstance Win32_OperatingSystem -ErrorAction Stop
    $computer = Get-CimInstance Win32_ComputerSystem -ErrorAction Stop
    $processor = Get-CimInstance Win32_Processor -ErrorAction Stop | Select-Object -First 1
    $details.os = "$($os.Caption) $($os.Version) build $($os.BuildNumber)"
    $details.processor = $processor.Name.Trim()
    $details.physical_memory_bytes = [long]$computer.TotalPhysicalMemory
  }
  catch {
    $details.cim_query = "unavailable: $($_.Exception.Message)"
  }
  return $details
}

function ConvertTo-MarkdownReport {
  param([Parameter(Mandatory)]$Report)

  $lines = [Collections.Generic.List[string]]::new()
  $lines.Add('# FluentCopy transfer benchmark')
  $lines.Add('')
  $lines.Add("- Run ID: ``$($Report.run_id)``")
  $lines.Add("- Started (UTC): $($Report.started_utc)")
  $lines.Add("- Verification: $($Report.configuration.verification_mode)")
  $lines.Add("- Trials: $($Report.configuration.trials) measured + $($Report.configuration.warmup_runs) warm-up per engine/scenario")
  if ($Report.configuration.requested_engine_labels -contains 'Windows-Robocopy') {
    $lines.Add("- Baseline: $($Report.methodology.windows_baseline)")
  }
  if ($Report.methodology.windows_mt16_baseline) {
    $lines.Add("- Additional baseline: $($Report.methodology.windows_mt16_baseline)")
  }
  $lines.Add('')
  $lines.Add('> This is a result for this machine, these volumes, and this dataset only. Robocopy is a Windows file API baseline; it is not an exact Explorer-dialog measurement and must not be marketed as one.')
  $lines.Add('')
  $lines.Add('## Summary')
  $lines.Add('')
  $lines.Add('| Scenario | Engine | Trials | Average (s) | Median (s) | Median MiB/s |')
  $lines.Add('|---|---|---:|---:|---:|---:|')
  foreach ($summary in $Report.summaries) {
    $lines.Add("| $($summary.scenario) | $($summary.engine) | $($summary.trials) | $($summary.average_seconds) | $($summary.median_seconds) | $($summary.median_mib_per_second) |")
  }
  if ($Report.improvements.Count -gt 0) {
    $lines.Add('')
    $lines.Add('## FastCopy comparison')
    $lines.Add('')
    $lines.Add('| Scenario | Baseline median (s) | FastCopy median (s) | Seconds saved | Improvement |')
    $lines.Add('|---|---:|---:|---:|---:|')
    foreach ($comparison in $Report.improvements) {
      $lines.Add("| $($comparison.scenario) | $($comparison.baseline_median_seconds) | $($comparison.fastcopy_median_seconds) | $($comparison.seconds_saved) | $($comparison.improvement_percent)% |")
    }
  }
  if ($Report.mt16_improvements.Count -gt 0) {
    $lines.Add('')
    $lines.Add('## FastCopy comparison against Robocopy /MT:16')
    $lines.Add('')
    $lines.Add('| Scenario | Robocopy /MT:16 median (s) | FastCopy median (s) | Seconds saved | Improvement |')
    $lines.Add('|---|---:|---:|---:|---:|')
    foreach ($comparison in $Report.mt16_improvements) {
      $lines.Add("| $($comparison.scenario) | $($comparison.baseline_median_seconds) | $($comparison.fastcopy_median_seconds) | $($comparison.seconds_saved) | $($comparison.improvement_percent)% |")
    }
  }
  $lines.Add('')
  $lines.Add('## Measured trials')
  $lines.Add('')
  $lines.Add('| Scenario | Trial | Order | Engine | Seconds | MiB/s | Verified |')
  $lines.Add('|---|---:|---:|---|---:|---:|---|')
  foreach ($result in $Report.results) {
    $lines.Add("| $($result.scenario) | $($result.trial) | $($result.order) | $($result.engine) | $($result.elapsed_seconds) | $($result.mib_per_second) | $($result.verification.passed) |")
  }
  $lines.Add('')
  $lines.Add('## Skipped engines')
  $lines.Add('')
  if ($Report.skipped.Count -eq 0) {
    $lines.Add('None.')
  }
  else {
    foreach ($skip in $Report.skipped) {
      $lines.Add("- $($skip.engine): $($skip.reason)")
    }
  }
  $lines.Add('')
  $lines.Add('## Interpretation limits')
  $lines.Add('')
  $lines.Add('- Alternating or rotating order reduces order bias, but Windows cache, antivirus, thermal state, and other processes can still affect results.')
  $lines.Add('- Verification runs after each timed copy and is excluded from elapsed time.')
  $lines.Add('- Positive improvement means the FastCopy median was faster; a negative value means it was slower.')
  $lines.Add('- Publish only the measured numbers together with dataset, volume, trial count, and baseline labels.')
  return $lines -join [Environment]::NewLine
}

$runId = [Guid]::NewGuid().ToString('N')
$startedUtc = [DateTime]::UtcNow.ToString('o')
$defaultBase = [IO.Path]::GetTempPath()
$sourceBase = if ($BenchmarkRoot) { Get-NormalizedFullPath $BenchmarkRoot } else { Get-NormalizedFullPath $defaultBase }
$destinationBase = if ($DestinationBenchmarkRoot) { Get-NormalizedFullPath $DestinationBenchmarkRoot } else { $sourceBase }
$runDirectoryName = "FluentCopy-Benchmark-$runId"
$sourceRunRoot = Join-Path $sourceBase $runDirectoryName
$destinationRunRoot = if ($destinationBase.Equals($sourceBase, [StringComparison]::OrdinalIgnoreCase)) {
  $sourceRunRoot
}
else {
  Join-Path $destinationBase $runDirectoryName
}
[string[]]$selectedScenarios = if ($Scenario -eq 'Both') { @('SmallFiles', 'LargeFile') } else { @($Scenario) }
[string[]]$requestedEngineNames = switch ($Engines) {
  'Windows' { 'Windows-Robocopy' }
  'FastCopy' { 'FastCopy' }
  'Both' { 'Windows-Robocopy'; 'FastCopy' }
  'WindowsMT16' { 'Windows-Robocopy-MT16' }
  'All' { 'Windows-Robocopy'; 'Windows-Robocopy-MT16'; 'FastCopy' }
}
$mt16Baseline = if ($requestedEngineNames -contains 'Windows-Robocopy-MT16') { $script:WindowsMt16BaselineName } else { $null }
$fastCopyExecutable = Resolve-FastCopyExecutable $FastCopyPath
$fastCopyCommand = if ($fastCopyExecutable) { Get-FastCopyCommandPath $fastCopyExecutable } else { $null }

$plan = [ordered]@{
  dry_run = $true
  run_id = $runId
  source_run_root = $sourceRunRoot
  destination_run_root = $destinationRunRoot
  scenarios = $selectedScenarios
  engines = $Engines
  requested_engine_labels = $requestedEngineNames
  trials = $Trials
  warmup_runs = $WarmupRuns
  windows_baseline = $script:WindowsBaselineName
  windows_mt16_baseline = $mt16Baseline
  fastcopy = if ($fastCopyCommand) { $fastCopyCommand } else { 'not found; FastCopy will be skipped' }
  dataset = [ordered]@{
    small_file_count = $SmallFileCount
    small_file_size_kib = $SmallFileSizeKiB
    large_file_size_mib = $LargeFileSizeMiB
  }
  filesystem_changes = 'none (DryRun)'
}

if ($DryRun) {
  $planJson = $plan | ConvertTo-Json -Depth 8 -Compress
  if ($PassThru) {
    Write-Output $planJson
  }
  else {
    Write-Host ($plan | ConvertTo-Json -Depth 8)
  }
  return
}

$sourceRunRoot = Initialize-OwnedRunRoot -RunRoot $sourceRunRoot -RunId $runId
if (-not $destinationRunRoot.Equals($sourceRunRoot, [StringComparison]::OrdinalIgnoreCase)) {
  $destinationRunRoot = Initialize-OwnedRunRoot -RunRoot $destinationRunRoot -RunId $runId
}
$sourceWork = Join-Path $sourceRunRoot 'work\source'
$destinationWork = Join-Path $destinationRunRoot 'work\destination'
$reportsRoot = Join-Path $sourceRunRoot 'reports'
[void](New-Item -ItemType Directory -Path $sourceWork -Force:$false)
[void](New-Item -ItemType Directory -Path $destinationWork -Force:$false)
[void](New-Item -ItemType Directory -Path $reportsRoot -Force:$false)

$cleanup = [ordered]@{
  requested = -not $KeepData.IsPresent
  source_removed = $false
  destination_removed = $false
  error = $null
}

try {
  $datasets = [Collections.Generic.List[object]]::new()
  foreach ($selectedScenario in $selectedScenarios) {
    $datasetPath = Join-Path $sourceWork $selectedScenario
    if ($selectedScenario -eq 'SmallFiles') {
      New-SmallFilesDataset -DatasetPath $datasetPath -Count $SmallFileCount -SizeKiB $SmallFileSizeKiB
    }
    else {
      New-LargeFileDataset -DatasetPath $datasetPath -SizeMiB $LargeFileSizeMiB
    }
    $manifest = New-ReferenceManifest -DatasetPath $datasetPath -Mode $VerificationMode -SampleSize $HashSampleSize
    $datasets.Add([ordered]@{
      scenario = $selectedScenario
      path = $datasetPath
      manifest = $manifest
    })
  }

  $availableEngines = [Collections.Generic.List[string]]::new()
  $skipped = [Collections.Generic.List[object]]::new()
  if ($Engines -ne 'FastCopy') {
    [void](Get-Command 'robocopy.exe' -CommandType Application -ErrorAction Stop)
  }
  foreach ($engine in $requestedEngineNames) {
    if ($engine -eq 'FastCopy' -and -not $fastCopyCommand) {
      $skipped.Add([ordered]@{
        engine = 'FastCopy'
        reason = 'FastCopy was not found on this machine; no binary was downloaded or bundled.'
      })
      continue
    }
    $availableEngines.Add($engine)
  }

  $results = [Collections.Generic.List[object]]::new()
  foreach ($dataset in $datasets) {
    for ($warmup = 1; $warmup -le $WarmupRuns; $warmup++) {
      $warmupOrder = @(Get-AlternatingEngineOrder -AvailableEngines @($availableEngines) -Iteration $warmup)
      $orderPosition = 0
      foreach ($engine in $warmupOrder) {
        $orderPosition++
        $container = Join-Path $destinationWork "$($dataset.scenario)\warmup-$warmup-$orderPosition-$engine"
        [void](New-Item -ItemType Directory -Path $container -Force:$false)
        $expected = Join-Path $container ([IO.Path]::GetFileName($dataset.path))
        $logPath = Join-Path $reportsRoot "warmup-$($dataset.scenario)-$warmup-$engine.log"
        if ($engine -ne 'FastCopy') {
          [void](Invoke-WindowsBaselineCopy -SourcePath $dataset.path -DestinationPath $expected -LogPath $logPath -MultiThreaded:($engine -eq 'Windows-Robocopy-MT16'))
        }
        else {
          [void](Invoke-FastCopyCopy -CommandPath $fastCopyCommand -SourcePath $dataset.path -DestinationContainer $container -ExpectedDestination $expected -Manifest $dataset.manifest -LogPath $logPath -Timeout $TimeoutSeconds)
        }
        $verification = Test-CopiedDataset -DestinationPath $expected -Manifest $dataset.manifest
        if (-not $verification.passed) {
          throw "Warm-up verification failed for $engine / $($dataset.scenario)."
        }
      }
    }

    for ($trial = 1; $trial -le $Trials; $trial++) {
      $trialOrder = @(Get-AlternatingEngineOrder -AvailableEngines @($availableEngines) -Iteration $trial)
      $orderPosition = 0
      foreach ($engine in $trialOrder) {
        $orderPosition++
        $container = Join-Path $destinationWork "$($dataset.scenario)\trial-$trial-$orderPosition-$engine"
        [void](New-Item -ItemType Directory -Path $container -Force:$false)
        $expected = Join-Path $container ([IO.Path]::GetFileName($dataset.path))
        $logPath = Join-Path $reportsRoot "trial-$($dataset.scenario)-$trial-$engine.log"
        $elapsed = if ($engine -ne 'FastCopy') {
          Invoke-WindowsBaselineCopy -SourcePath $dataset.path -DestinationPath $expected -LogPath $logPath -MultiThreaded:($engine -eq 'Windows-Robocopy-MT16')
        }
        else {
          Invoke-FastCopyCopy -CommandPath $fastCopyCommand -SourcePath $dataset.path -DestinationContainer $container -ExpectedDestination $expected -Manifest $dataset.manifest -LogPath $logPath -Timeout $TimeoutSeconds
        }
        $verification = Test-CopiedDataset -DestinationPath $expected -Manifest $dataset.manifest
        if (-not $verification.passed) {
          throw "Measured verification failed for $engine / $($dataset.scenario) / trial $trial."
        }
        $mib = [double]$dataset.manifest.bytes / 1MB
        # Group-Object resolves note properties, not OrderedDictionary keys. Keep every timed
        # sample as a PSCustomObject so scenario+engine grouping cannot silently collapse all
        # measurements into the first row.
        $results.Add([pscustomobject][ordered]@{
          scenario = $dataset.scenario
          trial = $trial
          order = $orderPosition
          engine = $engine
          elapsed_seconds = [Math]::Round([double]$elapsed, 6)
          mib_per_second = if ($elapsed -gt 0) { [Math]::Round($mib / [double]$elapsed, 3) } else { $null }
          bytes = [long]$dataset.manifest.bytes
          files = [long]$dataset.manifest.count
          verification = $verification
        })
      }
    }
  }

  $summaries = [Collections.Generic.List[object]]::new()
  foreach ($group in ($results | Group-Object scenario, engine)) {
    $items = @($group.Group)
    $seconds = [double[]]@($items | ForEach-Object { [double]$_.elapsed_seconds })
    $medianSeconds = Get-Median $seconds
    $averageSeconds = ($seconds | Measure-Object -Average).Average
    $medianThroughput = if ($medianSeconds -gt 0) { ([double]$items[0].bytes / 1MB) / $medianSeconds } else { $null }
    $summaries.Add([pscustomobject][ordered]@{
      scenario = $items[0].scenario
      engine = $items[0].engine
      trials = $items.Count
      average_seconds = [Math]::Round([double]$averageSeconds, 6)
      median_seconds = [Math]::Round([double]$medianSeconds, 6)
      median_mib_per_second = if ($null -ne $medianThroughput) { [Math]::Round([double]$medianThroughput, 3) } else { $null }
    })
  }

  $improvements = [Collections.Generic.List[object]]::new()
  $mt16Improvements = [Collections.Generic.List[object]]::new()
  foreach ($selectedScenario in $selectedScenarios) {
    $fastCopy = $summaries | Where-Object { $_.scenario -eq $selectedScenario -and $_.engine -eq 'FastCopy' } | Select-Object -First 1
    if (-not $fastCopy) { continue }
    $baselines = $summaries | Where-Object { $_.scenario -eq $selectedScenario -and $_.engine -ne 'FastCopy' }
    foreach ($baseline in $baselines) {
      if ([double]$baseline.median_seconds -le 0) { continue }
      $saved = [double]$baseline.median_seconds - [double]$fastCopy.median_seconds
      $percent = ($saved / [double]$baseline.median_seconds) * 100
      $comparison = [pscustomobject][ordered]@{
        scenario = $selectedScenario
        baseline_median_seconds = $baseline.median_seconds
        fastcopy_median_seconds = $fastCopy.median_seconds
        seconds_saved = [Math]::Round($saved, 6)
        improvement_percent = [Math]::Round($percent, 2)
      }
      if ($baseline.engine -eq 'Windows-Robocopy-MT16') { $mt16Improvements.Add($comparison) }
      else { $improvements.Add($comparison) }
    }
  }

  if (-not $KeepData) {
    try {
      Remove-OwnedTree -RunRoot $sourceRunRoot -Candidate $sourceWork -RunId $runId
      $cleanup.source_removed = -not (Test-Path -LiteralPath $sourceWork)
      Remove-OwnedTree -RunRoot $destinationRunRoot -Candidate $destinationWork -RunId $runId
      $cleanup.destination_removed = -not (Test-Path -LiteralPath $destinationWork)
    }
    catch {
      $cleanup.error = $_.Exception.Message
      throw
    }
  }

  $jsonReportPath = Join-Path $reportsRoot 'benchmark-report.json'
  $markdownReportPath = Join-Path $reportsRoot 'benchmark-report.md'
  $status = if ($results.Count -eq 0) { 'skipped' } elseif ($skipped.Count -gt 0) { 'completed_with_skips' } else { 'completed' }
  $report = [ordered]@{
    status = $status
    run_id = $runId
    started_utc = $startedUtc
    completed_utc = [DateTime]::UtcNow.ToString('o')
    configuration = [ordered]@{
      scenarios = $selectedScenarios
      requested_engines = $Engines
      requested_engine_labels = $requestedEngineNames
      trials = $Trials
      warmup_runs = $WarmupRuns
      verification_mode = $VerificationMode
      hash_sample_size = $HashSampleSize
      small_file_count = $SmallFileCount
      small_file_size_kib = $SmallFileSizeKiB
      large_file_size_mib = $LargeFileSizeMiB
      keep_data = $KeepData.IsPresent
    }
    methodology = [ordered]@{
      windows_baseline = $script:WindowsBaselineName
      windows_mt16_baseline = $mt16Baseline
      order = 'Two engines alternate on successive trials. Three engines rotate through all positions in each three-trial block and reverse direction in the next block.'
      timing = 'Copy process plus any completion wait; post-copy verification is excluded.'
      claim_scope = 'This machine, these volumes, this dataset, and this run only.'
    }
    fastcopy = [ordered]@{
      detected = $null -ne $fastCopyExecutable
      executable = $fastCopyExecutable
      command = $fastCopyCommand
      version = if ($fastCopyExecutable) { (Get-Item -LiteralPath $fastCopyExecutable).VersionInfo.FileVersion } else { $null }
    }
    system = Get-SystemDetails
    volumes = [ordered]@{
      source = Get-VolumeDetails $sourceRunRoot
      destination = Get-VolumeDetails $destinationRunRoot
    }
    work_paths = [ordered]@{
      source = $sourceWork
      destination = $destinationWork
    }
    cleanup = $cleanup
    skipped = @($skipped)
    results = @($results)
    summaries = @($summaries)
    improvements = @($improvements)
    mt16_improvements = $mt16Improvements.ToArray()
    report_paths = [ordered]@{
      json = $jsonReportPath
      markdown = $markdownReportPath
    }
  }

  [IO.File]::WriteAllText(
    $jsonReportPath,
    ($report | ConvertTo-Json -Depth 14),
    [Text.UTF8Encoding]::new($false)
  )
  [IO.File]::WriteAllText(
    $markdownReportPath,
    (ConvertTo-MarkdownReport $report),
    [Text.UTF8Encoding]::new($false)
  )

  if ($PassThru) {
    Write-Output ($report | ConvertTo-Json -Depth 14 -Compress)
  }
  else {
    Write-Host "FluentCopy benchmark completed: $status"
    Write-Host "JSON: $jsonReportPath"
    Write-Host "Markdown: $markdownReportPath"
    foreach ($summary in $summaries) {
      Write-Host ("{0} / {1}: median {2}s, average {3}s" -f $summary.scenario, $summary.engine, $summary.median_seconds, $summary.average_seconds)
    }
  }
}
catch {
  if (-not $KeepData) {
    try {
      Remove-OwnedTree -RunRoot $sourceRunRoot -Candidate $sourceWork -RunId $runId
      Remove-OwnedTree -RunRoot $destinationRunRoot -Candidate $destinationWork -RunId $runId
    }
    catch {
      Write-Warning "Benchmark cleanup also failed: $($_.Exception.Message)"
    }
  }
  throw
}
