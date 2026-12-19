use super::*;
use std::fs;

const OK: &str = "Result : (ErrFiles : 0 / ErrDirs : 0) at 2026/12/04 13:52:27";

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "fluentcopy-verify-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let fixture = Self(root);
        for dir in ["src", "dst"] {
            let tree = fixture.0.join(dir).join("folder");
            fs::create_dir_all(tree.join("nested/empty")).unwrap();
            fs::write(tree.join("nested/文件.dat"), b"hello").unwrap();
            fs::write(tree.join("zero"), []).unwrap();
        }
        fixture
    }

    fn verify(&self, log: &str) -> std::result::Result<FastCopyCompletion, String> {
        validate_fastcopy_completion_with_bytes(
            FastCopyCmd::Copy,
            &[self.0.join("src/folder")],
            &self.0.join("dst"),
            true,
            log,
            true,
            None,
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn success_requires_the_whole_tree_before_publication() {
    let fixture = Fixture::new();
    let dir = fixture.0.join("dst/folder/nested");
    let file = dir.join("文件.dat");
    assert_eq!(fixture.verify(OK).unwrap().verified_totals(), Some((2, 5)));
    fs::remove_dir(dir.join("empty")).unwrap();
    assert!(fixture.verify(OK).is_err());
    fs::create_dir(dir.join("empty")).unwrap();
    fs::write(&file, b"hell").unwrap();
    assert!(fixture.verify(OK).is_err());
    fs::remove_file(&file).unwrap();
    fs::write(dir.join("unexpected.dat"), b"hello").unwrap();
    assert!(fixture.verify(OK).is_err());
    fs::create_dir(&file).unwrap();
    assert!(fixture.verify(OK).is_err());
    fs::remove_dir(&file).unwrap();
    fs::write(&file, b"hello").unwrap();
    assert!(fixture.verify(OK).is_err());
}

#[test]
fn directory_verification_observes_cancellation_inside_a_root() {
    let fixture = Fixture::new();
    let calls = std::cell::Cell::new(0);
    let error = verify::copy(
        &[fixture.0.join("src/folder")],
        &fixture.0.join("dst"),
        true,
        Some(&|| {
            calls.set(calls.get() + 1);
            calls.get() >= 3
        }),
    )
    .unwrap_err();
    assert!(error.contains("取消"));
}

#[test]
fn footer_requires_consistent_counts_and_a_final_result() {
    let actual = format!("TotalFiles = 4,096 (42)\r\nSkipFiles = 0 (0)\r\n{OK}\r\n\r\n");
    assert_eq!(validate_operation_log(&actual, true).unwrap(), Some(4096));
    for line in [
        "SkipFiles = ? (0)",
        "SkipDirs: 1",
        "skipfiles = 0 (1)",
        "SkipFiles = 0 (",
        "SkipFiles",
        "TotalFiles = 1,00",
        "TotalFiles = 1\nTotalFiles = 1",
    ] {
        assert!(
            validate_operation_log(&format!("{line}\n{OK}"), true).is_err(),
            "{line}"
        );
    }
    assert!(validate_operation_log(&format!("{OK}\nCopy failed"), true).is_err());
    let fixture = Fixture::new();
    assert!(fixture
        .verify(&format!("TotalFiles = 1 (3)\n{OK}"))
        .is_err());
    assert!(fixture.verify(&format!("TotalFiles = 2 (3)\n{OK}")).is_ok());
}

#[test]
fn a_writer_still_holding_the_log_blocks_verification() {
    let fixture = Fixture::new();
    let path = fixture.0.join("transfer.log");
    let mut writer = File::create_new(&path).unwrap();
    writer.write_all(OK.as_bytes()).unwrap();
    assert!(read_operation_log(&path).is_err());
    drop(writer);
    assert_eq!(read_operation_log(&path).unwrap(), OK);
}
