#requires -Version 7.0
<#
.SYNOPSIS
Plans the S3 matrix by default. Record runs ONE scenario interactively.
Report reads saved evidence only. See docs/BENCHMARK-LIVE.md.
#>
[CmdletBinding()]
param(
  [ValidateSet('Plan','Record','Report')][string]$Mode = 'Plan',
  [ValidateRange(1,5)][int]$Scenario,
  [ValidatePattern('^[A-Za-z]$')][string]$SourceDrive,
  [ValidatePattern('^[A-Za-z]$')][string]$DestinationDrive,
  [string]$FcpPath,
  [string]$Conditions,
  [string]$TimingMethod,
  [string]$SsdEvidence,
  [string[]]$Runs,
  [string]$OutputDirectory
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$cases = @(
  @{ id=1; label='NVMe → NVMe'; preset='Small10k'; folder='S3-Small-10000'; files=10000; bytes=10000*4KB }
  @{ id=2; label='NVMe → 无缓存 SSD/exFAT'; preset='Small10k'; folder='S3-Small-10000'; files=10000; bytes=10000*4KB }
  @{ id=3; label='单文件 4 GiB'; preset='SingleLarge'; folder='04-Large-Sequential'; files=1; bytes=4GB }
  @{ id=4; label='200 × 104 MiB'; preset='LargeBatch'; folder='S3-Large-Batch'; files=200; bytes=200*104MB }
  @{ id=5; label='分层混合'; preset='Mixed'; folder='S3-Mixed'; files=10002; bytes=10000*4KB+512MB }
)
$engines = @('Explorer','Robocopy-MT16','FastCopy')
$protocol = 'FluentCopy-S3-v1'
$generator = Join-Path $PSScriptRoot '../../scripts/create-manual-benchmark-data.ps1'

function Get-Schedule {
  foreach ($round in 1..3) {
    foreach ($position in 1..3) {
      $engine = $engines[($round + $position - 2) % 3]
      [pscustomobject]@{
        round=$round; position=$position; engine=$engine
        name="R$round-P$position-$engine"
        clock=if ($engine -eq 'Explorer') { 'drop' } else { 'process' }
      }
    }
  }
}

function Write-NewText([string]$Path, [string]$Body) {
  $bytes = [Text.Encoding]::UTF8.GetBytes($Body)
  $stream = [IO.File]::Open($Path, 'CreateNew', 'Write', 'None')
  try { $stream.Write($bytes, 0, $bytes.Length) } finally { $stream.Dispose() }
}

function Write-Evidence([string]$Path, $Data) {
  Write-NewText $Path ($Data | ConvertTo-Json -Depth 12)
}

function Get-TextDigest([string]$Text) {
  $sha = [Security.Cryptography.SHA256]::Create()
  try {
    return [BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($Text))).Replace('-', '')
  } finally { $sha.Dispose() }
}

function Assert-PlainPath([string]$Path) {
  $part = [IO.Path]::GetFullPath($Path)
  while ($part) {
    if ([IO.File]::GetAttributes($part) -band [IO.FileAttributes]::ReparsePoint) {
      throw "拒绝重解析路径 $part"
    }
    $parent = [IO.Directory]::GetParent($part)
    if (!$parent) { break }
    $part = $parent.FullName
  }
}

function New-PlainDirectory([string]$Path) {
  Assert-PlainPath ([IO.Path]::GetDirectoryName($Path))
  if (Test-Path -LiteralPath $Path) { throw "目录已存在，拒绝复用 $Path" }
  $null = New-Item -Path $Path -ItemType Directory -Force:$false
  Assert-PlainPath $Path
}

function Read-Evidence([string]$Path) {
  Assert-PlainPath $Path
  return [IO.File]::ReadAllText($Path) | ConvertFrom-Json
}

