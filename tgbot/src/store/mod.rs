mod inbox;
pub mod facts;
mod state;

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::Connection;
use std::{path::PathBuf, time::Duration};
use tokio::sync::{mpsc, oneshot};

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

/// One bounded queue and one database thread. No SQLite work blocks an async worker.
#[derive(Clone)]
pub struct Store { tx: mpsc::Sender<Job> }

impl Store {
    pub async fn open(path: PathBuf) -> Result<Self> {
        let (tx, mut rx) = mpsc::channel::<Job>(256);
        let (ready_tx, ready_rx) = oneshot::channel();
        std::thread::Builder::new().name("memory-store".into()).spawn(move || {
            let init = (|| -> Result<Connection> {
                if path.to_string_lossy() != ":memory:" {
                    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                        std::fs::create_dir_all(parent)?;
                    }
                    let mut opts = std::fs::OpenOptions::new();
                    opts.create(true).append(true);
                    #[cfg(unix)] {
                        use std::os::unix::fs::OpenOptionsExt;
                        opts.mode(0o600);
                    }
                    opts.open(&path)?;
                }
                let db = Connection::open(path)?;
                db.busy_timeout(Duration::from_secs(5))?;
                let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
                if version > 1 { bail!("database schema is newer than this program"); }
                db.execute_batch(include_str!("schema.sql"))?;
                db.execute("UPDATE inbox SET status=0 WHERE status=1", [])?;
                Ok(db)
            })();
            match init {
                Ok(mut db) => {
                    let _ = ready_tx.send(Ok(()));
                    while let Some(job) = rx.blocking_recv() { job(&mut db); }
                }
                Err(e) => { let _ = ready_tx.send(Err(e)); }
            }
        }).context("start database worker")?;
        ready_rx.await.context("database worker stopped")??;
        Ok(Self { tx })
    }

    pub async fn call<T, F>(&self, work: F) -> Result<T>
    where T: Send + 'static, F: FnOnce(&mut Connection) -> Result<T> + Send + 'static {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Box::new(move |db| { let _ = tx.send(work(db)); })).await
            .map_err(|_| anyhow!("database queue closed"))?;
        rx.await.context("database worker stopped")?
    }
}
