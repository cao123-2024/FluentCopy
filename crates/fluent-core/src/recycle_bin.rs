//! Safe Windows Recycle Bin access through the Shell namespace.
//!
//! Callers never provide filesystem paths to destructive operations. A fresh
//! enumeration replaces the internal cache and returns opaque random tokens;
//! restore and permanent-delete resolve only those tokens. No Explorer process,
//! hook, remote thread, or injected DLL is involved.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use windows::core::{implement, Interface, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{FILETIME, HANDLE};
use windows::Win32::System::Com::{
    CoCreateGuid, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::SystemServices::SFGAO_FOLDER;
use windows::Win32::UI::Shell::PropertiesSystem::{PSGetPropertyKeyFromName, PROPERTYKEY};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_RecycleBinFolder, FileOperation, IEnumShellItems, IFileOperation,
    IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem, IShellItem2,
    SHCreateItemFromParsingName, SHEmptyRecycleBinW, SHGetKnownFolderItem, FILEOPERATION_FLAGS,
    FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_RENAMEONCOLLISION, FOF_SILENT, KF_FLAG_DEFAULT,
    SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND, SIGDN_DESKTOPABSOLUTEPARSING,
    SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY,
};

use crate::{Error, Result};

const MAX_SELECTION: usize = 4_096;
const WINDOWS_TO_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;
const SHELL_VISIBILITY_RETRIES: usize = 3;
const SHELL_VISIBILITY_RETRY_DELAY: Duration = Duration::from_millis(25);

