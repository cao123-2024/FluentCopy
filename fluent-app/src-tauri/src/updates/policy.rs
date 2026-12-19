//! Local authorization is separate from WebView check/reminder timestamps.
//! A pre-upgrade "download automatically" setting never grants permission to run.
use super::*;
use std::io::ErrorKind;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    Notify,
    Manual,
    Automatic,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    pub mode: Mode,
    pub attempted: Option<String>,
}

const PREFS_ERROR: &str = "无法读取更新偏好，自动操作已暂停。请重新选择更新方式。";
const SAVE_ERROR: &str = "更新偏好未保存。请检查本地数据目录权限。";

impl Policy {
    pub fn load(app: &AppHandle) -> Result<Option<Self>, String> {
        let path = app
            .path()
            .app_local_data_dir()
            .map_err(|_| PREFS_ERROR)?
            .join("update-policy-v1.json");
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(0x00200000)
            .open(path)
        {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(PREFS_ERROR.into()),
            Ok(f) => f,
        };
        let meta = file.metadata().map_err(|_| PREFS_ERROR)?;
        if !meta.is_file() || meta.file_attributes() & 0x400 != 0 || meta.len() > 2048 {
            return Err(PREFS_ERROR.into());
        }
        let mut data = Vec::new();
        Read::by_ref(&mut file)
            .take(2049)
            .read_to_end(&mut data)
            .map_err(|_| PREFS_ERROR)?;
        serde_json::from_slice(&data)
            .map(Some)
            .map_err(|_| PREFS_ERROR.into())
    }

    pub fn save(&self, app: &AppHandle) -> Result<(), String> {
        let dir = app.path().app_local_data_dir().map_err(|_| SAVE_ERROR)?;
        fs::create_dir_all(&dir).map_err(|_| SAVE_ERROR)?;
        if !dir
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir() && m.file_attributes() & 0x400 == 0)
        {
            return Err(SAVE_ERROR.into());
        }
        let bytes = serde_json::to_vec(self).map_err(|_| SAVE_ERROR)?;
        let temp = dir.join(format!("update-policy-{}.tmp", std::process::id()));
        let mut output = OpenOptions::new()
            .create_new(true)
            .write(true)
            .share_mode(0)
            .open(&temp)
            .map_err(|_| SAVE_ERROR)?;
        let result = output.write_all(&bytes).and_then(|_| output.sync_all());
        drop(output);
        if result
            .and_then(|_| fs::rename(&temp, dir.join("update-policy-v1.json")))
            .is_err()
        {
            let _ = fs::remove_file(temp);
            return Err(SAVE_ERROR.into());
        }
        Ok(())
    }

    pub fn allows(&self, version: &str) -> bool {
        self.mode == Mode::Automatic && self.attempted.as_deref() != Some(version)
    }
}

pub(super) struct Countdown {
    pub version: String,
    pub digest: String,
    pub started: Instant,
    pub revision: u64,
}

impl Countdown {
    pub fn ready(&self, version: &str, digest: &str, revision: u64, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.started);
        self.version == version
            && self.digest == digest
            && self.revision == revision
            && (Duration::from_secs(30)..Duration::from_secs(90)).contains(&elapsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_authorization_is_version_scoped_after_an_attempt() {
        for mode in [Mode::Notify, Mode::Manual] {
            assert!(!Policy {
                mode,
                attempted: None
            }
            .allows("2.0.0"));
        }
        let policy = Policy {
            mode: Mode::Automatic,
            attempted: Some("2.0.0".into()),
        };
        assert!(!policy.allows("2.0.0"));
        assert!(policy.allows("2.0.1"));
        assert!(serde_json::from_str::<Policy>(r#"{"download":true}"#).is_err());
    }

    #[test]
    fn countdown_cannot_be_reused_after_task_or_release_changes_or_sleep() {
        let started = Instant::now();
        let timer = Countdown {
            version: "2".into(),
            digest: "a".into(),
            started,
            revision: 4,
        };
        let end = started + Duration::from_secs(30);
        assert!(timer.ready("2", "a", 4, end));
        assert!(!timer.ready("2", "a", 4, started));
        assert!(!timer.ready("2", "a", 4, end + Duration::from_secs(60)));
        assert!(!timer.ready("2", "a", 5, end));
        assert!(!timer.ready("2", "b", 4, end));
        assert!(!timer.ready("3", "a", 4, end));
    }
}
