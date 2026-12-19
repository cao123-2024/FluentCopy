//! 配置管理
//!
//! 配置文件位置：%APPDATA%\FluentCopy\config.json

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use windows::core::{HRESULT, PCWSTR};
use windows::Win32::Foundation::ERROR_UNABLE_TO_MOVE_REPLACEMENT_2;
use windows::Win32::Storage::FileSystem::{
    MoveFileExW, ReplaceFileW, MOVEFILE_WRITE_THROUGH, REPLACE_FILE_FLAGS,
};

use crate::error::{Error, Result};
use crate::fastcopy::{FastCopyCmd, FastCopyOptions, SpeedMode};

// Disk-only metadata. IPC snapshots and default Config values are not proof
// of the format (or revision) of a file on disk.
const CONFIG_SCHEMA_VERSION: u64 = 1;
const SAFE_UNDO_POLICY_VERSION: u8 = 1;
static NEXT_CONFIG_FILE: AtomicU64 = AtomicU64::new(0);

// Read the two independent version keys before interpreting any settings.
// Unlike a Value map, derived deserialization rejects duplicate markers.
#[derive(Deserialize)]
struct DiskVersions {
    #[serde(default)]
    schema_version: u64,
    #[serde(default)]
    safe_undo_policy_version: u64,
}

fn guard_config_versions(content: &[u8], path: &Path) -> Result<()> {
    // Windows editors may prepend a BOM. Never strip it from the bytes used
    // for revision checks or restoration.
    let content = config_json(content);
    let versions =
        match DiskVersions::deserialize(&mut serde_json::Deserializer::from_slice(content)) {
            Ok(versions) => versions,
            // Broken JSON and non-object documents are handled by normal parsing
            // and remain eligible for explicit, archived recovery. An ambiguous
            // version in an object must never authorize a downgrade.
            Err(error)
                if (!error.is_data()
                    && serde_json::from_slice::<serde::de::IgnoredAny>(content).is_err())
                    || content.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') =>
            {
                return Ok(());
            }
            Err(error) => {
                return Err(Error::Config(format!(
                    "{} 的配置版本标记无效或重复，已保留原文件。请核对版本后再操作。{error}",
                    path.display()
                )));
            }
        };
    if versions.schema_version > CONFIG_SCHEMA_VERSION
        || versions.safe_undo_policy_version > u64::from(SAFE_UNDO_POLICY_VERSION)
    {
        return Err(Error::Config(format!(
            "{} 使用较新的配置格式（schema_version={}，safe_undo_policy_version={}）。请使用支持该版本的 FluentCopy，配置与备份均未更改。",
            path.display(), versions.schema_version, versions.safe_undo_policy_version
        )));
    }
    Ok(())
}

fn config_json(content: &[u8]) -> &[u8] {
    content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(content)
}

/// The exact disk revision a settings copy was loaded from or last saved to.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct ConfigRevision(Mutex<Option<[u8; 32]>>);

impl ConfigRevision {
    fn get(&self) -> Option<[u8; 32]> {
        *self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn record(&self, content: &[u8]) {
        let mut current = self.0.lock().unwrap_or_else(|error| error.into_inner());
        *current = Some(Sha256::digest(content).into());
    }
}

impl Clone for ConfigRevision {
    fn clone(&self) -> Self {
        // A later save by one settings copy must not validate its older clones.
        Self(Mutex::new(self.get()))
    }
}

/// 引擎模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EngineMode {
    /// 使用 FastCopy 引擎
    #[default]
    FastCopy,
    /// 使用 Windows 原生复制
    WindowsNative,
}

/// 控制面板与复制浮窗主题。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

/// Windows 窗口和 WebView 光学层共同使用的三档玻璃材质。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GlassMaterialMode {
    /// 自然：中心近乎透明，仅在薄边缘保留明显折射与色散。
    Liquid,
    /// 真实：叠加极轻磨砂，在通透度和文字可读性之间取平衡。
    #[default]
    LiquidFrosted,
    /// 柔和：遮罩稍厚，但仍保留克制的边缘折射和真实桌面背景。
    Frosted,
}

/// Missing in old configurations: inherit once before either window is edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowAppearance {
    pub material: GlassMaterialMode,
    pub frost_percent: u8,
    pub opacity_percent: u8,
}

const fn default_glass_opacity_percent() -> u8 {
    100
}
const fn default_jelly_stretch_percent() -> u8 {
    60
}

/// 已完成任务在进度浮窗中的收尾方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProgressCompletionPolicy {
    /// 任务成功后立即隐藏浮窗。
    Immediate,
    /// 任务成功后显示倒计时，再隐藏浮窗。
    Delayed,
    /// 成功后保持浮窗显示，等待用户手动关闭。
    #[default]
    KeepVisible,
}

/// 目标位置已存在同名项目时的处理方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// 自动选择无数据损失的方式；当前等同于保留两者。
    #[default]
    Auto,
    /// 为新项目生成 Windows 风格的“名称 (2)”副本名。
    KeepBoth,
    /// 接管操作后在 FluentCopy 应用内等待用户决定。旧版 `ask_windows`
    /// 配置会迁移到此策略，绝不会因此重放 Explorer 的系统冲突窗口。
    #[serde(alias = "ask_windows")]
    AskApp,
    /// 覆盖已有项目；只建议明确理解风险的用户开启。
    Replace,
    /// 跳过所有发生冲突的项目，继续其余项目。
    Skip,
}

/// 一组覆盖传输性能、系统响应和记录开销的完整预设。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PerformanceProfile {
    MaximumSpeed,
    SpeedPriority,
    #[default]
    Balanced,
    Responsiveness,
    Integrity,
}

/// 路径规则（异步检查，不阻塞复制）
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PathRules {
    /// 黑名单路径（这些路径始终用 Windows 原生复制）
    ///
    /// 说明：该规则是“可选优化”，不在 hot path 中扫描。
    /// daemon 接收到 hook 请求后，如果检测到路径在黑名单中，直接转发给原生 API。
    /// 这个检测是异步的、一次性的（每次请求 1 次），不会扫描文件内容。
    pub blacklist: Vec<String>,

    /// 白名单路径（仅这些路径用 FastCopy）
    /// 如果为空，则全部路径都考虑用 FastCopy
    pub whitelist: Vec<String>,

    /// 旧版配置兼容字段。当前直传链路不会为了判断大小扫描目录，也不会依据
    /// 此值切换引擎；保留字段仅用于无损读取旧配置。
    pub small_file_threshold: u64,
}

