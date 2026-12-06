use super::*;

#[test]
fn streaming_never_exposes_a_partial_sticker_marker() {
    for tag in ["[sticker:wave]", "[STICKER:wave]", "【貼圖：wave】", "[貼紙:wave]"] {
        let full = format!("你好。{tag}");
        for end in 0..=full.len() {
            if full.is_char_boundary(end) {
                let shown = telegram::preview(&full[..end]);
                assert!("你好。".starts_with(&shown), "marker leaked at {end}: {shown}");
            }
        }
        assert_eq!(tgbot::stickers::take(&full), (Some("wave".into()), "你好。".into()));
    }
    assert_eq!(telegram::preview("這是[範例]文字"), "這是[範例]文字");
    assert_eq!(tgbot::stickers::take("你好[sticker:wave").1, "你好");
    assert_eq!(tgbot::stickers::take(&"[普通文字".repeat(2000)).1, "[普通文字".repeat(2000));
}

#[tokio::test]
async fn a_judge_outage_falls_back_for_questions_and_casual_chat() -> Result<()> {
    let (model, prompts) = http_stub(|_, _| (200, "application/json",
        serde_json::json!({"choices":[{"message":{"content":"可以先確認插頭有沒有插穩。"}}]}).to_string())).await;
    let (judge, _) = http_stub(|_, _| (503, "application/json", "{\"error\":\"unavailable\"}".into())).await;
    let (telegram, _) = telegram_stub_ids().await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    cfg.jev_enabled = true;
    cfg.jev_base = judge;
    cfg.jev_key = "test-only".into();
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store.ingest(vec![update(1, 5, 11, "有人知道電腦無法開機怎麼辦？")], bot(), cfg.clone()).await?;
    engine.process_chat(5).await?;
    assert_eq!(prompts.lock().unwrap().len(), 1);
    store.ingest(vec![update(2, 6, 22, "今天喝的茶很香")], bot(), cfg.clone()).await?;
    engine.process_chat(6).await?;
    assert_eq!(prompts.lock().unwrap().len(), 2, "an unavailable judge releases ordinary chatter to the fallback too");
    Ok(())
}

#[tokio::test]
async fn a_rejected_model_sticker_reports_failure_without_a_fake_text_sticker() -> Result<()> {
    let (model, _) = http_stub(model_turns(vec![sse_text("[sticker:wave]")])).await;
    let (telegram_base, sent) = http_stub(|path, _| {
        if path.ends_with("/sendSticker") {
            (400, "application/json", "{\"ok\":false,\"error_code\":400,\"description\":\"invalid sticker\"}".into())
        } else { (200, "application/json", "{\"ok\":true,\"result\":{\"message_id\":501}}".into()) }
    }).await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    cfg.stickers_file = sticker_file("rejected-shape", "wave = CAACAgQAAxkBAAIwave\n")?;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, Telegram::with_base(&telegram_base)?);
    store.ingest(vec![private(1, 5, "給我一張貼紙")], bot(), cfg).await?;
    engine.process_chat(5).await?;
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.iter().filter(|r| r.contains("/sendSticker")).count(), 1);
    assert!(sent.iter().any(|r| r.contains("貼紙沒有送出")));
    assert!(!sent.iter().any(|r| r.contains("[sticker:")));
    assert!(store.recent(5, 10).await?.iter().all(|m| m.role != "assistant"), "a refused sticker is not recorded as sent");
    Ok(())
}

#[test]
fn sticker_shapes_are_described_without_exposing_targets_to_the_model() -> Result<()> {
    let catalog = tgbot::stickers::parse_catalog("wave = CAACAgQAAxkBAAIwave | 兔子揮手打招呼\n")
        .map_err(anyhow::Error::msg)?;
    assert_eq!(catalog["wave"].description, "兔子揮手打招呼");
    assert_eq!(catalog["wave"].target, "CAACAgQAAxkBAAIwave");
    assert!(tgbot::stickers::parse_catalog(&format!("wave = x | {}", "字".repeat(101))).is_err());
    assert_eq!(tgbot::stickers::parse("wave = CAACAgQAAxkBAAIwave").unwrap()["wave"], "CAACAgQAAxkBAAIwave");
    Ok(())
}

