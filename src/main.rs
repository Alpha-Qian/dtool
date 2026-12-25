//! `dtool` 命令行可执行入口。

use std::process::ExitCode;

use clap::Parser;
use dtool::cil::{CliArgs, run_cli};

#[compio::main]
async fn main() -> ExitCode {
    let args = CliArgs::parse();
    match run_cli(args).await {
        Ok(_) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("dtool 下载失败: {err}");
            ExitCode::FAILURE
        }
    }
}
