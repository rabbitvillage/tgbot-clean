use super::Store;
use crate::{config::Config, model::{EventKind, Pending, Update, User}, now};
use anyhow::Result;
use rusqlite::{params, OptionalExtension};

impl Store {
    /// Poll cursor for one bot. Telegram update_id sequences are per-bot, so another bot's
    /// cursor (including the pre-namespacing shared 'offset' row) is never borrowed: offset 0
    /// only returns updates Telegram has not confirmed yet, and the inbox drops repeats.
    pub async fn offset(&self, bot_id: i64) -> Result<i64> {
        self.call(move |db| {
            let value: Option<String> = db.query_row("SELECT value FROM meta WHERE key=?1", [format!("offset:{bot_id}")], |r| r.get(0)).optional()?;
            Ok(value.and_then(|v| v.parse().ok()).unwrap_or(0))
        }).await
    }

    /// Persist the whole poll and its acknowledgement cursor in one transaction.
    pub async fn ingest(&self, updates: Vec<Update>, bot: User, cfg: Config) -> Result<i64> {
        self.call(move |db| {
            let tx = db.transaction()?;
            let key = format!("offset:{}", bot.id);
            let scoped: Option<String> = tx.query_row("SELECT value FROM meta WHERE key=?1", [&key], |r| r.get(0)).optional()?;
            let current: Option<String> = tx.query_row("SELECT value FROM meta WHERE key='current_bot'", [], |r| r.get(0)).optional()?;
            if current.as_deref() != Some(bot.id.to_string().as_str()) {
                // A different credential: finished rows only exist for de-duplication, and their
                // update_ids come from another id space where they could swallow new updates.
                // A database from before this marker keeps them: they may be this bot's own.
                if let Some(previous) = current.as_deref() {
                    let cleared = tx.execute("DELETE FROM inbox WHERE status=2", [])?;
                    eprintln!("{}", serde_json::json!({"event":"inbox_reset","from":previous,"to":bot.id,"cleared":cleared}));
                }
                tx.execute("INSERT INTO meta(key,value) VALUES('current_bot',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [bot.id.to_string()])?;
            }
            // Telegram keeps unconfirmed updates for 24 hours; older finished rows cannot repeat.
            tx.execute("DELETE FROM inbox WHERE status=2 AND received_at<?1", [now()-2*86400])?;
            let mut offset = scoped.and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
            // A cursor beyond every id we can still see would make max() a no-op below.
            if let Some(newest) = updates.iter().map(|u| u.update_id).max() {
                if offset > newest.saturating_add(1) { offset = newest; }
            }
            for mut update in updates {
                offset = offset.max(update.update_id.saturating_add(1));
                // Nothing may vanish without a trace: a message from another bot, an
                // unsupported chat type, or an unknown update shape used to disappear
                // here, leaving "the bot ignored me" impossible to diagnose.
                let Some(kind) = update.classify(&bot) else {
                    if let Some(m) = update.message.as_ref() {
                        eprintln!("{}", serde_json::json!({"event":"update_dropped","update_id":update.update_id,
                            "chat_id":m.chat.id,"chat_kind":m.chat.kind,"from":m.from.as_ref().map(|u| u.id),
                            "username":m.from.as_ref().and_then(|u| u.username.clone()),
                            "from_bot":m.from.as_ref().map(|u| u.is_bot).unwrap_or(false),
                            "text":crate::clip(m.body().unwrap_or(""),60)}));
                    } else if update.callback_query.is_none() {
                        eprintln!("{}", serde_json::json!({"event":"update_dropped","update_id":update.update_id,"reason":"unsupported"}));
                    }
                    continue;
                };
                let Some(chat) = update.chat().cloned() else { continue };
                if !cfg.allowed(chat.id) { continue; }
                if let Some(m) = &mut update.message {
                    m.text = m.text.as_deref().map(|t| crate::clip(t, cfg.input_chars));
                    m.caption = m.caption.as_deref().map(|t| crate::clip(t, cfg.input_chars));
                    if let Some(r) = &mut m.reply_to_message {
                        r.text = r.text.as_deref().map(|t| crate::clip(t, 1000));
                        r.caption = r.caption.as_deref().map(|t| crate::clip(t, 1000));
                        r.reply_to_message = None;
                    }
                }
                tx.execute("INSERT INTO chats(chat_id,kind,last_activity) VALUES(?1,?2,?3)
                    ON CONFLICT(chat_id) DO UPDATE SET kind=excluded.kind", params![chat.id,chat.kind,now()])?;
                // A summons is worth a line: "I called it and nothing happened" needs to be
                // answerable from the journal alone.
                if kind != EventKind::Passive {
                    let m = update.message.as_ref();
                    eprintln!("{}", serde_json::json!({"event":"update_received","update_id":update.update_id,
                        "chat_id":chat.id,"kind":if kind==EventKind::Direct {"direct"} else {"control"},
                        "from":m.and_then(|m| m.from.as_ref()).map(|u| u.id),
                        "text":crate::clip(m.and_then(|m| m.body()).unwrap_or(""),80)}));
                }
                tx.execute("INSERT OR IGNORE INTO inbox(update_id,chat_id,priority,payload,received_at) VALUES(?1,?2,?3,?4,?5)",
                    params![update.update_id,chat.id,kind as i64,serde_json::to_string(&update)?,now()])?;
            }
            tx.execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key,offset.to_string()])?;
            tx.execute("DELETE FROM meta WHERE key='offset'", [])?;
            tx.commit()?;
            Ok(offset)
        }).await
    }

