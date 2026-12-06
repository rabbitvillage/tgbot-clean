use super::Store;
use crate::{config::{Config, Settings}, model::{Pending, StoredMessage}, now};
use anyhow::Result;
use rusqlite::{params, OptionalExtension};

pub(crate) fn message_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredMessage> {
    Ok(StoredMessage { seq:r.get(0)?,message_id:r.get(1)?,sender_id:r.get(2)?,sender_name:r.get(3)?,role:r.get(4)?,content:r.get(5)?,created_at:r.get(6)? })
}

pub(crate) const MESSAGE_COLUMNS: &str = "seq,message_id,sender_id,sender_name,role,content,created_at";

impl Store {
    pub async fn settings(&self, chat: i64) -> Result<Settings> {
        self.call(move |db| {
            let data: Option<String> = db.query_row("SELECT settings FROM chats WHERE chat_id=?1", [chat], |r| r.get(0)).optional()?;
            Ok(serde_json::from_str(data.as_deref().unwrap_or("{}"))?)
        }).await
    }

    pub async fn set_settings(&self, chat: i64, event: i64, settings: Settings) -> Result<()> {
        self.call(move |db| {
            let tx = db.transaction()?;
            // Invalidate a concurrent extraction. Resuming memory starts with new input.
            let old: String = tx.query_row("SELECT settings FROM chats WHERE chat_id=?1", [chat], |r| r.get(0))?;
            let old: Settings = serde_json::from_str(&old)?;
            tx.execute("UPDATE chats SET settings=?2 WHERE chat_id=?1", params![chat,serde_json::to_string(&settings)?])?;
            // Only a memory switch invalidates in-flight extraction; cooldowns and personas do not.
            if old.memory_enabled != settings.memory_enabled {
                tx.execute("UPDATE chats SET memory_epoch=memory_epoch+1,memory_cursor=coalesce((SELECT max(seq) FROM messages WHERE chat_id=?1),0) WHERE chat_id=?1", [chat])?;
            }
            tx.execute("UPDATE inbox SET status=2,payload='' WHERE update_id=?1", [event])?;
            tx.commit()?;
            Ok(())
        }).await
    }

