use crate::{
    config::Config, engine::Engine, jev::Jev, llm::Llm, store::Store, telegram::Telegram, web::Web,
};
use anyhow::{anyhow, bail, Result};
use futures_util::FutureExt;
use std::{
    collections::HashSet, future::Future, panic::AssertUnwindSafe, sync::Arc, time::Duration,
};
use tokio::{
    sync::{watch, Notify},
    task::JoinSet,
};

pub async fn run(cfg: Arc<Config>, store: Store) -> Result<()> {
    cfg.validate_live()?;
    let telegram = Telegram::new(&cfg.tg_token)?;
    let bot = telegram.me().await?;
    let engine = Engine {
        jev: Jev::new(cfg.as_ref())?,
        web: Web::new(cfg.as_ref())?,
        llm: Llm::new(cfg.clone())?,
        cfg: cfg.clone(),
        store,
        telegram,
        bot,
        wake: Arc::new(Notify::new()),
    };
    // The project memory file exists from boot: refreshed from the database, created if new.
    engine.sync_memory_file().await;
    let (stop, rx) = watch::channel(false);
    // Read at startup: the engine itself moves into the workers below.
    let jev_on = engine.jev.enabled();
    let web_on = engine.web.is_some();
    let mut poll = tokio::spawn(poll(engine.clone(), rx.clone()));
    let mut chats = tokio::spawn(schedule_chats(engine.clone(), rx.clone()));
    let mut memories = tokio::spawn(schedule_memory(engine, rx));
    eprintln!(
        "bot started; bounded chat workers={}, reply slots={}, background slots={}",
        cfg.max_workers, cfg.reply_parallel, cfg.background_parallel
    );
    eprintln!(
        "{}",
        serde_json::json!({"event":"startup","jev":jev_on,"web":web_on,
        "memory_model":cfg.memory_model,"group_model":cfg.llm_model})
    );
    let reason = tokio::select! {
        signal = shutdown_signal() => { signal?; None }
        result = &mut poll => Some(format!("polling task stopped: {}",task_result(result))),
        result = &mut chats => Some(format!("chat scheduler stopped: {}",task_result(result))),
        result = &mut memories => Some(format!("memory scheduler stopped: {}",task_result(result))),
    };
    let _ = stop.send(true);
    let grace = Duration::from_secs(cfg.request_secs.max(cfg.small_secs) + 20);
    // Do not await a JoinHandle twice if select already consumed its result.
    if !poll.is_finished() && tokio::time::timeout(grace, &mut poll).await.is_err() {
        poll.abort();
    }
    if !chats.is_finished() && tokio::time::timeout(grace, &mut chats).await.is_err() {
        chats.abort();
    }
    if !memories.is_finished() && tokio::time::timeout(grace, &mut memories).await.is_err() {
        memories.abort();
    }
    if let Some(reason) = reason {
        bail!("{reason}");
    }
    Ok(())
}

/// Turn a panic inside one chat's work into an ordinary error for that chat only, so the
/// scheduler keeps serving every other chat.
async fn contained(work: impl Future<Output = Result<()>>) -> Result<()> {
    AssertUnwindSafe(work)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| Err(anyhow!("worker panicked")))
}

fn task_result(result: std::result::Result<Result<()>, tokio::task::JoinError>) -> String {
    match result {
        Ok(Ok(())) => "finished unexpectedly".into(),
        Ok(Err(e)) => e.to_string(),
        Err(_) => "worker interrupted".into(),
    }
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! { result = tokio::signal::ctrl_c() => result?, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
    }
    Ok(())
}

async fn poll(e: Engine, mut stop: watch::Receiver<bool>) -> Result<()> {
    // Cursors are namespaced per bot: Telegram update_id sequences are not comparable
    // across credentials, so a cursor inherited from another token stays valid.
    let mut offset = e.store.offset(e.bot.id).await?;
    let mut idle = 0u32;
    let mut stalls = 0u32;
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        if e.store.pending_count().await? >= e.cfg.max_pending {
            tokio::select! { _ = tokio::time::sleep(Duration::from_millis(500)) => {}, _ = stop.changed() => {} }
            continue;
        }
        let result = tokio::select! {
            result = e.telegram.updates(offset) => result,
            _ = stop.changed() => return Ok(()),
        };
        match result {
            Ok(updates) => {
                let received = updates.len();
                let previous = offset;
                // The next poll acknowledges only updates already safely committed locally.
                offset = e
                    .store
                    .ingest(updates, e.bot.clone(), (*e.cfg).clone())
                    .await?;
                if received == 0 {
                    idle += 1;
                    // Staying silent while deaf is the worst failure mode: say so. Every
                    // ~10 quiet polls (~5 min) is enough to prove the poller is alive.
                    if idle.is_multiple_of(20) {
                        eprintln!("poll idle: {idle} empty polls in a row, cursor={offset}");
                    }
                } else if offset <= previous {
                    idle = 0;
                    stalls += 1;
                    eprintln!("poll stalled: {received} updates returned but cursor held at {offset} (stall {stalls})");
                } else {
                    idle = 0;
                    stalls = 0;
                }
                e.wake.notify_one();
            }
            Err(error) => {
                eprintln!("poll failed: {error}");
                tokio::select! { _ = tokio::time::sleep(Duration::from_secs(3)) => {}, _ = stop.changed() => return Ok(()) }
            }
        }
    }
}