/// FluentCopy 主配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[doc(hidden)]
    #[serde(skip)]
    pub disk_revision: ConfigRevision,

    /// 后台主开关。关闭后保留托盘和设置界面，但所有接管立即回退到 Windows。
    #[serde(default = "default_enabled")]
    pub app_enabled: bool,

    /// 当前引擎模式
    pub engine_mode: EngineMode,

    /// 当前选择的五档性能预设；高级设置仍可在预设之后单独调整。
    #[serde(default)]
    pub performance_profile: PerformanceProfile,

    /// fastcopy.exe 路径（为空则自动检测）
    pub fastcopy_exe: Option<PathBuf>,

    /// FastCopy 默认选项
    pub fastcopy_options: FastCopyOptions,

    /// 路径规则
    pub path_rules: PathRules,

    /// 接管 Explorer 的复制操作。
    #[serde(default = "default_enabled")]
    pub intercept_copy_enabled: bool,

    /// 接管 Explorer 的移动/剪切操作。
    #[serde(default = "default_enabled")]
    pub intercept_move_enabled: bool,

    /// 在前台文件资源管理器中安全接管 Ctrl+V 文件复制。
    /// 仅处理明确的复制剪贴板；剪切、非文件内容和无法识别的目标会交还 Explorer。
    #[serde(default = "default_explorer_paste_enabled")]
    pub explorer_paste_enabled: bool,

    /// 通过 explorer.exe 内的 IFileOperation 桥接接管拖拽、菜单和工具栏复制。
    #[serde(default = "default_explorer_shell_hook_enabled")]
    pub explorer_shell_hook_enabled: bool,

    /// 接管前检查目标目录的有效写入权限；本地权限拒绝由托管 API 请求 UAC，
    /// 其他无法安全表达的目标错误才交还 Windows。
    #[serde(default = "default_enabled")]
    pub destination_preflight_enabled: bool,

    /// FastCopy 完成后通知 Shell 刷新目标目录，保持 Explorer 视图和路径状态同步。
    #[serde(default = "default_enabled")]
    pub shell_refresh_enabled: bool,

    /// 启动前递归扫描源目录以计算精确文件数和总大小。
    /// 默认关闭：FastCopy 会直接开始传输，进度以实时吞吐显示。
    #[serde(default)]
    pub exact_progress_enabled: bool,

    /// 同名文件和文件夹的默认处理策略。
    #[serde(default)]
    pub conflict_policy: ConflictPolicy,

    /// 关闭主窗口后继续在托盘运行。
    #[serde(default = "default_enabled")]
    pub close_to_tray: bool,

    /// 自动启动时不弹出控制面板。
    #[serde(default = "default_enabled")]
    pub start_minimized: bool,

    /// 复制开始后显示独立进度浮窗。
    #[serde(default = "default_enabled")]
    pub show_progress_window: bool,

    /// 成功任务完成后进度浮窗的处理方式；失败和取消任务始终保持显示。
    #[serde(default)]
    pub progress_completion_policy: ProgressCompletionPolicy,

    /// 已知顶层文件总量低于此值时，允许给任务一段短暂的静默完成时间。
    /// 文件夹总量未知时不会为了此设置递归扫描，而是立即显示。
    #[serde(default = "default_progress_window_min_bytes")]
    pub progress_window_min_bytes: u64,

    /// 已知小文件任务的浮窗延迟，用于避免数十毫秒任务只闪一下。
    #[serde(default = "default_progress_window_grace_ms")]
    pub progress_window_grace_ms: u16,

    /// 延时关闭秒数，界面和命令层将其限制在 1..=300。
    #[serde(default = "default_progress_completion_delay_seconds")]
    pub progress_completion_delay_seconds: u16,

    /// 在进度浮窗中显示最近一段时间的实时速度曲线。
    #[serde(default = "default_enabled")]
    pub show_speed_graph: bool,

    /// 显示经过平滑处理的预计剩余时间。
    #[serde(default = "default_enabled")]
    pub show_eta: bool,

    /// 显示实时传输速度相对上一秒的百分比变化。
    #[serde(default, alias = "show_eta_delta")]
    pub show_speed_delta: bool,

    /// 显示每秒完成的文件数量；没有可靠样本时界面显示“正在采样”。
    #[serde(default = "default_enabled")]
    pub show_file_rate: bool,

    /// 显示当前正在处理的文件；引擎没有提供该信息时不伪造路径。
    #[serde(default = "default_enabled")]
    pub show_current_item: bool,

    /// 是否跨任务记住用户手动展开的详细信息区域。
    #[serde(default)]
    pub remember_progress_details: bool,

    /// 运行中的任务点击停止时先要求确认。
    #[serde(default = "default_enabled")]
    pub cancel_confirmation: bool,

    /// 内测选项：为主动撤销完整读取目标内容，默认关闭以优先保证传输。
    #[serde(default)]
    pub safe_undo_enabled: bool,

    /// Independent of the file schema. An absent switch defaults to off, while
    /// an explicit choice (including a legacy true) survives format migration.
    #[serde(default)]
    pub safe_undo_policy_version: u8,

    /// 已完成撤销记录的保留天数。
    #[serde(default = "default_undo_retention_days")]
    pub undo_retention_days: u16,

    /// 撤销历史的最大任务数；正在运行和等待处理的任务永不被淘汰。
    #[serde(default = "default_undo_history_limit")]
    pub undo_history_limit: u32,

    /// 速度曲线保留的最近秒数。
    #[serde(default = "default_progress_graph_window_seconds")]
    pub progress_graph_window_seconds: u16,

    /// 控制面板与进度浮窗主题。
    #[serde(default)]
    pub theme_mode: ThemeMode,

    /// 用户选择的强调色，使用 #RRGGBB。
    #[serde(default = "default_accent_color")]
    pub accent_color: String,

    /// 窗口材质：自然、真实或柔和液态玻璃。枚举键保留旧名称以兼容已有配置。
    #[serde(default)]
    pub glass_material: GlassMaterialMode,

    /// 磨砂强度百分比。自然模式固定使用透明中心，其余模式限制在 0..=100。
    #[serde(default = "default_glass_frost_percent")]
    pub glass_frost_percent: u8,

    #[serde(default = "default_glass_opacity_percent")]
    pub glass_opacity_percent: u8,

    #[serde(default)]
    pub transfer_appearance: Option<WindowAppearance>,

    /// 是否将短时边缘折射扩展到控制面板；传输浮窗始终使用所选液态材质。
    #[serde(default = "default_enabled")]
    pub liquid_glass_experimental: bool,

    /// 为按钮和传输浮窗关键控件启用按压、拖动与阻尼回弹反馈。
    #[serde(default = "default_enabled")]
    pub jelly_interactions_enabled: bool,

    /// 果冻反馈强度；只影响视觉形变，不改变文件操作逻辑。
    #[serde(default = "default_jelly_elasticity_percent")]
    pub jelly_elasticity_percent: u8,

    #[serde(default = "default_jelly_stretch_percent")]
    pub jelly_stretch_percent: u8,

    /// 是否在启动时自动注入 explorer
    pub auto_inject: bool,

    /// 已废弃兼容字段。v0.3 起 DLL 不再包含 CopyFileExW/MoveFileWithProgressW Hook；
    /// 保留字段仅用于读取旧配置，值不会改变运行行为。
    #[serde(default)]
    pub experimental_legacy_hook: bool,

    /// daemon 是否开机启动
    pub autostart: bool,

    /// 日志级别（trace/debug/info/warn/error）
    pub log_level: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            disk_revision: ConfigRevision::default(),
            app_enabled: true,
            engine_mode: EngineMode::FastCopy,
            performance_profile: PerformanceProfile::Balanced,
            fastcopy_exe: None,
            fastcopy_options: FastCopyOptions::default(),
            path_rules: PathRules::default(),
            intercept_copy_enabled: true,
            intercept_move_enabled: true,
            explorer_paste_enabled: true,
            explorer_shell_hook_enabled: true,
            destination_preflight_enabled: true,
            shell_refresh_enabled: true,
            exact_progress_enabled: false,
            conflict_policy: ConflictPolicy::Auto,
            close_to_tray: true,
            start_minimized: true,
            show_progress_window: true,
            progress_completion_policy: ProgressCompletionPolicy::KeepVisible,
            progress_window_min_bytes: default_progress_window_min_bytes(),
            progress_window_grace_ms: default_progress_window_grace_ms(),
            progress_completion_delay_seconds: default_progress_completion_delay_seconds(),
            show_speed_graph: true,
            show_eta: true,
            show_speed_delta: false,
            show_file_rate: true,
            show_current_item: true,
            remember_progress_details: false,
            cancel_confirmation: true,
            safe_undo_enabled: false,
            safe_undo_policy_version: SAFE_UNDO_POLICY_VERSION,
            undo_retention_days: default_undo_retention_days(),
            undo_history_limit: default_undo_history_limit(),
            progress_graph_window_seconds: default_progress_graph_window_seconds(),
            theme_mode: ThemeMode::System,
            accent_color: default_accent_color(),
            glass_material: GlassMaterialMode::LiquidFrosted,
            glass_frost_percent: default_glass_frost_percent(),
            glass_opacity_percent: default_glass_opacity_percent(),
            transfer_appearance: None,
            liquid_glass_experimental: true,
            jelly_interactions_enabled: true,
            jelly_elasticity_percent: default_jelly_elasticity_percent(),
            jelly_stretch_percent: default_jelly_stretch_percent(),
            auto_inject: false,
            experimental_legacy_hook: false,
            // FluentCopy only owns Explorer operations while its independent
            // background host is alive. New installations therefore resume at
            // sign-in by default; the control panel still lets users opt out.
            autostart: true,
            log_level: "info".to_string(),
        }
    }
}

