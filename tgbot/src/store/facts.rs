use super::{
    state::{message_row, MESSAGE_COLUMNS},
    Store,
};
use crate::{
    config::{Config, Settings},
    memory::{self, Proposal, Snapshot},
    model::Fact,
    now,
};
use anyhow::{Context, Result};
use rusqlite::{params, OptionalExtension};
use std::collections::HashMap;

const COLUMNS: &str = "f.id,f.subject,coalesce(e.label,f.subject),f.predicate,f.value,f.object_entity,f.confidence,f.updated_at";
const JOIN: &str = "facts f LEFT JOIN entities e ON e.chat_id=f.chat_id AND e.entity_key=f.subject";
fn fact_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Fact> {
    Ok(Fact {
        id: r.get(0)?,
        subject: r.get(1)?,
        subject_label: r.get(2)?,
        predicate: r.get(3)?,
        value: r.get(4)?,
        object_entity: r.get(5)?,
        confidence: r.get(6)?,
        updated_at: r.get(7)?,
    })
}

pub(crate) fn index_fact(db: &rusqlite::Connection, chat: i64, id: i64, text: &str) -> Result<()> {
    for term in memory::terms(text) {
        db.execute(
            "INSERT OR IGNORE INTO fact_terms(chat_id,term,fact_id) VALUES(?1,?2,?3)",
            params![chat, term, id],
        )?;
    }
    Ok(())
}

