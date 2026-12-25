// 构建期工具：旧版单库（内容 + 进度）→ 只读内容库 content.db。
//
// 用法：
//   cargo run --release -p deskwords-import --bin split_legacy -- \
//       --legacy dist/deskwords.db --content dist/content.db

use std::env;
use std::error::Error;
use std::path::PathBuf;

use deskwords_store::migrate_legacy_content;

fn main() -> Result<(), Box<dyn Error>> {
    let mut legacy: Option<PathBuf> = None;
    let mut content: Option<PathBuf> = None;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--legacy" => legacy = args.next().map(PathBuf::from),
            "--content" => content = args.next().map(PathBuf::from),
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }
    let legacy = legacy.ok_or("missing --legacy <deskwords.db>")?;
    let content = content.ok_or("missing --content <content.db>")?;
    migrate_legacy_content(&legacy, &content)?;
    println!("content db: {}", content.display());
    Ok(())
}