#[tokio::test]
async fn an_interrupted_sticker_marker_keeps_the_failure_notice_visible() -> Result<()> {
    for partial in ["你好。[sticker:wave", "[sti", "【貼"] {
        let stream = format!("data: {}\n\n", serde_json::json!({"choices":[{"delta":{"content":partial},"finish_reason":null}]}));
        let (model, _) = http_stub(model_turns(vec![stream])).await;
        let (telegram, sent) = telegram_stub_ids().await;
        let mut cfg = config();
        cfg.llm_base = format!("{model}/v1");
        let store = Store::open(":memory:".into()).await?;
        let engine = engine(cfg.clone(), &store, telegram);
        store.ingest(vec![private(1, 5, "給我一張貼紙")], bot(), cfg).await?;
        engine.process_chat(5).await?;
        let sent = sent.lock().unwrap().clone();
        assert!(sent.iter().any(|r| r.contains("模型回覆到一半中斷了")), "the notice was lost after {partial}");
        assert!(!sent.iter().any(|r| r.contains("[sti") || r.contains("【貼") || r.contains("/sendSticker")));
        assert!(store.recent(5, 10).await?.iter().all(|m| m.role != "assistant"));
    }
    Ok(())
}

#[tokio::test]
async fn one_important_statement_is_remembered_without_waiting_for_a_busy_room() -> Result<()> {
    let store = Store::open(":memory:".into()).await?;
    input(&store, 1, 101, 11, "請記住，我對花生過敏").await?;
    input(&store, 2, 202, 22, "哈哈").await?;
    input(&store, 3, 303, 33, "你還記得我喜歡什麼嗎？").await?;
    assert_eq!(store.memory_candidates(config()).await?, vec![101]);
    let snapshot = store.memory_snapshot(101, 40).await?.unwrap();
    store.apply_memory(snapshot.clone(), vec![proposal(&snapshot, 0, "other", "對花生過敏")], 200).await?;
    assert!(store.memory_candidates(config()).await?.is_empty(), "processed input is not extracted twice");
    assert_eq!(store.retrieve(101, "花生".into(), None, 8).await?[0].value, "對花生過敏");
    assert!(store.retrieve(202, "花生".into(), None, 8).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_quiet_room_extracts_two_messages_and_keeps_its_budget_and_off_switch() -> Result<()> {
    let store = Store::open(":memory:".into()).await?;
    input(&store, 1, 5, 11, "週末準備開始新的工作").await?;
    input(&store, 2, 5, 11, "是在城市另一邊的小店").await?;
    assert!(store.memory_candidates(config()).await?.is_empty());
    store.call(|db| { db.execute("UPDATE messages SET created_at=?1", [tgbot::now()-121])?; Ok(()) }).await?;
    assert_eq!(store.memory_candidates(config()).await?, vec![5]);
    assert!(store.reserve_memory(5, 1).await?);
    assert!(!store.reserve_memory(5, 1).await?);
    assert!(store.memory_candidates(config()).await?.is_empty());
    store.memory_backoff(5, 0).await?;
    store.set_settings(5, 0, Settings { memory_enabled: Some(false), ..Default::default() }).await?;
    input(&store, 3, 5, 11, "請記住我不吃花生").await?;
    assert!(store.memory_candidates(config()).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn recall_follows_a_persons_current_name_without_reindexing_every_fact() -> Result<()> {
    let store = Store::open(":memory:".into()).await?;
    input(&store, 1, 5, 11, "我很喜歡長跑").await?;
    let snapshot = store.memory_snapshot(5, 40).await?.unwrap();
    store.apply_memory(snapshot.clone(), vec![proposal(&snapshot, 0, "likes", "長跑")], 200).await?;
    store.call(|db| { db.execute("UPDATE entities SET label='小雲' WHERE entity_key='user:11'", [])?; Ok(()) }).await?;
    let found = store.retrieve(5, "小雲平常都做些什麼".into(), Some(22), 8).await?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].value, "長跑");
    assert_eq!(found[0].subject_label, "小雲");
    Ok(())
}

#[tokio::test]
async fn casual_group_chat_can_send_a_real_sticker_and_respects_the_cooldown() -> Result<()> {
    let (model, prompts) = http_stub(|_, _| (200, "application/json",
        serde_json::json!({"choices":[{"message":{"content":"[sticker:wave]"}}]}).to_string())).await;
    let (judge, verdicts) = http_stub(|_, body| (200, "application/json", super::decisions::choice_answer(body, "sticker:wave", 0.5))).await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    cfg.jev_enabled = true;
    cfg.jev_base = judge;
    cfg.jev_key = "test-only".into();
    cfg.stickers_file = sticker_file("group-shape", "wave = CAACAgQAAxkBAAIwave | 兔子開心揮手\n")?;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store.ingest(vec![update(1, 5, 11, "今天終於把房間整理好了，好舒服")], bot(), cfg.clone()).await?;
    engine.process_chat(5).await?;
    assert_eq!(verdicts.lock().unwrap().len(), 1);
    let prompt = verdicts.lock().unwrap().join("\n");
    assert!(prompt.contains("兔子開心揮手"));
    assert!(!prompt.contains("CAACAgQAAxkBAAIwave"));
    let prompts_seen = prompts.lock().unwrap().clone();
    let reviews: Vec<&String> = prompts_seen
        .iter()
        .filter(|r| r.contains(super::decisions::REVIEW_MARK))
        .collect();
    assert_eq!(
        reviews.len(),
        1,
        "the selected sticker is reviewed once: {prompts_seen:?}"
    );
    assert!(
        !reviews[0].contains("CAACAgQAAxkBAAIwave"),
        "no file id in a review"
    );
    assert!(
        prompts_seen
            .iter()
            .all(|r| r.contains(super::decisions::REVIEW_MARK)),
        "Jev sends its selected sticker without a writer"
    );
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.iter().filter(|r| r.contains("/sendSticker")).count(), 1);
    assert!(!sent.iter().any(|r| r.contains("/sendMessage")), "a sticker-only reply is not a text substitute");
    assert!(!sent.iter().any(|r| r.contains("[sticker:")));
    assert_eq!(store.recent(5, 10).await?.last().unwrap().content, "（已傳送貼紙）");
    store.ingest(vec![update(2, 5, 11, "接著來喝杯茶放鬆一下")], bot(), cfg.clone()).await?;
    engine.process_chat(5).await?;
    assert!(prompts
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.contains(super::decisions::REVIEW_MARK)));
    assert_eq!(verdicts.lock().unwrap().len(), 1, "a sticker consumes the speech budget too");
    Ok(())
}