const fn default_explorer_paste_enabled() -> bool {
    true
}

const fn default_explorer_shell_hook_enabled() -> bool {
    true
}

const fn default_enabled() -> bool {
    true
}

fn default_accent_color() -> String {
    "#0078D4".to_string()
}

const fn default_glass_frost_percent() -> u8 {
    34
}

const fn default_jelly_elasticity_percent() -> u8 {
    72
}

const fn default_progress_completion_delay_seconds() -> u16 {
    5
}

const fn default_progress_window_min_bytes() -> u64 {
    1_048_576
}

const fn default_progress_window_grace_ms() -> u16 {
    180
}

const fn default_undo_retention_days() -> u16 {
    30
}

const fn default_undo_history_limit() -> u32 {
    1_000
}

const fn default_progress_graph_window_seconds() -> u16 {
    60
}

impl Config {
    pub fn panel_appearance(&self) -> WindowAppearance {
        WindowAppearance {
            material: self.glass_material,
            frost_percent: self.glass_frost_percent.min(100),
            opacity_percent: self.glass_opacity_percent.min(100),
        }
    }

    pub fn transfer_window_appearance(&self) -> WindowAppearance {
        self.transfer_appearance.unwrap_or_else(|| {
            let mut appearance = self.panel_appearance();
            // A progress window is short-lived and sits over other windows. An
            // inherited 100% opacity made the default dark reading plane look
            // solid; keep explicit transfer settings fully authoritative.
            appearance.opacity_percent = appearance.opacity_percent.min(60);
            appearance
        })
    }

    pub fn separate_transfer_appearance(&mut self) {
        self.transfer_appearance = Some(self.transfer_window_appearance());
    }

    /// 获取配置文件路径
    pub fn config_path() -> Result<PathBuf> {
        let appdata = std::env::var("APPDATA")
            .map_err(|_| Error::Config("APPDATA env var not set".to_string()))?;
        let dir = PathBuf::from(appdata).join("FluentCopy");
        Ok(dir.join("config.json"))
    }

    fn parse(content: &[u8], path: &Path) -> Result<Self> {
        guard_config_versions(content, path)?;
        let mut config: Self = serde_json::from_slice(config_json(content)).map_err(|error| {
            Error::Config(format!(
                "parse config failed at {}: {error}",
                path.display()
            ))
        })?;
        // Schema 0 (including unversioned files) already uses the serde
        // aliases and defaults above. Migrate in memory only. Keep the digest
        // of the original bytes until the next successful, locked save.
        config.safe_undo_policy_version = SAFE_UNDO_POLICY_VERSION;
        config.disk_revision.record(content);
        Ok(config)
    }

    fn load_from(path: &Path) -> Result<Self> {
        if let Some(content) = read_optional_config(path)? {
            return Self::parse(&content, path);
        }
        // Only initialization writes here. Re-read under the
        // same lock used by saves, since a writer may have beaten this load.
        let _lock = lock_config(path)?;
        let Some(content) = read_optional_config(path)? else {
            require_no_previous_config(path)?;
            let config = Self::default();
            let content = config.serialize_for_disk(None)?;
            write_config(path, &content, None)?;
            config.disk_revision.record(&content);
            return Ok(config);
        };
        Self::parse(&content, path)
    }

    /// 加载配置（仅在主文件和上一版备份均不存在时创建默认）
    pub fn load() -> Result<Self> {
        let path = Self::config_path()?;
        Self::load_from(&path)
    }

    /// 保存配置
    pub fn save(&self) -> Result<()> {
        let path = Self::config_path()?;
        self.save_to(&path)
    }

    fn save_to(&self, path: &Path) -> Result<()> {
        let _lock = lock_config(path)?;
        let current = read_optional_config(path)?;
        let expected = self.disk_revision.get();
        if let Some(current) = &current {
            let loaded = Self::parse(current, path)?;
            if expected.is_none() || expected != loaded.disk_revision.get() {
                return Err(Error::Config(format!(
                    "configuration at {} changed or was not loaded; reload it before saving",
                    path.display()
                )));
            }
        } else if expected.is_some() {
            return Err(Error::Config(format!(
                "configuration at {} disappeared after it was loaded; verify it before saving",
                path.display()
            )));
        } else {
            require_no_previous_config(path)?;
        }
        let content = self.serialize_for_disk(current.as_deref())?;
        if current.as_deref() == Some(content.as_slice()) {
            return Ok(());
        }
        let backup = current.is_some().then(|| previous_config_path(path));
        if let Some(previous) = &backup {
            // ReplaceFileW would otherwise silently rotate a newer backup
            // away even when the primary itself is supported.
            if let Some(bytes) = read_optional_config(previous)? {
                guard_config_versions(&bytes, previous)?;
            }
        }
        write_config(path, &content, backup.as_deref())?;
        self.disk_revision.record(&content);
        Ok(())
    }

    fn serialize_for_disk(&self, previous: Option<&[u8]>) -> Result<Vec<u8>> {
        if self.safe_undo_policy_version > SAFE_UNDO_POLICY_VERSION {
            return Err(Error::Config("当前版本无法保存较新的撤销策略。".into()));
        }
        let serialize_error = |error| Error::Config(format!("serialize config failed: {error}"));
        let mut updated = serde_json::to_value(self).map_err(serialize_error)?;
        updated["schema_version"] = Value::from(CONFIG_SCHEMA_VERSION);
        updated["safe_undo_policy_version"] = Value::from(SAFE_UNDO_POLICY_VERSION);
        if let Some(previous) = previous {
            let mut previous: Value = serde_json::from_slice(config_json(previous))
                .map_err(|error| Error::Config(format!("parse original config failed: {error}")))?;
            if let Some(fields) = previous.as_object_mut() {
                // The legacy key is an alias for a known setting, not an extension.
                fields.remove("show_eta_delta");
            }
            overlay_config(&mut previous, updated);
            updated = previous;
        }
        serde_json::to_vec_pretty(&updated).map_err(serialize_error)
    }

    /// Restore the previous validated configuration after explicit user confirmation.
    /// The displaced primary, if present, is preserved in a separate recovery file.
    pub fn restore_previous_after_load_failure() -> Result<Self> {
        Self::restore_previous_after_load_failure_from(&Self::config_path()?)
    }

    fn restore_previous_after_load_failure_from(path: &Path) -> Result<Self> {
        let _lock = lock_config(path)?;
        let primary = read_optional_config(path)?;
        if let Some(bytes) = &primary {
            guard_config_versions(bytes, path)?;
            if serde_json::from_slice::<Self>(config_json(bytes)).is_ok() {
                return Err(Error::Config(
                    "主配置已可读取，请重启 FluentCopy 载入当前设置。磁盘上的配置和备份均已保留。"
                        .to_string(),
                ));
            }
        }
        let previous = previous_config_path(path);
        let content = read_optional_config(&previous)?
            .ok_or_else(|| Error::Config(format!("未找到上次设置备份 {}", previous.display())))?;
        // Restore the validated bytes exactly, including any unknown fields.
        let config = Self::parse(&content, &previous)?;
        let archive = primary
            .is_some()
            .then(|| unique_config_path(path, "before-restore"));
        write_config(path, &content, archive.as_deref())?;
        if let Some(archive) = archive {
            log::info!(
                "Preserved the displaced configuration at {}",
                archive.display()
            );
        }
        Ok(config)
    }

