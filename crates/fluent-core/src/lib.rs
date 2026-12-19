//! fluent-core: FluentCopy 核心共享库
//!
//! 提供 FastCopy CLI wrapper、IPC 协议、配置管理

pub mod config;
pub mod error;
#[cfg(windows)]
pub mod explorer_paste;
pub mod fastcopy;
pub mod ipc;
#[cfg(windows)]
pub mod ipc_security;
pub mod journal;
#[cfg(windows)]
pub mod rehearsal;
#[cfg(windows)]
pub mod recycle_bin;
#[cfg(windows)]
pub mod service;
#[cfg(windows)]
pub mod shell_hook;
#[cfg(windows)]
mod shell_safety;
#[cfg(windows)]
pub mod startup;
#[cfg(windows)]
pub mod storage;
#[cfg(windows)]
pub mod tasks;
mod timing;

pub use config::{Config, EngineMode};
pub use error::{Error, Result};
pub use fastcopy::{FastCopy, FastCopyCmd, FastCopyOptions, FastCopyResult};
pub use ipc::{IpcMessage, IpcRequest, IpcResponse, ShellFileOperation};
#[cfg(windows)]
pub use recycle_bin::{RecycleBinFailure, RecycleBinItem, RecycleBinManager, RecycleBinMutation};