impl Store {
    pub async fn facts(&self, chat: i64, limit: usize) -> Result<Vec<Fact>> {
        self.call(move |db| {
            let mut q = db.prepare(&format!("SELECT {COLUMNS} FROM {JOIN} WHERE f.chat_id=?1 AND f.state='active' ORDER BY f.id LIMIT ?2"))?;
            let facts = q.query_map(params![chat,limit as i64], fact_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(facts)
        }).await
    }

    /// Every active fact, newest first: the source for the project-level MEMORY.md.
    pub async fn project_facts(&self) -> Result<Vec<Fact>> {
        self.call(move |db| {
            let mut q = db.prepare(&format!("SELECT {COLUMNS} FROM {JOIN} WHERE f.state='active' ORDER BY f.updated_at DESC,f.id DESC LIMIT 500"))?;
            let facts = q.query_map([], fact_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(facts)
        }).await
    }

    pub async fn retrieve(
        &self,
        chat: i64,
        query: String,
        speaker: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Fact>> {
        self.call(move |db| {
            let mut scored: HashMap<i64,(Fact,f64)> = HashMap::new();
            // One indexed query replaces up to 64 separate lookups. Longer overlapping
            // terms contribute more than short fragments, with a bounded candidate set.
            let terms: Vec<_> = memory::terms(&query).into_iter().take(64).collect();
            let mut q = db.prepare(&format!("SELECT {COLUMNS},sum(min(length(t.term),3)) AS relevance
                FROM json_each(?2) query_terms JOIN fact_terms t ON t.term=query_terms.value AND t.chat_id=?1
                JOIN facts f ON f.id=t.fact_id
                LEFT JOIN entities e ON e.chat_id=f.chat_id AND e.entity_key=f.subject
                WHERE f.chat_id=?1 AND f.state='active'
                GROUP BY f.id ORDER BY relevance DESC,f.updated_at DESC,f.id DESC LIMIT 256"))?;
            for row in q.query_map(params![chat,serde_json::to_string(&terms)?], |r| Ok((fact_row(r)?,r.get::<_,f64>(8)?)))? {
                let (fact,score) = row?;
                scored.insert(fact.id,(fact,score));
            }
            let hits = scored.len();
            // Facts about the room itself (its name, shared matters) apply to every question.
            let mut q = db.prepare(&format!("SELECT {COLUMNS} FROM {JOIN} WHERE f.chat_id=?1 AND f.subject='chat' AND f.state='active' ORDER BY f.updated_at DESC LIMIT 4"))?;
            for row in q.query_map([chat], fact_row)? {
                let f = row?;
                let entry = scored.entry(f.id).or_insert((f,0.0));
                entry.1 += 2.5;
            }
            // The speaker's own facts bias the answer, but only while the query found little
            // on its own; otherwise they drown out what was actually asked about.
            // Resolve current display names directly, including names changed since a
            // fact was indexed. A named person's facts outrank generic word overlap.
            let mut named = false;
            let mut q = db.prepare(&format!("SELECT {COLUMNS} FROM {JOIN}
                WHERE f.chat_id=?1 AND f.state='active' AND f.subject<>'chat'
                AND length(e.label)>=2 AND instr(lower(?2),lower(e.label))>0
                ORDER BY f.updated_at DESC,f.id DESC LIMIT 30"))?;
            for row in q.query_map(params![chat,query], fact_row)? {
                let fact = row?;
                let entry = scored.entry(fact.id).or_insert((fact,0.0));
                entry.1 += 8.0;
                named = true;
            }
            if let Some(speaker) = speaker.filter(|_| hits < 3 && !named) {
                let mut q = db.prepare(&format!("SELECT {COLUMNS} FROM {JOIN} WHERE f.chat_id=?1 AND f.subject=?2 AND f.state='active' ORDER BY f.updated_at DESC LIMIT 4"))?;
                for row in q.query_map(params![chat,format!("user:{speaker}")], fact_row)? {
                    let f = row?;
                    let entry = scored.entry(f.id).or_insert((f,0.0));
                    entry.1 += 0.5;
                }
            }
            let mut seeds: Vec<_> = scored.values().cloned().collect();
            seeds.sort_by(|a,b| b.1.total_cmp(&a.1).then(b.0.updated_at.cmp(&a.0.updated_at)));
            // One-hop graph expansion only, always within this chat.
            for entity in seeds.iter().take(3).filter_map(|(f,_)| f.object_entity.as_ref()) {
                let mut q = db.prepare(&format!("SELECT {COLUMNS} FROM {JOIN} WHERE f.chat_id=?1 AND f.subject=?2 AND f.state='active' ORDER BY f.updated_at DESC LIMIT 3"))?;
                for row in q.query_map(params![chat,entity], fact_row)? {
                    let f = row?;
                    scored.entry(f.id).or_insert((f,0.5));
                }
            }
            let mut ranked: Vec<_> = scored.into_values().collect();
            ranked.sort_by(|a,b| b.1.total_cmp(&a.1).then(b.0.updated_at.cmp(&a.0.updated_at)).then(b.0.id.cmp(&a.0.id)));
            Ok(ranked.into_iter().take(limit).map(|(f,_)| f).collect())
        }).await
    }

    pub async fn memory_candidates(&self, cfg: Config) -> Result<Vec<i64>> {
        self.call(move |db| {
            let mut q = db.prepare("SELECT c.chat_id,c.settings,count(m.seq),max(m.created_at) FROM chats c
                JOIN messages m ON m.chat_id=c.chat_id AND m.seq>c.memory_cursor AND m.role='user'
                WHERE c.memory_retry_at<=?1 GROUP BY c.chat_id
                ORDER BY min(m.seq)")?;
            let rows = q.query_map([now()], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?)))?;
            let mut pending = db.prepare("SELECT content FROM messages WHERE chat_id=?1 AND role='user'
                AND seq>(SELECT memory_cursor FROM chats WHERE chat_id=?1) ORDER BY seq LIMIT ?2")?;
            let mut result = Vec::new();
            for row in rows {
                let (id,json,count,last) = row?;
                let settings: Settings = serde_json::from_str(&json)?;
                if !cfg.allowed(id) || !settings.memory(&cfg) { continue; }
                let batched = count >= cfg.memory_every_msgs as i64;
                let idle = count >= 2 && last <= now()-cfg.memory_idle_secs;
                let salient = if batched || idle { false } else {
                    pending.query_map(params![id,cfg.memory_batch as i64], |r| r.get::<_,String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?.iter().any(|text| memory::salient(text))
                };
                if batched || idle || salient { result.push(id); }
                if result.len()>=128 { break; }
            }
            Ok(result)
        }).await
    }

    pub async fn memory_snapshot(&self, chat: i64, limit: usize) -> Result<Option<Snapshot>> {
        self.call(move |db| {
            let (epoch,cursor): (i64,i64) = db.query_row("SELECT memory_epoch,memory_cursor FROM chats WHERE chat_id=?1", [chat], |r| Ok((r.get(0)?,r.get(1)?)))?;
            let mut q = db.prepare(&format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE chat_id=?1 AND role='user' AND seq>?2 ORDER BY seq LIMIT ?3"))?;
            let rows = q.query_map(params![chat,cursor,limit as i64], message_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut messages = Vec::new();
            let mut chars = 0;
            for m in rows {
                let n = m.content.chars().count();
                if !messages.is_empty() && chars+n > 8000 { break; }
                chars += n;
                messages.push(m);
            }
            let Some(last) = messages.last() else { return Ok(None) };
            let end_seq = last.seq;
            let mut q = db.prepare(&format!("SELECT {COLUMNS} FROM {JOIN} WHERE f.chat_id=?1 AND f.state='active' ORDER BY f.updated_at DESC LIMIT 30"))?;
            let existing = q.query_map([chat], fact_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(Some(Snapshot { chat_id:chat,epoch,cursor,end_seq,messages,existing }))
        }).await
    }

    /// Record a failed extraction of this snapshot. After `limit` failures of the same batch,
    /// move the cursor past it so one unparseable batch cannot block memory for good.
    pub async fn memory_failed(
        &self,
        snapshot_epoch: i64,
        chat: i64,
        cursor: i64,
        end_seq: i64,
        limit: i64,
    ) -> Result<bool> {
        self.call(move |db| {
            let tx = db.transaction()?;
            let current: (i64,i64) = tx.query_row("SELECT memory_epoch,memory_cursor FROM chats WHERE chat_id=?1", [chat], |r| Ok((r.get(0)?,r.get(1)?)))?;
            if current != (snapshot_epoch,cursor) { return Ok(false); }
            let key = format!("memory_fail:{chat}");
            let previous: Option<String> = tx.query_row("SELECT value FROM meta WHERE key=?1", [&key], |r| r.get(0)).optional()?;
            let (seen_cursor, count) = previous.as_deref().and_then(|v| v.split_once(':'))
                .and_then(|(a,b)| Some((a.parse::<i64>().ok()?, b.parse::<i64>().ok()?))).unwrap_or((-1,0));
            let count = if seen_cursor == cursor { count + 1 } else { 1 };
            let skipped = count >= limit;
            if skipped {
                tx.execute("UPDATE chats SET memory_cursor=?2 WHERE chat_id=?1", params![chat,end_seq])?;
                tx.execute("DELETE FROM meta WHERE key=?1", [&key])?;
            } else {
                tx.execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key,format!("{cursor}:{count}")])?;
            }
            tx.commit()?;
            Ok(skipped)
        }).await
    }

    pub async fn memory_backoff(&self, chat: i64, seconds: i64) -> Result<()> {
        self.call(move |db| {
            db.execute(
                "UPDATE chats SET memory_retry_at=?2 WHERE chat_id=?1",
                params![chat, now() + seconds],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn reserve_memory(&self, chat: i64, limit: usize) -> Result<bool> {
        self.call(move |db| {
            let tx = db.transaction()?;
            let (count,oldest): (i64,i64) = tx.query_row("SELECT count(*),coalesce(min(happened_at),0) FROM rate_events WHERE chat_id=?1 AND category='memory' AND happened_at>?2",
                params![chat,now()-3600], |r| Ok((r.get(0)?,r.get(1)?)))?;
            if count>=limit as i64 {
                tx.execute("UPDATE chats SET memory_retry_at=?2 WHERE chat_id=?1",params![chat,oldest+3601])?;
                tx.commit()?;
                return Ok(false);
            }
            tx.execute("INSERT INTO rate_events VALUES(?1,'memory',?2)",params![chat,now()])?;
            tx.execute("DELETE FROM rate_events WHERE happened_at<?1",[now()-86400])?;
            tx.commit()?;
            Ok(true)
        }).await
    }

    pub async fn apply_memory(
        &self,
        snapshot: Snapshot,
        proposals: Vec<Proposal>,
        cap: usize,
    ) -> Result<bool> {
        let proposals = memory::validate(&serde_json::to_string(&proposals)?, &snapshot)?;
        self.call(move |db| {
            let tx = db.transaction()?;
            let chat = snapshot.chat_id;
            let current: (i64,i64) = tx.query_row("SELECT memory_epoch,memory_cursor FROM chats WHERE chat_id=?1", [chat], |r| Ok((r.get(0)?,r.get(1)?)))?;
            if current != (snapshot.epoch,snapshot.cursor) { return Ok(false); }
            for p in proposals {
                // Repeated evidence extends a fact; it does not replace the whole memory set.
                let same: Option<i64> = tx.query_row("SELECT id FROM facts WHERE chat_id=?1 AND subject=?2 AND predicate=?3 AND lower(value)=lower(?4) AND state='active' AND object_entity IS ?5 LIMIT 1",
                    params![chat,p.subject,p.predicate,p.value,p.object_entity], |r| r.get(0)).optional()?;
                let id = if let Some(id) = same {
                    tx.execute("UPDATE facts SET updated_at=?2,confidence=max(confidence,?3) WHERE id=?1", params![id,now(),p.confidence])?;
                    id
                } else {
                    let single = matches!(p.predicate.as_str(), "name" | "lives_in" | "works_as");
                    let previous: Option<i64> = if single {
                        tx.query_row("SELECT id FROM facts WHERE chat_id=?1 AND subject=?2 AND predicate=?3 AND state='active' ORDER BY id DESC LIMIT 1", params![chat,p.subject,p.predicate], |r| r.get(0)).optional()?
                    } else { p.supersedes };
                    if let Some(old) = previous {
                        let changed = tx.execute("UPDATE facts SET state='superseded' WHERE id=?1 AND chat_id=?2 AND subject=?3 AND predicate=?4 AND state='active'", params![old,chat,p.subject,p.predicate])?;
                        if changed == 0 { continue; }
                    }
                    tx.execute("INSERT INTO facts(chat_id,subject,predicate,value,object_entity,confidence,supersedes,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?8)",
                        params![chat,p.subject,p.predicate,p.value,p.object_entity,p.confidence,previous,now()])?;
                    let id = tx.last_insert_rowid();
                    let label: String = tx.query_row("SELECT label FROM entities WHERE chat_id=?1 AND entity_key=?2", params![chat,p.subject], |r| r.get(0))?;
                    index_fact(&tx,chat,id,&format!("{} {} {}",label,p.predicate,p.value))?;
                    id
                };
                for e in p.evidence {
                    // Validate again at the persistence boundary, including tenant and speaker.
                    let source = snapshot.messages.iter().find(|m| m.seq==e.seq).context("unknown evidence")?;
                    if !source.content.contains(&e.quote) { anyhow::bail!("unmatched evidence"); }
                    tx.execute("INSERT OR IGNORE INTO evidence(fact_id,message_seq,quote) VALUES(?1,?2,?3)", params![id,e.seq,e.quote])?;
                }
            }
            tx.execute("UPDATE facts SET state='archived' WHERE chat_id=?1 AND state='active' AND id NOT IN
                (SELECT id FROM facts WHERE chat_id=?1 AND state='active' ORDER BY updated_at DESC,confidence DESC,id DESC LIMIT ?2)", params![chat,cap as i64])?;
            tx.execute("UPDATE chats SET memory_cursor=?2,memory_retry_at=0 WHERE chat_id=?1", params![chat,snapshot.end_seq])?;
            tx.execute("DELETE FROM meta WHERE key=?1", [format!("memory_fail:{chat}")])?;
            tx.commit()?;
            Ok(true)
        }).await
    }

    /// Stable IDs; invalidate in-flight extraction and hide old context to prevent resurrection.
    pub async fn forget(&self, chat: i64, fact: Option<i64>, event: i64) -> Result<usize> {
        self.call(move |db| {
            let tx = db.transaction()?;
            let ids: Vec<i64> = if let Some(id) = fact {
                let mut q = tx.prepare("WITH RECURSIVE lineage(id) AS (
                    SELECT id FROM facts WHERE id=?1 AND chat_id=?2 AND state<>'forgotten'
                    UNION SELECT f.supersedes FROM facts f JOIN lineage l ON f.id=l.id WHERE f.chat_id=?2 AND f.supersedes IS NOT NULL)
                    SELECT id FROM lineage")?;
                let ids = q.query_map(params![id,chat], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
                ids
            } else {
                let mut q = tx.prepare("SELECT id FROM facts WHERE chat_id=?1 AND state<>'forgotten'")?;
                let ids = q.query_map([chat], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
                ids
            };
            for id in &ids {
                tx.execute("UPDATE facts SET state='forgotten',value='',object_entity=NULL WHERE id=?1 AND chat_id=?2", params![id,chat])?;
                tx.execute("DELETE FROM fact_terms WHERE fact_id=?1 AND chat_id=?2", params![id,chat])?;
                tx.execute("UPDATE evidence SET quote='' WHERE fact_id=?1", [id])?;
            }
            if !ids.is_empty() || fact.is_none() {
                tx.execute("UPDATE chats SET memory_epoch=memory_epoch+1,
                    context_floor=coalesce((SELECT max(seq) FROM messages WHERE chat_id=?1),0),
                    memory_cursor=coalesce((SELECT max(seq) FROM messages WHERE chat_id=?1),0) WHERE chat_id=?1", [chat])?;
            }
            tx.execute("UPDATE inbox SET status=2,payload='' WHERE update_id=?1", [event])?;
            tx.commit()?;
            Ok(ids.len())
        }).await
    }

    pub async fn fact_detail(&self, chat: i64, id: i64) -> Result<String> {
        self.call(move |db| {
            let fact = db.query_row(&format!("SELECT {COLUMNS} FROM {JOIN} WHERE f.chat_id=?1 AND f.id=?2 AND f.state='active'"),params![chat,id],fact_row).optional()?;
            let Some(f) = fact else { return Ok("找不到這個聊天室的記憶編號。".into()) };
            let mut text = format!("#{} {}：{}\n這是來源陳述，尚未經獨立核實。\n來源：\n",f.id,f.subject_label,f.value);
            let mut q = db.prepare("SELECT e.message_seq,e.quote,e.origin,m.message_id FROM evidence e LEFT JOIN messages m ON m.seq=e.message_seq AND m.chat_id=?1 WHERE e.fact_id=?2 ORDER BY e.rowid DESC LIMIT 4")?;
            let rows = q.query_map(params![chat,id], |r| Ok((r.get::<_,Option<i64>>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,Option<i64>>(3)?)))?;
            for row in rows {
                let (seq,quote,origin,message) = row?;
                let source = if origin=="message" { format!("訊息 {}，紀錄 {}",message.unwrap_or(0),seq.unwrap_or(0)) } else { "舊版匯入，無原始訊息證據".into() };
                text.push_str(&format!("{source}：{}\n",crate::clip(&quote,350)));
            }
            Ok(text)
        }).await
    }
}
