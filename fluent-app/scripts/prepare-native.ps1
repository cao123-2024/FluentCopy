$ErrorActionPreference = 'Stop'

$appRoot = Split-Path -Parent $PSScriptRoot
$workspaceRoot = Split-Path -Parent $appRoot
$manifest = Join-Path $workspaceRoot 'Cargo.toml'
$releaseDir = Join-Path $workspaceRoot 'target\release'
$resourceDir = Join-Path $appRoot 'src-tauri\resources'
$toolchain = if ($env:FLUENTCOPY_RUST_TOOLCHAIN) {
    $env:FLUENTCOPY_RUST_TOOLCHAIN
} else {
    'stable-x86_64-pc-windows-msvc'
}

$cargoCommand = "cargo build --release --locked --manifest-path `"$manifest`" -p fluent-hook -p fluent-injector"
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$vcvars = $null
if (Test-Path -LiteralPath $vswhere) {
    $visualStudio = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if ($visualStudio) {
        $candidate = Join-Path $visualStudio 'VC\Auxiliary\Build\vcvars64.bat'
        if (Test-Path -LiteralPath $candidate) {
            $vcvars = $candidate
        }
    }
}

$previousToolchain = $env:RUSTUP_TOOLCHAIN
$env:RUSTUP_TOOLCHAIN = $toolchain
try {
    if ($vcvars) {
        & cmd.exe /d /s /c "call `"$vcvars`" >nul && $cargoCommand"
    } else {
        & cargo build --release --locked --manifest-path $manifest -p fluent-hook -p fluent-injector
    }
    if ($LASTEXITCODE -ne 0) {
        throw 'Failed to build FluentCopy native Explorer components. Install Visual Studio Desktop development with C++ and the Windows 10/11 SDK.'
    }
} finally {
    $env:RUSTUP_TOOLCHAIN = $previousToolchain
}

New-Item -ItemType Directory -Path $resourceDir -Force | Out-Null
Copy-Item -LiteralPath (Join-Path $releaseDir 'fluent_hook.dll') -Destination $resourceDir -Force
Copy-Item -LiteralPath (Join-Path $releaseDir 'fluent-injector.exe') -Destination $resourceDir -Force

$workspaceManifest = Get-Content -LiteralPath $manifest -Raw
$versionMatch = [regex]::Match(
    $workspaceManifest,
    '(?ms)^\s*\[workspace\.package\]\s*(?<body>.*?)(?=^\s*\[|\z)'
)
if (-not $versionMatch.Success) {
    throw 'Could not read [workspace.package] while generating the native component manifest.'
}
$versionValue = [regex]::Match(
    $versionMatch.Groups['body'].Value,
    '(?m)^\s*version\s*=\s*"(?<value>[^"]+)"\s*$'
).Groups['value'].Value
if (-not $versionValue) {
    throw 'Could not read workspace package version while generating the native component manifest.'
}

$componentManifest = [ordered]@{
    schema_version = 1
    release_version = $versionValue
    bridge_build_id = if ($env:FLUENTCOPY_BRIDGE_BUILD_ID) { $env:FLUENTCOPY_BRIDGE_BUILD_ID } else { "$versionValue-resident-dev" }
    target = 'x86_64-pc-windows-msvc'
    profile = 'release'
    components = @(
        foreach ($componentName in @('fluent-injector.exe', 'fluent_hook.dll')) {
            $componentPath = Join-Path $resourceDir $componentName
            [ordered]@{
                path = "resources/$componentName"
                sha256 = (Get-FileHash -LiteralPath $componentPath -Algorithm SHA256).Hash.ToLowerInvariant()
            }
        }
    )
}
$componentManifest |
    ConvertTo-Json -Depth 4 |
    Set-Content -LiteralPath (Join-Path $resourceDir 'component-manifest.json') -Encoding utf8NoBOM