    /// 切换引擎模式（原子操作：保存 + 通知 hook）
    pub fn toggle_engine(&mut self) -> Result<EngineMode> {
        let mode = match self.engine_mode {
            EngineMode::FastCopy => EngineMode::WindowsNative,
            EngineMode::WindowsNative => EngineMode::FastCopy,
        };
        self.set_engine(mode)?;
        Ok(mode)
    }

    /// 设置引擎模式
    pub fn set_engine(&mut self, mode: EngineMode) -> Result<()> {
        self.set_engine_at(mode, &Self::config_path()?)
    }

    fn set_engine_at(&mut self, mode: EngineMode, path: &Path) -> Result<()> {
        let mut candidate = self.clone();
        candidate.apply_engine_selection(mode);
        candidate.save_to(path)?;
        *self = candidate;
        Ok(())
    }

    /// 应用一次用户可见的引擎选择，不执行磁盘写入。
    ///
    /// 引擎卡片与底部 Explorer 桥接开关必须保持同一条可见状态：选择
    /// Windows 原生会立即关闭桥接偏好，选择 FastCopy 会恢复总接管和桥接。
    /// 这样不会出现两个引擎同时显示为启用，也不会出现“FastCopy 已选中但
    /// 桥接开关仍关闭”的半启用状态。
    pub fn apply_engine_selection(&mut self, mode: EngineMode) {
        self.engine_mode = mode;
        if mode == EngineMode::FastCopy {
            // Selecting the high-speed engine is an explicit request to resume
            // interception. Keeping the master switch paused here produced a
            // contradictory UI: the FastCopy card was selected while every new
            // Explorer operation still went to Windows.
            self.app_enabled = true;
            self.explorer_shell_hook_enabled = true;
            self.explorer_paste_enabled = true;
        } else {
            self.explorer_shell_hook_enabled = false;
        }
    }

    /// 应用一个完整的性能预设。调用者仍可在此之后覆盖高级单项设置。
    pub fn apply_performance_profile(&mut self, profile: PerformanceProfile) {
        self.performance_profile = profile;
        self.fastcopy_options.autosize = true;
        self.fastcopy_options.estimate = false;
        self.fastcopy_options.disk_mode = crate::fastcopy::DiskMode::Auto;
        self.fastcopy_options.reparse = true;
        self.destination_preflight_enabled = true;
        self.conflict_policy = ConflictPolicy::Auto;
        self.show_progress_window = true;
        self.cancel_confirmation = true;
        self.show_eta = true;
        self.show_speed_delta = false;
        self.show_current_item = true;
        self.remember_progress_details = false;

        match profile {
            PerformanceProfile::MaximumSpeed => {
                self.fastcopy_options.bufsize = 0;
                self.fastcopy_options.speed_mode = SpeedMode::Full;
                self.fastcopy_options.low_io = false;
                self.fastcopy_options.verify = false;
                self.fastcopy_options.acl = false;
                self.fastcopy_options.stream = false;
                self.exact_progress_enabled = false;
                self.shell_refresh_enabled = false;
                self.safe_undo_enabled = false;
                self.show_speed_graph = false;
                self.show_file_rate = false;
                self.show_eta = false;
                self.show_current_item = false;
                self.cancel_confirmation = false;
                self.progress_completion_policy = ProgressCompletionPolicy::Immediate;
                self.progress_window_min_bytes = 64 * 1_048_576;
                self.progress_window_grace_ms = 250;
                self.progress_completion_delay_seconds = 1;
                self.progress_graph_window_seconds = 30;
            }
            PerformanceProfile::SpeedPriority => {
                self.fastcopy_options.bufsize = 0;
                self.fastcopy_options.speed_mode = SpeedMode::Full;
                self.fastcopy_options.low_io = false;
                self.fastcopy_options.verify = false;
                self.fastcopy_options.acl = false;
                self.fastcopy_options.stream = true;
                self.exact_progress_enabled = false;
                self.shell_refresh_enabled = false;
                self.safe_undo_enabled = false;
                self.show_speed_graph = true;
                self.show_file_rate = false;
                self.show_current_item = false;
                self.progress_completion_policy = ProgressCompletionPolicy::Delayed;
                self.progress_window_min_bytes = 8 * 1_048_576;
                self.progress_window_grace_ms = 180;
                self.progress_completion_delay_seconds = 2;
                self.progress_graph_window_seconds = 45;
            }
            PerformanceProfile::Balanced => {
                self.fastcopy_options.bufsize = 0;
                self.fastcopy_options.speed_mode = SpeedMode::Full;
                self.fastcopy_options.low_io = false;
                self.fastcopy_options.verify = false;
                self.fastcopy_options.acl = false;
                self.fastcopy_options.stream = true;
                self.exact_progress_enabled = false;
                self.shell_refresh_enabled = true;
                self.safe_undo_enabled = false;
                self.show_speed_graph = true;
                self.show_file_rate = true;
                self.progress_completion_policy = ProgressCompletionPolicy::KeepVisible;
                self.progress_window_min_bytes = 1_048_576;
                self.progress_window_grace_ms = 180;
                self.progress_completion_delay_seconds = 5;
                self.progress_graph_window_seconds = 60;
            }
            PerformanceProfile::Responsiveness => {
                self.fastcopy_options.bufsize = 64;
                self.fastcopy_options.speed_mode = SpeedMode::AutoSlow;
                self.fastcopy_options.low_io = true;
                self.fastcopy_options.verify = false;
                self.fastcopy_options.acl = false;
                self.fastcopy_options.stream = true;
                self.exact_progress_enabled = false;
                self.shell_refresh_enabled = true;
                self.safe_undo_enabled = false;
                self.show_speed_graph = true;
                self.show_file_rate = true;
                self.show_speed_delta = true;
                self.progress_completion_policy = ProgressCompletionPolicy::Delayed;
                self.progress_window_min_bytes = 1_048_576;
                self.progress_window_grace_ms = 100;
                self.progress_completion_delay_seconds = 5;
                self.progress_graph_window_seconds = 90;
            }
            PerformanceProfile::Integrity => {
                self.fastcopy_options.bufsize = 64;
                self.fastcopy_options.speed_mode = SpeedMode::AutoSlow;
                self.fastcopy_options.low_io = true;
                self.fastcopy_options.verify = true;
                self.fastcopy_options.acl = true;
                self.fastcopy_options.stream = true;
                self.exact_progress_enabled = true;
                self.shell_refresh_enabled = true;
                self.safe_undo_enabled = true;
                self.show_speed_graph = true;
                self.show_file_rate = true;
                self.show_speed_delta = true;
                self.remember_progress_details = true;
                self.progress_completion_policy = ProgressCompletionPolicy::KeepVisible;
                self.progress_window_min_bytes = 0;
                self.progress_window_grace_ms = 0;
                self.progress_completion_delay_seconds = 10;
                self.progress_graph_window_seconds = 120;
            }
        }
    }

    /// 自适应调度器的全局并发上限；同一卷仍会被单独串行化。
    pub fn max_parallel_transfers(&self) -> usize {
        match self.performance_profile {
            PerformanceProfile::MaximumSpeed => 3,
            PerformanceProfile::SpeedPriority | PerformanceProfile::Balanced => 2,
            PerformanceProfile::Responsiveness | PerformanceProfile::Integrity => 1,
        }
    }

    /// 检查路径是否该用 FastCopy（异步检查，不扫文件）
    ///
    /// 此函数仅做路径字符串前缀匹配，*不扫描文件内容*，复杂度 O(规则数)。
    /// 默认规则数 < 100，耗时 < 1µs。
    pub fn should_use_fastcopy(&self, sources: &[String]) -> bool {
        self.should_use_fastcopy_for_endpoints(sources, None)
    }

