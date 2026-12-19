//! FluentCopy 原生命令行入口。

#![cfg(windows)]

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use fluent_core::fastcopy::{FastCopy, FastCopyCmd, FastCopyOptions};
use fluent_core::Config;

#[derive(Debug, Parser)]
#[command(
    name = "fluentcopy",
    version,
    about = "Windows 文件复制与移动，可选 FastCopy 加速"
)]
struct Cli {
    /// 指定本机 fcp.exe 或 FastCopy.exe 的绝对路径。
    #[arg(long, global = true, value_name = "PATH")]
    fastcopy: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// 复制一个或多个文件、目录。
    Copy(TransferArgs),
    /// 移动一个或多个文件、目录。
    Move(TransferArgs),
    /// 将源同步到目标目录。
    Sync(TransferArgs),
    /// 删除一个或多个文件、目录。
    Delete(DeleteArgs),
    /// 查看内置文件操作和可选 FastCopy 加速状态。
    Status,
}

#[derive(Debug, Args)]
struct TransferArgs {
    /// 源文件或目录，可指定多个。
    #[arg(required = true, value_name = "SOURCE")]
    sources: Vec<PathBuf>,

    /// 目标目录。
    #[arg(long, short = 't', required = true, value_name = "DIRECTORY")]
    to: PathBuf,

    #[command(flatten)]
    options: OperationOptions,
}

#[derive(Debug, Args)]
struct DeleteArgs {
    /// 要删除的文件或目录，可指定多个。
    #[arg(required = true, value_name = "PATH")]
    paths: Vec<PathBuf>,

    #[command(flatten)]
    options: OperationOptions,
}

#[derive(Debug, Args)]
struct OperationOptions {
    /// 复制完成后校验数据。
    #[arg(long)]
    verify: bool,

    /// FastCopy 主缓冲区大小（MB）；0 使用配置值。
    #[arg(long, default_value_t = 0, value_name = "MB")]
    bufsize: u32,

    /// 显示 FastCopy 窗口；默认后台运行。
    #[arg(long)]
    visible: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::load().context("无法读取 FluentCopy 配置")?;
    let fastcopy = match cli.fastcopy {
        Some(path) => FastCopy::with_exe_path(path).and_then(|fc| {
            fc.background_command_path()?;
            Ok(fc)
        }),
        None => FastCopy::resolve_background(config.fastcopy_exe.as_deref()),
    };

    if matches!(&cli.command, Command::Status) {
        println!("Status: ready (Windows copy/move)");
        match fastcopy {
            Ok(engine) => println!("FastCopy: {}", engine.background_command_path()?.display()),
            Err(_) => println!("FastCopy: optional, unavailable"),
        }
        return Ok(());
    }

    if let Command::Copy(args) | Command::Move(args) = &cli.command {
        let cmd = if matches!(&cli.command, Command::Copy(_)) {
            FastCopyCmd::Copy
        } else {
            FastCopyCmd::Move
        };
        let sources: Vec<_> = args
            .sources
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if fastcopy.is_err()
            || !config.operation_enabled(cmd)
            || !config.should_use_fastcopy_for_transfer(&sources, &args.to.to_string_lossy())
        {
            if args.options.verify || config.fastcopy_options.verify {
                anyhow::bail!("本次无法使用 FastCopy 数据校验，未开始写入");
            }
            fluent_core::service::run_builtin_transfer(cmd, &args.sources, &args.to)?;
            println!("Completed using Windows file operations");
            return Ok(());
        }
    }
    let fastcopy = fastcopy.context("同步和删除需要可用的 FastCopy 控制台程序")?;
    let result = match cli.command {
        Command::Copy(args) => run_transfer(&fastcopy, FastCopyCmd::Copy, args, &config),
        Command::Move(args) => run_transfer(&fastcopy, FastCopyCmd::Move, args, &config),
        Command::Sync(args) => run_transfer(&fastcopy, FastCopyCmd::Sync, args, &config),
        Command::Delete(args) => {
            let options = merge_options(config.fastcopy_options.clone(), &args.options);
            fastcopy.run_blocking(FastCopyCmd::Delete, &args.paths, None, &options)
        }
        Command::Status => unreachable!(),
    }
    .context("FastCopy operation failed")?;

    if !result.stdout.trim().is_empty() {
        print!("{}", result.stdout);
    }
    if !result.success {
        if !result.stderr.trim().is_empty() {
            eprint!("{}", result.stderr);
        }
        anyhow::bail!("FastCopy exited with code {}", result.exit_code);
    }

    println!("Completed in {:.2?}", result.duration);
    Ok(())
}

fn run_transfer(
    fastcopy: &FastCopy,
    command: FastCopyCmd,
    args: TransferArgs,
    config: &Config,
) -> fluent_core::Result<fluent_core::FastCopyResult> {
    let options = merge_options(config.fastcopy_options.clone(), &args.options);
    fastcopy.run_blocking(command, &args.sources, Some(&args.to), &options)
}

fn merge_options(mut options: FastCopyOptions, overrides: &OperationOptions) -> FastCopyOptions {
    if overrides.bufsize > 0 {
        options.bufsize = overrides.bufsize;
    }
    if overrides.verify {
        options.verify = true;
    }
    options.no_ui = !overrides.visible;
    options.close = true;
    options
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_copy_command() {
        let cli = Cli::try_parse_from([
            "fluentcopy",
            "copy",
            "C:\\source one",
            "C:\\source-two",
            "--to",
            "D:\\target",
            "--verify",
        ])
        .expect("copy command should parse");

        let Command::Copy(args) = cli.command else {
            panic!("expected copy command");
        };
        assert_eq!(args.sources.len(), 2);
        assert_eq!(args.to, PathBuf::from("D:\\target"));
        assert!(args.options.verify);
    }
}