function Get-VolumeIdentity([string]$Letter) {
  $volume = Get-Volume -DriveLetter $Letter -ErrorAction Stop
  $disk = Get-Partition -DriveLetter $Letter -ErrorAction Stop | Get-Disk -ErrorAction Stop
  if (!$volume.UniqueId -or !$volume.FileSystem -or !$volume.AllocationUnitSize -or
      @($disk).Count -ne 1 -or !$disk.FriendlyName) { throw "无法确认卷或磁盘 $Letter" }
  [ordered]@{
    letter=$Letter; id=Get-TextDigest $volume.UniqueId; file_system=[string]$volume.FileSystem
    unit=[long]$volume.AllocationUnitSize; disk_number=$disk.Number
    model=$disk.FriendlyName; bus=[string]$disk.BusType
    disk_id=Get-TextDigest "$($disk.UniqueId)|$($disk.SerialNumber)"
  }
}

function Assert-ScenarioVolumes($Case, $From, $To, [string]$Evidence) {
  if ($Case.id -in 1,2 -and $From.bus -ne 'NVMe') { throw '场景 1、2 需要可确认的 NVMe 源盘。' }
  if ($Case.id -eq 1 -and $To.bus -ne 'NVMe') { throw '场景 1 需要 NVMe 目标盘。' }
  if ($Case.id -eq 2 -and ($To.file_system -ne 'exFAT' -or $From.disk_number -eq $To.disk_number -or
      [string]::IsNullOrWhiteSpace($Evidence))) { throw '场景 2 需独立 exFAT 目标和无缓存 SSD 型号依据。' }
  if ($Case.id -eq 3 -and ($From.file_system -in 'FAT','FAT32' -or $To.file_system -in 'FAT','FAT32')) {
    throw '单个 4 GiB 文件不能使用 FAT/FAT32。'
  }
}

