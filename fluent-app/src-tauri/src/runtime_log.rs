//! GUI builds have no attached stderr. Keep a small per-process diagnostic log
//! so shutdown and cross-integrity IPC failures can be inspected after exit.
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};

struct BoundedLog {
    file: File,
    bytes: usize,
}
const LIMIT: usize = 2 * 1024 * 1024;

impl Write for BoundedLog {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.bytes.saturating_add(data.len()) > LIMIT {
            // Only this process's diagnostic file is truncated, never user data.
            self.file.set_len(0)?;
            self.file.seek(SeekFrom::Start(0))?;
            self.bytes = 0;
        }
        let size = self.file.write(data)?;
        self.bytes += size;
        Ok(size)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub fn init() {
    let log = (|| -> Option<BoundedLog> {
        let path = fluent_core::config::Config::config_path().ok()?;
        let directory = path.parent()?.join("logs");
        std::fs::create_dir_all(&directory).ok()?;
        let path = directory.join(format!("runtime-{}.log", std::process::id()));
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .ok()?;
        Some(BoundedLog { file, bytes: 0 })
    })();
    let mut builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    builder.format_timestamp_millis();
    if let Some(log) = log {
        builder.target(env_logger::Target::Pipe(Box::new(log)));
    }
    let _ = builder.try_init();
}