#[tokio::test]
async fn a_human_to_human_reply_is_not_interrupted_but_a_room_invitation_is() -> Result<()> {
    let (model, prompts) = http_stub(|_, _| (200, "application/json",
        serde_json::json!({"choices":[{"message":{"content":"辛苦了，收工喝杯茶吧！"}}]}).to_string())).await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    let mut exchange = update(2, 5, 11, "你明天幾點有空？");
    exchange.message.as_mut().unwrap().reply_to_message = update(1, 5, 22, "明天討論一下").message.map(Box::new);
    store.ingest(vec![exchange], bot(), cfg.clone()).await?;
    engine.process_chat(5).await?;
    assert!(prompts.lock().unwrap().is_empty());
    let mut invitation = update(3, 5, 11, "大家今天都忙完了嗎？");
    invitation.message.as_mut().unwrap().reply_to_message = update(1, 5, 22, "明天討論一下").message.map(Box::new);
    store.ingest(vec![invitation], bot(), cfg.clone()).await?;
    engine.process_chat(5).await?;
    assert_eq!(prompts.lock().unwrap().len(), 1);
    assert!(sent.lock().unwrap().iter().any(|r| r.contains("辛苦了")));
    Ok(())
}

#[tokio::test]
async fn a_direct_sticker_only_answer_replaces_the_placeholder() -> Result<()> {
    let (model, _) = http_stub(model_turns(vec![sse_text("【貼圖：wave】")])).await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    cfg.stickers_file = sticker_file("direct-shape", "wave = CAACAgQAAxkBAAIwave\n")?;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store.ingest(vec![private(1, 5, "給我一張揮手的貼紙")], bot(), cfg).await?;
    engine.process_chat(5).await?;
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.iter().filter(|r| r.contains("/sendSticker")).count(), 1);
    assert!(sent.iter().any(|r| r.contains("/deleteMessage")), "remove the text placeholder after the sticker lands");
    assert!(!sent.iter().any(|r| r.contains("【貼圖") || r.contains("[sticker:")));
    Ok(())
}