    pub async fn record_inputs(&self, events: Vec<Pending>) -> Result<()> {
        self.call(move |db| {
            let tx = db.transaction()?;
            for e in events {
                let Some(m) = e.update.message else { continue };
                let Some(text) = m.transcript() else { continue };
                let user = m.from.as_ref().map(|u| u.id);
                let label = m.from.as_ref().map(|u| u.label()).unwrap_or_else(|| "匿名成員".into());
                tx.execute("INSERT OR IGNORE INTO messages(chat_id,message_id,sender_id,sender_name,role,content,created_at) VALUES(?1,?2,?3,?4,'user',?5,?6)",
                    params![m.chat.id,m.message_id,user,label,text,m.date.unwrap_or_else(now)])?;
                tx.execute("INSERT OR IGNORE INTO entities(chat_id,entity_key,label) VALUES(?1,'chat','本聊天室')", [m.chat.id])?;
                if let Some(id) = user {
                    tx.execute("INSERT INTO entities(chat_id,entity_key,label) VALUES(?1,?2,?3)
                        ON CONFLICT(chat_id,entity_key) DO UPDATE SET label=excluded.label", params![m.chat.id,format!("user:{id}"),label])?;
                }
                tx.execute("UPDATE chats SET last_activity=?2 WHERE chat_id=?1", params![m.chat.id,now()])?;
            }
            tx.commit()?;
            Ok(())
        }).await
    }

    pub async fn record_reply(&self, chat: i64, message_id: i64, content: String) -> Result<()> {
        self.call(move |db| {
            let tx = db.transaction()?;
            tx.execute("INSERT OR IGNORE INTO messages(chat_id,message_id,role,content,created_at) VALUES(?1,?2,'assistant',?3,?4)", params![chat,message_id,content,now()])?;
            tx.execute("UPDATE chats SET last_activity=?2 WHERE chat_id=?1", params![chat,now()])?;
            tx.commit()?;
            Ok(())
        }).await
    }

    pub async fn recent(&self, chat: i64, limit: usize) -> Result<Vec<StoredMessage>> {
        self.call(move |db| {
            let mut q = db.prepare(&format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE chat_id=?1 AND seq>(SELECT context_floor FROM chats WHERE chat_id=?1) ORDER BY seq DESC LIMIT ?2"))?;
            let mut rows = q.query_map(params![chat,limit as i64], message_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            rows.reverse();
            Ok(rows)
        }).await
    }

    pub async fn reset_context(&self, chat: i64, event: i64) -> Result<()> {
        self.call(move |db| {
            let tx = db.transaction()?;
            tx.execute("UPDATE chats SET context_floor=coalesce((SELECT max(seq) FROM messages WHERE chat_id=?1),0),
                memory_cursor=coalesce((SELECT max(seq) FROM messages WHERE chat_id=?1),0),memory_epoch=memory_epoch+1 WHERE chat_id=?1", [chat])?;
            tx.execute("UPDATE inbox SET status=2,payload='' WHERE update_id=?1", [event])?;
            tx.commit()?;
            Ok(())
        }).await
    }

    /// Count attempts (including silence/errors) independently from successful speech.
    pub async fn reserve_auto(&self, chat: i64, cfg: Config, settings: Settings, proactive: bool) -> Result<bool> {
        self.call(move |db| {
            let tx = db.transaction()?;
            let time = now();
            let (checks, last_check): (i64,i64) = tx.query_row("SELECT count(*),coalesce(max(happened_at),0) FROM rate_events WHERE chat_id=?1 AND category='check' AND happened_at>?2", params![chat,time-3600], |r| Ok((r.get(0)?,r.get(1)?)))?;
            let (spoken, last_spoken): (i64,i64) = tx.query_row("SELECT count(*),coalesce(max(happened_at),0) FROM rate_events WHERE chat_id=?1 AND category='spoken' AND happened_at>?2", params![chat,time-3600], |r| Ok((r.get(0)?,r.get(1)?)))?;
            // An opener attempt counts as "tried" even when refused, so one capped group cannot
            // hold the head of the proactive queue and starve the others.
            if proactive { tx.execute("UPDATE chats SET last_proactive=?2 WHERE chat_id=?1", params![chat,time])?; }
            if checks >= cfg.auto_checks_per_hour as i64 || time-last_check < cfg.auto_check_secs
                || spoken >= settings.max(&cfg) as i64 || time-last_spoken < settings.cooldown(&cfg) {
                tx.commit()?;
                return Ok(false);
            }
            tx.execute("INSERT INTO rate_events VALUES(?1,'check',?2)", params![chat,time])?;
            tx.execute("DELETE FROM rate_events WHERE happened_at<?1", [time-86400])?;
            tx.commit()?;
            Ok(true)
        }).await
    }

    pub async fn mark_spoken(&self, chat: i64) -> Result<()> {
        self.call(move |db| { db.execute("INSERT INTO rate_events VALUES(?1,'spoken',?2)", params![chat,now()])?; Ok(()) }).await
    }

    /// An opener the judge turned down still counts as tried, so a quiet group is asked again
    /// after its next proactive interval rather than on every scheduler tick.
    pub async fn opener_declined(&self, chat: i64) -> Result<()> {
        self.call(move |db| { db.execute("UPDATE chats SET last_proactive=?2 WHERE chat_id=?1", params![chat,now()])?; Ok(()) }).await
    }

    /// Web lookups (searches and page reads) per chat per rolling hour. False means the
    /// budget is spent; nothing is recorded then. Each attempt is recorded before its
    /// request goes out — success or failure — because one round runs its calls
    /// concurrently (check-after would overshoot) and a failed attempt still reached the
    /// lookup service; there is no refund to assume.
    pub async fn reserve_web(&self, chat: i64, limit: usize) -> Result<bool> {
        self.call(move |db| {
            let tx = db.transaction()?;
            let time = now();
            let used: i64 = tx.query_row("SELECT count(*) FROM rate_events WHERE chat_id=?1 AND category='web' AND happened_at>?2",
                params![chat,time-3600], |r| r.get(0))?;
            if used >= limit as i64 { return Ok(false); }
            tx.execute("INSERT INTO rate_events VALUES(?1,'web',?2)", params![chat,time])?;
            tx.execute("DELETE FROM rate_events WHERE happened_at<?1", [time-86400])?;
            tx.commit()?;
            Ok(true)
        }).await
    }


    pub async fn proactive_chats(&self, cfg: Config) -> Result<Vec<i64>> {
        self.call(move |db| {
            // Quiet time is measured from the last human message: the bot's own openers do not
            // count as activity. After two unanswered bot messages in a row it stops opening.
            let mut q = db.prepare("SELECT c.chat_id,c.settings,c.last_proactive,
                    coalesce((SELECT max(created_at) FROM messages m WHERE m.chat_id=c.chat_id AND m.role='user'),0),
                    (SELECT count(*) FROM messages m WHERE m.chat_id=c.chat_id AND m.role='assistant'
                        AND m.seq>coalesce((SELECT max(seq) FROM messages u WHERE u.chat_id=c.chat_id AND u.role='user'),0))
                FROM chats c WHERE c.kind IN ('group','supergroup') ORDER BY c.last_proactive,c.chat_id")?;
            let rows = q.query_map([], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?,r.get::<_,i64>(4)?)))?;
            let mut result = Vec::new();
            for row in rows {
                let (id,json,opener,human,unanswered) = row?;
                let s: Settings = serde_json::from_str(&json)?;
                let wait = s.proactive(&cfg);
                if cfg.allowed(id) && wait > 0 && human > 0 && unanswered < 2 && now()-human >= wait && now()-opener >= wait { result.push(id); }
                if result.len() >= cfg.max_workers { break; }
            }
            Ok(result)
        }).await
    }
}
