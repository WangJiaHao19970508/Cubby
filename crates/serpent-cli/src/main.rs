//! Serpent（Rust 版）命令行入口。
//!
//! 本文件的职责只有「解析参数 → 分发」；具体命令实现在各自的模块里。

mod cli;
mod import;
mod manage;
mod migrate;
mod output;
mod query;

use anyhow::Result;
use clap::Parser;

use cli::{Cli, Command};

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Init(args) => manage::init(&args),
        Command::Import(args) => import::run(&args),
        Command::ImportEagle(args) => migrate::run(&args, migrate::MigrateKind::Eagle),
        Command::ImportBillfish(args) => migrate::run(&args, migrate::MigrateKind::Billfish),
        Command::List(args) => query::run_list(&args.library, &args.filter),
        Command::Search(args) => {
            query::run_search(&args.library, &args.filter, &args.query, &args.exclude)
        }
        Command::Set(args) => manage::set(&args),
        Command::Trash(args) => manage::trash(&args),
        Command::Restore(args) => manage::restore(&args),
        Command::Purge(args) => manage::purge(&args),
        Command::Tag(args) => manage::tag(&args),
        Command::Collection(args) => manage::collection(&args),
        Command::Thumb(args) => manage::thumb(&args),
        Command::Info(args) => manage::info(&args),
        Command::Verify(args) => manage::verify(&args),
        Command::Dedupe(args) => manage::dedupe(&args),
        Command::Roots(args) => manage::roots(&args),
        Command::Reindex(args) => manage::reindex(&args),
    }
}
