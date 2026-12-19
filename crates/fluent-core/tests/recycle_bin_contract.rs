#![cfg(windows)]

use fluent_core::recycle_bin::RecycleBinManager;
use std::collections::HashSet;

/// Real Shell test, restricted to the uniquely-created probe. Never empties
/// the user's Recycle Bin and never selects by a user-supplied filesystem path.
#[test]
#[ignore = "creates, restores and permanently deletes only its own disposable probe"]
fn controlled_recycle_roundtrip_restores_and_permanently_deletes_nested_folder() {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        FileOperation, IFileOperation, IShellItem, SHCreateItemFromParsingName,
        FOFX_RECYCLEONDELETE, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
    };

    let name = format!(
        "fluentcopy-recycle-probe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let source = std::env::temp_dir().join(&name);
    let payload = source.join("nested").join("payload.txt");
    std::fs::create_dir_all(payload.parent().unwrap()).unwrap();
    std::fs::write(&payload, b"recycle roundtrip verified").unwrap();
    let recycle = || {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .unwrap();
        let operation: IFileOperation =
            unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER) }.unwrap();
        let wide = source
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let item: IShellItem =
            unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }.unwrap();
        unsafe {
            operation
                .SetOperationFlags(
                    FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT | FOFX_RECYCLEONDELETE,
                )
                .unwrap();
            operation.DeleteItem(&item, None).unwrap();
            operation.PerformOperations().unwrap();
            assert!(!operation.GetAnyOperationsAborted().unwrap().as_bool());
        }
        drop(item);
        drop(operation);
        unsafe {
            CoUninitialize();
        }
        assert!(!source.exists());
    };
    let manager = RecycleBinManager::default();
    recycle();
    let items = manager.list_items().unwrap();
    let item = items
        .iter()
        .find(|item| item.name == name)
        .expect("own recycled probe");
    // A collision is recoverable and must leave both trees intact.
    std::fs::create_dir(&source).unwrap();
    let collision = manager.restore(std::slice::from_ref(&item.token)).unwrap();
    assert!(collision.succeeded_tokens.is_empty());
    assert!(collision.failures[0].recoverable);
    std::fs::remove_dir(&source).unwrap();
    let restored = manager.restore(std::slice::from_ref(&item.token)).unwrap();
    assert!(restored.failures.is_empty(), "{restored:?}");
    assert_eq!(
        std::fs::read(&payload).unwrap(),
        b"recycle roundtrip verified"
    );
    recycle();
    let items = manager.list_items().unwrap();
    let item = items
        .iter()
        .find(|item| item.name == name)
        .expect("own recycled probe");
    let deleted = manager
        .permanently_delete(std::slice::from_ref(&item.token), true)
        .unwrap();
    assert!(deleted.failures.is_empty(), "{deleted:?}");
    assert_eq!(deleted.succeeded_tokens.len(), 1);
    assert!(manager
        .list_items()
        .unwrap()
        .iter()
        .all(|item| item.name != name));
}

#[test]
#[ignore = "read-only size check for an explicitly named generated acceptance fixture"]
fn recycled_file_reports_its_actual_payload_size() {
    let name = std::env::var("FLUENTCOPY_RECYCLE_SIZE_PROBE_NAME").unwrap();
    assert!(name.starts_with("__FluentCopyProbe") || name.starts_with("fluentcopy-recycle-probe-"));
    let expected: u64 = std::env::var("FLUENTCOPY_RECYCLE_SIZE_PROBE_BYTES")
        .unwrap()
        .parse()
        .unwrap();
    let manager = RecycleBinManager::default();
    let items = manager.list_items().unwrap();
    let matches = items
        .iter()
        .filter(|item| item.name == name)
        .collect::<Vec<_>>();
    assert_eq!(matches.len(), 1, "acceptance fixture must be unambiguous");
    assert_eq!(matches[0].size_bytes, Some(expected));
}

#[test]
fn shell_enumeration_issues_unique_opaque_tokens_without_mutating_items() {
    let manager = RecycleBinManager::default();
    let items = manager
        .list_items()
        .expect("the current user's Windows Recycle Bin namespace must be enumerable");
    let unique = items
        .iter()
        .map(|item| item.token.as_str())
        .collect::<HashSet<_>>();

    assert_eq!(unique.len(), items.len());
    assert!(items.iter().all(|item| {
        item.token.len() == 32
            && item
                .token
                .chars()
                .all(|character| character.is_ascii_hexdigit())
    }));
    assert!(items.iter().all(|item| {
        let upper = item.name.to_ascii_uppercase();
        !upper.starts_with("$R") && !upper.starts_with("$I")
    }));
}

#[test]
fn permanent_delete_requires_an_explicit_confirmation() {
    let manager = RecycleBinManager::default();
    let error = manager
        .permanently_delete(&["not-a-real-token".to_string()], false)
        .expect_err("permanent deletion must fail closed without confirmation");

    assert!(error.to_string().contains("确认"));
}

#[test]
fn empty_recycle_bin_requires_an_explicit_confirmation() {
    let manager = RecycleBinManager::default();
    let error = manager
        .empty(false)
        .expect_err("emptying the Recycle Bin must fail closed without confirmation");

    assert!(error.to_string().contains("确认"));
}

#[test]
fn restore_rejects_tokens_that_were_not_returned_by_enumeration() {
    let manager = RecycleBinManager::default();
    let error = manager
        .restore(&["forged-token".to_string()])
        .expect_err("a caller-provided path or forged token must never reach Shell");

    assert!(error.to_string().contains("无效或已过期"));
}

#[test]
fn permanent_delete_rejects_tokens_that_were_not_returned_by_enumeration() {
    let manager = RecycleBinManager::default();
    let error = manager
        .permanently_delete(&["forged-token".to_string()], true)
        .expect_err("a forged token must never select a filesystem path");

    assert!(error.to_string().contains("无效或已过期"));
}

/// Destructive only for a caller-created, uniquely named probe that has already
/// been moved to the Recycle Bin. It stays ignored in normal CI and gives the
/// release audit a real Windows Shell mutation path instead of a mocked token.
#[test]
#[ignore = "set FLUENTCOPY_RECYCLE_DELETE_PROBE_NAME to a disposable recycled item"]
fn permanent_delete_removes_a_controlled_recycle_bin_probe() {
    let probe_name = std::env::var("FLUENTCOPY_RECYCLE_DELETE_PROBE_NAME")
        .expect("FLUENTCOPY_RECYCLE_DELETE_PROBE_NAME must identify a disposable probe");
    assert!(probe_name.starts_with("fluentcopy-recycle-probe-"));

    let manager = RecycleBinManager::default();
    let items = manager.list_items().expect("enumerate Recycle Bin");
    let probe = items
        .iter()
        .find(|item| item.name == probe_name)
        .unwrap_or_else(|| panic!("controlled probe {probe_name} was not enumerated"));
    let result = manager
        .permanently_delete(std::slice::from_ref(&probe.token), true)
        .expect("invoke permanent delete for controlled probe");

    assert!(
        result.failures.is_empty(),
        "permanent delete returned item failures: {:?}",
        result.failures
    );
    assert_eq!(result.succeeded_tokens, vec![probe.token.clone()]);
    assert!(
        manager
            .list_items()
            .expect("re-enumerate Recycle Bin")
            .iter()
            .all(|item| item.name != probe_name),
        "controlled probe remained in the Recycle Bin"
    );
}