async fn schedule_chats(e: Engine, mut stop: watch::Receiver<bool>) -> Result<()> {
    let mut workers = JoinSet::<(i64, Result<()>)>::new();
    let mut active = HashSet::new();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_proactive = tokio::time::Instant::now();
    loop {
        while let Some(result) = workers.try_join_next() {
            chat_done(&e, &mut active, result).await;
        }
        if *stop.borrow() {
            break;
        }
        let pending = e.store.pending_chats(e.cfg.max_workers * 2).await?;
        for chat in pending {
            if active.len() >= e.cfg.max_workers {
                break;
            }
            if active.contains(&chat) {
                continue;
            }
            if !e.cfg.allowed(chat) {
                let events = e.store.claim(chat, e.cfg.batch_size).await?;
                e.store
                    .finish(events.iter().map(|p| p.update.update_id).collect())
                    .await?;
                continue;
            }
            active.insert(chat);
            let worker = e.clone();
            workers.spawn(async move { (chat, contained(worker.process_chat(chat)).await) });
        }
        if last_proactive.elapsed() >= Duration::from_secs(60) {
            for chat in e.store.proactive_chats((*e.cfg).clone()).await? {
                if active.len() >= e.cfg.max_workers {
                    break;
                }
                if !active.insert(chat) {
                    continue;
                }
                let worker = e.clone();
                workers.spawn(async move { (chat, contained(worker.proactive(chat)).await) });
            }
            last_proactive = tokio::time::Instant::now();
        }
        tokio::select! {
            _ = tick.tick() => {},
            _ = e.wake.notified() => {},
            result = workers.join_next(), if !workers.is_empty() => {
                if let Some(result) = result { chat_done(&e,&mut active,result).await; }
            }
            _ = stop.changed() => {},
        }
    }
    while let Some(result) = workers.join_next().await {
        chat_done(&e, &mut active, result).await;
    }
    Ok(())
}

async fn chat_done(
    e: &Engine,
    active: &mut HashSet<i64>,
    result: std::result::Result<(i64, Result<()>), tokio::task::JoinError>,
) {
    let Ok((chat, result)) = result else {
        eprintln!("chat worker was cancelled");
        return;
    };
    active.remove(&chat);
    if let Err(error) = result {
        eprintln!("chat processing failed chat={chat}: {error}");
        // Whatever this worker had claimed must not stay "processing" until a restart, nor be
        // replayed into the same panic; it is closed out.
        if let Err(error) = e.store.abandon(chat).await {
            eprintln!("could not release chat={chat}: {error}");
        }
    }
}

async fn schedule_memory(e: Engine, mut stop: watch::Receiver<bool>) -> Result<()> {
    let mut workers = JoinSet::<(i64, Result<()>)>::new();
    let mut active = HashSet::new();
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        while let Some(result) = workers.try_join_next() {
            memory_done(&e, &mut active, result).await;
        }
        if *stop.borrow() {
            break;
        }
        if active.len() < e.cfg.background_parallel {
            for chat in e.store.memory_candidates((*e.cfg).clone()).await? {
                if active.len() >= e.cfg.background_parallel {
                    break;
                }
                if !active.insert(chat) {
                    continue;
                }
                let worker = e.clone();
                workers.spawn(async move { (chat, contained(worker.extract_memory(chat)).await) });
            }
        }
        tokio::select! { _ = tick.tick() => {}, _ = stop.changed() => {} }
    }
    while let Some(result) = workers.join_next().await {
        memory_done(&e, &mut active, result).await;
    }
    Ok(())
}

async fn memory_done(
    e: &Engine,
    active: &mut HashSet<i64>,
    result: std::result::Result<(i64, Result<()>), tokio::task::JoinError>,
) {
    let Ok((chat, result)) = result else {
        eprintln!("memory worker was cancelled");
        return;
    };
    active.remove(&chat);
    if let Err(error) = result {
        eprintln!("memory extraction deferred chat={chat}: {error}");
        if let Err(error) = e.store.memory_backoff(chat, 120).await {
            eprintln!("memory backoff failed chat={chat}: {error}");
        }
    }
}
