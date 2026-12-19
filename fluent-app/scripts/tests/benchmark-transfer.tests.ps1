#requires -Version 7.0

[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Assert-True {
  param(
    [Parameter(Mandatory)]
    [bool]$Condition,

    [Parameter(Mandatory)]
    [string]$Message
  )

  if (-not $Condition) {
    throw "ASSERTION FAILED: $Message"
  }
}

$scriptPath = Join-Path (Split-Path -Parent $PSScriptRoot) 'benchmark-transfer.ps1'
$testId = [Guid]::NewGuid().ToString('N')
$testRoot = Join-Path ([IO.Path]::GetTempPath()) "FluentCopy-Benchmark-Test-$testId"
$dryRunRoot = Join-Path $testRoot 'dry-run-root'
$realRunRoot = Join-Path $testRoot 'real-run-root'

try {
  $dryRunJson = & $scriptPath `
    -BenchmarkRoot $dryRunRoot `
    -Scenario SmallFiles `
    -Engines Windows `
    -SmallFileCount 7 `
    -SmallFileSizeKiB 1 `
    -Trials 3 `
    -WarmupRuns 1 `
    -DryRun `
    -PassThru

  $dryRun = $dryRunJson | ConvertFrom-Json
  Assert-True ($dryRun.dry_run -eq $true) 'DryRun result must be explicitly identified.'
  Assert-True (-not (Test-Path -LiteralPath $dryRunRoot)) 'DryRun must not create its benchmark root.'
  Assert-True ($dryRun.scenarios -is [Array]) 'Scenario lists must keep a stable JSON array shape even with one item.'
  Assert-True ($dryRun.trials -eq 3) 'DryRun must preserve the requested trial count.'
  Assert-True ($dryRun.windows_baseline -match 'Robocopy') 'The Windows baseline must be named precisely.'

  $volumeRoot = [IO.Path]::GetPathRoot($testRoot)
  $rootPlanJson = & $scriptPath -BenchmarkRoot $volumeRoot -Scenario SmallFiles -Engines Windows -DryRun -PassThru
  $rootPlan = $rootPlanJson | ConvertFrom-Json
  $expectedRootPrefix = [IO.Path]::GetFullPath($volumeRoot)
  Assert-True ($rootPlan.source_run_root.StartsWith($expectedRootPrefix, [StringComparison]::OrdinalIgnoreCase)) 'A volume-root parent must remain rooted rather than becoming a drive-relative path.'

  [void](New-Item -ItemType Directory -Path $realRunRoot -Force:$false)
  $sentinelPath = Join-Path $realRunRoot 'pre-existing-user-file.txt'
  [IO.File]::WriteAllText($sentinelPath, 'must remain unchanged', [Text.UTF8Encoding]::new($false))

  $resultJson = & $scriptPath `
    -BenchmarkRoot $realRunRoot `
    -Scenario SmallFiles `
    -Engines Both `
    -SmallFileCount 7 `
    -SmallFileSizeKiB 1 `
    -Trials 3 `
    -WarmupRuns 1 `
    -VerificationMode Full `
    -PassThru

  $result = $resultJson | ConvertFrom-Json
  Assert-True ($result.status -in @('completed', 'completed_with_skips')) 'The tiny benchmark must complete; absent FastCopy may be skipped.'
  Assert-True (@($result.results | Where-Object { $_.engine -eq 'Windows-Robocopy' }).Count -eq 3) 'Warmup runs must not be included in Windows baseline results.'
  Assert-True (@($result.results | Where-Object { -not $_.verification.passed }).Count -eq 0) 'Every measured copy must pass verification.'
  Assert-True (@($result.results | Where-Object { $_.engine -notin @('Windows-Robocopy', 'FastCopy') }).Count -eq 0) 'Results must use precise engine labels.'
  $fastCopyResults = @($result.results | Where-Object { $_.engine -eq 'FastCopy' } | Sort-Object trial)
  if ($fastCopyResults.Count -gt 0) {
    Assert-True ($fastCopyResults.Count -eq 3) 'An available FastCopy engine must have three measured trials.'
    $windowsResults = @($result.results | Where-Object { $_.engine -eq 'Windows-Robocopy' } | Sort-Object trial)
    Assert-True ($windowsResults[0].order -eq 1 -and $fastCopyResults[0].order -eq 2) 'Odd trials must start with the Windows baseline.'
    Assert-True ($fastCopyResults[1].order -eq 1 -and $windowsResults[1].order -eq 2) 'Even trials must reverse the engine order.'
  }
  Assert-True (Test-Path -LiteralPath $result.report_paths.json) 'The JSON report must exist.'
  Assert-True (Test-Path -LiteralPath $result.report_paths.markdown) 'The Markdown report must exist.'
  Assert-True (-not (Test-Path -LiteralPath $result.work_paths.source)) 'Generated source data must be removed by default.'
  Assert-True (-not (Test-Path -LiteralPath $result.work_paths.destination)) 'Generated destination data must be removed by default.'
  Assert-True ((Get-Content -Raw -LiteralPath $sentinelPath) -eq 'must remain unchanged') 'Pre-existing files in the supplied parent root must remain unchanged.'
  Assert-True (([IO.Path]::GetFullPath($result.report_paths.json)).StartsWith(([IO.Path]::GetFullPath($realRunRoot) + [IO.Path]::DirectorySeparatorChar), [StringComparison]::OrdinalIgnoreCase)) 'Reports must stay inside the supplied benchmark root.'

  $persisted = Get-Content -Raw -LiteralPath $result.report_paths.json | ConvertFrom-Json
  Assert-True ($persisted.configuration.scenarios -is [Array]) 'Persisted scenario lists must remain JSON arrays.'
  Assert-True (@($persisted.results | Where-Object { $_.engine -eq 'Windows-Robocopy' }).Count -eq 3) 'The persisted JSON report must contain all measured Windows trials.'
  $expectedSummaryCount = if ($fastCopyResults.Count -gt 0) { 2 } else { 1 }
  Assert-True (@($persisted.summaries).Count -eq $expectedSummaryCount) 'Every scenario and engine pair must receive its own summary row.'
  Assert-True (@($persisted.summaries | Where-Object { $_.trials -ne 3 }).Count -eq 0) 'Each summary must contain only that engine pair measured trials.'
  if ($fastCopyResults.Count -gt 0) {
    Assert-True (@($persisted.improvements).Count -eq 1) 'A FastCopy-versus-Windows run must emit one comparison for the scenario.'
  }
  Assert-True ($persisted.summaries[0].median_seconds -ge 0) 'The report must include a median.'
  Assert-True ($persisted.summaries[0].average_seconds -ge 0) 'The report must include an average.'
  Assert-True ($persisted.volumes.source.size_bytes -gt 0) 'Volume size must remain available when the Storage module cannot load.'
  Assert-True ($persisted.volumes.source.free_bytes -ge 0) 'Volume free space must be recorded.'

  Write-Output 'benchmark-transfer.tests.ps1: PASS'
}
finally {
  if (Test-Path -LiteralPath $testRoot) {
    $resolvedTemp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd([IO.Path]::DirectorySeparatorChar)
    $resolvedTest = [IO.Path]::GetFullPath($testRoot)
    if (-not $resolvedTest.StartsWith("$resolvedTemp$([IO.Path]::DirectorySeparatorChar)", [StringComparison]::OrdinalIgnoreCase)) {
      throw "Refusing to clean test path outside the temp directory: $resolvedTest"
    }
    Remove-Item -LiteralPath $resolvedTest -Recurse -Force
  }
}