    pub async fn pending_count(&self) -> Result<usize> {
        self.call(|db| Ok(db.query_row("SELECT count(*) FROM inbox WHERE status<>2", [], |r| r.get::<_, i64>(0))? as usize)).await
    }

    pub async fn pending_chats(&self, limit: usize) -> Result<Vec<i64>> {
        self.call(move |db| {
            let mut q = db.prepare("SELECT chat_id FROM inbox WHERE status=0 GROUP BY chat_id ORDER BY max(priority) DESC,min(update_id) LIMIT ?1")?;
            let rows = q.query_map([limit as i64], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        }).await
    }

    pub async fn has_direct(&self, chat: i64) -> Result<bool> {
        self.call(move |db| Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM inbox WHERE chat_id=?1 AND status=0 AND priority>0)", [chat], |r| r.get(0))?)).await
    }

    pub async fn has_pending(&self, chat: i64) -> Result<bool> {
        self.call(move |db| Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM inbox WHERE chat_id=?1 AND status=0)", [chat], |r| r.get(0))?)).await
    }

    /// One worker owns a chat; consecutive passive messages become one model decision.
    /// A direct request also takes the rest of its photo album, so an album gets one reply.
    pub async fn claim(&self, chat: i64, limit: usize) -> Result<Vec<Pending>> {
        self.call(move |db| {
            let tx = db.transaction()?;
            let rows = {
                let mut q = tx.prepare("SELECT payload,priority FROM inbox WHERE chat_id=?1 AND status=0 ORDER BY update_id LIMIT ?2")?;
                let rows = q.query_map(params![chat,limit as i64], |r| Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            let mut result: Vec<Pending> = Vec::new();
            let mut album: Option<String> = None;
            for (payload, priority) in rows {
                let kind = match priority { 0 => EventKind::Passive, 1 => EventKind::Direct, _ => EventKind::Control };
                let update: Update = serde_json::from_str(&payload)?;
                let group = update.message.as_ref().and_then(|m| m.media_group_id.clone());
                if let Some(id) = &album {
                    if group.as_ref() != Some(id) { break; }
                } else if kind == EventKind::Direct && !result.is_empty() {
                    // A row that named the bot while the album it belongs to already started
                    // with caption-less rows: continue that album instead of splitting it
                    // (splitting would answer the mention without the album's first photos).
                    let started = group.as_deref().filter(|g| result.iter().all(|p|
                        p.update.message.as_ref().and_then(|m| m.media_group_id.as_deref()) == Some(*g)));
                    match started {
                        Some(g) => album = Some(g.to_string()),
                        None => break,
                    }
                } else if !result.is_empty() && kind != EventKind::Passive {
                    break;
                }
                let first_direct = result.is_empty() && kind == EventKind::Direct;
                tx.execute("UPDATE inbox SET status=1 WHERE update_id=?1", [update.update_id])?;
                result.push(Pending { update, kind });
                if first_direct && group.is_some() { album = group; continue; }
                if album.is_none() && kind != EventKind::Passive { break; }
            }
            tx.commit()?;
            Ok(result)
        }).await
    }

    /// Close out everything a failed worker had claimed for this chat.
    pub async fn abandon(&self, chat: i64) -> Result<()> {
        self.call(move |db| { db.execute("UPDATE inbox SET status=2,payload='' WHERE chat_id=?1 AND status=1", [chat])?; Ok(()) }).await
    }

    pub async fn finish(&self, ids: Vec<i64>) -> Result<()> {
        self.call(move |db| {
            let tx = db.transaction()?;
            for id in ids { tx.execute("UPDATE inbox SET status=2,payload='' WHERE update_id=?1", [id])?; }
            tx.commit()?;
            Ok(())
        }).await
    }
}