// Each child owns its working directory, so this exercises the real legacy export
// path without changing cwd or touching a real MEMORY.md in the parent test process.
#[test]
fn prompt_isolation_includes_the_legacy_global_export_and_memory_off() -> Result<()> {
    if std::env::var_os("TGBOT_ISOLATION_PROBE").is_none() {
        let directory = std::env::temp_dir().join(format!("tgbot-isolation-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos()));
        std::fs::create_dir(&directory)?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "refinements::prompt_isolation_includes_the_legacy_global_export_and_memory_off", "--nocapture"])
            .env("TGBOT_ISOLATION_PROBE", "1").current_dir(directory).output()?;
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return Ok(());
    }
    tokio::runtime::Runtime::new()?.block_on(async {
        let store = Store::open(":memory:".into()).await?;
        input(&store, 1, 202, 22, "我住在只有私聊才知道的城市").await?;
        let other = store.memory_snapshot(202, 40).await?.unwrap();
        store.apply_memory(other.clone(), vec![proposal(&other, 0, "lives_in", "只有私聊才知道的城市")], 200).await?;
        input(&store, 2, 101, 7, "請記住，我喜歡烏龍茶").await?;
        let snapshot = store.memory_snapshot(101, 40).await?.unwrap();
        let extraction = serde_json::to_string(&vec![proposal(&snapshot, 0, "likes", "烏龍茶")])?;
        let (model, prompts) = http_stub(move |_, body| {
            if body.contains("\"stream\":false") {
                (200, "application/json", serde_json::json!({"choices":[{"message":{"content":extraction}}]}).to_string())
            } else { (200, "text/event-stream", sse_text("收到")) }
        }).await;
        let (telegram, _) = telegram_stub_ids().await;
        let mut cfg = config();
        cfg.llm_base = format!("{model}/v1");
        let engine = engine(cfg.clone(), &store, telegram);
        engine.extract_memory(101).await?;
        assert_eq!(store.facts(101, 10).await?[0].value, "烏龍茶");
        assert!(std::fs::read_to_string(memory::FILE)?.contains("只有私聊才知道的城市"), "the old export really contains other rooms");
        store.reset_context(101, 0).await?;
        store.ingest(vec![private(3, 101, "我喜歡喝什麼")], bot(), cfg.clone()).await?;
        engine.process_chat(101).await?;
        let first = prompts.lock().unwrap().last().unwrap().clone();
        assert!(first.contains("烏龍茶"), "scoped memory reaches the model after context reset");
        assert!(!first.contains("只有私聊才知道的城市"), "another room's export must never enter this prompt");
        store.set_settings(101, 0, Settings { memory_enabled: Some(false), ..Default::default() }).await?;
        store.reset_context(101, 0).await?;
        store.ingest(vec![private(4, 101, "打聲招呼")], bot(), cfg).await?;
        engine.process_chat(101).await?;
        let last = prompts.lock().unwrap().last().unwrap().clone();
        assert!(!last.contains("烏龍茶") && !last.contains("只有私聊才知道的城市"), "memory off includes the export path");
        Ok(())
    })
}