fn restore_shell_operation_flags() -> u32 {
    // The PreMoveItem guard rejects occupied destinations. Retain a no-clobber
    // fallback for a collision that appears after the callback.
    FOF_NOCONFIRMATION.0 | FOF_NOERRORUI.0 | FOF_SILENT.0 | FOF_RENAMEONCOLLISION.0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecycleBinItem {
    /// Opaque, process-local selection token. It is replaced by the next list call.
    pub token: String,
    pub name: String,
    /// Original absolute path reported by the Windows property system.
    pub original_path: Option<String>,
    /// UTC Unix timestamp in milliseconds, when Windows exposes it.
    pub deleted_at_unix_ms: Option<u64>,
    /// Logical size reported by Shell. Directories may have no value.
    pub size_bytes: Option<u64>,
    /// `None` means Shell did not expose a reliable folder attribute.
    pub is_directory: Option<bool>,
    /// False when the original location property is unavailable.
    pub restore_available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecycleBinFailure {
    pub token: String,
    pub message: String,
    pub recoverable: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecycleBinMutation {
    pub succeeded_tokens: Vec<String>,
    pub failures: Vec<RecycleBinFailure>,
}

#[derive(Debug, Clone)]
struct CachedRecycleItem {
    parsing_name: String,
    original_path: Option<PathBuf>,
}

#[derive(Debug)]
struct ItemMutationError {
    source: Error,
    recoverable: bool,
}

impl ItemMutationError {
    fn stale(source: Error) -> Self {
        Self {
            source,
            recoverable: false,
        }
    }

    fn retryable(source: Error) -> Self {
        Self {
            source,
            recoverable: true,
        }
    }

    fn finalized(source: Error) -> Self {
        Self {
            source,
            recoverable: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecycleFileIdentity {
    volume_serial_number: u64,
    file_id: [u8; 16],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecycleShellItemKind {
    Move,
    Delete,
}

#[derive(Debug, Clone)]
struct RecycleShellItemResult {
    kind: RecycleShellItemKind,
    hresult: HRESULT,
    actual_path: Option<PathBuf>,
    actual_identity: Option<RecycleFileIdentity>,
    newly_created_present: bool,
}

#[derive(Debug, Clone)]
struct RecycleShellBatchResult {
    items: Vec<RecycleShellItemResult>,
    perform_hresult: HRESULT,
    finish_hresult: Option<HRESULT>,
    aborted: bool,
}

impl RecycleShellBatchResult {
    #[cfg(test)]
    fn for_test(items: Vec<RecycleShellItemResult>) -> Self {
        Self {
            items,
            perform_hresult: HRESULT(0),
            finish_hresult: Some(HRESULT(0)),
            aborted: false,
        }
    }
}

fn normalized_path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn validate_single_shell_callback(
    batch: &RecycleShellBatchResult,
    expected_kind: RecycleShellItemKind,
) -> std::result::Result<&RecycleShellItemResult, String> {
    if batch.perform_hresult.is_err() {
        return Err(format!(
            "Shell operation failed with 0x{:08X}",
            batch.perform_hresult.0 as u32
        ));
    }
    if batch.finish_hresult.is_none_or(HRESULT::is_err) {
        return Err("Shell did not report a successful FinishOperations result".to_string());
    }
    if batch.aborted {
        return Err("Windows cancelled the Shell operation".to_string());
    }
    if batch.items.len() != 1 {
        return Err(format!(
            "expected one Shell completion callback, received {}",
            batch.items.len()
        ));
    }
    let item = &batch.items[0];
    if item.kind != expected_kind {
        return Err(format!(
            "unexpected Shell callback kind: expected {expected_kind:?}, got {:?}",
            item.kind
        ));
    }
    if item.hresult.is_err() {
        return Err(format!(
            "Shell item operation failed with 0x{:08X}",
            item.hresult.0 as u32
        ));
    }
    Ok(item)
}

fn validate_restore_shell_result(
    expected_path: &Path,
    batch: &RecycleShellBatchResult,
    target_identity: Option<RecycleFileIdentity>,
    source_still_in_recycle_bin: bool,
) -> std::result::Result<(), ItemMutationError> {
    let item =
        validate_single_shell_callback(batch, RecycleShellItemKind::Move).map_err(|detail| {
            let error = Error::Other(format!("Windows 未能完整核验回收站恢复：{detail}"));
            if source_still_in_recycle_bin {
                ItemMutationError::retryable(error)
            } else {
                ItemMutationError::finalized(error)
            }
        })?;
    let actual_path = item.actual_path.as_deref().ok_or_else(|| {
        ItemMutationError::finalized(Error::Other(
            "Windows 没有返回实际恢复路径；项目状态需要人工检查".to_string(),
        ))
    })?;
    if normalized_path_key(actual_path) != normalized_path_key(expected_path) {
        return Err(ItemMutationError::finalized(Error::Other(format!(
            "执行恢复的瞬间原位置出现同名项目；Windows 未覆盖它，而是把恢复文件安全保留在 {}。请处理名称冲突后刷新回收站",
            actual_path.display()
        ))));
    }
    if item.actual_identity.is_none()
        || target_identity.is_none()
        || item.actual_identity != target_identity
    {
        return Err(ItemMutationError::finalized(Error::Other(format!(
            "恢复路径 {} 的文件身份无法与 Shell 创建结果对应；未误报恢复成功",
            expected_path.display()
        ))));
    }
    if source_still_in_recycle_bin {
        return Err(ItemMutationError::retryable(Error::Other(
            "Windows 回收站中仍能找到原项目，请刷新后重试".to_string(),
        )));
    }
    Ok(())
}

fn validate_permanent_delete_result(
    batch: &RecycleShellBatchResult,
    source_still_in_recycle_bin: bool,
) -> std::result::Result<(), ItemMutationError> {
    let item =
        validate_single_shell_callback(batch, RecycleShellItemKind::Delete).map_err(|detail| {
            let error = Error::Other(format!("Windows 未能完整核验永久删除：{detail}"));
            if source_still_in_recycle_bin {
                ItemMutationError::retryable(error)
            } else {
                ItemMutationError::finalized(error)
            }
        })?;
    if item.newly_created_present {
        // Microsoft documents a non-null psiNewlyCreated as "the deleted item,
        // now in the Recycle Bin". It is not a permanent deletion even when the
        // old namespace identity disappeared and hrDelete reported success.
        return Err(ItemMutationError::finalized(Error::Other(
            "Windows 没有永久删除该项目；该项目仍在 Windows 回收站中，请刷新列表后重试".to_string(),
        )));
    }
    if source_still_in_recycle_bin {
        return Err(ItemMutationError::retryable(Error::Other(
            "Windows 尚未确认项目已永久删除，请刷新后重试".to_string(),
        )));
    }
    Ok(())
}

/// The Shell namespace can publish a mutation a few milliseconds after
/// `PerformOperations` returns.  Wait only for that bounded propagation
/// window; never turn an unknown state into a success.
fn retry_shell_visibility<F>(expected_present: bool, mut probe: F) -> Result<bool>
where
    F: FnMut() -> Result<bool>,
{
    let mut present = probe()?;
    for attempt in 0..=SHELL_VISIBILITY_RETRIES {
        if present == expected_present || attempt == SHELL_VISIBILITY_RETRIES {
            return Ok(present);
        }
        std::thread::sleep(SHELL_VISIBILITY_RETRY_DELAY);
        present = probe()?;
    }
    Ok(present)
}

#[derive(Default)]
pub struct RecycleBinManager {
    operation_gate: Mutex<()>,
    cache: Mutex<HashMap<String, CachedRecycleItem>>,
}

#[derive(Default)]
struct ResolvedRecycleSelection {
    selected: Vec<(String, CachedRecycleItem)>,
    failures: Vec<RecycleBinFailure>,
}

impl RecycleBinManager {
    /// Enumerates the current user's aggregate Windows Recycle Bin namespace.
    /// A successful call invalidates every previously issued selection token.
    pub fn list_items(&self) -> Result<Vec<RecycleBinItem>> {
        let _operation = self.lock_operation()?;
        let enumerated = run_on_shell_thread(enumerate_shell_items)?;
        let mut cache = self
            .cache
            .lock()
            .map_err(|error| Error::Other(format!("回收站缓存锁异常：{error}")))?;
        cache.clear();

        let mut response = Vec::with_capacity(enumerated.len());
        for item in enumerated {
            let token = create_token()?;
            cache.insert(
                token.clone(),
                CachedRecycleItem {
                    parsing_name: item.parsing_name,
                    original_path: item.original_path.clone().map(PathBuf::from),
                },
            );
            response.push(RecycleBinItem {
                token,
                name: item.name,
                original_path: item.original_path,
                deleted_at_unix_ms: item.deleted_at_unix_ms,
                size_bytes: item.size_bytes,
                is_directory: item.is_directory,
                restore_available: item.restore_available,
            });
        }
        Ok(response)
    }

    /// Restores selected Shell items to their original locations.
    /// Existing same-name targets are reported as recoverable conflicts instead
    /// of being overwritten or silently renamed.
    pub fn restore(&self, tokens: &[String]) -> Result<RecycleBinMutation> {
        let _operation = self.lock_operation()?;
        let resolved = self.resolve_selection_partition(tokens)?;
        require_resolved_selection(&resolved)?;
        let mut result = run_on_shell_thread(move || restore_shell_items(resolved.selected))?;
        result.failures.extend(resolved.failures);
        self.forget_finalized(&result)?;
        Ok(result)
    }

    /// Permanently deletes selected items. `confirmed` is a mandatory backend
    /// guard in addition to any UI confirmation.
    pub fn permanently_delete(
        &self,
        tokens: &[String],
        confirmed: bool,
    ) -> Result<RecycleBinMutation> {
        require_confirmation(confirmed, "永久删除")?;
        let _operation = self.lock_operation()?;
        let resolved = self.resolve_selection_partition(tokens)?;
        require_resolved_selection(&resolved)?;
        // Never translate a cached "all selected" snapshot into SHEmptyRecycleBin:
        // another process may add a new item after enumeration. Itemized deletion
        // keeps ownership exact and requires one successful PostDelete callback per token.
        let mut result =
            run_on_shell_thread(move || permanently_delete_shell_items(resolved.selected))?;
        result.failures.extend(resolved.failures);
        self.forget_finalized(&result)?;
        Ok(result)
    }

    /// Empties the current user's Windows Recycle Bin across all drives.
    pub fn empty(&self, confirmed: bool) -> Result<()> {
        require_confirmation(confirmed, "清空回收站")?;
        let _operation = self.lock_operation()?;
        run_on_shell_thread(|| {
            empty_shell_recycle_bin()?;
            let remaining =
                retry_shell_visibility(false, || Ok(!enumerate_shell_items()?.is_empty()))?;
            if remaining {
                return Err(Error::Other(
                    "Windows 回收站尚未确认为空，未将本次操作误报为成功".to_string(),
                ));
            }
            Ok(())
        })?;
        self.cache
            .lock()
            .map_err(|error| Error::Other(format!("回收站缓存锁异常：{error}")))?
            .clear();
        Ok(())
    }

    fn lock_operation(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        self.operation_gate
            .lock()
            .map_err(|error| Error::Other(format!("回收站操作锁异常：{error}")))
    }

    fn resolve_selection_partition(&self, tokens: &[String]) -> Result<ResolvedRecycleSelection> {
        validate_token_list(tokens)?;
        let cache = self
            .cache
            .lock()
            .map_err(|error| Error::Other(format!("回收站缓存锁异常：{error}")))?;
        let mut resolved = ResolvedRecycleSelection::default();
        for token in tokens {
            if let Some(item) = cache.get(token).cloned() {
                resolved.selected.push((token.clone(), item));
            } else {
                resolved.failures.push(RecycleBinFailure {
                    token: token.clone(),
                    message: format!("回收站项目 token 无效或已过期，请刷新列表后重试：{token}"),
                    recoverable: false,
                });
            }
        }
        Ok(resolved)
    }

    fn forget_finalized(&self, result: &RecycleBinMutation) -> Result<()> {
        let mut cache = self
            .cache
            .lock()
            .map_err(|error| Error::Other(format!("回收站缓存锁异常：{error}")))?;
        for token in &result.succeeded_tokens {
            cache.remove(token);
        }
        for failure in result
            .failures
            .iter()
            .filter(|failure| !failure.recoverable)
        {
            cache.remove(&failure.token);
        }
        Ok(())
    }
}

fn require_resolved_selection(resolved: &ResolvedRecycleSelection) -> Result<()> {
    if !resolved.selected.is_empty() {
        return Ok(());
    }
    let detail = resolved
        .failures
        .iter()
        .map(|failure| failure.message.as_str())
        .collect::<Vec<_>>()
        .join("；");
    Err(Error::Other(if detail.is_empty() {
        "没有可安全操作的回收站项目，请刷新列表后重试".to_string()
    } else {
        detail
    }))
}

fn require_confirmation(confirmed: bool, action: &str) -> Result<()> {
    if confirmed {
        Ok(())
    } else {
        Err(Error::Other(format!("{action}需要用户明确确认")))
    }
}

fn validate_token_list(tokens: &[String]) -> Result<()> {
    if tokens.is_empty() {
        return Err(Error::Other("请至少选择一个回收站项目".to_string()));
    }
    if tokens.len() > MAX_SELECTION {
        return Err(Error::Other(format!(
            "一次最多处理 {MAX_SELECTION} 个回收站项目"
        )));
    }
    let mut unique = HashSet::with_capacity(tokens.len());
    if tokens
        .iter()
        .any(|token| token.is_empty() || !unique.insert(token.as_str()))
    {
        return Err(Error::Other("回收站项目 token 不能为空或重复".to_string()));
    }
    Ok(())
}

fn create_token() -> Result<String> {
    let guid = unsafe { CoCreateGuid() }
        .map_err(|error| Error::Windows(format!("生成回收站选择 token：{error}")))?;
    Ok(format!("{:032x}", guid.to_u128()))
}

fn run_on_shell_thread<T, F>(operation: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    std::thread::Builder::new()
        .name("fluentcopy-recycle-bin".to_string())
        .spawn(move || {
            let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            initialized
                .ok()
                .map_err(|error| Error::Windows(format!("初始化回收站 Shell 线程：{error}")))?;
            let result = operation();
            if initialized.is_ok() {
                unsafe { CoUninitialize() };
            }
            result
        })
        .map_err(Error::Io)?
        .join()
        .map_err(|_| Error::Other("回收站 Shell 线程异常退出".to_string()))?
}

#[derive(Debug)]
struct EnumeratedShellItem {
    parsing_name: String,
    name: String,
    original_path: Option<String>,
    deleted_at_unix_ms: Option<u64>,
    size_bytes: Option<u64>,
    is_directory: Option<bool>,
    restore_available: bool,
}

fn enumerate_shell_items() -> Result<Vec<EnumeratedShellItem>> {
    let deleted_from_key = property_key("System.Recycle.DeletedFrom").ok();
    let deleted_at_key = property_key("System.Recycle.DateDeleted").ok();
    let file_name_key = property_key("System.FileName").ok();
    let size_key = property_key("System.Size").ok();
    let recycle_bin: IShellItem = unsafe {
        SHGetKnownFolderItem(
            &FOLDERID_RecycleBinFolder,
            KF_FLAG_DEFAULT,
            HANDLE::default(),
        )
    }
    .map_err(|error| Error::Windows(format!("打开 Windows 回收站：{error}")))?;
    let enumerator: IEnumShellItems =
        unsafe { recycle_bin.BindToHandler(None, &BHID_EnumItems) }
            .map_err(|error| Error::Windows(format!("枚举 Windows 回收站：{error}")))?;

    let mut result = Vec::new();
    loop {
        let mut slot = [None];
        let mut fetched = 0;
        unsafe { enumerator.Next(&mut slot, Some(&mut fetched)) }
            .map_err(|error| Error::Windows(format!("读取 Windows 回收站项目：{error}")))?;
        if fetched == 0 {
            break;
        }
        let Some(item) = slot[0].take() else {
            continue;
        };
        if let Some(value) = describe_shell_item(
            &item,
            deleted_from_key.as_ref(),
            deleted_at_key.as_ref(),
            file_name_key.as_ref(),
            size_key.as_ref(),
        ) {
            result.push(value);
        }
    }
    Ok(result)
}

fn describe_shell_item(
    item: &IShellItem,
    deleted_from_key: Option<&PROPERTYKEY>,
    deleted_at_key: Option<&PROPERTYKEY>,
    file_name_key: Option<&PROPERTYKEY>,
    size_key: Option<&PROPERTYKEY>,
) -> Option<EnumeratedShellItem> {
    let parsing_name = shell_display_name(item, SIGDN_DESKTOPABSOLUTEPARSING)?;
    let item2 = item.cast::<IShellItem2>().ok();
    let name = item2
        .as_ref()
        .and_then(|value| file_name_key.and_then(|key| shell_property_string(value, key)))
        .or_else(|| shell_display_name(item, SIGDN_NORMALDISPLAY))
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "未命名项目".to_string());
    let deleted_from = item2
        .as_ref()
        .and_then(|value| deleted_from_key.and_then(|key| shell_property_string(value, key)));
    let original_path = deleted_from.as_ref().and_then(|directory| {
        if directory.trim().is_empty() {
            None
        } else {
            Some(
                Path::new(directory)
                    .join(&name)
                    .to_string_lossy()
                    .into_owned(),
            )
        }
    });
    let deleted_at_unix_ms = item2
        .as_ref()
        .and_then(|value| deleted_at_key.and_then(|key| unsafe { value.GetFileTime(key) }.ok()))
        .and_then(filetime_to_unix_ms);
    let shell_size_bytes = item2
        .as_ref()
        .and_then(|value| size_key.and_then(|key| unsafe { value.GetUInt64(key) }.ok()));
    let is_directory = unsafe { item.GetAttributes(SFGAO_FOLDER) }
        .ok()
        .map(|attributes| attributes.0 & SFGAO_FOLDER.0 != 0);
    // Some Recycle Bin providers return a successful zero System.Size for a
    // nonempty file. Read the item resolved by Shell, never its original path
    // (which may now contain a different file). No recursive folder scan.
    let size_bytes = shell_item_filesystem_path(item)
        .and_then(|path| std::fs::symlink_metadata(path).ok())
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len())
        .or(shell_size_bytes);

    Some(EnumeratedShellItem {
        parsing_name,
        name,
        restore_available: original_path.is_some(),
        original_path,
        deleted_at_unix_ms,
        size_bytes,
        is_directory,
    })
}

fn property_key(name: &str) -> Result<PROPERTYKEY> {
    let wide = wide_string(name);
    let mut key = PROPERTYKEY::default();
    unsafe { PSGetPropertyKeyFromName(PCWSTR(wide.as_ptr()), &mut key) }
        .map_err(|error| Error::Windows(format!("读取 Windows 属性 {name}：{error}")))?;
    Ok(key)
}

fn shell_property_string(item: &IShellItem2, key: &PROPERTYKEY) -> Option<String> {
    let value = unsafe { item.GetString(key) }.ok()?;
    take_shell_string(value)
}

fn shell_display_name(item: &IShellItem, kind: windows::Win32::UI::Shell::SIGDN) -> Option<String> {
    let value = unsafe { item.GetDisplayName(kind) }.ok()?;
    take_shell_string(value)
}

fn take_shell_string(value: PWSTR) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let converted = unsafe { value.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(value.0.cast::<c_void>())) };
    converted
}

fn filetime_to_unix_ms(value: FILETIME) -> Option<u64> {
    let ticks = (u64::from(value.dwHighDateTime) << 32) | u64::from(value.dwLowDateTime);
    ticks
        .checked_sub(WINDOWS_TO_UNIX_EPOCH_100NS)
        .map(|duration| duration / 10_000)
}

fn shell_item_filesystem_path(item: &IShellItem) -> Option<PathBuf> {
    let raw = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.ok()?;
    if raw.is_null() {
        return None;
    }
    let value = unsafe { raw.to_string() }.ok().map(PathBuf::from);
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    value
}

fn collect_recycle_file_identity(path: &Path) -> Result<Option<RecycleFileIdentity>> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let handle = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)
        .map_err(|error| {
            Error::Other(format!(
                "打开恢复结果 {} 以核验文件身份：{error}",
                path.display()
            ))
        })?;
    let mut info = FILE_ID_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(handle.as_raw_handle()),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .map_err(|error| {
        Error::Windows(format!(
            "读取恢复结果 {} 的文件身份：{error}",
            path.display()
        ))
    })?;
    Ok(Some(RecycleFileIdentity {
        volume_serial_number: info.VolumeSerialNumber,
        file_id: info.FileId.Identifier,
    }))
}

#[derive(Default)]
struct RecycleShellProgressState {
    items: Vec<RecycleShellItemResult>,
    finish_hresult: Option<HRESULT>,
    nested_failure: Option<HRESULT>,
}

#[implement(IFileOperationProgressSink)]
struct RecycleShellProgressSink {
    state: Arc<Mutex<RecycleShellProgressState>>,
    expected_source: Option<String>,
}

impl RecycleShellProgressSink {
    fn record(
        &self,
        kind: RecycleShellItemKind,
        source: Option<&IShellItem>,
        hresult: HRESULT,
        newly_created: Option<&IShellItem>,
    ) {
        if let (Some(expected), Some(actual)) = (
            &self.expected_source,
            source.and_then(|item| shell_display_name(item, SIGDN_DESKTOPABSOLUTEPARSING)),
        ) {
            if !expected.eq_ignore_ascii_case(&actual) {
                if hresult.is_err() {
                    if let Ok(mut state) = self.state.lock() {
                        state.nested_failure = Some(hresult);
                    }
                }
                return;
            }
        }
        let newly_created_present = newly_created.is_some();
        let actual_path = newly_created.and_then(shell_item_filesystem_path);
        let actual_identity = actual_path
            .as_deref()
            .and_then(|path| collect_recycle_file_identity(path).ok().flatten());
        if let Ok(mut state) = self.state.lock() {
            state.items.push(RecycleShellItemResult {
                kind,
                hresult,
                actual_path,
                actual_identity,
                newly_created_present,
            });
        }
    }
}

impl IFileOperationProgressSink_Impl for RecycleShellProgressSink_Impl {
    fn StartOperations(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn FinishOperations(&self, hrresult: HRESULT) -> windows::core::Result<()> {
        if let Ok(mut state) = self.state.lock() {
            state.finish_hresult = Some(hrresult);
        }
        Ok(())
    }

    fn PreRenameItem(
        &self,
        _dwflags: u32,
        _psiitem: Option<&IShellItem>,
        _psznewname: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn PostRenameItem(
        &self,
        _dwflags: u32,
        _psiitem: Option<&IShellItem>,
        _psznewname: &PCWSTR,
        _hrrename: HRESULT,
        _psinewlycreated: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn PreMoveItem(
        &self,
        dwflags: u32,
        psiitem: Option<&IShellItem>,
        psidestinationfolder: Option<&IShellItem>,
        psznewname: &PCWSTR,
    ) -> windows::core::Result<()> {
        crate::shell_safety::guard_history_destination(
            dwflags,
            psiitem,
            psidestinationfolder,
            psznewname,
        )
    }

    fn PostMoveItem(
        &self,
        _dwflags: u32,
        psiitem: Option<&IShellItem>,
        _psidestinationfolder: Option<&IShellItem>,
        _psznewname: &PCWSTR,
        hrmove: HRESULT,
        psinewlycreated: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        self.record(RecycleShellItemKind::Move, psiitem, hrmove, psinewlycreated);
        Ok(())
    }

    fn PreCopyItem(
        &self,
        _dwflags: u32,
        _psiitem: Option<&IShellItem>,
        _psidestinationfolder: Option<&IShellItem>,
        _psznewname: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn PostCopyItem(
        &self,
        _dwflags: u32,
        _psiitem: Option<&IShellItem>,
        _psidestinationfolder: Option<&IShellItem>,
        _psznewname: &PCWSTR,
        _hrcopy: HRESULT,
        _psinewlycreated: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn PreDeleteItem(
        &self,
        _dwflags: u32,
        _psiitem: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn PostDeleteItem(
        &self,
        _dwflags: u32,
        psiitem: Option<&IShellItem>,
        hrdelete: HRESULT,
        psinewlycreated: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        self.record(
            RecycleShellItemKind::Delete,
            psiitem,
            hrdelete,
            psinewlycreated,
        );
        Ok(())
    }

    fn PreNewItem(
        &self,
        _dwflags: u32,
        _psidestinationfolder: Option<&IShellItem>,
        _psznewname: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn PostNewItem(
        &self,
        _dwflags: u32,
        _psidestinationfolder: Option<&IShellItem>,
        _psznewname: &PCWSTR,
        _psztemplatename: &PCWSTR,
        _dwfileattributes: u32,
        _hrnew: HRESULT,
        _psinewitem: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn UpdateProgress(&self, _iworktotal: u32, _iworksofar: u32) -> windows::core::Result<()> {
        Ok(())
    }

    fn ResetTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn PauseTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn ResumeTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

fn snapshot_recycle_shell_result(
    state: &Arc<Mutex<RecycleShellProgressState>>,
    perform_hresult: HRESULT,
    aborted: bool,
) -> RecycleShellBatchResult {
    let state = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    RecycleShellBatchResult {
        items: state.items.clone(),
        perform_hresult: state.nested_failure.unwrap_or(perform_hresult),
        finish_hresult: state.finish_hresult,
        aborted,
    }
}

fn restore_shell_items(selected: Vec<(String, CachedRecycleItem)>) -> Result<RecycleBinMutation> {
    let mut result = RecycleBinMutation::default();
    for (token, cached) in selected {
        let item_result = shell_item_from_parsing_name(&cached.parsing_name)
            .map_err(ItemMutationError::stale)
            .and_then(|source| restore_one(&cached, &source));
        record_item_result(&mut result, token, item_result);
    }
    Ok(result)
}

fn restore_one(
    cached: &CachedRecycleItem,
    source: &IShellItem,
) -> std::result::Result<(), ItemMutationError> {
    let original_path = cached.original_path.as_deref().ok_or_else(|| {
        ItemMutationError::retryable(Error::Other(
            "Windows 未提供该项目的原始位置，无法安全恢复".to_string(),
        ))
    })?;
    if original_path.exists() {
        return Err(ItemMutationError::retryable(Error::Other(format!(
            "原位置已存在同名项目，未覆盖：{}",
            original_path.display()
        ))));
    }
    let destination = original_path
        .parent()
        .filter(|path| path.is_dir())
        .ok_or_else(|| {
            ItemMutationError::retryable(Error::Other(format!(
                "原文件夹已不存在，未自动创建：{}",
                original_path.display()
            )))
        })?;
    let file_name = original_path.file_name().ok_or_else(|| {
        ItemMutationError::retryable(Error::Other(format!(
            "原始文件名不可用：{}",
            original_path.display()
        )))
    })?;

    let destination_item =
        shell_item_from_path(destination).map_err(ItemMutationError::retryable)?;
    let new_name = wide_os_string(file_name);
    let operation: IFileOperation =
        unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER) }.map_err(
            |error| {
                ItemMutationError::retryable(Error::Windows(format!("创建回收站恢复操作：{error}")))
            },
        )?;
    let progress_state = Arc::new(Mutex::new(RecycleShellProgressState::default()));
    let progress_sink: IFileOperationProgressSink = RecycleShellProgressSink {
        state: Arc::clone(&progress_state),
        expected_source: shell_display_name(source, SIGDN_DESKTOPABSOLUTEPARSING),
    }
    .into();
    let progress_cookie = unsafe { operation.Advise(&progress_sink) }.map_err(|error| {
        ItemMutationError::retryable(Error::Windows(format!("连接回收站恢复结果核验：{error}")))
    })?;
    unsafe {
        operation
            // The sink rejects collisions before moving; flags also prevent
            // overwriting if another writer races after that check.
            .SetOperationFlags(FILEOPERATION_FLAGS(restore_shell_operation_flags()))
            .map_err(|error| {
                ItemMutationError::retryable(Error::Windows(format!("设置回收站恢复选项：{error}")))
            })?;
        operation
            .MoveItem(source, &destination_item, PCWSTR(new_name.as_ptr()), None)
            .map_err(|error| {
                ItemMutationError::retryable(Error::Windows(format!("安排回收站恢复操作：{error}")))
            })?;
    }
    let perform_hresult = match unsafe { operation.PerformOperations() } {
        Ok(()) => HRESULT(0),
        Err(error) => error.code(),
    };
    let aborted = unsafe {
        operation
            .GetAnyOperationsAborted()
            .map_err(|error| {
                ItemMutationError::finalized(Error::Windows(format!("读取回收站恢复结果：{error}")))
            })?
            .as_bool()
    };
    if let Err(error) = unsafe { operation.Unadvise(progress_cookie) } {
        log::warn!("无法断开回收站恢复结果核验：{error}");
    }
    let batch = snapshot_recycle_shell_result(&progress_state, perform_hresult, aborted);
    let source_still_in_recycle_bin = retry_shell_visibility(false, || {
        Ok(enumerate_shell_items()?
            .iter()
            .any(|item| item.parsing_name == cached.parsing_name))
    })
    .map_err(|error| {
        ItemMutationError::finalized(Error::Other(format!(
            "恢复执行后无法重新枚举回收站，结果需要人工检查：{error}"
        )))
    })?;
    let target_identity = collect_recycle_file_identity(original_path).ok().flatten();
    log::debug!(
        "recycle_restore_verify callbacks={} perform_hr=0x{:08X} finish_hr={} aborted={} source_still={} target_identity={} actual_identity={}",
        batch.items.len(),
        batch.perform_hresult.0 as u32,
        batch
            .finish_hresult
            .map(|hr| format!("0x{:08X}", hr.0 as u32))
            .unwrap_or_else(|| "missing".to_string()),
        batch.aborted,
        source_still_in_recycle_bin,
        target_identity.is_some(),
        batch.items.first().and_then(|item| item.actual_identity).is_some(),
    );
    validate_restore_shell_result(
        original_path,
        &batch,
        target_identity,
        source_still_in_recycle_bin,
    )
}

fn permanently_delete_shell_items(
    selected: Vec<(String, CachedRecycleItem)>,
) -> Result<RecycleBinMutation> {
    let mut result = RecycleBinMutation::default();
    for (token, cached) in selected {
        let item_result = shell_item_from_parsing_name(&cached.parsing_name)
            .map_err(ItemMutationError::stale)
            .and_then(|source| permanently_delete_one(&cached, &source));
        record_item_result(&mut result, token, item_result);
    }
    Ok(result)
}

fn record_item_result(
    result: &mut RecycleBinMutation,
    token: String,
    item_result: std::result::Result<(), ItemMutationError>,
) {
    match item_result {
        Ok(()) => result.succeeded_tokens.push(token),
        Err(error) => result.failures.push(RecycleBinFailure {
            token,
            message: error.source.to_string(),
            recoverable: error.recoverable,
        }),
    }
}

fn permanently_delete_one(
    cached: &CachedRecycleItem,
    source: &IShellItem,
) -> std::result::Result<(), ItemMutationError> {
    let operation: IFileOperation =
        unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER) }.map_err(
            |error| {
                ItemMutationError::retryable(Error::Windows(format!(
                    "创建回收站永久删除操作：{error}"
                )))
            },
        )?;
    let progress_state = Arc::new(Mutex::new(RecycleShellProgressState::default()));
    let progress_sink: IFileOperationProgressSink = RecycleShellProgressSink {
        state: Arc::clone(&progress_state),
        expected_source: shell_display_name(source, SIGDN_DESKTOPABSOLUTEPARSING),
    }
    .into();
    let progress_cookie = unsafe { operation.Advise(&progress_sink) }.map_err(|error| {
        ItemMutationError::retryable(Error::Windows(format!("连接永久删除结果核验：{error}")))
    })?;
    unsafe {
        operation
            .SetOperationFlags(FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT)
            .map_err(|error| {
                ItemMutationError::retryable(Error::Windows(format!("设置永久删除选项：{error}")))
            })?;
        operation.DeleteItem(source, None).map_err(|error| {
            ItemMutationError::retryable(Error::Windows(format!("安排永久删除操作：{error}")))
        })?;
    }
    let perform_hresult = match unsafe { operation.PerformOperations() } {
        Ok(()) => HRESULT(0),
        Err(error) => error.code(),
    };
    let aborted = unsafe {
        operation
            .GetAnyOperationsAborted()
            .map_err(|error| {
                ItemMutationError::finalized(Error::Windows(format!("读取永久删除结果：{error}")))
            })?
            .as_bool()
    };
    if let Err(error) = unsafe { operation.Unadvise(progress_cookie) } {
        log::warn!("无法断开永久删除结果核验：{error}");
    }
    let batch = snapshot_recycle_shell_result(&progress_state, perform_hresult, aborted);
    let source_still_in_recycle_bin = retry_shell_visibility(false, || {
        Ok(enumerate_shell_items()?
            .iter()
            .any(|item| item.parsing_name == cached.parsing_name))
    })
    .map_err(|error| {
        ItemMutationError::finalized(Error::Other(format!(
            "永久删除执行后无法重新枚举回收站，结果需要人工检查：{error}"
        )))
    })?;
    log::debug!(
        "recycle_permanent_delete_verify callbacks={} perform_hr=0x{:08X} finish_hr={} aborted={} source_still={} newly_created={}",
        batch.items.len(),
        batch.perform_hresult.0 as u32,
        batch
            .finish_hresult
            .map(|hr| format!("0x{:08X}", hr.0 as u32))
            .unwrap_or_else(|| "missing".to_string()),
        batch.aborted,
        source_still_in_recycle_bin,
        batch.items.first().is_some_and(|item| item.newly_created_present),
    );
    validate_permanent_delete_result(&batch, source_still_in_recycle_bin)
}

fn empty_shell_recycle_bin() -> Result<()> {
    unsafe {
        SHEmptyRecycleBinW(
            None,
            PCWSTR::null(),
            SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND,
        )
    }
    .map_err(|error| Error::Windows(format!("清空 Windows 回收站：{error}")))
}

fn shell_item_from_parsing_name(parsing_name: &str) -> Result<IShellItem> {
    let wide = wide_string(parsing_name);
    unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }
        .map_err(|error| Error::Windows(format!("打开回收站项目：{error}")))
}

fn shell_item_from_path(path: &Path) -> Result<IShellItem> {
    let wide = wide_os_string(path.as_os_str());
    unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }
        .map_err(|error| Error::Windows(format!("打开原始文件夹 {}：{error}", path.display())))
}

fn wide_string(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_os_string(value: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_duplicate_and_oversized_token_lists() {
        assert!(validate_token_list(&[]).is_err());
        assert!(validate_token_list(&["".to_string()]).is_err());
        assert!(validate_token_list(&["a".to_string(), "a".to_string()]).is_err());
        assert!(validate_token_list(&vec!["x".to_string(); MAX_SELECTION + 1]).is_err());
    }

    #[test]
    fn filetime_conversion_is_checked_and_uses_milliseconds() {
        let epoch = FILETIME {
            dwLowDateTime: WINDOWS_TO_UNIX_EPOCH_100NS as u32,
            dwHighDateTime: (WINDOWS_TO_UNIX_EPOCH_100NS >> 32) as u32,
        };
        assert_eq!(filetime_to_unix_ms(epoch), Some(0));
        assert_eq!(
            filetime_to_unix_ms(FILETIME {
                dwLowDateTime: (WINDOWS_TO_UNIX_EPOCH_100NS + 12_340_000) as u32,
                dwHighDateTime: ((WINDOWS_TO_UNIX_EPOCH_100NS + 12_340_000) >> 32) as u32,
            }),
            Some(1_234)
        );
        assert_eq!(filetime_to_unix_ms(FILETIME::default()), None);
    }

    #[test]
    fn stale_shell_item_failures_are_not_offered_as_retryable() {
        let mut mutation = RecycleBinMutation::default();
        record_item_result(
            &mut mutation,
            "stale-token".to_string(),
            Err(ItemMutationError::stale(Error::Other(
                "cached Shell item no longer resolves".to_string(),
            ))),
        );

        assert!(mutation.succeeded_tokens.is_empty());
        assert_eq!(mutation.failures.len(), 1);
        assert!(!mutation.failures[0].recoverable);
    }

    #[test]
    fn nonrecoverable_tokens_are_evicted_from_the_selection_cache() {
        let manager = RecycleBinManager::default();
        manager.cache.lock().unwrap().insert(
            "stale-token".to_string(),
            CachedRecycleItem {
                parsing_name: "stale".to_string(),
                original_path: None,
            },
        );
        manager
            .forget_finalized(&RecycleBinMutation {
                succeeded_tokens: Vec::new(),
                failures: vec![RecycleBinFailure {
                    token: "stale-token".to_string(),
                    message: "stale".to_string(),
                    recoverable: false,
                }],
            })
            .unwrap();

        assert!(manager.cache.lock().unwrap().is_empty());
    }

    #[test]
    fn collision_renamed_restore_is_not_reported_as_exact_success() {
        let batch = RecycleShellBatchResult::for_test(vec![RecycleShellItemResult {
            kind: RecycleShellItemKind::Move,
            hresult: windows::core::HRESULT(0),
            actual_path: Some(PathBuf::from(r"C:\target\item (2).bin")),
            actual_identity: Some(RecycleFileIdentity {
                volume_serial_number: 1,
                file_id: [7; 16],
            }),
            newly_created_present: true,
        }]);

        let error = validate_restore_shell_result(
            Path::new(r"C:\target\item.bin"),
            &batch,
            Some(RecycleFileIdentity {
                volume_serial_number: 1,
                file_id: [8; 16],
            }),
            false,
        )
        .expect_err("Windows collision rename must not count as an exact restore");

        assert!(!error.recoverable);
        assert!(error.source.to_string().contains("item (2).bin"));
    }

    #[test]
    fn restore_flags_retain_last_resort_no_clobber_protection() {
        assert_ne!(
            restore_shell_operation_flags() & windows::Win32::UI::Shell::FOF_RENAMEONCOLLISION.0,
            0
        );
    }

    #[test]
    fn permanent_delete_requires_a_successful_post_delete_callback() {
        let missing_callback = RecycleShellBatchResult::for_test(Vec::new());
        let error = validate_permanent_delete_result(&missing_callback, false)
            .expect_err("namespace disappearance alone cannot prove item ownership");
        assert!(!error.recoverable);

        let callback = RecycleShellBatchResult::for_test(vec![RecycleShellItemResult {
            kind: RecycleShellItemKind::Delete,
            hresult: windows::core::HRESULT(0),
            actual_path: None,
            actual_identity: None,
            newly_created_present: false,
        }]);
        validate_permanent_delete_result(&callback, false).unwrap();
    }

    #[test]
    fn permanent_delete_never_counts_an_item_recycled_again_as_destroyed() {
        let recycled_again = RecycleShellBatchResult::for_test(vec![RecycleShellItemResult {
            kind: RecycleShellItemKind::Delete,
            hresult: windows::core::HRESULT(0),
            actual_path: None,
            actual_identity: None,
            newly_created_present: true,
        }]);

        let error = validate_permanent_delete_result(&recycled_again, false)
            .expect_err("a newly-created recycle item is not a permanent deletion");
        assert!(!error.recoverable);
        assert!(error.source.to_string().contains("仍在 Windows 回收站"));
    }

    #[test]
    fn expired_token_does_not_block_other_valid_selected_items() {
        let manager = RecycleBinManager::default();
        manager.cache.lock().unwrap().insert(
            "valid-token".to_string(),
            CachedRecycleItem {
                parsing_name: "valid-shell-item".to_string(),
                original_path: None,
            },
        );

        let resolved = manager
            .resolve_selection_partition(&["expired-token".to_string(), "valid-token".to_string()])
            .unwrap();

        assert_eq!(resolved.selected.len(), 1);
        assert_eq!(resolved.selected[0].0, "valid-token");
        assert_eq!(resolved.failures.len(), 1);
        assert_eq!(resolved.failures[0].token, "expired-token");
        assert!(!resolved.failures[0].recoverable);
    }

    #[test]
    fn shell_visibility_retry_handles_transient_namespace_lag() {
        let mut observations = [true, true, false].into_iter();
        let visible = retry_shell_visibility(false, || {
            Ok(observations
                .next()
                .expect("probe should be called at most three times"))
        })
        .unwrap();

        assert!(!visible);
    }

    #[test]
    fn shell_visibility_retry_does_not_sleep_or_probe_after_expected_state() {
        let mut probes = 0;
        let visible = retry_shell_visibility(false, || {
            probes += 1;
            Ok(false)
        })
        .unwrap();

        assert!(!visible);
        assert_eq!(probes, 1);
    }
}
