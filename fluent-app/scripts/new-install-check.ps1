[CmdletBinding()]
param([Parameter(Mandatory)][string]$StagedOutput)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$directory = (Get-Item -LiteralPath $StagedOutput -Force).FullName
$source = Get-Content -LiteralPath (Join-Path $directory 'BUILD-PROVENANCE.json') -Raw -Encoding utf8 |
    ConvertFrom-Json
if ($source.schema_version -ne 2 -or $source.build_id -cnotmatch '^[0-9a-f]{32}$') {
    throw "Missing or invalid release manifest."
}
$components = @(
    'FluentCopy.exe'
    'resources/fluent-injector.exe'
    'resources/fluent_hook.dll'
    'resources/component-manifest.json'
)
$assets = @("FluentCopy-$($source.product_version)-setup-x64.exe",
            "FluentCopy-$($source.product_version)-portable-x64.zip")
$digests = [ordered]@{}
foreach ($name in $assets) {
    $items = @($source.assets | Where-Object name -ceq $name)
    if ($items.Count -ne 1 -or $items[0].sha256 -cnotmatch '^[0-9a-f]{64}$') {
        throw "Expected one digest for $name"
    }
    $digests[$name] = $items[0].sha256
}
foreach ($name in $components) {
    $items = @($source.portable_files | Where-Object { $_.path.Replace('\', '/') -ceq $name })
    if ($items.Count -ne 1 -or $items[0].sha256 -cnotmatch '^[0-9a-f]{64}$') {
        throw "Expected one digest for $name"
    }
    $digests[$name] = $items[0].sha256
}
$record = [ordered]@{
    version = $source.product_version
    build = $source.build_id
    assets = $assets
    components = $components
    hashes = $digests
} | ConvertTo-Json -Depth 4 -Compress -EscapeHandling EscapeHtml
$template = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'install-check.html'))
if ([regex]::Matches($template, '__INSTALL_DATA__').Count -ne 1) {
    throw "Installation checklist template missing data placeholder."
}
$path = Join-Path $directory 'INSTALL-CHECK.html'
$stream = [IO.File]::Open($path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
try {
    $bytes = [Text.Encoding]::UTF8.GetBytes($template.Replace('__INSTALL_DATA__', $record))
    $stream.Write($bytes, 0, $bytes.Length)
} finally {
    $stream.Dispose()
}
