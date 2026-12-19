//! 错误类型

use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("FastCopy not found at: {0}")]
    FastCopyNotFound(String),

    #[error("FastCopy failed with exit code {code}: {stderr}")]
    FastCopyFailed { code: i32, stderr: String },

    #[error("FastCopy process error: {0}")]
    ProcessError(String),

    #[error("Invalid source path: {0}")]
    InvalidSource(String),

    #[error("Invalid destination path: {0}")]
    InvalidDestination(String),

    #[error("IPC error: {0}")]
    Ipc(String),

    #[error("Config error: {0}")]
    Config(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Windows API error: {0}")]
    Windows(String),

    #[error("{0}")]
    Other(String),
}

impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Error::Other(e.to_string())
    }
}