    /// 检查一次完整传输的所有端点是否允许使用 FastCopy。
    ///
    /// 路径规则表达的是“这些位置始终交给 Windows”，因此目标目录与来源
    /// 必须使用同一套边界匹配。该检查仍然只比较字符串，不访问文件系统。
    pub fn should_use_fastcopy_for_transfer(&self, sources: &[String], destination: &str) -> bool {
        self.should_use_fastcopy_for_endpoints(sources, Some(destination))
    }

    fn should_use_fastcopy_for_endpoints(
        &self,
        sources: &[String],
        destination: Option<&str>,
    ) -> bool {
        if !self.app_enabled || self.engine_mode != EngineMode::FastCopy {
            return false;
        }

        // 黑名单检查
        for src in sources.iter().map(String::as_str).chain(destination) {
            for bl in &self.path_rules.blacklist {
                if windows_path_matches_rule(src, bl) {
                    return false;
                }
            }
        }

        // 白名单检查（如果非空）
        if !self.path_rules.whitelist.is_empty() {
            for src in sources.iter().map(String::as_str).chain(destination) {
                let mut matched = false;
                for wl in &self.path_rules.whitelist {
                    if windows_path_matches_rule(src, wl) {
                        matched = true;
                        break;
                    }
                }
                if !matched {
                    return false;
                }
            }
        }

        true
    }

    /// 本次操作是否允许由 FluentCopy 接管。
    pub fn operation_enabled(&self, command: FastCopyCmd) -> bool {
        if !self.app_enabled {
            return false;
        }
        match command {
            FastCopyCmd::Copy => self.intercept_copy_enabled,
            FastCopyCmd::Move => self.intercept_move_enabled,
            FastCopyCmd::Delete | FastCopyCmd::Sync | FastCopyCmd::Verify => true,
        }
    }
}

fn windows_path_matches_rule(path: &str, rule: &str) -> bool {
    let normalize = |value: &str| {
        let mut path = value.replace('/', "\\").to_lowercase();
        let verbatim_unc_prefix = r"\\?\unc\";
        let verbatim_prefix = r"\\?\";
        if path.starts_with(verbatim_unc_prefix) {
            path.replace_range(..verbatim_unc_prefix.len(), r"\\");
        } else if path
            .strip_prefix(verbatim_prefix)
            .and_then(|suffix| suffix.as_bytes().get(..3))
            .is_some_and(|prefix| prefix[0].is_ascii_alphabetic() && &prefix[1..] == b":\\")
        {
            path.replace_range(..verbatim_prefix.len(), "");
        }
        path.truncate(path.trim_end_matches('\\').len());
        path
    };
    let path = normalize(path);
    let rule = normalize(rule);
    if rule.is_empty() || !path.starts_with(&rule) {
        return false;
    }
    path.len() == rule.len() || path.as_bytes().get(rule.len()) == Some(&b'\\')
}

fn lock_config(path: &Path) -> Result<File> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let lock_path = path.with_extension("lock");
    // Keep the lock file itself in place. Windows releases exclusive access
    // when the handle closes, including after an unexpected process exit.
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .share_mode(0)
        .open(&lock_path)
        .map_err(|error| {
            Error::Config(format!(
                "could not lock configuration at {}: {error}",
                path.display()
            ))
        })
}

fn read_optional_config(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => Err(Error::Config(format!(
            "没有权限读取配置 {}：{error}",
            path.display()
        ))),
        Err(error) => Err(Error::Config(format!(
            "读取配置文件 {} 失败：{error}",
            path.display()
        ))),
    }
}

fn previous_config_path(path: &Path) -> PathBuf {
    path.with_extension("previous.json")
}

fn require_no_previous_config(path: &Path) -> Result<()> {
    let previous = previous_config_path(path);
    if previous.try_exists()? {
        return Err(Error::Config(format!(
            "configuration at {} is missing; explicitly restore or inspect {} before saving",
            path.display(),
            previous.display()
        )));
    }
    Ok(())
}

fn overlay_config(original: &mut Value, updated: Value) {
    match (original, updated) {
        (Value::Object(original), Value::Object(updated)) => {
            for (key, value) in updated {
                if let Some(existing) = original.get_mut(&key) {
                    overlay_config(existing, value);
                } else {
                    original.insert(key, value);
                }
            }
        }
        (original, updated) => *original = updated,
    }
}

fn unique_config_path(path: &Path, purpose: &str) -> PathBuf {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT_CONFIG_FILE.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!(
        "{purpose}-{}-{now}-{sequence}.json",
        std::process::id()
    ))
}

