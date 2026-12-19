#Requires -Version 7.2
# An on-demand metadata read. No authentication, asset downloads or writes
# to GitHub. A new baseline is saved only if explicitly requested.
[CmdletBinding()]
param(
    [string]$LocalDirectory,
    [string]$PreviousSnapshot,
    [string]$SaveSnapshot
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$repo = 'cao123-2024/FluentCopy'
$endpoint = "https://api.github.com/repos/$repo/releases/latest"
$pattern = '^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
$release = Invoke-RestMethod -Uri $endpoint -Method Get -MaximumRedirection 0 -TimeoutSec 18 -Headers @{
    Accept = 'application/vnd.github+json'
    'User-Agent' = 'FluentCopy-Release-Report'
}
if ($release.draft -ne $false -or $release.prerelease -ne $false -or $release.tag_name -cnotmatch $pattern) {
    throw 'GitHub latest 没有返回稳定版 vX.Y.Z，客户端不会采用此记录。'
}
$tag = [string]$release.tag_name
$version = $tag.Substring(1)
$previous = $null
if ($PreviousSnapshot) {
    $previous = Get-Content -LiteralPath $PreviousSnapshot -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($previous.repository -cne $repo -or $previous.schema -ne 1) {
        throw '历史记录的项目或格式不匹配。'
    }
}
$manifest = $null
if ($LocalDirectory) {
    $manifest = Get-Content -LiteralPath (Join-Path $LocalDirectory 'BUILD-PROVENANCE.json') -Raw -Encoding utf8 |
        ConvertFrom-Json
    if ($manifest.schema_version -ne 2 -or $manifest.source_state -ne 'clean-checkout') {
        throw '本地来源未确认，请使用有完整构建来源记录的目录。'
    }
    if ($manifest.product_version -cne $version) {
        throw "公开版为 $tag，本地为 $($manifest.product_version)，不跨版本比较摘要。"
    }
}
$items = foreach ($kind in 'setup','portable') {
    $file = if ($kind -eq 'setup') { "FluentCopy-$version-setup-x64.exe" } else { "FluentCopy-$version-portable-x64.zip" }
    $matchesForName = @($release.assets | Where-Object name -CEQ $file)
    if ($matchesForName.Count -ne 1) { throw "缺少唯一的发布资产 $file" }
    $asset = $matchesForName[0]
    $url = "https://github.com/$repo/releases/download/$tag/$file"
    if ($asset.state -cne 'uploaded' -or $asset.browser_download_url -cne $url -or
        $asset.digest -cnotmatch '^sha256:[0-9a-fA-F]{64}$' -or $asset.size -lt 1 -or
        ($kind -eq 'setup' -and $asset.size -gt 300MB)) {
        throw "文件尚未就绪、摘要缺失、大小不符或来源有误，检查 $file"
    }
    $hash = $asset.digest.Substring(7).ToLowerInvariant()
    if ($manifest) {
        $entry = @($manifest.assets | Where-Object name -CEQ $file)
        $local = Get-Item -LiteralPath (Join-Path $LocalDirectory $file)
        if ($entry.Count -ne 1 -or $entry[0].sha256 -ine $hash -or $local.Length -ne $asset.size -or
            (Get-FileHash -LiteralPath $local.FullName -Algorithm SHA256).Hash -ine $hash) {
            throw "公开版摘要与本地文件或构建清单不同，请先排查 $file"
        }
    }
    $delta = $null
    $note = '首次记录'
    if ($previous -and $previous.tag -ceq $tag) {
        $old = @($previous.packages | Where-Object name -CEQ $file)
        if ($previous.release_id -ne $release.id -or $old.Count -ne 1 -or
            $old[0].id -ne $asset.id -or $old[0].sha256 -ine $hash) {
            $note = '同版资产已变化，需核实来源'
        } elseif ($asset.download_count -lt $old[0].downloads) {
            $note = '计数下降，不推断增量'
        } else {
            $delta = [long]$asset.download_count - [long]$old[0].downloads
            $note = if ($delta) { "新增 $delta 次下载" } else { '无新增下载' }
        }
    } elseif ($previous) {
        $note = '已换版本，重新记录'
    }
    [ordered]@{
        name = $file
        id = $asset.id
        sha256 = $hash
        downloads = [long]$asset.download_count
        delta = $delta
        note = $note
    }
}
$summary = [ordered]@{
    schema = 1
    repository = $repo
    timestamp = [DateTimeOffset]::UtcNow.ToString('o')
    release_id = $release.id
    tag = $tag
    local_files_compared = [bool]$manifest
    packages = @($items)
}
$json = $summary | ConvertTo-Json -Depth 5
if ($SaveSnapshot) {
    if ([IO.Path]::GetExtension($SaveSnapshot) -ine '.json') { throw '请指定一个新的 JSON 文件。' }
    $full = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($SaveSnapshot)
    $stream = [IO.File]::Open($full, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try {
        $bytes = [Text.Encoding]::UTF8.GetBytes($json)
        $stream.Write($bytes, 0, $bytes.Length)
    } finally {
        $stream.Dispose()
    }
}
$json
