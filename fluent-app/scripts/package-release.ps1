[CmdletBinding()]
param(
    [switch]$ValidateOnly,

    # Keep the default version path stable and allow a separate local build.
    [string]$ArtifactName = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$appRoot = Split-Path -Parent $PSScriptRoot
$workspaceRoot = Split-Path -Parent $appRoot
$tauriRoot = Join-Path $appRoot 'src-tauri'
$configPath = Join-Path $tauriRoot 'tauri.conf.json'
$rootCargoPath = Join-Path $workspaceRoot 'Cargo.toml'
$rootCargoLockPath = Join-Path $workspaceRoot 'Cargo.lock'
$tauriCargoPath = Join-Path $tauriRoot 'Cargo.toml'
$tauriCargoLockPath = Join-Path $tauriRoot 'Cargo.lock'
$packagePath = Join-Path $appRoot 'package.json'
$packageLockPath = Join-Path $appRoot 'package-lock.json'
$indexPath = Join-Path $appRoot 'index.html'

function Get-TomlString {
    param(
        [Parameter(Mandatory)] [string]$Path,
        [Parameter(Mandatory)] [string]$Section,
        [Parameter(Mandatory)] [string]$Key
    )

    $content = Get-Content -LiteralPath $Path -Raw
    $sectionMatch = [regex]::Match(
        $content,
        "(?ms)^\s*\[$([regex]::Escape($Section))\]\s*(?<body>.*?)(?=^\s*\[|\z)"
    )
    if (-not $sectionMatch.Success) {
        throw "Missing [$Section] section in $Path"
    }
    $keyMatch = [regex]::Match(
        $sectionMatch.Groups['body'].Value,
        "(?m)^\s*$([regex]::Escape($Key))\s*=\s*`"(?<value>[^`"]+)`"\s*$"
    )
    if (-not $keyMatch.Success) {
        throw "Missing $Key in [$Section] section of $Path"
    }
    $keyMatch.Groups['value'].Value
}

function Get-CargoLockVersion {
    param(
        [Parameter(Mandatory)] [string]$Path,
        [Parameter(Mandatory)] [string]$PackageName
    )

    $content = Get-Content -LiteralPath $Path -Raw
    $matches = [regex]::Matches(
        $content,
        "(?ms)^\[\[package\]\]\s*name\s*=\s*`"$([regex]::Escape($PackageName))`"\s*version\s*=\s*`"(?<version>[^`"]+)`""
    )
    if ($matches.Count -ne 1) {
        throw "Expected exactly one $PackageName package in $Path; found $($matches.Count)."
    }
    $matches[0].Groups['version'].Value
}

function Assert-VersionEquals {
    param(
        [Parameter(Mandatory)] [string]$Label,
        [Parameter(Mandatory)] [string]$Actual,
        [Parameter(Mandatory)] [string]$Expected
    )

    if (-not [string]::Equals($Actual, $Expected, [StringComparison]::Ordinal)) {
        throw "$Label version mismatch: expected '$Expected', found '$Actual'."
    }
}

function Assert-ReleaseFile {
    param([Parameter(Mandatory)] [string]$Path)

    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Required release file is missing: $Path"
    }
    if ((Get-Item -LiteralPath $Path).Length -eq 0) {
        throw "Required release file is empty: $Path"
    }
}

function Assert-ProductVersion {
    param(
        [Parameter(Mandatory)] [string]$Path,
        [Parameter(Mandatory)] [string]$Expected
    )

    $actual = (Get-Item -LiteralPath $Path).VersionInfo.ProductVersion
    if (-not [string]::Equals($actual, $Expected, [StringComparison]::Ordinal)) {
        throw "ProductVersion mismatch for ${Path}: expected '$Expected', found '$actual'."
    }
}

function Assert-ReleaseWorkspacePath {
    param([Parameter(Mandatory)] [string]$Path)

    $cursor = [IO.Path]::GetFullPath($Path)
    $workspace = [IO.Path]::GetFullPath($workspaceRoot).TrimEnd('\')
    if ($cursor -ine $workspace -and -not $cursor.StartsWith($workspace + '\', [StringComparison]::OrdinalIgnoreCase)) {
        throw "Release path is outside the checkout: $cursor"
    }
    while ($cursor) {
        $item = Get-Item -LiteralPath $cursor -Force -ErrorAction SilentlyContinue
        if ($item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Refusing a release path through a reparse point: $cursor"
        }
        $cursor = [IO.Path]::GetDirectoryName($cursor)
    }
}

function Move-PreviousBuildOutput {
    param(
        [Parameter(Mandatory)] [string]$Path,
        [Parameter(Mandatory)] [string]$BackupDir
    )

    Assert-ReleaseWorkspacePath -Path $Path
    $item = Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue
    if (-not $item) { return }
    if ($item.PSIsContainer) { throw "Expected a build-output file at $Path." }
    $backupPath = Join-Path $BackupDir ([Guid]::NewGuid().ToString('N') + '-' + $item.Name)
    [IO.File]::Move($Path, $backupPath)
    [pscustomobject]@{ path = $Path; backup_path = $backupPath }
}

function Get-ReleaseSignatureStatus {
    param([Parameter(Mandatory)] [string]$Path)

    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    $status = [string]$signature.Status
    if ($status -in @('HashMismatch', 'NotSupportedFileFormat', 'Incompatible')) {
        throw "Invalid Authenticode result for ${Path}: $status"
    }
    [ordered]@{
        status = $status
        signer_thumbprint = if ($signature.SignerCertificate) { $signature.SignerCertificate.Thumbprint } else { $null }
    }
}

function Assert-X64ReleaseBinary {
    param([Parameter(Mandatory)] [string]$Path)

    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($Path))
    try {
        if ($reader.BaseStream.Length -lt 64 -or $reader.ReadUInt16() -ne 0x5a4d) {
            throw "Release binary has no DOS header: $Path"
        }
        $reader.BaseStream.Position = 0x3c
        $peOffset = $reader.ReadInt32()
        if ($peOffset -lt 64 -or $peOffset -gt $reader.BaseStream.Length - 6) {
            throw "Release binary has an invalid PE header offset: $Path"
        }
        $reader.BaseStream.Position = $peOffset
        if ($reader.ReadUInt32() -ne 0x00004550 -or $reader.ReadUInt16() -ne 0x8664) {
            throw "Release binary is not Windows x64: $Path"
        }
    } finally {
        $reader.Dispose()
    }
}

function Get-ReleaseSourceState {
    if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
        return $null
    }
    $checkout = git -C $workspaceRoot rev-parse --show-toplevel 2>$null
    if ($LASTEXITCODE -ne 0 -or [IO.Path]::GetFullPath($checkout) -ine $workspaceRoot) {
        return $null
    }
    $commit = git -C $workspaceRoot rev-parse --verify HEAD
    if ($LASTEXITCODE -ne 0) { throw 'Cannot resolve the source commit.' }
    $tree = git -C $workspaceRoot rev-parse --verify 'HEAD^{tree}'
    if ($LASTEXITCODE -ne 0) { throw 'Cannot resolve the source tree.' }
    # The release regenerates these two sets of files. The component manifest
    # and corresponding binaries are checked independently before packaging.
    $changes = @(git -C $workspaceRoot status --porcelain=v1 --untracked-files=all -- . `
        ':(exclude)artifacts/**' `
        ':(exclude)FluentCopy-startup-backup.txt' `
        ':(exclude)fluent-app/src-tauri/gen/schemas/**' `
        ':(exclude)fluent-app/src-tauri/resources/component-manifest.json')
    if ($LASTEXITCODE -ne 0) { throw 'Cannot inspect the release source checkout.' }
    [ordered]@{ commit = $commit; tree = $tree; clean_build_inputs = $changes.Count -eq 0 }
}

$config = Get-Content -LiteralPath $configPath -Raw | ConvertFrom-Json
$package = Get-Content -LiteralPath $packagePath -Raw | ConvertFrom-Json
$packageLock = Get-Content -LiteralPath $packageLockPath -Raw | ConvertFrom-Json -AsHashtable
$version = [string]$config.version

if ($version -notmatch '^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$') {
    throw "Tauri version is not valid SemVer: '$version'."
}

$packageLockRoot = $packageLock['packages']['']
if ($null -eq $packageLockRoot) {
    throw "package-lock.json is missing the root packages[''] entry."
}

$versionSources = [ordered]@{
    'Cargo workspace' = Get-TomlString -Path $rootCargoPath -Section 'workspace.package' -Key 'version'
    'Tauri Cargo package' = Get-TomlString -Path $tauriCargoPath -Section 'package' -Key 'version'
    'npm package' = [string]$package.version
    'npm lock root' = [string]$packageLock['version']
    'npm lock package' = [string]$packageLockRoot['version']
    'Tauri config' = $version
}

foreach ($entry in $versionSources.GetEnumerator()) {
    Assert-VersionEquals -Label $entry.Key -Actual ([string]$entry.Value) -Expected $version
}

foreach ($packageName in @(
    'fluent-cli',
    'fluent-core',
    'fluent-daemon',
    'fluent-hook',
    'fluent-injector',
    'fluent-tray'
)) {
    Assert-VersionEquals -Label "Cargo.lock package $packageName" `
        -Actual (Get-CargoLockVersion -Path $rootCargoLockPath -PackageName $packageName) `
        -Expected $version
}
foreach ($packageName in @('fluent-app', 'fluent-core')) {
    Assert-VersionEquals -Label "Tauri Cargo.lock package $packageName" `
        -Actual (Get-CargoLockVersion -Path $tauriCargoLockPath -PackageName $packageName) `
        -Expected $version
}

$indexContent = Get-Content -LiteralPath $indexPath -Raw
foreach ($elementId in @('title-version', 'about-version')) {
    $match = [regex]::Match(
        $indexContent,
        "id=`"$([regex]::Escape($elementId))`">(?<version>[^<]+)<"
    )
    if (-not $match.Success) {
        throw "Could not find the fallback version element '$elementId' in $indexPath."
    }
    Assert-VersionEquals -Label "HTML fallback $elementId" -Actual $match.Groups['version'].Value -Expected $version
}

$readmePath = Join-Path $workspaceRoot 'README.md'
$changelogPath = Join-Path $workspaceRoot 'CHANGELOG.md'
$licensePath = Join-Path $workspaceRoot 'LICENSE'
$thirdPartyPath = Join-Path $workspaceRoot 'THIRD-PARTY-NOTICES.md'
foreach ($releaseFile in @($readmePath, $changelogPath, $licensePath, $thirdPartyPath)) {
    Assert-ReleaseFile -Path $releaseFile
}

$readmeContent = Get-Content -LiteralPath $readmePath -Raw
$readmeVersion = [regex]::Match($readmeContent, '当前版本：`(?<version>[^`]+)`').Groups['version'].Value
Assert-VersionEquals -Label 'README current version' -Actual $readmeVersion -Expected $version
$changelogContent = Get-Content -LiteralPath $changelogPath -Raw
$changelogVersion = [regex]::Match($changelogContent, '(?m)^##\s+(?<version>\S+)').Groups['version'].Value
Assert-VersionEquals -Label 'CHANGELOG latest release' -Actual $changelogVersion -Expected $version

$expectedResources = [ordered]@{
    'resources/fluent-injector.exe' = 'resources/fluent-injector.exe'
    'resources/fluent_hook.dll' = 'resources/fluent_hook.dll'
    'resources/component-manifest.json' = 'resources/component-manifest.json'
    '../../README.md' = 'README.md'
    '../../CHANGELOG.md' = 'CHANGELOG.md'
    '../../LICENSE' = 'LICENSE'
    '../../THIRD-PARTY-NOTICES.md' = 'THIRD-PARTY-NOTICES.md'
}
$bundleResources = $config.bundle.resources
if ($null -eq $bundleResources -or $bundleResources -is [Array]) {
    throw 'Tauri bundle.resources must be a source-to-target map for auditable installer contents.'
}
if (@($bundleResources.PSObject.Properties).Count -ne $expectedResources.Count) {
    throw 'Installer and portable resource lists must have the same explicitly audited entries.'
}
foreach ($resource in $expectedResources.GetEnumerator()) {
    $property = $bundleResources.PSObject.Properties[$resource.Key]
    if ($null -eq $property -or -not [string]::Equals([string]$property.Value, $resource.Value, [StringComparison]::Ordinal)) {
        throw "Tauri resource mapping is missing '$($resource.Key)' -> '$($resource.Value)'."
    }
    $sourcePath = [IO.Path]::GetFullPath((Join-Path $tauriRoot $resource.Key))
    # prepare-native creates all three resources. Verify the regenerated
    # manifest together with its binaries after the build, even on a clean tree.
    if ($resource.Key -notlike 'resources/*.exe' -and $resource.Key -notlike 'resources/*.dll' -and
        $resource.Key -ne 'resources/component-manifest.json') {
        Assert-ReleaseFile -Path $sourcePath
    }
}

$resourceDir = Join-Path $tauriRoot 'resources'
$forbiddenFastCopy = if (Test-Path -LiteralPath $resourceDir -PathType Container) {
    Get-ChildItem -LiteralPath $resourceDir -File -Recurse |
        Where-Object { $_.Name -match '(?i)^fastcopy.*\.(exe|dll|msi|zip|7z)$' }
}
if ($forbiddenFastCopy) {
    throw "FastCopy redistribution is not authorized; remove bundled file: $($forbiddenFastCopy.FullName -join ', ')"
}
foreach ($property in $bundleResources.PSObject.Properties) {
    if ($property.Name -match '(?i)fastcopy' -or [string]$property.Value -match '(?i)fastcopy') {
        throw "FastCopy redistribution is not authorized in bundle.resources: $($property.Name)"
    }
}

$artifactDirectoryName = if ([string]::IsNullOrWhiteSpace($ArtifactName)) {
    "v$version"
} else {
    if ($ArtifactName -match '[\\/:*?"<>|\x00-\x1f]|[ .]$|^(CON|CONIN\$|CONOUT\$|PRN|AUX|NUL|COM[1-9¹²³]|LPT[1-9¹²³])(?: *\.|$)' -or
        $ArtifactName.StartsWith('.fluentcopy-package', [StringComparison]::OrdinalIgnoreCase)) {
        throw "ArtifactName must be one safe directory name without path separators: '$ArtifactName'."
    }
    if ($ArtifactName -ine "v$version" -and $ArtifactName -match '^v\d+\.\d+\.\d+(?:\+[0-9A-Za-z.-]+)?$') {
        throw "ArtifactName '$ArtifactName' is reserved for its own version. Use a named local build directory."
    }
    $ArtifactName
}
$artifactRoot = Join-Path $workspaceRoot "artifacts\$artifactDirectoryName"
$channel = if ($artifactDirectoryName -ieq "v$version") { 'version-directory' } else { 'named-local' }
Write-Output "[release] Version metadata is consistent: $version"
Write-Output "[release] Artifact directory: $artifactRoot"
Write-Output "[release] Output channel: $channel (local files)"
Write-Output '[release] FastCopy is not bundled; only an existing user installation is discovered at runtime.'

$tauriTarget = Join-Path $tauriRoot 'target\release'
$nativeTarget = Join-Path $workspaceRoot 'target\release'
$bundleName = "FluentCopy_${version}_x64-setup.exe"
$installer = Join-Path $tauriTarget "bundle\nsis\$bundleName"
$application = Join-Path $tauriTarget 'FluentCopy.exe'
$generatedNsis = Join-Path $tauriTarget 'nsis\x64\installer.nsi'
$componentManifestPath = Join-Path $resourceDir 'component-manifest.json'
$nativeResources = @('fluent-injector.exe', 'fluent_hook.dll')
$toolchain = if ($env:FLUENTCOPY_RUST_TOOLCHAIN) {
    $env:FLUENTCOPY_RUST_TOOLCHAIN
} else {
    'stable-x86_64-pc-windows-msvc'
}

$artifactFull = [IO.Path]::GetFullPath($artifactRoot)
$expectedParent = [IO.Path]::GetFullPath((Join-Path $workspaceRoot 'artifacts')).TrimEnd('\')
$actualParent = [IO.Directory]::GetParent($artifactFull).FullName.TrimEnd('\')
if (-not [string]::Equals($actualParent, $expectedParent, [StringComparison]::OrdinalIgnoreCase)) {
    throw "Refusing an artifact directory outside $expectedParent"
}

Assert-ReleaseWorkspacePath -Path $artifactFull
# The release script audits the base resource map and fixed x64 output paths.
# Reject Windows signing overrides in the config the CLI would merge.
$windowsConfigPath = Join-Path $tauriRoot 'tauri.windows.conf.json'
foreach ($tauriConfigPath in @($configPath, $windowsConfigPath)) {
    if (-not (Test-Path -LiteralPath $tauriConfigPath -PathType Leaf)) { continue }
    $bundle = (Get-Content -LiteralPath $tauriConfigPath -Raw | ConvertFrom-Json -AsHashtable)['bundle']
    if (-not $bundle) { continue }
    $windows = $bundle['windows']
    if (($windows -and ($windows['certificateThumbprint'] -or $windows['signCommand'])) -or $bundle['createUpdaterArtifacts']) {
        throw 'This local package script does not execute configured signing commands or create signed updater artifacts.'
    }
}
if ($ValidateOnly) {
    if (Test-Path -LiteralPath $artifactFull) {
        Write-Warning 'A full build would refuse to overwrite this output directory. Use a new -ArtifactName.'
    }
    Write-Output '[release] Validation-only mode completed without starting a build.'
    return
}
if (Test-Path -LiteralPath $artifactFull) {
    throw "Artifact directory already exists: $artifactFull. Choose a new -ArtifactName."
}
if ($env:CARGO_TARGET_DIR -or $env:CARGO_BUILD_TARGET_DIR -or $env:CARGO_BUILD_TARGET) {
    throw 'Unset Cargo target overrides for this release build so both Cargo workspaces use the audited x64 output paths.'
}

$acceptanceScript = Join-Path $PSScriptRoot 'new-manual-acceptance.ps1'
Assert-ReleaseWorkspacePath -Path $acceptanceScript
Assert-ReleaseFile -Path $acceptanceScript
$acceptanceTemplate = Join-Path $PSScriptRoot 'manual-acceptance.html'
Assert-ReleaseWorkspacePath -Path $acceptanceTemplate
Assert-ReleaseFile -Path $acceptanceTemplate
$buildId = [Guid]::NewGuid().ToString('N')
$stageRoot = Join-Path $expectedParent ".fluentcopy-package-$buildId"
$stagedOutput = Join-Path $stageRoot 'output'
$backupDir = Join-Path $stageRoot 'prior'
$portableRoot = Join-Path $stagedOutput "FluentCopy-$version-portable"
$previousOutputs = [Collections.Generic.List[object]]::new()
$stageOwned = $false
[void][IO.Directory]::CreateDirectory($expectedParent)
$lockPath = Join-Path $expectedParent '.fluentcopy-package.lock'
Assert-ReleaseWorkspacePath -Path $lockPath
try {
    $releaseLock = [IO.File]::Open($lockPath, 'OpenOrCreate', 'ReadWrite', 'None')
} catch [IO.IOException] {
    throw "Cannot lock this checkout for packaging. Another package-release run may be active. $($_.Exception.Message)"
}
try {
    if (Test-Path -LiteralPath $artifactFull) {
        throw "Artifact directory already exists: $artifactFull. Choose a new -ArtifactName."
    }
    if (Test-Path -LiteralPath $stageRoot) {
        throw "Staging directory already exists: $stageRoot"
    }
    New-Item -ItemType Directory -Path $stageRoot | Out-Null
    $stageOwned = $true
    New-Item -ItemType Directory -Path $stagedOutput, $backupDir | Out-Null
    $sourceBeforeBuild = Get-ReleaseSourceState
    $expectedOutputs = @($application, $installer, $generatedNsis, $componentManifestPath)
    foreach ($nativeResource in $nativeResources) {
        $expectedOutputs += Join-Path $nativeTarget $nativeResource
        $expectedOutputs += Join-Path $resourceDir $nativeResource
    }
    foreach ($outputPath in $expectedOutputs) {
        $backup = Move-PreviousBuildOutput -Path $outputPath -BackupDir $backupDir
        if ($backup) { $previousOutputs.Add($backup) }
    }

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
    $previousBridgeBuild = $env:FLUENTCOPY_BRIDGE_BUILD_ID
    Push-Location $appRoot
    try {
        $env:RUSTUP_TOOLCHAIN = $toolchain
        $env:FLUENTCOPY_BRIDGE_BUILD_ID = $buildId
        $rustVersion = (& rustc --version)
        if ($LASTEXITCODE -ne 0) { throw 'Cannot identify the Rust compiler for this build.' }
        if ($vcvars) {
            $buildCommand = 'npm run tauri -- build --bundles nsis'
            & cmd.exe /d /s /c "call `"$vcvars`" >nul && $buildCommand"
        } else {
            npm run tauri -- build --bundles nsis
        }
        if ($LASTEXITCODE -ne 0) {
            throw 'Tauri release build failed.'
        }
    } finally {
        $env:RUSTUP_TOOLCHAIN = $previousToolchain
        $env:FLUENTCOPY_BRIDGE_BUILD_ID = $previousBridgeBuild
        Pop-Location
    }

    foreach ($outputPath in $expectedOutputs) {
        Assert-ReleaseWorkspacePath -Path $outputPath
        Assert-ReleaseFile -Path $outputPath
    }
    Assert-ProductVersion -Path $application -Expected $version
    Assert-X64ReleaseBinary -Path $application
    Assert-ProductVersion -Path $installer -Expected $version
    foreach ($binary in @($application) + @($nativeResources | ForEach-Object { Join-Path $resourceDir $_ })) {
        $binaryText = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($binary))
        if (-not $binaryText.Contains($buildId, [StringComparison]::Ordinal)) {
            throw "Native bridge build identity is missing from $binary."
        }
    }
    $componentManifest = Get-Content -LiteralPath $componentManifestPath -Raw | ConvertFrom-Json
    Assert-VersionEquals -Label 'Native component manifest' -Actual ([string]$componentManifest.release_version) -Expected $version
    if ($componentManifest.bridge_build_id -cne $buildId) { throw "Native manifest has a different bridge build ID." }
    if ($componentManifest.schema_version -ne 1 -or $componentManifest.target -cne 'x86_64-pc-windows-msvc' -or
        $componentManifest.profile -cne 'release' -or @($componentManifest.components).Count -ne $nativeResources.Count) {
        throw 'The generated native component manifest does not match the x64 release build.'
    }
    foreach ($nativeResource in $nativeResources) {
        $entryPath = "resources/$nativeResource"
        $entry = @($componentManifest.components | Where-Object { $_.path -eq $entryPath })
        if ($entry.Count -ne 1) {
            throw "Native component manifest must contain exactly one entry for $entryPath."
        }
        $actualHash = (Get-FileHash -LiteralPath (Join-Path $resourceDir $nativeResource) -Algorithm SHA256).Hash
        $nativeOutput = Join-Path $nativeTarget $nativeResource
        Assert-X64ReleaseBinary -Path $nativeOutput
        $builtHash = (Get-FileHash -LiteralPath $nativeOutput -Algorithm SHA256).Hash
        if ($actualHash -ine $builtHash -or $actualHash -ine [string]$entry[0].sha256) {
            throw "Build output, bundled resource and manifest hashes do not match for $entryPath."
        }
    }

    $generatedNsisContent = Get-Content -LiteralPath $generatedNsis -Raw
    $mainBinary = [regex]::Match($generatedNsisContent, '(?m)^\s*!define\s+MAINBINARYSRCPATH\s+"(?<source>[^"]+)"')
    if (-not $mainBinary.Success -or [IO.Path]::GetFullPath($mainBinary.Groups['source'].Value) -ine $application -or
        $generatedNsisContent -cnotmatch '(?m)^\s*File\s+"\${MAINBINARYSRCPATH}"') {
        throw 'The generated NSIS script does not point to the freshly built application.'
    }
    $nsisResources = [regex]::Matches($generatedNsisContent, '(?m)^\s*File\s+(?:/a\s+)?"/oname=(?<name>[^"]+)"\s+"(?<source>[^"]+)"')
    foreach ($resource in $expectedResources.GetEnumerator()) {
        $resourceTarget = $resource.Value.Replace('/', '\')
        $sourcePath = [IO.Path]::GetFullPath((Join-Path $tauriRoot $resource.Key))
        $entries = @($nsisResources | Where-Object { $_.Groups['name'].Value -ieq $resourceTarget })
        if ($entries.Count -ne 1 -or [IO.Path]::GetFullPath($entries[0].Groups['source'].Value) -ine $sourcePath) {
            throw "Generated NSIS script has an unexpected source for $resourceTarget."
        }
    }

    New-Item -ItemType Directory -Path $portableRoot -Force | Out-Null
    $portableInputs = [ordered]@{ 'FluentCopy.exe' = $application }
    foreach ($resource in $expectedResources.GetEnumerator()) {
        $portableInputs[$resource.Value] = [IO.Path]::GetFullPath((Join-Path $tauriRoot $resource.Key))
    }
    [void][IO.Directory]::CreateDirectory((Join-Path $portableRoot 'resources'))
    foreach ($inputFile in $portableInputs.GetEnumerator()) {
        Copy-Item -LiteralPath $inputFile.Value -Destination (Join-Path $portableRoot $inputFile.Key)
    }

    $portableArchive = Join-Path $stagedOutput "FluentCopy-$version-portable-x64.zip"
    Compress-Archive -Path (Join-Path $portableRoot '*') -DestinationPath $portableArchive -CompressionLevel Optimal

    $archive = [IO.Compression.ZipFile]::OpenRead($portableArchive)
    try {
        $archiveFiles = @($archive.Entries | Where-Object Name)
        if ($archiveFiles.Count -ne $portableInputs.Count) {
            throw 'The portable archive has an unexpected file count.'
        }
        foreach ($inputFile in $portableInputs.GetEnumerator()) {
            $entries = @($archiveFiles | Where-Object { $_.FullName.Replace('\', '/') -ceq $inputFile.Key })
            if ($entries.Count -ne 1) {
                throw "Portable archive is missing a unique entry: $($inputFile.Key)"
            }
            $entryStream = $entries[0].Open()
            try {
                $archivedHash = (Get-FileHash -InputStream $entryStream -Algorithm SHA256).Hash
            } finally {
                $entryStream.Dispose()
            }
            if ($archivedHash -ine (Get-FileHash -LiteralPath $inputFile.Value -Algorithm SHA256).Hash) {
                throw "Portable archive has an unexpected entry hash: $($inputFile.Key)"
            }
        }
    } finally {
        $archive.Dispose()
    }

    $installerTarget = Join-Path $stagedOutput "FluentCopy-$version-setup-x64.exe"
    Copy-Item -LiteralPath $installer -Destination $installerTarget
    if ((Get-FileHash -LiteralPath $installerTarget -Algorithm SHA256).Hash -ine (Get-FileHash -LiteralPath $installer -Algorithm SHA256).Hash) {
        throw 'The staged installer does not match the generated NSIS output.'
    }
    $signatures = [ordered]@{
        installer = Get-ReleaseSignatureStatus -Path $installerTarget
        portable_application = Get-ReleaseSignatureStatus -Path (Join-Path $portableRoot 'FluentCopy.exe')
        portable_injector = Get-ReleaseSignatureStatus -Path (Join-Path $portableRoot 'resources\fluent-injector.exe')
        portable_hook = Get-ReleaseSignatureStatus -Path (Join-Path $portableRoot 'resources\fluent_hook.dll')
    }

    $sourceAfterBuild = Get-ReleaseSourceState
    if ($sourceBeforeBuild -and $sourceAfterBuild -and $sourceBeforeBuild.commit -ne $sourceAfterBuild.commit) {
        throw 'HEAD changed during the build. Retry from one checkout state.'
    }
    $sourceMatches = $null -ne $sourceBeforeBuild -and $null -ne $sourceAfterBuild -and
        $sourceBeforeBuild.commit -eq $sourceAfterBuild.commit -and
        $sourceBeforeBuild.tree -eq $sourceAfterBuild.tree -and
        $sourceBeforeBuild.clean_build_inputs -and $sourceAfterBuild.clean_build_inputs
    $builtAssets = @($installerTarget, $portableArchive) | ForEach-Object {
        $hash = Get-FileHash -LiteralPath $_ -Algorithm SHA256
        [ordered]@{ name = [IO.Path]::GetFileName($_); sha256 = $hash.Hash.ToLowerInvariant() }
    }
    $hashManifest = Join-Path $stagedOutput 'SHA256SUMS.txt'
    $hashLines = foreach ($asset in $builtAssets) {
        "$($asset.sha256)  $($asset.name)"
    }
    Set-Content -LiteralPath $hashManifest -Value $hashLines -Encoding utf8NoBOM

    $provenance = [ordered]@{
        schema_version = 2
        build_id = $buildId
        product_version = $version
        build_name = $artifactDirectoryName
        output_channel = $channel
        publication_state = 'local-files'
        built_at_utc = [DateTimeOffset]::UtcNow.ToString('o')
        target = [string]$componentManifest.target
        rust_compiler = $rustVersion
        source_commit = if ($sourceMatches) { $sourceBeforeBuild.commit } else { $null }
        source_tree = if ($sourceMatches) { $sourceBeforeBuild.tree } else { $null }
        checkout_base_commit = if ($sourceBeforeBuild) { $sourceBeforeBuild.commit } else { $null }
        source_state = if ($sourceMatches) { 'clean-checkout' } else { 'unverified-checkout' }
        authenticode = $signatures
        assets = $builtAssets
        portable_files = @(
            foreach ($inputFile in $portableInputs.GetEnumerator()) {
                $digest = Get-FileHash -LiteralPath (Join-Path $portableRoot $inputFile.Key) -Algorithm SHA256
                [ordered]@{ path = $inputFile.Key; sha256 = $digest.Hash.ToLowerInvariant() }
            }
        )
    }
    $provenancePath = Join-Path $stagedOutput 'BUILD-PROVENANCE.json'
    $provenance | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $provenancePath -Encoding utf8NoBOM
    # Mutable evidence belongs beside the immutable assets. Never regenerate
    # a checklist in a previously published or manually edited directory.
    Assert-ReleaseWorkspacePath -Path $stagedOutput
    & $acceptanceScript -StagedOutput $stagedOutput -Provenance $provenance
    $checklistPath = Join-Path $stagedOutput 'MANUAL-ACCEPTANCE.md'
    Assert-ReleaseFile -Path $checklistPath
    # The text checklist is the sole source of scenario IDs and instructions.
    $manualCases = @(
        foreach ($line in [IO.File]::ReadLines($checklistPath)) {
            if ($line -match '^\| ([EFA]\d+) ([^|]+?) \| ([^|]+?) \| 待验 \| 待验 \|$') {
                [ordered]@{ key = $Matches[1]; title = $Matches[2]; detail = $Matches[3] }
            } elseif ($line -match '^\| [EFA]\d+ ') {
                throw 'Malformed manual checklist row.'
            }
        }
    )
    if ($manualCases.Count -eq 0 -or @($manualCases.key | Sort-Object -Unique).Count -ne $manualCases.Count) {
        throw 'Manual checklist requires distinct scenario IDs.'
    }
    $caseData = [ordered]@{ version = $version; build = $buildId; cases = $manualCases } |
        ConvertTo-Json -Depth 5 -Compress -EscapeHandling EscapeHtml
    $template = [IO.File]::ReadAllText($acceptanceTemplate)
    if ([regex]::Matches($template, '__CHECKLIST_DATA__').Count -ne 1) {
        throw 'Manual acceptance template is missing its data placeholder.'
    }
    $pagePath = Join-Path $stagedOutput 'MANUAL-ACCEPTANCE.html'
    $pageFile = [IO.File]::Open($pagePath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try {
        $pageBytes = [Text.Encoding]::UTF8.GetBytes($template.Replace('__CHECKLIST_DATA__', $caseData))
        $pageFile.Write($pageBytes, 0, $pageBytes.Length)
    } finally {
        $pageFile.Dispose()
    }
    Assert-ReleaseFile -Path $pagePath
    & (Join-Path $PSScriptRoot 'new-install-check.ps1') -StagedOutput $stagedOutput
    Assert-ReleaseFile -Path (Join-Path $stagedOutput 'INSTALL-CHECK.html')
    if (-not $sourceMatches) {
        Write-Warning 'The package was built without a verified source commit. It remains a local build.'
    }
    foreach ($signature in $signatures.GetEnumerator()) {
        Write-Output "[release] Authenticode $($signature.Key): $($signature.Value.status)"
    }

    Assert-ReleaseWorkspacePath -Path $artifactFull
    [IO.Directory]::Move($stagedOutput, $artifactFull)
    try {
        Assert-ReleaseWorkspacePath -Path $stageRoot
        Remove-Item -LiteralPath $stageRoot -Recurse -Force
    } catch {
        Write-Warning "Validated artifacts were saved; staging cleanup failed at ${stageRoot}: $($_.Exception.Message)"
    }

    Write-Output "Installer: $(Join-Path $artifactFull ([IO.Path]::GetFileName($installerTarget)))"
    Write-Output "Portable:  $(Join-Path $artifactFull ([IO.Path]::GetFileName($portableArchive)))"
    Write-Output "Hashes:    $(Join-Path $artifactFull 'SHA256SUMS.txt')"
    Write-Output "Source:    $(Join-Path $artifactFull 'BUILD-PROVENANCE.json')"
    Write-Output "Offline:   $(Join-Path $artifactFull 'MANUAL-ACCEPTANCE.html')"
    Write-Output "Integrity: $(Join-Path $artifactFull 'INSTALL-CHECK.html')"
    Write-Output "Checklist: $(Join-Path $artifactFull 'MANUAL-ACCEPTANCE.md')"
} catch {
    $failure = $_
    foreach ($previous in $previousOutputs) {
        try {
            Assert-ReleaseWorkspacePath -Path $previous.path
            if (-not (Test-Path -LiteralPath $previous.path)) {
                [IO.File]::Move($previous.backup_path, $previous.path)
            }
        } catch {
            Write-Warning "Could not restore the prior build output at $($previous.path): $($_.Exception.Message)"
        }
    }
    if ($stageOwned) { Write-Warning "Build staging and any remaining prior outputs are retained at $stageRoot." }
    throw $failure
} finally {
    $releaseLock.Dispose()
}
