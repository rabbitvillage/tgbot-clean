use anyhow::{anyhow, bail, Context, Result};
use std::{path::Path, sync::Arc};
use tgbot::{config::Config, runtime, store::Store};

#[tokio::main]
async fn main() {
    if let Err(error) = entry().await {
        eprintln!("fatal: {error}");
        std::process::exit(1);
    }
}

async fn entry() -> Result<()> {
    dotenvy::dotenv().ok();
    let args: Vec<_> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str).unwrap_or("run");
    if matches!(command,"--help" | "-h" | "help") {
        println!("tgbot run『啟動機器人』");
        return Ok(());
    }
    if args.len()>1 || command!="run" { bail!("unknown command; use --help"); }
    let cfg = Arc::new(Config::from_env()?);
    if command=="run" { cfg.validate_live()?; }
    // Held through shutdown: a second bot process must not share this database.
    let _lock = lock_database(&cfg.database)?;
    let store = Store::open(cfg.database.clone()).await?;
    runtime::run(cfg,store).await
}

fn lock_database(path: &Path) -> Result<std::fs::File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) { std::fs::create_dir_all(parent)?; }
    let path = path.with_extension("lock");
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)] {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path).context("open database lock")?;
    // std file locking (stable since Rust 1.89), no external crate needed.
    file.try_lock().map_err(|error| anyhow!("another bot owns this database ({error})"))?;
    Ok(file)
}
