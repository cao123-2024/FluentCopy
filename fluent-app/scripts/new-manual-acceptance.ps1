#requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string]$StagedOutput,
    [Parameter(Mandatory)] [System.Collections.IDictionary]$Provenance
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Only create a sibling of this build's receipt, before the staging directory
# is renamed. Do not search prior releases or merge any historical results.
$buildId = [string]$Provenance['build_id']
$version = [string]$Provenance['product_version']
$output = [IO.DirectoryInfo]::new($StagedOutput)
if ($buildId -notmatch '^[a-f0-9]{32}$' -or $version -notmatch '^[0-9A-Za-z.+-]+$' -or
    $output.Name -cne 'output' -or $output.Parent.Name -cne ".fluentcopy-package-$buildId" -or
    -not $output.Exists -or ($output.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
    ($output.Parent.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
    throw 'Manual acceptance requires a new staging directory for the current build.'
}

$assets = @($Provenance['assets'])
$setups = @($assets | Where-Object { $_.name -ceq "FluentCopy-$version-setup-x64.exe" })
$archives = @($assets | Where-Object { $_.name -ceq "FluentCopy-$version-portable-x64.zip" })
if ($assets.Count -ne 2 -or $setups.Count -ne 1 -or $archives.Count -ne 1 -or
    $setups[0].sha256 -notmatch '^[a-f0-9]{64}$' -or $archives[0].sha256 -notmatch '^[a-f0-9]{64}$') {
    throw 'Expected one installer and one portable ZIP with SHA-256 hashes from this build.'
}

$sourceCommit = [string]$Provenance['source_commit']
$baseCommit = [string]$Provenance['checkout_base_commit']
if ($Provenance['source_state'] -eq 'clean-checkout' -and $sourceCommit -match '^(?:[a-f0-9]{40}|[a-f0-9]{64})$') {
    $source = $sourceCommit
} elseif ($baseCommit -match '^(?:[a-f0-9]{40}|[a-f0-9]{64})$') {
    $source = "未核实。检出基线为 $baseCommit，工作区可能另有改动。"
} else {
    $source = '未核实，未取得检出基线。'
}
$builtAt = [DateTimeOffset]::Parse([string]$Provenance['built_at_utc'], [Globalization.CultureInfo]::InvariantCulture)
$reviewDate = $builtAt.UtcDateTime.AddDays(7).ToString('yyyy-MM-dd', [Globalization.CultureInfo]::InvariantCulture)

$checklist = @"
# FluentCopy $version 手测验收清单

本次结论　**待验**　｜　操作者 ______　｜　日期与时区 ______　｜　复核人 ______

## 先确认正在使用的包

- 构建 ID　$buildId
- 构建时间（UTC）　$($Provenance['built_at_utc'])
- 源码提交　$source
- 构建收据　BUILD-PROVENANCE.json　｜　文件校验表　SHA256SUMS.txt

| 包型 | 文件 | SHA-256 |
| --- | --- | --- |
| 安装包 | $($setups[0].name) | $($setups[0].sha256) |
| 便携包 | $($archives[0].name) | $($archives[0].sha256) |

核对下载文件的 SHA-256、实际运行路径和构建 ID。版本号相同也不得沿用旧包结果。安装包和便携包分开记录，未使用的一栏保留待验。请只在独立测试目录使用可丢弃副本，保留初始清单和文件摘要。

Windows 版本与内部版本号 ______　｜　实际运行路径 ______　｜　FastCopy 版本 ______　｜　卷、文件系统与共享环境 ______

## 如何填写

每格填写「待验／通过／失败／阻塞」和记录号。缺少日志、设备或可复现条件时保留待验或注明阻塞原因。复测请追加记录，保留上次结果。建议所有未结项在 **$reviewDate（UTC）** 复核，可按实际计划调整。逾期先排查宿主与文件安全项，注明负责人和下次日期。

| 证据层级 | 状态 | 执行人、日期与本构建的报告位置 |
| --- | --- | --- |
| L0 单元 | 待验 | ______ |
| L1 契约 | 待验 | ______ |
| L2 集成 | 待验 | ______ |
| L3 宿主自动化 | 待验 | ______ |
| L4 人工验收 | 待验 | 见下表和逐次记录 |

构建成功只说明已生成文件。L0 至 L3 各自记录，均不能替代 L4。

## Explorer 四项（S1）

每次只做一笔有独立路径的动作。核对实际执行方、源与目标，确认整批只写入一次。每项记录时间到秒、Explorer PID 与创建时间、载入编号、桥接状态及任务编号。48 小时日用观察只作补充。

| 编号与场景 | 操作与核对 | 安装包 | 便携包 |
| --- | --- | --- | --- |
| E1 重启 | 同一 Explorer 停用再启用，保存工作后另测 Explorer 重启。核对新旧进程、构建和窗口响应 | 待验 | 待验 |
| E2 慢路径 | 用已有慢共享复制，同时观察另一个窗口。记录最慢动作、耗时和后续是否回退。慢请求未返回时停用并重新启用，核对新会话。20 ms 无法中断同步 COM | 待验 | 待验 |
| E3 原生回退 | 对照纯原生和一次接管被拒或混合操作。另用大批多选验证回退。核对首项、临界项和末项，Windows 实际执行、无重复文件、无漏项 | 待验 | 待验 |
| E4 退出 | 分开记录接管前停用、接管后正常退出。重新打开核对任务终态、恢复提示与文件实际位置 | 待验 | 待验 |
| E5 重开接管 | 空闲时从托盘正常退出并重新打开，首笔复制应只执行一次。另在快速连发两个隔离任务后正常退出，核对重开时的服务状态、两端内容与待核对记录。不结束 Explorer | 待验 | 待验 |
| E6 连续重启 | 只在自然出现连续重启时记录。五分钟内两次更换桌面进程后，新操作应由 Windows 处理，已接任务不得重复执行。记录最后一次重启及恢复接管时间。不要故意使资源管理器崩溃 | 待验 | 待验 |

诊断可用时，在仓库根目录用本构建编号采集，另存本次报告，开始时间按实际填写。

    pwsh -NoProfile -File .\scripts\collect-explorer-evidence.ps1 -ExpectedBuildId $buildId -Since '替换为含时区的开始时间'

比对报告中的 build_comparison、决定记录与任务结果。没有记录不代表通过。异常时保留现场与事件记录 ID，避免直接重复整批。

## 文件安全与恢复

| 编号与场景 | 操作与核对 | 安装包 | 便携包 |
| --- | --- | --- | --- |
| F1 同盘移动 | 用剪切粘贴和拖放分别移动。确认原处移除、目标仅一份且内容一致 | 待验 | 待验 |
| F2 跨盘复制 | 混合目录、空文件、长路径和中文文件名。核对相对路径、数量、摘要及源文件保留 | 待验 | 待验 |
| F3 停止并回滚 | 无冲突复制、跨盘移动分别中途停止。确认写入已停、源仍可用、无误删和残缺发布 | 待验 | 待验 |
| F4 替换停止 | 仅用有备份的同名副本，分别取消确认和确认停止。核对风险提示、原目标实际内容及待核对状态，不假定能还原旧内容 | 待验 | 待验 |
| F5 恢复暂存 | 用已有中断样本重开，核对恢复记录、预定暂存位置与实际残留。未确认进程已停时勿删除，不凭目录名判断归属 | 待验 | 待验 |
| F6 连续撤销 | 启用安全撤销后，用两个文件夹在应用中依次 A→B→C。从第一笔执行一次应 C→A，恢复一次应 A→C。另测同路径内容变化时是否阻止操作 | 待验 | 待验 |
| F7 外部移动 | 再做一组 A→B→C，关闭接管并在 Windows 移回 B，确认没有相应软件记录。重新启用后 B→D，只撤销最新一笔应 D→B。不要自动移回 A | 待验 | 待验 |
| F8 源被替换 | 在临时目录触发移动同名询问。保留原源文件并改名，同路径另放一份同大小新文件。继续移动应中止，旧目标与新源均保留。再测复制时选择替换 | 待验 | 待验 |
| F9 历史缺失 | 用已有隔离样本检查缺少前一笔或清理了末笔的历史，重开查看。应提示记录不连续，不允许跨过缺口撤销。无需删除日用历史 | 待验 | 待验 |
| F10 目录核验 | 复制含空目录、空文件、深层文件的样本，核对数量与字节。另在核验期间停止，检查进程停止、目标未发布和暂存状态。未观察到核验阶段则记待验 | 待验 | 待验 |
| F11 目录归属 | 选 Windows 文件操作，复制多个目录。第一项结束后在目标目录加一个标记文件，随后停止余项。已复制目录和标记应留在原处，恢复中心应提示核对 | 待验 | 待验 |
| F12 保留两者 | 按 F8 更换源项目，选择保留两者。核对两个引擎均不应复制后来放入的同名文件。仅大小写不同的历史路径不得误报已恢复 | 待验 | 待验 |
| F13 发布后更改 | 开启安全撤销，用 FastCopy 复制普通文件，确认完成后可预览撤销。另复制目录，向目标新增文件再预览。必须停止自动撤销，保留新增文件 | 待验 | 待验 |
| F14 原地编辑 | 保持 FluentCopy 接管，确认实际引擎为 Windows 文件操作。复制多个文件。在余项未完成时，用同长度内容修改已复制的文件并保存，再停止整批。已改文件应被保留，检查恢复提示 | 待验 | 待验 |
| F15 停止与清理 | 用隔离样本停止 FastCopy。核对已停止写入、暂存清理、原件完整。若已有异常中断或混入其他文件的样本，核对是否保留不明内容并提示检查。不要改动日用目录 | 待验 | 待验 |
| F16 复制中改动 | 保持 FluentCopy 接管，开启安全撤销，核对实际引擎是 Windows 文件操作。不要选择 Windows 原生模式。先核对普通文件可预览撤销。再整批复制 06 样本，先完成的目录中加入额外文件，等余项正常结束。检查整批不能直接撤销，新增文件仍在。错过时机留待验 | 待验 | 待验 |
| F17 关联批次 | 开启安全撤销。用 01 样本将游戏与配乐一起从 A 移到 B，单独将游戏从 B 移到 C。打开第二条记录，点“查看整批”只应展开第一条。确认预览分别是 C、B 回到 A。核对两项后再决定是否撤销 | 待验 | 待验 |
| F18 目录核验中停止 | 开启安全撤销，在 06 样本核对源或暂存目录期间点停止。核对原件和目标、任务终态及已保留的待处理内容。操作过快可留待验 | 待验 | 待验 |

## 引擎、配置与界面

| 编号与场景 | 操作与核对 | 安装包 | 便携包 |
| --- | --- | --- | --- |
| A1 引擎切换 | 切换 Windows 与 FastCopy，核对总开关、实际执行引擎及回退原因。再核对下一笔选择和已排队复制 | 待验 | 待验 |
| A2 配置保存 | 改开关、预设和完成策略，关闭重开并重启应用。核对保存结果、实际生效和默认值恢复 | 待验 | 待验 |
| A3 配置恢复 | 只用隔离的配置副本。核对读取失败提示、恢复上次配置、保留原件和外部修复后拒绝覆盖 | 待验 | 待验 |
| A4 界面 | 用键盘打开设置和历史，核对刷新后焦点。并发时检查浮窗文件名、引擎、失败提示和完成关闭策略 | 待验 | 待验 |
| A5 引擎状态 | 在现有可用环境对照含 fcp.exe 与仅有图形界面的安装。后者应说明无法跟踪，普通复制应走 Windows，避免重复启动。无需改动日用安装 | 待验 | 待验 |
| A6 历史分页 | 有足够样本时在第 51 条以后的记录中筛选、展开、刷新并查看路径。核对翻页、焦点、冲突定位及重新核验，完成后清空筛选 | 待验 | 待验 |
| A7 文件分布 | 复制 07 样本，再单独移动一份。展开详细信息，按说明核对类型与大小边界、完整或抽样及源或目标标记。切换任务、折叠再打开，旧统计不得覆盖新任务，也不得改写已核验总数 | 待验 | 待验 |
| A8 日志异常 | 仅在隔离环境已有异常日志副本时检查。完整坏行或未知格式应提示失败、行号和保留原件，接管暂停且原件不变。另用断电半行样本检查先备份再恢复。不要修改日用日志，无样本留待验 | 待验 | 待验 |
| A9 目标补查 | 对照完成记录中的核验值与目标元数据分布。完成后若目录里又加入文件，核对显示来源，后来的文件不能夸大本次传输速度。没有可靠值时允许显示未知 | 待验 | 待验 |
| A10 无扩展新机 | 无需安装 FastCopy。在未安装它的电脑上用 U 盘带去安装版。拔出 U 盘后启动，核对内置方式、服务及接管状态。用样本分别试粘贴、拖拽复制和同卷移动，应只执行一次。记录实际方式与完成状态 | 待验 | 待验 |
| A11 旧路径处理 | 旧设置已指定失效路径时，重新检测，取消清除应保留原值。再确认恢复自动查找，重启后不能写回旧路径。没有合适环境可留待验 | 待验 | 待验 |
| A12 首次覆盖 | 在原机等任务结束，从托盘退出旧版，覆盖安装，保留原目录。核对启动路径、1.0.2 版本、选项、仍在保留期内的历史和资源管理器接管。便携版完整解压到新目录 | 待验 | 待验 |
| A13 检查更新 | 关于页关闭自动检查，重开后保持关闭。离线手动检查应明确报错，不影响内置复制。联网恢复检查，线上同版或更旧时不得下载或降级。便携版不自动覆盖安装版 | 待验 | 待验 |
| A14 新版交接 | 仅在有更高正式版后进行。启用自动下载，确认下载后仍等待手动安装。传输中确认安装应被拒绝。任务结束再确认，向导应保留当前目录与设置，成功后重新打开新版。便携版应只提供发布页 | 待验 | 待验 |
| A15 异常更新 | 在隔离环境用独立测试副本验证安装包缺失、校验失败、组件被占用。损坏包不能启动，组件被占用时应提示且不强行结束进程。条件不具备时保持待验 | 待验 | 待验 |

## 逐次记录（复制本节追加）

- 记录号 ______　场景编号 ______　包型 ______　操作者 ______　日期、时间与时区 ______
- 环境与前置条件 ______　复现步骤 ______　出现次数／尝试次数 ______
- 预期 ______　实际现象 ______　结果 ______　任务编号与执行方 ______
- 源、目标、暂存位置及内容核对 ______　Explorer 进程与载入信息 ______
- 证据文件、截图、事件记录 ID 或缺证原因 ______
- 遗留风险 ______　负责人 ______　下次复核日期 ______
"@

$path = Join-Path $output.FullName 'MANUAL-ACCEPTANCE.md'
$stream = [IO.File]::Open($path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
try {
    $bytes = [Text.UTF8Encoding]::new($false).GetBytes($checklist + [Environment]::NewLine)
    $stream.Write($bytes, 0, $bytes.Length)
} finally {
    $stream.Dispose()
}