fn write_config(path: &Path, content: &[u8], backup: Option<&Path>) -> Result<()> {
    let temp_path = unique_config_path(path, "tmp");
    let mut temp = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp_path)?;
    let written = temp.write_all(content).and_then(|()| temp.sync_all());
    drop(temp);
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error.into());
    }

    let path_wide = wide_path(path);
    let temp_wide = wide_path(&temp_path);
    let replaced = unsafe {
        if let Some(backup) = backup {
            let backup_wide = wide_path(backup);
            ReplaceFileW(
                PCWSTR(path_wide.as_ptr()),
                PCWSTR(temp_wide.as_ptr()),
                PCWSTR(backup_wide.as_ptr()),
                REPLACE_FILE_FLAGS(0),
                None,
                None,
            )
        } else {
            MoveFileExW(
                PCWSTR(temp_wide.as_ptr()),
                PCWSTR(path_wide.as_ptr()),
                MOVEFILE_WRITE_THROUGH,
            )
        }
    };
    if let Err(error) = replaced {
        let _ = std::fs::remove_file(&temp_path);
        if error.code() == HRESULT::from_win32(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2.0) {
            if let Some(backup) = backup {
                return Err(Error::Config(format!(
                    "configuration replacement failed; Windows moved the original to {}: {error}",
                    backup.display()
                )));
            }
        }
        return Err(Error::Config(format!(
            "atomically replace config failed: {error}"
        )));
    }
    log::info!("Config saved to {}", path.display());
    Ok(())
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_window_settings_keep_the_legacy_transfer_appearance() {
        let mut config = Config {
            glass_material: GlassMaterialMode::Frosted,
            glass_frost_percent: 40,
            ..Config::default()
        };
        let before = config.transfer_window_appearance();
        config.separate_transfer_appearance();
        config.glass_material = GlassMaterialMode::Liquid;
        config.glass_opacity_percent = 0;
        assert_eq!(config.transfer_window_appearance(), before);
        let restored: Config =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(restored.transfer_window_appearance(), before);
        assert_eq!(restored.panel_appearance().opacity_percent, 0);
    }

    #[test]
    fn inherited_transfer_window_is_readable_without_becoming_opaque() {
        let mut config = Config {
            glass_material: GlassMaterialMode::LiquidFrosted,
            glass_frost_percent: 34,
            glass_opacity_percent: 100,
            ..Config::default()
        };
        assert_eq!(config.transfer_window_appearance().opacity_percent, 60);

        config.transfer_appearance = Some(WindowAppearance {
            material: GlassMaterialMode::LiquidFrosted,
            frost_percent: 34,
            opacity_percent: 100,
        });
        assert_eq!(config.transfer_window_appearance().opacity_percent, 100);
    }

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert!(config.app_enabled);
        assert_eq!(config.engine_mode, EngineMode::FastCopy);
        assert!(config.intercept_copy_enabled);
        assert!(config.intercept_move_enabled);
        assert!(config.explorer_paste_enabled);
        assert!(config.explorer_shell_hook_enabled);
        assert!(config.destination_preflight_enabled);
        assert!(config.shell_refresh_enabled);
        assert!(!config.exact_progress_enabled);
        assert!(config.close_to_tray);
        assert!(config.start_minimized);
        assert!(config.show_progress_window);
        assert_eq!(config.theme_mode, ThemeMode::System);
        assert_eq!(config.glass_material, GlassMaterialMode::LiquidFrosted);
        assert_eq!(config.glass_frost_percent, 34);
        assert!(config.liquid_glass_experimental);
        assert!(config.jelly_interactions_enabled);
        assert_eq!(config.jelly_elasticity_percent, 72);
        assert_eq!(config.accent_color, "#0078D4");
        assert!(!config.auto_inject);
        assert!(!config.experimental_legacy_hook);
        assert!(
            config.autostart,
            "a system-wide Explorer replacement must resume after sign-in by default"
        );
    }

    #[test]
    fn changing_engine_persists_before_publishing_the_new_mode() {
        let root = unique_config_path(&std::env::temp_dir().join("fluentcopy-config"), "engine");
        let path = root.join("config.json");
        let mut config = Config::load_from(&path).unwrap();
        assert_eq!(config.engine_mode, EngineMode::FastCopy);

        config
            .set_engine_at(EngineMode::WindowsNative, &path)
            .unwrap();
        assert_eq!(config.engine_mode, EngineMode::WindowsNative);
        assert_eq!(
            Config::load_from(&path).unwrap().engine_mode,
            EngineMode::WindowsNative
        );

        let writer = lock_config(&path).unwrap();
        assert!(config.set_engine_at(EngineMode::FastCopy, &path).is_err());
        assert_eq!(config.engine_mode, EngineMode::WindowsNative);
        drop(writer);

        config.set_engine_at(EngineMode::FastCopy, &path).unwrap();
        assert_eq!(config.engine_mode, EngineMode::FastCopy);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn choosing_fastcopy_restores_the_explorer_bridge_preference() {
        let mut config = Config {
            engine_mode: EngineMode::WindowsNative,
            app_enabled: false,
            explorer_shell_hook_enabled: false,
            explorer_paste_enabled: false,
            ..Config::default()
        };

        config.apply_engine_selection(EngineMode::WindowsNative);
        assert!(!config.explorer_shell_hook_enabled);
        assert!(!config.explorer_paste_enabled);

        config.apply_engine_selection(EngineMode::FastCopy);
        assert_eq!(config.engine_mode, EngineMode::FastCopy);
        assert!(config.app_enabled);
        assert!(config.explorer_shell_hook_enabled);
        assert!(config.explorer_paste_enabled);
    }

    #[test]
    fn operation_preferences_remain_independent_until_fastcopy_is_explicitly_selected() {
        let mut config = Config {
            explorer_paste_enabled: false,
            intercept_copy_enabled: false,
            intercept_move_enabled: true,
            ..Config::default()
        };

        config.apply_engine_selection(EngineMode::WindowsNative);
        assert!(!config.explorer_paste_enabled);
        assert!(!config.intercept_copy_enabled);
        assert!(config.intercept_move_enabled);

        config.apply_engine_selection(EngineMode::FastCopy);
        assert!(config.explorer_paste_enabled);
        assert!(!config.intercept_copy_enabled);
        assert!(config.intercept_move_enabled);
    }

    #[test]
    fn choosing_windows_native_turns_off_the_visible_bridge_switch() {
        let mut config = Config::default();
        assert!(config.explorer_shell_hook_enabled);

        config.apply_engine_selection(EngineMode::WindowsNative);

        assert_eq!(config.engine_mode, EngineMode::WindowsNative);
        assert!(!config.explorer_shell_hook_enabled);
    }

    #[test]
    fn test_should_use_fastcopy_no_rules() {
        let config = Config::default();
        let sources = vec!["C:\\test.txt".to_string()];
        assert!(config.should_use_fastcopy(&sources));
    }

    #[test]
    fn test_should_use_fastcopy_blacklist() {
        let mut config = Config::default();
        config.path_rules.blacklist = vec!["C:\\Windows\\".to_string()];

        assert!(!config.should_use_fastcopy(&["C:\\Windows\\System32\\x".to_string()]));
        assert!(config.should_use_fastcopy(&["D:\\test.txt".to_string()]));
    }

    #[test]
    fn native_path_rules_cover_the_destination_as_well_as_every_source() {
        let mut config = Config::default();
        config.path_rules.blacklist = vec![r"C:\Windows".to_string()];

        assert!(!config.should_use_fastcopy_for_transfer(
            &[r"D:\source\file.bin".to_string()],
            r"C:\Windows\Temp",
        ));
        assert!(config.should_use_fastcopy_for_transfer(
            &[r"D:\source\file.bin".to_string()],
            r"C:\Windows-old\Temp",
        ));
    }

    #[test]
    fn whitelist_requires_both_sources_and_destination_to_stay_inside_allowed_roots() {
        let mut config = Config::default();
        config.path_rules.whitelist = vec![r"D:\managed".to_string()];

        assert!(config.should_use_fastcopy_for_transfer(
            &[r"D:\managed\source\file.bin".to_string()],
            r"D:\managed\destination",
        ));
        assert!(!config.should_use_fastcopy_for_transfer(
            &[r"D:\managed\source\file.bin".to_string()],
            r"C:\outside",
        ));
    }

    #[test]
    fn path_rules_are_case_insensitive_and_respect_component_boundaries() {
        assert!(windows_path_matches_rule(
            r"C:\Users\Example\Downloads\file.bin",
            r"c:/users/example/downloads/"
        ));
        assert!(!windows_path_matches_rule(
            r"C:\Users\Example\Downloads-archive\file.bin",
            r"C:\Users\Example\Downloads"
        ));
    }

    #[test]
    fn path_rules_recognize_extended_drive_paths_and_unc_shares() {
        let mut config = Config::default();
        config.path_rules.whitelist = vec![r"G:\managed".into(), r"\\server\share".into()];
        assert!(config.should_use_fastcopy_for_transfer(
            &[r"\\?\g:\MANAGED\source\file.bin".into()],
            r"\\?\UNC\server\share\destination",
        ));
        assert!(!config.should_use_fastcopy_for_transfer(
            &[r"\\?\G:\managed-old\file.bin".into()],
            r"\\server\share\destination",
        ));
        assert!(!config.should_use_fastcopy_for_transfer(
            &[r"G:\managed\file.bin".into()],
            r"\\?\UNC\server\share-old\destination",
        ));
        config.path_rules.blacklist = vec![r"\\?\G:\managed\private".into()];
        assert!(!config.should_use_fastcopy_for_transfer(
            &[r"G:\managed\private\file.bin".into()],
            r"\\server\share\destination",
        ));
    }

    #[test]
    fn test_should_use_fastcopy_whitelist() {
        let mut config = Config::default();
        config.path_rules.whitelist = vec!["D:\\data\\".to_string()];

        assert!(config.should_use_fastcopy(&["D:\\data\\x".to_string()]));
        assert!(!config.should_use_fastcopy(&["C:\\test.txt".to_string()]));
    }

    #[test]
    fn test_should_use_fastcopy_native_mode() {
        let config = Config {
            engine_mode: EngineMode::WindowsNative,
            ..Config::default()
        };
        assert!(!config.should_use_fastcopy(&["D:\\test.txt".to_string()]));
    }

    #[test]
    fn operation_switches_are_independent() {
        let mut config = Config {
            intercept_copy_enabled: false,
            ..Config::default()
        };
        assert!(!config.operation_enabled(FastCopyCmd::Copy));
        assert!(config.operation_enabled(FastCopyCmd::Move));

        config.app_enabled = false;
        assert!(!config.operation_enabled(FastCopyCmd::Move));
    }

    #[test]
    fn older_config_files_enable_new_safety_mechanisms_by_default() {
        let mut value = serde_json::to_value(Config::default()).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("destination_preflight_enabled");
        object.remove("shell_refresh_enabled");
        object.remove("exact_progress_enabled");
        object.remove("liquid_glass_experimental");
        let migrated: Config = serde_json::from_value(value).unwrap();
        assert!(migrated.destination_preflight_enabled);
        assert!(migrated.shell_refresh_enabled);
        assert!(!migrated.exact_progress_enabled);
        assert!(migrated.liquid_glass_experimental);
    }

    #[test]
    fn progress_window_completion_waits_for_user_confirmation_by_default() {
        let config = Config::default();
        assert_eq!(
            config.progress_completion_policy,
            ProgressCompletionPolicy::KeepVisible
        );
        assert_eq!(config.progress_completion_delay_seconds, 5);
    }

    #[test]
    fn older_config_files_receive_safe_progress_completion_defaults() {
        let mut value = serde_json::to_value(Config::default()).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("progress_completion_policy");
        object.remove("progress_completion_delay_seconds");

        let migrated: Config = serde_json::from_value(value).unwrap();
        assert_eq!(
            migrated.progress_completion_policy,
            ProgressCompletionPolicy::KeepVisible
        );
        assert_eq!(migrated.progress_completion_delay_seconds, 5);
    }

    #[test]
    fn public_beta_progress_and_undo_controls_have_safe_defaults() {
        let config = Config::default();
        assert!(config.show_speed_graph);
        assert!(config.show_eta);
        assert!(!config.show_speed_delta);
        assert!(config.show_file_rate);
        assert!(config.show_current_item);
        assert!(!config.remember_progress_details);
        assert!(config.cancel_confirmation);
        assert!(!config.safe_undo_enabled);
        assert_eq!(config.undo_retention_days, 30);
        assert_eq!(config.undo_history_limit, 1_000);
        assert_eq!(config.progress_graph_window_seconds, 60);
        assert_eq!(config.conflict_policy, ConflictPolicy::Auto);
    }

    #[test]
    fn legacy_ask_windows_policy_migrates_to_the_app_dialog_without_round_tripping_legacy_state() {
        let migrated: ConflictPolicy = serde_json::from_str("\"ask_windows\"").unwrap();

        assert_eq!(migrated, ConflictPolicy::AskApp);
        assert_eq!(serde_json::to_string(&migrated).unwrap(), "\"ask_app\"");
    }

    #[test]
    fn old_eta_delta_setting_migrates_to_the_correct_speed_delta_name() {
        let mut value = serde_json::to_value(Config::default()).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("show_speed_delta");
        object.insert("show_eta_delta".to_string(), serde_json::Value::Bool(true));

        let migrated: Config = serde_json::from_value(value).unwrap();
        assert!(migrated.show_speed_delta);
    }

    #[test]
    fn five_performance_profiles_apply_complete_and_distinct_tradeoffs() {
        let mut config = Config::default();
        config.apply_performance_profile(PerformanceProfile::MaximumSpeed);
        assert_eq!(config.performance_profile, PerformanceProfile::MaximumSpeed);
        assert!(!config.fastcopy_options.verify);
        assert!(!config.fastcopy_options.low_io);
        assert!(!config.exact_progress_enabled);
        assert!(!config.safe_undo_enabled);
        assert_eq!(config.max_parallel_transfers(), 3);

        config.apply_performance_profile(PerformanceProfile::SpeedPriority);
        assert!(!config.safe_undo_enabled);
        assert!(!config.fastcopy_options.verify);
        assert_eq!(config.max_parallel_transfers(), 2);

        config.apply_performance_profile(PerformanceProfile::Balanced);
        assert!(config.shell_refresh_enabled);
        assert!(config.show_speed_graph);
        assert_eq!(config.max_parallel_transfers(), 2);

        config.apply_performance_profile(PerformanceProfile::Responsiveness);
        assert!(config.fastcopy_options.low_io);
        assert_eq!(config.fastcopy_options.speed_mode, SpeedMode::AutoSlow);
        assert_eq!(config.max_parallel_transfers(), 1);

        config.apply_performance_profile(PerformanceProfile::Integrity);
        assert!(config.fastcopy_options.verify);
        assert!(config.fastcopy_options.acl);
        assert!(config.exact_progress_enabled);
        assert_eq!(config.max_parallel_transfers(), 1);
    }

    #[test]
    fn no_two_performance_profiles_are_only_different_by_their_label() {
        let profiles = [
            PerformanceProfile::MaximumSpeed,
            PerformanceProfile::SpeedPriority,
            PerformanceProfile::Balanced,
            PerformanceProfile::Responsiveness,
            PerformanceProfile::Integrity,
        ];
        let snapshots = profiles.map(|profile| {
            let mut config = Config::default();
            config.apply_performance_profile(profile);
            let mut value = serde_json::to_value(config).unwrap();
            value.as_object_mut().unwrap().remove("performance_profile");
            value
        });

        for left in 0..snapshots.len() {
            for right in (left + 1)..snapshots.len() {
                assert_ne!(
                    snapshots[left], snapshots[right],
                    "profiles {:?} and {:?} apply the same settings",
                    profiles[left], profiles[right],
                );
            }
        }
    }

    #[test]
    fn atomic_save_replaces_the_config_and_keeps_the_previous_valid_copy() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-config-atomic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("config.json");
        let first = Config::default();
        first.save_to(&path).unwrap();
        let mut second = first.clone();
        second.explorer_shell_hook_enabled = false;
        second.save_to(&path).unwrap();
        let mut third = second.clone();
        third.shell_refresh_enabled = false;
        third.save_to(&path).unwrap();
        third.save_to(&path).unwrap();

        let current: Config =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let previous: Config = serde_json::from_str(
            &std::fs::read_to_string(path.with_extension("previous.json")).unwrap(),
        )
        .unwrap();
        assert!(!current.explorer_shell_hook_enabled);
        assert!(!current.shell_refresh_enabled);
        assert!(!previous.explorer_shell_hook_enabled);
        assert!(previous.shell_refresh_enabled);
        assert!(std::fs::read_dir(&root).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("tmp-")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explicit_recovery_preserves_the_corrupt_primary_and_the_readable_backup() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-config-backup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("config.json");
        let prior = Config {
            autostart: false,
            explorer_shell_hook_enabled: false,
            ..Config::default()
        };
        prior.save_to(&path).unwrap();
        let mut newer = prior.clone();
        newer.show_speed_graph = false;
        newer.save_to(&path).unwrap();
        let backup = path.with_extension("previous.json");
        let last_readable = std::fs::read(&backup).unwrap();
        let original = b"{truncated";
        std::fs::write(&path, original).unwrap();

        assert!(newer.save_to(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let repaired = Config::restore_previous_after_load_failure_from(&path).unwrap();
        let kept = std::fs::read(&backup).unwrap();
        let current = Config::load_from(&path).unwrap();
        let archive = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .contains("before-restore-")
            })
            .expect("restore should archive the displaced original");
        assert_eq!(std::fs::read(archive).unwrap(), original);
        std::fs::remove_dir_all(root).unwrap();

        assert!(
            kept == last_readable,
            "the last readable backup was overwritten"
        );
        assert!(!current.explorer_shell_hook_enabled);
        assert!(!repaired.autostart);
        assert!(current.show_speed_graph);
    }

    #[test]
    fn a_missing_primary_does_not_reenable_settings_from_defaults() {
        let path = unique_config_path(&std::env::temp_dir().join("fluentcopy-config"), "missing")
            .join("config.json");
        let _guard = lock_config(&path).unwrap();
        let previous = Config {
            app_enabled: false,
            ..Config::default()
        };
        let backup = previous_config_path(&path);
        let original = serde_json::to_vec(&previous).unwrap();
        std::fs::write(&backup, &original).unwrap();
        drop(_guard);

        assert!(Config::load_from(&path).is_err());
        assert!(Config::default().save_to(&path).is_err());
        assert!(!path.exists());
        assert!(
            !Config::restore_previous_after_load_failure_from(&path)
                .unwrap()
                .app_enabled
        );
        assert_eq!(std::fs::read(backup).unwrap(), original);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn recovery_preserves_a_primary_that_is_readable_again() {
        let root = unique_config_path(&std::env::temp_dir().join("fluentcopy-config"), "fixed");
        let path = root.join("config.json");
        let mut config = Config::load_from(&path).unwrap();
        config.app_enabled = false;
        config.save_to(&path).unwrap();
        let backup = previous_config_path(&path);
        let original = std::fs::read(&path).unwrap();
        let previous = std::fs::read(&backup).unwrap();

        let result = Config::restore_previous_after_load_failure_from(&path).unwrap_err();
        assert!(result.to_string().contains("请重启 FluentCopy"));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read(&backup).unwrap(), previous);

        let opened = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let error = Config::restore_previous_after_load_failure_from(&path).unwrap_err();
        assert!(error.to_string().contains("读取配置"));
        drop(opened);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read(&backup).unwrap(), previous);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_clones_and_overlapping_writers_cannot_replace_current_settings() {
        let path = unique_config_path(&std::env::temp_dir().join("fluentcopy-config"), "stale")
            .join("config.json");
        let mut current = Config::load_from(&path).unwrap();
        let mut old = current.clone();
        let writer = lock_config(&path).unwrap();
        assert!(old.save_to(&path).is_err());
        drop(writer);

        current.app_enabled = false;
        current.save_to(&path).unwrap();
        old.show_speed_graph = false;
        assert!(old.save_to(&path).is_err());
        let latest = Config::load_from(&path).unwrap();
        assert!(!latest.app_enabled);
        assert!(latest.show_speed_graph);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_normal_save_keeps_future_fields_and_canonicalizes_the_existing_alias() {
        let path = unique_config_path(&std::env::temp_dir().join("fluentcopy-config"), "future")
            .join("config.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut initial = serde_json::to_value(Config::default()).unwrap();
        let fields = initial.as_object_mut().unwrap();
        fields.remove("show_speed_delta");
        fields.insert("show_eta_delta".into(), Value::Bool(true));
        initial["future_switch"] = Value::Bool(false);
        initial["fastcopy_options"]["future_limit"] = Value::from(15);
        std::fs::write(&path, serde_json::to_vec(&initial).unwrap()).unwrap();

        let mut config = Config::load_from(&path).unwrap();
        config.explorer_shell_hook_enabled = false;
        config.save_to(&path).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["future_switch"], Value::Bool(false));
        assert_eq!(saved["fastcopy_options"]["future_limit"], Value::from(15));
        assert!(saved.get("show_eta_delta").is_none());
        assert!(Config::load_from(&path).unwrap().show_speed_delta);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn unversioned_settings_migrate_only_on_explicit_save() {
        let root = unique_config_path(&std::env::temp_dir().join("fluentcopy-config"), "schema");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("config.json");
        let backup = previous_config_path(&path);
        let mut old = serde_json::to_value(Config::default()).unwrap();
        let fields = old.as_object_mut().unwrap();
        fields.remove("safe_undo_policy_version");
        fields.remove("show_speed_delta");
        old["show_eta_delta"] = Value::Bool(true);
        old["safe_undo_enabled"] = Value::Bool(true);
        old["app_enabled"] = Value::Bool(false);
        old["path_rules"]["extension"] = serde_json::json!({"modes": ["x", "y"]});
        let original = serde_json::to_vec(&old).unwrap();
        std::fs::write(&path, &original).unwrap();

        let config = Config::load_from(&path).unwrap();
        assert!(config.safe_undo_enabled && config.show_speed_delta);
        assert!(!config.app_enabled);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(!backup.exists());
        let stale = config.clone();
        config.save_to(&path).unwrap();
        assert!(stale.save_to(&path).is_err());
        config.save_to(&path).unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), original);
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["schema_version"], CONFIG_SCHEMA_VERSION);
        assert_eq!(saved["safe_undo_policy_version"], SAFE_UNDO_POLICY_VERSION);
        assert_eq!(saved["path_rules"], old["path_rules"]);
        assert_eq!(saved["safe_undo_enabled"], true);
        assert_eq!(saved["show_speed_delta"], true);
        assert!(saved.get("show_eta_delta").is_none());
        assert_eq!(saved["app_enabled"], false);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn incompatible_primary_cannot_authorize_recovery_or_save() {
        let root = unique_config_path(&std::env::temp_dir().join("fluentcopy-config"), "newer");
        let path = root.join("config.json");
        let backup = previous_config_path(&path);
        let current = Config::load_from(&path).unwrap();
        let original = std::fs::read(&path).unwrap();
        let mut document: Value = serde_json::from_slice(&original).unwrap();
        assert_eq!(document["schema_version"], CONFIG_SCHEMA_VERSION);
        std::fs::write(&backup, &original).unwrap();
        document["schema_version"] = Value::from(CONFIG_SCHEMA_VERSION + 1);
        for bytes in [
            serde_json::to_vec(&document).unwrap(),
            b"\xef\xbb\xbf{\"schema_version\":2}".to_vec(),
            br#"{"schema_version":2,"engine_mode":"future_only"}"#.to_vec(),
            br#"{"schema_version":2,"schema_version":1}"#.to_vec(),
            br#"{"schema_version":null}"#.to_vec(),
            br#"{"schema_version":"1"}"#.to_vec(),
            br#"{"schema_version":-1}"#.to_vec(),
            br#"{"safe_undo_policy_version":2}"#.to_vec(),
        ] {
            std::fs::write(&path, &bytes).unwrap();
            assert!(Config::load_from(&path).is_err());
            assert!(current.save_to(&path).is_err());
            assert!(Config::restore_previous_after_load_failure_from(&path).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert_eq!(std::fs::read(&backup).unwrap(), original);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn newer_backup_is_neither_rotated_nor_restored() {
        let root = unique_config_path(&std::env::temp_dir().join("fluentcopy-config"), "backup");
        let path = root.join("config.json");
        let backup = previous_config_path(&path);
        let mut config = Config::load_from(&path).unwrap();
        let original = std::fs::read(&path).unwrap();
        let mut document: Value = serde_json::from_slice(&original).unwrap();
        document["schema_version"] = Value::from(CONFIG_SCHEMA_VERSION + 1);
        let future = serde_json::to_vec(&document).unwrap();
        std::fs::write(&backup, &future).unwrap();
        config.app_enabled = false;
        assert!(config.save_to(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        std::fs::write(&path, b"{truncated").unwrap();
        assert!(Config::restore_previous_after_load_failure_from(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{truncated");
        std::fs::remove_file(&path).unwrap();
        assert!(Config::restore_previous_after_load_failure_from(&path).is_err());
        assert!(!path.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), future);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explicit_restore_of_schema_zero_keeps_original_bytes_and_revision() {
        let root = unique_config_path(&std::env::temp_dir().join("fluentcopy-config"), "legacy");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("config.json");
        let backup = previous_config_path(&path);
        let mut legacy = serde_json::to_value(Config::default()).unwrap();
        legacy["schema_version"] = Value::from(0);
        legacy["safe_undo_policy_version"] = Value::from(0);
        legacy["safe_undo_enabled"] = Value::Bool(true);
        legacy["extension"] = serde_json::json!([1, 2, 3]);
        let mut bytes = b"\xef\xbb\xbf".to_vec();
        bytes.extend(serde_json::to_vec(&legacy).unwrap());
        std::fs::write(&backup, &bytes).unwrap();
        let restored = Config::restore_previous_after_load_failure_from(&path).unwrap();
        assert!(restored.safe_undo_enabled);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(std::fs::read(&backup).unwrap(), bytes);
        restored.save_to(&path).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["schema_version"], CONFIG_SCHEMA_VERSION);
        assert_eq!(saved["extension"], legacy["extension"]);
        assert_eq!(std::fs::read(&backup).unwrap(), bytes);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn corrupted_config_is_reported_instead_of_reenabling_shell_defaults() {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-config-corrupt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("config.json");
        std::fs::write(&path, b"{not-valid-json").unwrap();

        let error = Config::load_from(&path).unwrap_err().to_string();
        assert!(error.contains("parse config failed"));
        assert_eq!(std::fs::read(&path).unwrap(), b"{not-valid-json");
        std::fs::remove_dir_all(root).unwrap();
    }
}