function Assert-FreeSpace($Volume, $Case, [int]$Copies) {
  # Allow one extra cluster per file/directory (especially exFAT), plus headroom.
  $need = [long](($Case.bytes + ($Case.files + 110) * $Volume.unit) * $Copies * 1.15 + 256MB)
  $drive = [IO.DriveInfo]::new($Volume.letter + ':\')
  if ($drive.AvailableFreeSpace -lt $need) { throw "$($drive.Name) 可用空间不足，需要至少 $need 字节。" }
}

function Get-BinaryIdentity([string]$Path) {
  Assert-PlainPath $Path
  $version = [Diagnostics.FileVersionInfo]::GetVersionInfo($Path).FileVersion
  if (!$version -and [IO.Path]::GetFileName($Path) -eq 'fcp.exe') {
    # Some console launchers have no PE version. Bind the launcher by hash and
    # require the version of FastCopy.exe from this installation separately.
    $version = '无版本资源，按 SHA-256 识别'
  }
  if (!$version) { throw "无法确认版本 $Path" }
  [ordered]@{ version=$version; sha256=(Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash }
}

function Get-EnvironmentIdentity {
  $from = Get-VolumeIdentity $SourceDrive
  $to = if ($SourceDrive -eq $DestinationDrive) { $from } else { Get-VolumeIdentity $DestinationDrive }
  [ordered]@{
    host_id=Get-TextDigest $env:COMPUTERNAME
    windows=[Environment]::OSVersion.VersionString; powershell=$PSVersionTable.PSVersion.ToString()
    source=$from; target=$to; same_volume=($from.id -eq $to.id); same_disk=($from.disk_number -eq $to.disk_number)
    explorer=Get-BinaryIdentity (Join-Path $env:windir 'explorer.exe')
    robocopy=Get-BinaryIdentity $robocopyPath
    fastcopy=Get-BinaryIdentity (Join-Path (Split-Path -Parent $FcpPath) 'FastCopy.exe')
    console=Get-BinaryIdentity $FcpPath
    harness=(Get-FileHash -LiteralPath $PSCommandPath -Algorithm SHA256).Hash
    generator=(Get-FileHash -LiteralPath $generator -Algorithm SHA256).Hash
  }
}

function Get-TreeManifest([string]$Root, $Case) {
  Assert-PlainPath $Root
  $pending = [Collections.Generic.Stack[string]]::new()
  $pending.Push($Root)
  $lines = [Collections.Generic.List[string]]::new()
  $count = 0
  $bytes = 0L
  while ($pending.Count) {
    $dir = $pending.Pop()
    foreach ($entry in [IO.Directory]::EnumerateFileSystemEntries($dir)) {
      $attributes = [IO.File]::GetAttributes($entry)
      if ($attributes -band [IO.FileAttributes]::ReparsePoint) { throw "拒绝链接 $entry" }
      $relative = [IO.Path]::GetRelativePath($Root, $entry)
      if ($attributes -band [IO.FileAttributes]::Directory) {
        $lines.Add("D|$relative")
        $pending.Push($entry)
      } else {
        $size = [IO.FileInfo]::new($entry).Length
        $count++
        $bytes += $size
        if ($count -gt $Case.files -or $bytes -gt $Case.bytes) { throw "超出预期规模 $Root" }
        $hash = (Get-FileHash -LiteralPath $entry -Algorithm SHA256).Hash
        $lines.Add("F|$relative|$size|$hash")
      }
    }
  }
  if ($count -ne $Case.files -or $bytes -ne $Case.bytes) { throw "清单不符 $Root ($count files, $bytes bytes)" }
  $lines.Sort([StringComparer]::Ordinal)
  return [string]::Join([string][char]10, $lines.ToArray())
}

function Read-DropTimes {
  Write-Host '仅限本人确认的原生 Explorer 复制。放手至首响应、首写、完成，单位毫秒，空格分隔；缺测用 - 。'
  $raw = (Read-Host '例如输入三列实测值，回退或失败请直接按回车').Trim()
  $parts = @($raw -split '\s+')
  if ($parts.Count -ne 3) { throw '未确认 Explorer 原生结果，停止该场景。' }
  $times = [ordered]@{ response_ms=$null; first_write_ms=$null; complete_ms=$null }
  $index = 0
  foreach ($key in @($times.Keys)) {
    $part = $parts[$index++]
    if ($part -eq '-') { continue }
    if ($part -notmatch '^\d{1,9}(\.\d{1,6})?$') { throw "非法毫秒数 $part" }
    $times[$key] = [double]$part
  }
  return $times
}

function Get-EngineArguments($Step, [string]$Source, [string]$Expected) {
  if ($Step.engine -eq 'Robocopy-MT16') {
    return @($Source,$Expected,'/E','/MT:16','/COPY:DAT','/DCOPY:T','/R:0','/W:0','/XJ','/NFL','/NDL','/NP')
  }
  $container = [IO.Path]::GetDirectoryName($Expected)
  return @('/cmd=force_copy','/estimate=FALSE','/disk_mode=auto','/speed=full',
    '/low_io=FALSE','/verify=FALSE','/no_ui','/balloon=FALSE','/auto_close','/acl=FALSE',
    '/stream=FALSE','/reparse=FALSE',$Source,"/to=$container\")
}

function Invoke-EngineTrial($Step, [string]$Source, [string]$Expected, [string]$Log) {
  $isRobo = $Step.engine -eq 'Robocopy-MT16'
  $command = if ($isRobo) { $robocopyPath } else { $FcpPath }
  $arguments = @(Get-EngineArguments $Step $Source $Expected)
  $info = [Diagnostics.ProcessStartInfo]::new()
  $info.FileName = $command
  $info.UseShellExecute = $false
  $info.RedirectStandardOutput = $true
  $info.RedirectStandardError = $true
  foreach ($argument in $arguments) { $info.ArgumentList.Add($argument) }
  $watch = [Diagnostics.Stopwatch]::StartNew()
  $process = [Diagnostics.Process]::Start($info)
  try {
    $stdout = $process.StandardOutput.ReadToEndAsync()
    $stderr = $process.StandardError.ReadToEndAsync()
    $process.WaitForExit()
    $watch.Stop()
    $exitCode = $process.ExitCode
    Write-NewText $Log ($stdout.GetAwaiter().GetResult() + [Environment]::NewLine + $stderr.GetAwaiter().GetResult())
    if (($isRobo -and $exitCode -ne 1) -or (!$isRobo -and $exitCode -ne 0)) {
      throw "$($Step.engine) 返回 $exitCode，请检查 $Log"
    }
    return [ordered]@{ elapsed_ms=$watch.Elapsed.TotalMilliseconds; exit_code=$exitCode; arguments=$arguments }
  } finally { $process.Dispose() }
}

function Assert-RunRoots([string]$SourceRoot,[string]$TargetRoot,[string]$Id) {
  $owner = Read-Evidence (Join-Path $SourceRoot '.fluentcopy-manual-benchmark-owner.json')
  $targetOwner = Read-Evidence (Join-Path $TargetRoot '.s3-owner.json')
  if ($owner.kind -ne 'FluentCopyManualBenchmark' -or $owner.run_id -ne $Id -or
      $targetOwner.kind -ne $protocol -or $targetOwner.run_id -ne $Id) { throw '运行标记不匹配。' }
}

function Start-Scenario($Case) {
  if (!$IsWindows -or !$SourceDrive -or !$DestinationDrive -or
      [string]::IsNullOrWhiteSpace($Conditions) -or [string]::IsNullOrWhiteSpace($TimingMethod) -or
      $FcpPath -notmatch '^[a-z]:\\.+\\fcp\.exe$') {
    throw '请在 Windows 提供源盘、目标盘、已安装的 fcp.exe 绝对路径、环境和计时方法。'
  }
  $SourceDrive = $SourceDrive.ToUpperInvariant()
  $DestinationDrive = $DestinationDrive.ToUpperInvariant()
  $robocopyPath = Join-Path ([Environment]::SystemDirectory) 'robocopy.exe'
  $environment = Get-EnvironmentIdentity
  Assert-ScenarioVolumes $Case $environment.source $environment.target $SsdEvidence
  Assert-FreeSpace $environment.source $Case $(if ($environment.same_volume) { 10 } else { 1 })
  if (!$environment.same_volume) { Assert-FreeSpace $environment.target $Case 9 }

  $id = [guid]::NewGuid().ToString('N')
  $sourceRoot = "$SourceDrive" + ":\FluentCopy-Manual-Benchmark-$id"
  $targetRoot = "$DestinationDrive" + ":\FluentCopy-S3-Targets-$id"
  $source = Join-Path $sourceRoot "Source\$($Case.folder)"
  $run = Join-Path $sourceRoot 'S3'
  Write-Host "S3-$($Case.id) $($Case.label)，源 $source，目标 $targetRoot"
  Write-Host "保留 1 份源和 9 份副本，合计净数据 $([math]::Round(10*$Case.bytes/1GB,3)) GiB。请关闭接管并保持系统条件一致。"
  if ((Read-Host '输入 RECORD 确认生成和测量') -cne 'RECORD') { throw '未确认，未创建样本。' }

  New-PlainDirectory $targetRoot
  Write-Evidence (Join-Path $targetRoot '.s3-owner.json') ([ordered]@{kind=$protocol; run_id=$id})
  $null = & $generator -DriveLetters $SourceDrive -RunId $id -Preset $Case.preset -LargeFileSizeMiB 4096 -LargeBatchFileCount 200 -LargeBatchFileSizeMiB 104 -PassThru
  Assert-RunRoots $sourceRoot $targetRoot $id
  New-PlainDirectory $run
  Write-Host "本轮记录目录 $run"
  $reference = Get-TreeManifest $source $Case
  $manifest = Get-TextDigest $reference
  Write-NewText (Join-Path $run 'manifest.txt') $reference
  $header = [ordered]@{
    protocol=$protocol; run_id=$id; scenario=$Case.id; started=[datetime]::UtcNow.ToString('o')
    source=$source; target_root=$targetRoot; files=$Case.files; bytes=$Case.bytes; manifest=$manifest
    environment=$environment; conditions=$Conditions; timing_method=$TimingMethod; ssd_evidence=$SsdEvidence
  }
  $headerPath = Join-Path $run 'session.json'
  Write-Evidence $headerPath $header
  $sessionHash = (Get-FileHash -LiteralPath $headerPath -Algorithm SHA256).Hash
  $remaining = 9
  foreach ($step in Get-Schedule) {
    $container = Join-Path $targetRoot $step.name
    $expected = Join-Path $container $Case.folder
    $row = [ordered]@{
      session_sha256=$sessionHash; run_id=$id; scenario=$Case.id
      round=$step.round; position=$step.position; engine=$step.engine; clock=$step.clock
      source=$source; destination=$expected; started=[datetime]::UtcNow.ToString('o')
      source_sha256=$null; target_sha256=$null; verified=$false
      drop=$null; process=$null; evidence=$null; error=$null
    }
    try {
      Write-Host "$($step.name) 核对环境和源数据…"
      Assert-RunRoots $sourceRoot $targetRoot $id
      $current = Get-EnvironmentIdentity
      if (($current | ConvertTo-Json -Depth 6 -Compress) -cne ($environment | ConvertTo-Json -Depth 6 -Compress)) {
        throw '设备、卷、版本或执行文件已变动。'
      }
      Assert-FreeSpace $current.target $Case $remaining
      $row.source_sha256 = Get-TextDigest (Get-TreeManifest $source $Case)
      if ($row.source_sha256 -ne $manifest) { throw '源清单变化。' }
      New-PlainDirectory $container
      if ([IO.Directory]::GetFileSystemEntries($container).Length) { throw "目标非空 $container" }
      if ($step.engine -eq 'Explorer') {
        Write-Host "现在请用原生 Explorer 按住 Ctrl 拖放整个文件夹 $source"
        Write-Host "到空白目录 $container ，确认是复制。待完成后再填写。"
        $row.drop = Read-DropTimes
        $row.evidence = (Read-Host '输入原生窗口/跟踪证据编号并确认无接管，例如 EXPLORER clip01；异常按回车').Trim()
        if ($row.evidence -cnotmatch '^EXPLORER \S') { throw '未确认真实 Explorer 复制。' }
      } else {
        $log = Join-Path $run "$($step.name).log"
        $row.process = Invoke-EngineTrial $step $source $expected $log
      }
      Assert-RunRoots $sourceRoot $targetRoot $id
      Assert-PlainPath $container
      if ([IO.Directory]::GetFileSystemEntries($container).Length -ne 1) { throw '本轮目录含多余项目或缺少结果。' }
      $row.target_sha256 = Get-TextDigest (Get-TreeManifest $expected $Case)
      if ($row.target_sha256 -ne $manifest) { throw '目标清单与源不一致。' }
      $row.verified = $true
      $remaining--
    } catch {
      $row.error = $_.Exception.Message
      throw
    } finally {
      Assert-PlainPath $run
      Write-Evidence (Join-Path $run "$($step.name).json") $row
    }
  }
  Assert-RunRoots $sourceRoot $targetRoot $id
  if ((Get-EnvironmentIdentity | ConvertTo-Json -Depth 6 -Compress) -cne ($environment | ConvertTo-Json -Depth 6 -Compress)) {
    throw '末次环境校验失败。'
  }
  if ((Get-TextDigest (Get-TreeManifest $source $Case)) -ne $manifest) { throw '末次源校验失败。' }
  Write-Evidence (Join-Path $run 'finished.json') ([ordered]@{
    session_sha256=$sessionHash; source_sha256=$manifest; ended=[datetime]::UtcNow.ToString('o')
  })
  return $run
}

function Test-Milliseconds($Value) {
  return ($Value -is [long] -or $Value -is [int] -or $Value -is [double]) -and
    [double]::IsFinite($Value) -and $Value -ge 0
}

function Get-RowIssue($Row, $Step, $Session, [string]$Hash, $Case) {
  # Do not require the original target drive to be mounted to review a report.
  $expected = [IO.Path]::Combine($Session.target_root, $Step.name, $Case.folder)
  if ($Row.session_sha256 -cne $Hash -or $Row.run_id -cne $Session.run_id -or
      $Row.scenario -ne $Case.id -or $Row.round -ne $Step.round -or $Row.position -ne $Step.position -or
      $Row.engine -cne $Step.engine -or $Row.clock -cne $Step.clock -or
      $Row.source -cne $Session.source -or $Row.destination -cne $expected) {
    return '记录批次、引擎、计时、路径或轮序不匹配'
  }
  if ($Row.error) { return "失败：$($Row.error)" }
  if ($Row.verified -isnot [bool] -or !$Row.verified -or $Row.source_sha256 -cne $Session.manifest -or
      $Row.target_sha256 -cne $Session.manifest) { return '校验未通过' }
  if ($Step.clock -eq 'drop') {
    if ($null -ne $Row.process -or $Row.evidence -cnotmatch '^EXPLORER \S') { return '未确认原生复制' }
    $d = $Row.drop
    if (!(Test-Milliseconds $d.complete_ms) -or $d.complete_ms -le 0 -or
        !(Test-Milliseconds $d.response_ms) -or !(Test-Milliseconds $d.first_write_ms)) { return '三段计时缺测或非法' }
    if ($d.complete_ms -lt $d.response_ms -or $d.complete_ms -lt $d.first_write_ms) { return '完成时间早于响应或首写' }
  } else {
    $p = $Row.process
    if ($null -ne $Row.drop -or !(Test-Milliseconds $p.elapsed_ms) -or $p.elapsed_ms -le 0) { return '进程计时缺失或非法' }
    $expectedArgs = @(Get-EngineArguments $Step $Row.source $Row.destination)
    $successCode = if ($Step.engine -eq 'Robocopy-MT16') { 1 } else { 0 }
    if ($p.exit_code -ne $successCode -or ($expectedArgs | ConvertTo-Json -Compress) -cne ($p.arguments | ConvertTo-Json -Compress)) {
      return '引擎参数或退出码异常'
    }
  }
}

function Read-Session([string]$Path) {
  $root = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Path)
  $headerPath = Join-Path $root 'session.json'
  $header = Read-Evidence $headerPath
  if ($header.protocol -cne $protocol -or $header.run_id -cnotmatch '^[0-9a-f]{32}$' -or
      $header.scenario -notin (1..5)) { throw "不支持的会话 $root" }
  $case = $cases[$header.scenario - 1]
  $envInfo = $header.environment
  $from = $envInfo.source
  $to = $envInfo.target
  Assert-ScenarioVolumes $case $from $to $header.ssd_evidence
  $expectedSource = $from.letter + ":\FluentCopy-Manual-Benchmark-$($header.run_id)\Source\$($case.folder)"
  $expectedTarget = $to.letter + ":\FluentCopy-S3-Targets-$($header.run_id)"
  if ($header.source -cne $expectedSource -or $header.target_root -cne $expectedTarget -or
      $header.files -ne $case.files -or $header.bytes -ne $case.bytes -or
      !$header.conditions -or !$header.timing_method -or !$from.id -or !$to.id -or
      $envInfo.same_volume -ne ($from.id -eq $to.id)) { throw "场景或环境记录不匹配 $root" }
  foreach ($binary in @('explorer','robocopy','fastcopy','console')) {
    if (!$envInfo.$binary.version -or $envInfo.$binary.sha256 -cnotmatch '^[A-F0-9]{64}$') { throw "版本或摘要缺失 $binary" }
  }
  $manifestPath = Join-Path $root 'manifest.txt'
  Assert-PlainPath $manifestPath
  if ((Get-FileHash -LiteralPath $manifestPath -Algorithm SHA256).Hash -cne $header.manifest) {
    throw "清单已变化 $root"
  }
  $hash = (Get-FileHash -LiteralPath $headerPath -Algorithm SHA256).Hash
  $problems = [Collections.Generic.List[string]]::new()
  $rows = @(foreach ($step in Get-Schedule) {
    $file = Join-Path $root "$($step.name).json"
    $row = $null
    $issue = '缺测'
    if (Test-Path -LiteralPath $file -PathType Leaf) {
      try {
        $row = Read-Evidence $file
        $issue = Get-RowIssue $row $step $header $hash $case
      } catch { $issue = $_.Exception.Message }
    }
    if ($issue) { $problems.Add("$($step.name) $issue") }
    [pscustomobject]@{ step=$step; issue=$issue; row=$row }
  })
  $finishPath = Join-Path $root 'finished.json'
  if (Test-Path -LiteralPath $finishPath -PathType Leaf) {
    $finish = Read-Evidence $finishPath
    if ($finish.session_sha256 -cne $hash -or $finish.source_sha256 -cne $header.manifest) {
      $problems.Add('末次源校验不匹配')
    }
  } else { $problems.Add('会话未完成') }
  [pscustomobject]@{ session=$header; problems=$problems.ToArray(); rows=$rows; complete=($problems.Count -eq 0) }
}

function Format-Measurement($Value) {
  if (!(Test-Milliseconds $Value)) { return '—' }
  return $Value.ToString('0.######', [Globalization.CultureInfo]::InvariantCulture)
}

function New-S3Report([string[]]$Paths) {
  $sessions = @{}
  $buildKey = $null
  foreach ($path in $Paths) {
    $data = Read-Session $path
    $header = $data.session
    $key = [int]$header.scenario
    if ($sessions.ContainsKey($key)) { throw "同一场景 $key 只能提交一次独立会话，禁止拼轮。" }
    $e = $header.environment
    $build = @($e.host_id,$e.windows,$e.powershell,$e.harness,$e.generator,$e.explorer.sha256,
      $e.robocopy.sha256,$e.fastcopy.sha256,$e.console.sha256,$header.conditions,$header.timing_method) | ConvertTo-Json -Compress
    if ($buildKey -and $buildKey -cne $build) { throw '主机、版本、执行文件、环境或计时方法不同，请分开报告。' }
    $buildKey = $build
    $sessions[$key] = $data
  }
  if ($sessions[1] -and $sessions[2] -and $sessions[1].session.manifest -cne $sessions[2].session.manifest) {
    throw '两组小文件的清单不一致，不能合表。'
  }

  $lines = [Collections.Generic.List[string]]::new()
  $lines.Add('# FluentCopy S3 · 本机记录')
  $lines.Add('')
  $lines.Add('单位为毫秒。Explorer 从放手计时。命令行从启动到进程退出。校验在计时后。横线代表缺测或该指标不适用。')
  $lines.Add('')
  $lines.Add('|场景|引擎|轮/位|首响应|首写|拖放完成|进程耗时|状态|')
  $lines.Add('|---|---|---|---:|---:|---:|---:|---|')
  $medians = [Collections.Generic.List[object]]::new()
  $completed = 0
  foreach ($case in $cases) {
    $data = $sessions[$case.id]
    $index = 0
    if ($data -and $data.complete) { $completed++ }
    foreach ($step in Get-Schedule) {
      $status = '未测'
      $values = @('—','—','—','—')
      if ($data) {
        $entry = $data.rows[$index]
        $status = if ($entry.issue) { '不计入' } else { '已核验' }
        if (!$entry.issue -or $entry.issue -eq '三段计时缺测或非法') {
          $row = $entry.row
          if ($step.clock -eq 'drop') {
            $values[0] = Format-Measurement $row.drop.response_ms
            $values[1] = Format-Measurement $row.drop.first_write_ms
            $values[2] = Format-Measurement $row.drop.complete_ms
          } else { $values[3] = Format-Measurement $row.process.elapsed_ms }
        }
      }
      $lines.Add("|$($case.id)|$($step.engine)|$($step.round)/$($step.position)|$($values -join '|')|$status|")
      $index++
    }
    if (!$data -or !$data.complete) { continue }
    foreach ($engine in $engines) {
      $samples = @($data.rows | Where-Object { $_.step.engine -eq $engine } | ForEach-Object { $_.row })
      $summary = [ordered]@{ scenario=$case.id; engine=$engine; response_ms=$null; first_write_ms=$null; complete_ms=$null; elapsed_ms=$null }
      if ($engine -eq 'Explorer') {
        foreach ($field in @('response_ms','first_write_ms','complete_ms')) {
          $summary[$field] = @($samples | ForEach-Object { $_.drop.$field } | Sort-Object)[1]
        }
      } else {
        $summary.elapsed_ms = @($samples | ForEach-Object { $_.process.elapsed_ms } | Sort-Object)[1]
      }
      $medians.Add([pscustomobject]$summary)
    }
  }

  $lines.Add('')
  $lines.Add("## 完整场景 $completed/5 · 三轮中位数（ms）")
  $lines.Add('')
  $lines.Add('未齐九格的场景不计算中位数。两种时钟不得混算，报告不推导 Explorer 提速。')
  $lines.Add('')
  $lines.Add('|场景|引擎|首响应|首写|拖放完成|进程耗时|')
  $lines.Add('|---|---|---:|---:|---:|---:|')
  foreach ($m in $medians) {
    $lines.Add("|$($m.scenario)|$($m.engine)|$(Format-Measurement $m.response_ms)|$(Format-Measurement $m.first_write_ms)|$(Format-Measurement $m.complete_ms)|$(Format-Measurement $m.elapsed_ms)|")
  }
  $lines.Add('')
  foreach ($case in $cases) {
    $data = $sessions[$case.id]
    $lines.Add("### $($case.id) · $($case.label)")
    if (!$data) { $lines.Add('未测'); continue }
    $header = $data.session
    $e = $header.environment
    $scope = if ($e.same_volume) { '同卷' } elseif ($e.same_disk) { '同盘跨卷' } else { '跨盘' }
    $lines.Add("- $scope · $($e.source.letter) $($e.source.model) $($e.source.file_system) → $($e.target.letter) $($e.target.model) $($e.target.file_system)")
    $lines.Add("- Explorer $($e.explorer.version) · Robocopy $($e.robocopy.version) · FastCopy $($e.fastcopy.version) · fcp $($e.console.version)")
    $lines.Add("- $($header.files) 个文件，$($header.bytes) 字节。会话 $($header.run_id)，清单 SHA-256 $($header.manifest)")
    $lines.Add("- 环境 $($header.conditions) · 计时 $($header.timing_method)")
    if ($case.id -eq 2) { $lines.Add("- SSD 人工依据 $($header.ssd_evidence)") }
    foreach ($problem in $data.problems) { $lines.Add("- $problem") }
    $lines.Add('')
  }
  if ($OutputDirectory) {
    $out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
    New-PlainDirectory $out
    $report = [ordered]@{
      protocol=$protocol; complete=($completed -eq 5); complete_scenarios=$completed; cases=$cases
      schedule=@(Get-Schedule); sessions=@($sessions.Values); medians_ms=$medians.ToArray()
    }
    Write-Evidence (Join-Path $out 's3-report.json') $report
    Write-NewText (Join-Path $out 'BENCHMARK-LIVE.md') ($lines -join [Environment]::NewLine)
    Write-Host "已保存 $out"
  }
  $lines -join [Environment]::NewLine
}

switch ($Mode) {
  'Plan' {
    foreach ($case in $cases) {
      Write-Output "$($case.id) $($case.label) · $($case.files) files · $($case.bytes) bytes · 9 copies + 1 source"
    }
    Write-Output 'Plan only. No devices queried, no data generated.'
    Get-Schedule
  }
  'Record' {
    if (!$Scenario) { throw 'Record 必须指定一个场景编号 1 至 5。' }
    $path = Start-Scenario $cases[$Scenario - 1]
    New-S3Report @($path)
  }
  'Report' {
    if (!$Runs) { throw 'Report 需要 -Runs 指定各场景的 S3 记录目录。' }
    New-S3Report $Runs
  }
}
