#requires -Version 7.0
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Assert-ChecklistContract {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw "Checklist contract failed: $Message" }
}

function Assert-ChecklistRefused {
    param([scriptblock]$Action)
    $refused = $false
    try { & $Action } catch { $refused = $true }
    Assert-ChecklistContract $refused 'Expected the generator to reject this input.'
}

$scripts = Split-Path -Parent $PSScriptRoot
$generator = Join-Path $scripts 'new-manual-acceptance.ps1'
$release = Get-Content -LiteralPath (Join-Path $scripts 'package-release.ps1') -Raw
$previous = -1
foreach ($step in @(
    'if ($ValidateOnly)',
    'throw "Artifact directory already exists:',
    'Compress-Archive -Path',
    'Set-Content -LiteralPath $hashManifest',
    'Set-Content -LiteralPath $provenancePath',
    '& $acceptanceScript -StagedOutput $stagedOutput -Provenance $provenance',
    '[IO.Directory]::Move($stagedOutput, $artifactFull)'
)) {
    $index = $release.IndexOf($step, [StringComparison]::Ordinal)
    Assert-ChecklistContract ($index -gt $previous) "Missing or misplaced packaging step $step"
    $previous = $index
}

# Exercise only a disposable receipt fixture. No packaging, EXE or ZIP is needed.
$buildId = [Guid]::NewGuid().ToString('N')
$stage = Join-Path ([IO.Path]::GetTempPath()) ".fluentcopy-package-$buildId"
$output = Join-Path $stage 'output'
$path = Join-Path $output 'MANUAL-ACCEPTANCE.md'
$setup = [ordered]@{ name = 'FluentCopy-1.2.3-setup-x64.exe'; sha256 = 'a' * 64 }
$archive = [ordered]@{ name = 'FluentCopy-1.2.3-portable-x64.zip'; sha256 = 'b' * 64 }
$receipt = [ordered]@{
    product_version = '1.2.3'
    build_id = $buildId
    built_at_utc = '2026-12-28T14:25:33.0000000+00:00'
    source_state = 'clean-checkout'
    source_commit = 'c' * 40
    checkout_base_commit = 'd' * 40
    assets = @($archive, $setup)
}

New-Item -Path $stage -ItemType Directory | Out-Null
try {
    New-Item -Path $output -ItemType Directory | Out-Null
    Assert-ChecklistRefused { & $generator -StagedOutput $stage -Provenance $receipt }
    $receipt.assets = @($setup, $setup)
    Assert-ChecklistRefused { & $generator -StagedOutput $output -Provenance $receipt }
    $receipt.assets = @($archive, $setup)
    $archive.sha256 = 'missing'
    Assert-ChecklistRefused { & $generator -StagedOutput $output -Provenance $receipt }
    Assert-ChecklistContract (-not (Test-Path -LiteralPath $path)) 'Invalid metadata created a checklist.'
    $archive.sha256 = 'b' * 64

    & $generator -StagedOutput $output -Provenance $receipt
    $text = Get-Content -LiteralPath $path -Raw
    foreach ($field in @(
        $buildId, $receipt.source_commit, '2027-01-04',
        "$($setup.name) | $($setup.sha256)", "$($archive.name) | $($archive.sha256)",
        '操作者', '日期与时区', '复现步骤', '证据文件', '替换停止', '恢复暂存', '引擎切换', '配置恢复', '界面'
    )) {
        Assert-ChecklistContract ($text.Contains($field)) "Missing $field"
    }
    foreach ($case in @('E1','E2','E3','E4','F1','F2','F3','F4','F5','F6','A1','A2','A3','A4')) {
        Assert-ChecklistContract ($text -match "(?m)^\| $case [^\r\n]+\| 待验 \| 待验 \|\r?$") "Expected both packages pending for $case"
    }
    Assert-ChecklistContract ([regex]::Matches($text, '(?m)^\| L[0-4] [^|]+\| 待验 \|').Count -eq 5) 'All layers must start pending.'

    $edited = $text + '用户已填写的结果'
    [IO.File]::WriteAllText($path, $edited)
    Assert-ChecklistRefused { & $generator -StagedOutput $output -Provenance $receipt }
    Assert-ChecklistContract ([IO.File]::ReadAllText($path) -ceq $edited) 'A repeated invocation changed existing results.'

    [IO.File]::Delete($path)
    $receipt.source_state = 'unverified-checkout'
    $receipt.source_commit = $null
    & $generator -StagedOutput $output -Provenance $receipt
    $text = Get-Content -LiteralPath $path -Raw
    Assert-ChecklistContract ($text.Contains("未核实。检出基线为 $($receipt.checkout_base_commit)")) 'A dirty checkout needs a distinct base commit.'
    Assert-ChecklistContract (-not $text.Contains('用户已填写的结果')) 'Historical results leaked into a new form.'
} finally {
    # Only the three fixture paths created above, never recursive cleanup.
    [IO.File]::Delete($path)
    if ([IO.Directory]::Exists($output)) { [IO.Directory]::Delete($output) }
    [IO.Directory]::Delete($stage)
}
