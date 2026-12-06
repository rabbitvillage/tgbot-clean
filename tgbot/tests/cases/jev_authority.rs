use super::*;
use serde_json::{json, Value};

pub(super) fn choice_answer(body: &str, selected: &str, confidence: f64) -> String {
    let request: Value = serde_json::from_str(body).unwrap();
    let criteria = request["questions"]["reply"]["criteria"]
        .as_object()
        .unwrap();
    let probabilities: serde_json::Map<String, Value> = criteria
        .keys()
        .map(|key| (key.clone(), json!(if key == selected { 1.0 } else { 0.0 })))
        .collect();
    json!({"answers":{"reply":{"type":"choice","choice":selected,"confidence":confidence,"probabilities":probabilities}}}).to_string()
}

/// A request containing this word is a sticker review rather than a writer turn:
/// only the review prompt asks the model for a "verdict".
pub(super) const REVIEW_MARK: &str = "verdict";

fn review_answer(verdict: &str) -> String {
    json!({"choices":[{"message":{"content":format!("{{\"verdict\":\"{verdict}\"}}")}}]})
        .to_string()
}

/// The model endpoint serves both kinds of turn: reviews get `verdict`, writer
/// turns go through the streamed turns in order (the last one repeats).
fn review_turns(
    turns: Vec<String>,
    verdict: &'static str,
) -> impl Fn(&str, &str) -> (u16, &'static str, String) + Send + Sync + 'static {
    let writer = model_turns(turns);
    move |_, body| {
        if body.contains(REVIEW_MARK) {
            (200, "application/json", review_answer(verdict))
        } else {
            writer("", body)
        }
    }
}

fn judged_config(model: &str, judge: String) -> Config {
    let mut cfg = config();
    cfg.llm_base = format!("{model}/v1");
    cfg.jev_enabled = true;
    cfg.jev_base = judge;
    cfg.jev_key = "test-only".into();
    cfg
}

/// Like `http_stub`, but the responder returns a future that the test can await.
/// The judge's delivery answer must be withheld until the concurrent direct ingest
/// commits (`deliver_decision` re-checks `store.has_direct()` right after the
/// response), and answering that with a blocking `recv_timeout` inside the stub
/// parks a Tokio worker against a wall-clock deadline that parallel test load can
/// occasionally blow past. An awaited `oneshot` parks no worker and races no clock.
async fn async_http_stub<F, Fut>(respond: F) -> (String, Arc<std::sync::Mutex<Vec<String>>>)
where
    F: Fn(&str, &str) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = (u16, &'static str, String)> + Send + 'static,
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
                let (status, kind, reply) = respond(&path, &body).await;
                let text = format!("HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
                let _ = sock.write_all(text.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), seen)
}

#[tokio::test]
async fn jev_can_send_a_private_sticker_without_calling_the_writer() -> Result<()> {
    let (model, drafts) = http_stub(review_turns(vec![sse_text("不應出現")], "approve")).await;
    let (judge, decisions) = http_stub(|_, body| {
        (
            200,
            "application/json",
            choice_answer(body, "sticker:wave", 0.01),
        )
    })
    .await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    // A canary credential: it may travel in a header, never in a body.
    cfg.llm_key = "sk-review-canary".into();
    cfg.stickers_file = sticker_file("jev-direct", "wave = CAACAgQAAxkBAAIwave | 兔子揮手\n")?;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "用我的兔子貼圖打招呼")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    // The writer is never asked: the model endpoint saw exactly one review turn.
    let model_seen = drafts.lock().unwrap().clone();
    assert_eq!(
        model_seen.len(),
        1,
        "exactly one review per selected sticker: {model_seen:?}"
    );
    assert!(model_seen[0].contains(REVIEW_MARK), "{model_seen:?}");
    let raw = &model_seen[0];
    let body = raw
        .split_once('\n')
        .map(|(_, body)| body)
        .unwrap_or(raw.as_str());
    let request: Value = serde_json::from_str(body).expect("the review request is JSON");
    assert!(
        request.get("tools").is_none() && request.get("tool_choice").is_none(),
        "a review never offers tools: {body}"
    );
    let state: Value = serde_json::from_str(
        request["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .expect("state carried as a string"),
    )
    .expect("the review state is JSON");
    assert_eq!(state["sticker"]["label"], "wave");
    assert_eq!(state["sticker"]["description"], "兔子揮手");
    assert_eq!(state["stage"], "route");
    assert_eq!(state["mode"], "reply");
    assert!(!body.contains("CAACAgQAAxkBAAIwave"), "no file id: {body}");
    assert!(!body.contains("sk-review-canary"), "no credential: {body}");
    assert!(!body.contains("test-only"), "no other key: {body}");
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("/sendSticker") && sent[0].contains("CAACAgQAAxkBAAIwave"));
    let request = decisions.lock().unwrap().join("\n");
    assert!(request.contains("兔子揮手") && request.contains("\"type\":\"choice\""));
    assert!(!request.contains("CAACAgQAAxkBAAIwave"));
    Ok(())
}

#[tokio::test]
async fn valid_jev_silence_never_falls_back_even_at_low_confidence() -> Result<()> {
    let (model, drafts) = http_stub(model_turns(vec![sse_text("不應出現")])).await;
    let (judge, decisions) =
        http_stub(|_, body| (200, "application/json", choice_answer(body, "silent", 0.0))).await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    cfg.auto_chance = 0.0;
    cfg.min_text_len = 100;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "嗨")], bot(), cfg.clone())
        .await?;
    engine.process_chat(5).await?;
    let mut reply = update(2, 6, 11, "嗯");
    reply.message.as_mut().unwrap().reply_to_message =
        update(1, 6, 22, "明天再說").message.map(Box::new);
    store.ingest(vec![reply], bot(), cfg).await?;
    engine.process_chat(6).await?;
    assert_eq!(
        decisions.lock().unwrap().len(),
        2,
        "local length, human-reply and sampling rules cannot bypass Jev"
    );
    assert!(drafts.lock().unwrap().is_empty() && sent.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn approved_text_is_buffered_and_cannot_smuggle_a_writer_selected_sticker() -> Result<()> {
    let (model, drafts) =
        http_stub(model_turns(vec![sse_text("今天辛苦了。\n[sticker:wave]")])).await;
    let (telegram, sent) = telegram_stub_ids().await;
    let pending_output = sent.clone();
    let (judge, decisions) = http_stub(move |_, body| {
        assert!(
            pending_output.lock().unwrap().is_empty(),
            "nothing may leave before the delivery choice"
        );
        let request: Value = serde_json::from_str(body).unwrap();
        if request["state"]["stage"] == "delivery" {
            assert_eq!(request["state"]["draft"], "今天辛苦了。");
        }
        (200, "application/json", choice_answer(body, "text", 0.01))
    })
    .await;
    let mut cfg = judged_config(&model, judge);
    cfg.stickers_file = sticker_file("jev-text", "wave = CAACAgQAAxkBAAIwave | 揮手\n")?;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "忙完工作了")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    assert_eq!(drafts.lock().unwrap().len(), 1);
    assert_eq!(decisions.lock().unwrap().len(), 2);
    let sent = sent.lock().unwrap().clone();
    assert_eq!(
        sent.len(),
        1,
        "no placeholder, preview or sticker accompanies approved text"
    );
    assert!(sent[0].contains("今天辛苦了。") && sent[0].contains("/sendMessage"));
    Ok(())
}

#[tokio::test]
async fn jev_can_replace_or_reject_a_draft_without_releasing_it() -> Result<()> {
    for final_choice in ["silent", "sticker:grin"] {
        let (model, drafts) = http_stub(review_turns(
            vec![sse_text("這段草稿不能發送。[sticker:wave]")],
            "approve",
        ))
        .await;
        let (judge, decisions) = http_stub(move |_, body| {
            let request: Value = serde_json::from_str(body).unwrap();
            let action = if request["state"]["stage"] == "route" {
                "text"
            } else {
                final_choice
            };
            (200, "application/json", choice_answer(body, action, 0.2))
        })
        .await;
        let (telegram, sent) = telegram_stub_ids().await;
        let mut cfg = judged_config(&model, judge);
        cfg.stickers_file = sticker_file(
            "jev-replace",
            "wave = CAACAgQAAxkBAAIwave | 揮手\ngrin = CAACAgQAAxkBAAIgrin | 大笑\n",
        )?;
        let store = Store::open(":memory:".into()).await?;
        let engine = engine(cfg.clone(), &store, telegram);
        store
            .ingest(vec![private(1, 5, "聊一下")], bot(), cfg)
            .await?;
        engine.process_chat(5).await?;
        assert_eq!(
            drafts
                .lock()
                .unwrap()
                .iter()
                .filter(|request| !request.contains(REVIEW_MARK))
                .count(),
            1,
            "exactly one writer turn"
        );
        assert_eq!(decisions.lock().unwrap().len(), 2);
        let sent = sent.lock().unwrap().clone();
        if final_choice == "silent" {
            assert!(sent.is_empty());
        } else {
            assert_eq!(sent.len(), 1);
            assert!(sent[0].contains("/sendSticker") && sent[0].contains("CAACAgQAAxkBAAIgrin"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn unavailable_or_malformed_jev_uses_the_legacy_reply_path() -> Result<()> {
    for failure in [
        "http",
        "unknown",
        "missing_probability",
        "invalid_confidence",
    ] {
        let (model, drafts) = http_stub(model_turns(vec![sse_text("備援回覆")])).await;
        let (judge, _) = http_stub(move |_, body| {
            let mut response: Value =
                serde_json::from_str(&choice_answer(body, "silent", 0.9)).unwrap();
            match failure {
                "unknown" => response["answers"]["reply"]["choice"] = "invented-sticker".into(),
                "missing_probability" => {
                    response["answers"]["reply"]["probabilities"]
                        .as_object_mut()
                        .unwrap()
                        .remove("text");
                }
                "invalid_confidence" => response["answers"]["reply"]["confidence"] = json!(1.5),
                _ => (),
            }
            (
                if failure == "http" { 503 } else { 200 },
                "application/json",
                response.to_string(),
            )
        })
        .await;
        let (telegram, sent) = telegram_stub_ids().await;
        let cfg = judged_config(&model, judge);
        let store = Store::open(":memory:".into()).await?;
        let engine = engine(cfg.clone(), &store, telegram);
        store
            .ingest(vec![private(1, 5, "你好")], bot(), cfg)
            .await?;
        engine.process_chat(5).await?;
        assert_eq!(drafts.lock().unwrap().len(), 1);
        assert!(
            sent.lock()
                .unwrap()
                .iter()
                .any(|request| request.contains("備援回覆")),
            "no fallback for {failure}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn losing_jev_at_delivery_reuses_the_buffered_draft_once() -> Result<()> {
    let (model, drafts) = http_stub(model_turns(vec![sse_text("已完成的文字草稿")])).await;
    let (judge, decisions) = http_stub(|_, body| {
        let request: Value = serde_json::from_str(body).unwrap();
        if request["state"]["stage"] == "delivery" {
            (503, "application/json", "{}".into())
        } else {
            (200, "application/json", choice_answer(body, "text", 0.9))
        }
    })
    .await;
    let (telegram, sent) = telegram_stub_ids().await;
    let cfg = judged_config(&model, judge);
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "你好")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    assert_eq!(drafts.lock().unwrap().len(), 1);
    assert_eq!(
        decisions.lock().unwrap().len(),
        3,
        "one route and a bounded delivery retry"
    );
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("已完成的文字草稿"));
    Ok(())
}

#[tokio::test]
async fn a_writer_failure_does_not_override_a_healthy_jev() -> Result<()> {
    let (model, _) = http_stub(|_, _| (503, "application/json", "{}".into())).await;
    let (judge, decisions) =
        http_stub(|_, body| (200, "application/json", choice_answer(body, "text", 0.9))).await;
    let (telegram, sent) = telegram_stub_ids().await;
    let cfg = judged_config(&model, judge);
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "你好")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    assert_eq!(decisions.lock().unwrap().len(), 1);
    assert!(
        sent.lock().unwrap().is_empty(),
        "no unchecked error message, sticker or alternate reply"
    );
    Ok(())
}

#[tokio::test]
async fn a_valid_group_choice_overrides_semantic_heuristics_but_keeps_rate_limits() -> Result<()> {
    let (model, drafts) = http_stub(|_, _| {
        (
            200,
            "application/json",
            json!({"choices":[{"message":{"content":"好，明天再聊。"}}]}).to_string(),
        )
    })
    .await;
    let (judge, decisions) =
        http_stub(|_, body| (200, "application/json", choice_answer(body, "text", 0.01))).await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    cfg.auto_chance = 0.0;
    cfg.min_text_len = 100;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    let mut reply = update(2, 5, 11, "嗯");
    reply.message.as_mut().unwrap().reply_to_message =
        update(1, 5, 22, "明天再聊").message.map(Box::new);
    store.ingest(vec![reply], bot(), cfg.clone()).await?;
    engine.process_chat(5).await?;
    assert_eq!(drafts.lock().unwrap().len(), 1);
    assert_eq!(decisions.lock().unwrap().len(), 2);
    assert!(sent
        .lock()
        .unwrap()
        .iter()
        .any(|request| request.contains("好，明天再聊。")));
    store
        .ingest(vec![update(3, 5, 11, "先去忙了")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    assert_eq!(
        decisions.lock().unwrap().len(),
        2,
        "the cooldown remains a transport limit"
    );
    Ok(())
}

#[tokio::test]
async fn an_opener_can_be_exactly_the_sticker_jev_selected() -> Result<()> {
    let (model, drafts) = http_stub(review_turns(vec![sse_text("不應出現")], "approve")).await;
    let (judge, decisions) = http_stub(|_, body| {
        (
            200,
            "application/json",
            choice_answer(body, "sticker:wave", 0.8),
        )
    })
    .await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    cfg.proactive_secs = 60;
    cfg.stickers_file = sticker_file("jev-opener", "wave = CAACAgQAAxkBAAIwave | 揮手招呼\n")?;
    let store = Store::open(":memory:".into()).await?;
    input(&store, 1, 5, 11, "等等再聊").await?;
    let engine = engine(cfg, &store, telegram);
    engine.proactive(5).await?;
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("/sendSticker"));
    let model_seen = drafts.lock().unwrap().clone();
    assert_eq!(
        model_seen.len(),
        1,
        "one review, no writer turn: {model_seen:?}"
    );
    assert!(
        model_seen[0].contains(REVIEW_MARK) && model_seen[0].contains("opener"),
        "{model_seen:?}"
    );
    assert!(decisions.lock().unwrap()[0].contains("\"mode\":\"opener\""));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_direct_request_cancels_an_already_approved_interjection() -> Result<()> {
    let store = Store::open(":memory:".into()).await?;
    let arrived = Arc::new(Notify::new());
    let (confirmed_tx, confirmed_rx) = tokio::sync::oneshot::channel::<()>();
    let confirmed_rx = Arc::new(std::sync::Mutex::new(Some(confirmed_rx)));
    let signal = arrived.clone();
    let (judge, _) = async_http_stub(move |_, body| {
        let request: Value = serde_json::from_str(body).unwrap();
        let delivery = request["state"]["stage"] == "delivery";
        let answer = choice_answer(body, "text", 0.9);
        let signal = signal.clone();
        let confirmed = confirmed_rx.clone();
        async move {
            if delivery {
                signal.notify_one();
                // The delivery answer is withheld until the direct ingest finishes:
                // deliver_decision() re-checks store.has_direct() straight after this
                // response, so the direct event must already be committed by then.
                // The oneshot is awaited, not polled on a blocked worker, so the wait
                // depends only on the ingest completing, never on a 2s clock.
                let waiting = confirmed.lock().unwrap().take();
                if let Some(rx) = waiting {
                    rx.await
                        .expect("the direct request completed before delivery is answered");
                }
            }
            (200, "application/json", answer)
        }
    })
    .await;
    let (model, _) = http_stub(|_, _| {
        (
            200,
            "application/json",
            json!({"choices":[{"message":{"content":"今晚吃麵吧。"}}]}).to_string(),
        )
    })
    .await;
    let (telegram, sent) = telegram_stub_ids().await;
    let cfg = judged_config(&model, judge);
    let receiver = store.clone();
    let next_cfg = cfg.clone();
    let incoming = tokio::spawn(async move {
        arrived.notified().await;
        receiver
            .ingest(
                vec![update(2, 5, 11, "@helper_bot 幫我看一下")],
                bot(),
                next_cfg,
            )
            .await
            .unwrap();
        confirmed_tx.send(()).unwrap();
    });
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![update(1, 5, 11, "今晚要吃什麼")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    incoming.await?;
    assert!(store.has_direct(5).await?);
    assert!(
        sent.lock().unwrap().is_empty(),
        "new direct work takes priority even during the final Jev call"
    );
    Ok(())
}

#[tokio::test]
async fn a_jev_timeout_uses_a_bounded_fallback() -> Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                drop(socket);
            });
        }
    });
    let (model, drafts) = http_stub(model_turns(vec![sse_text("逾時後的備援回覆")])).await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, format!("http://{address}"));
    cfg.jev_timeout_secs = 1;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "你好")], bot(), cfg)
        .await?;
    let result =
        tokio::time::timeout(std::time::Duration::from_secs(4), engine.process_chat(5)).await;
    server.abort();
    result??;
    assert_eq!(drafts.lock().unwrap().len(), 1);
    assert!(sent
        .lock()
        .unwrap()
        .iter()
        .any(|request| request.contains("逾時後的備援回覆")));
    Ok(())
}

// --- phase 1: an explicitly addressed summons is never left unanswered ---

/// The judge keeps every choice but one: with an explicit @mention, silence at the
/// route stage is re-issued as text, and the draft still passes delivery judgement.
#[tokio::test]
async fn an_explicit_mention_is_never_answered_with_silence() -> Result<()> {
    let (model, drafts) = http_stub(model_turns(vec![sse_text("早安，我在。")])).await;
    let (judge, decisions) = http_stub(|_, body| {
        let request: Value = serde_json::from_str(body).unwrap();
        let choice = if request["state"]["stage"] == "route" {
            "silent"
        } else {
            "text"
        };
        (200, "application/json", choice_answer(body, choice, 0.9))
    })
    .await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    cfg.stickers_file = PathBuf::from("/nonexistent/STICKERS-mention.md");
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![update(1, 5, 11, "@helper_bot 早安")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    assert_eq!(
        decisions.lock().unwrap().len(),
        2,
        "both stages are still judged; only the silence is overridden"
    );
    assert_eq!(
        drafts.lock().unwrap().len(),
        1,
        "the route override still asks the writer for a draft"
    );
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "exactly one reply, no placeholder or apology");
    assert!(sent[0].contains("早安，我在。") && sent[0].contains("/sendMessage"));
    Ok(())
}

/// Replying to one of the bot's own messages is the other way to be addressed.
#[tokio::test]
async fn a_reply_to_the_bots_own_message_is_never_answered_with_silence() -> Result<()> {
    let (model, drafts) = http_stub(model_turns(vec![sse_text("好，我再說一次。")])).await;
    let (judge, decisions) = http_stub(|_, body| {
        let request: Value = serde_json::from_str(body).unwrap();
        let choice = if request["state"]["stage"] == "route" {
            "silent"
        } else {
            "text"
        };
        (200, "application/json", choice_answer(body, choice, 0.4))
    })
    .await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    cfg.stickers_file = PathBuf::from("/nonexistent/STICKERS-reply.md");
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    let mut asked = update(1, 5, 11, "再說一次");
    let mut quoted = update(2, 5, 99, "我說完了");
    quoted.message.as_mut().unwrap().from = Some(bot());
    asked.message.as_mut().unwrap().reply_to_message =
        Some(Box::new(quoted.message.unwrap()));
    store.ingest(vec![asked], bot(), cfg).await?;
    engine.process_chat(5).await?;
    assert_eq!(decisions.lock().unwrap().len(), 2);
    assert_eq!(drafts.lock().unwrap().len(), 1);
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].contains("好，我再說一次。") && sent[0].contains("/sendMessage"),
        "the approved draft is delivered: {:?}",
        sent
    );
    Ok(())
}

/// Delivery may not swallow what the route stage already committed to: the approved
/// draft reaches the chat even when the judge answers "silent" the second time.
#[tokio::test]
async fn a_delivery_silence_cannot_swallow_an_addressed_draft() -> Result<()> {
    let (model, drafts) =
        http_stub(model_turns(vec![sse_text("查好了，明天會下雨。")])).await;
    let (judge, decisions) = http_stub(|_, body| {
        let request: Value = serde_json::from_str(body).unwrap();
        let choice = if request["state"]["stage"] == "route" {
            "text"
        } else {
            "silent"
        };
        (200, "application/json", choice_answer(body, choice, 0.9))
    })
    .await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    cfg.stickers_file = PathBuf::from("/nonexistent/STICKERS-delivery.md");
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![update(1, 5, 11, "@helper_bot 明天會下雨嗎")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    assert_eq!(
        decisions.lock().unwrap().len(),
        2,
        "the delivery stage is still asked"
    );
    assert_eq!(drafts.lock().unwrap().len(), 1);
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "the approved draft is not swallowed: {:?}", sent);
    assert!(sent[0].contains("查好了，明天會下雨。"));
    Ok(())
}

/// A writer failure behind an explicit summon gets one fixed notice, replying to the
/// summon, and nothing of the provider error reaches the chat.
#[tokio::test]
async fn an_addressed_draft_failure_sends_exactly_one_fixed_notice() -> Result<()> {
    let (model, drafts) = http_stub(|_, _| (503, "application/json", "{}".into())).await;
    let (judge, decisions) =
        http_stub(|_, body| (200, "application/json", choice_answer(body, "text", 0.9))).await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    cfg.stickers_file = PathBuf::from("/nonexistent/STICKERS-notice.md");
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![update(1, 5, 11, "@helper_bot 幫我查一下")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    assert_eq!(drafts.lock().unwrap().len(), 1, "the writer was asked and failed");
    assert_eq!(
        decisions.lock().unwrap().len(),
        1,
        "no delivery stage without a draft"
    );
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "one notice, never a stream of apologies");
    assert!(sent[0].contains("/sendMessage"));
    assert!(
        sent[0].contains("這次我沒能生成回答，請再問我一次。"),
        "the fixed notice: {:?}",
        sent
    );
    assert!(
        sent[0].contains("\"reply_parameters\"")
            && sent[0].contains("\"message_id\":1"),
        "the notice replies to the summon: {:?}",
        sent
    );
    assert!(
        !sent[0].contains("connection failed") && !sent[0].contains("unavailable"),
        "the provider detail stays in the log: {:?}",
        sent
    );
    Ok(())
}

/// A draft that tidies to nothing (a silent control tag) is not put to the judge and
/// gets the same single notice.
#[tokio::test]
async fn an_addressed_empty_draft_sends_exactly_one_fixed_notice() -> Result<()> {
    let (model, drafts) = http_stub(model_turns(vec![sse_text("<SILENT/>")])).await;
    let (judge, decisions) =
        http_stub(|_, body| (200, "application/json", choice_answer(body, "text", 0.9))).await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    cfg.stickers_file = PathBuf::from("/nonexistent/STICKERS-empty.md");
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![update(1, 5, 11, "@helper_bot 在嗎")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    assert_eq!(drafts.lock().unwrap().len(), 1);
    assert_eq!(
        decisions.lock().unwrap().len(),
        1,
        "an empty draft is never put to the judge"
    );
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "exactly one notice: {:?}", sent);
    assert!(sent[0].contains("這次我沒能生成回答，請再問我一次。"));
    assert!(
        sent[0].contains("\"reply_parameters\"")
            && sent[0].contains("\"message_id\":1")
    );
    Ok(())
}

/// MENTION_FORCE_REPLY=0 restores full judge authority over a mention.
#[tokio::test]
async fn mention_force_reply_can_be_switched_off() -> Result<()> {
    let (model, drafts) = http_stub(model_turns(vec![sse_text("不應出現")])).await;
    let (judge, decisions) =
        http_stub(|_, body| (200, "application/json", choice_answer(body, "silent", 0.9))).await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    cfg.mention_force_reply = false;
    cfg.stickers_file = PathBuf::from("/nonexistent/STICKERS-off.md");
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![update(1, 5, 11, "@helper_bot 早安")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    assert_eq!(
        decisions.lock().unwrap().len(),
        1,
        "silence stands when the switch is off"
    );
    assert!(drafts.lock().unwrap().is_empty());
    assert!(
        sent.lock().unwrap().is_empty(),
        "no draft, no notice and no reply"
    );
    Ok(())
}

/// Ordinary chatter nobody addressed keeps the judge's silence: no writer, no notice.
#[tokio::test]
async fn an_unaddressed_interjection_keeps_the_judges_silence() -> Result<()> {
    let (model, drafts) = http_stub(model_turns(vec![sse_text("我插一句")])).await;
    let (judge, decisions) =
        http_stub(|_, body| (200, "application/json", choice_answer(body, "silent", 0.9))).await;
    let (telegram, sent) = telegram_stub_ids().await;
    let cfg = judged_config(&model, judge);
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![update(1, -7, 11, "今天天氣真好")], bot(), cfg)
        .await?;
    engine.process_chat(-7).await?;
    assert_eq!(
        decisions.lock().unwrap().len(),
        1,
        "passive chatter is still judged"
    );
    assert!(drafts.lock().unwrap().is_empty(), "silence needs no writer");
    assert!(sent.lock().unwrap().is_empty(), "and no message");
    Ok(())
}

// --- phase 2: Jev's sticker choice answers to one strict review --------------

/// Route rejection on a direct message: the turn falls into the ordinary text
/// draft flow and is judged once at delivery — never back into a sticker review.
#[tokio::test]
async fn a_rejected_route_sticker_becomes_one_ordinary_text_draft() -> Result<()> {
    let (model, model_seen) =
        http_stub(review_turns(vec![sse_text("那就用文字回答吧。")], "reject")).await;
    let (judge, decisions) = http_stub(|_, body| {
        let request: Value = serde_json::from_str(body).unwrap();
        let choice = if request["state"]["stage"] == "route" {
            "sticker:wave"
        } else {
            "text"
        };
        (200, "application/json", choice_answer(body, choice, 0.9))
    })
    .await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    cfg.stickers_file = sticker_file("jev-review-route", "wave = CAACAgQAAxkBAAIwave | 揮手\n")?;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "打個招呼")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    assert_eq!(
        decisions.lock().unwrap().len(),
        2,
        "route, then exactly one delivery judgement: no recursion into a review"
    );
    let model_seen = model_seen.lock().unwrap().clone();
    let reviews: Vec<&String> = model_seen
        .iter()
        .filter(|r| r.contains(REVIEW_MARK))
        .collect();
    assert_eq!(
        reviews.len(),
        1,
        "the rejected sticker is never re-asked: {model_seen:?}"
    );
    assert!(reviews[0].contains("route"), "{reviews:?}");
    assert_eq!(
        model_seen
            .iter()
            .filter(|r| !r.contains(REVIEW_MARK))
            .count(),
        1,
        "one ordinary writer turn"
    );
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].contains("那就用文字回答吧。") && sent[0].contains("/sendMessage"),
        "{sent:?}"
    );
    assert!(!sent.iter().any(|r| r.contains("/sendSticker")));
    Ok(())
}

/// Delivery rejection: the draft that was already written and judged is sent as
/// text; nothing of the review's own output can surface.
#[tokio::test]
async fn a_rejected_delivery_sticker_releases_the_existing_draft() -> Result<()> {
    let (model, model_seen) =
        http_stub(review_turns(vec![sse_text("辛苦了，先休息吧。")], "reject")).await;
    let (judge, decisions) = http_stub(|_, body| {
        let request: Value = serde_json::from_str(body).unwrap();
        let choice = if request["state"]["stage"] == "route" {
            "text"
        } else {
            "sticker:wave"
        };
        (200, "application/json", choice_answer(body, choice, 0.9))
    })
    .await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    cfg.stickers_file = sticker_file("jev-review-delivery", "wave = CAACAgQAAxkBAAIwave | 揮手\n")?;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "辛苦了嗎")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    assert_eq!(decisions.lock().unwrap().len(), 2);
    let model_seen = model_seen.lock().unwrap().clone();
    let reviews: Vec<&String> = model_seen
        .iter()
        .filter(|r| r.contains(REVIEW_MARK))
        .collect();
    assert_eq!(reviews.len(), 1, "{model_seen:?}");
    assert!(reviews[0].contains("delivery"), "{reviews:?}");
    assert!(
        reviews[0].contains("辛苦了，先休息吧。"),
        "the delivery review sees the draft: {reviews:?}"
    );
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].contains("辛苦了，先休息吧。") && sent[0].contains("/sendMessage"),
        "{sent:?}"
    );
    assert!(!sent.iter().any(|r| r.contains("/sendSticker")));
    Ok(())
}

/// An interjection has no draft to fall back on: a rejected sticker leaves the
/// chat untouched.
#[tokio::test]
async fn a_rejected_interjection_sticker_sends_nothing() -> Result<()> {
    let (model, model_seen) = http_stub(review_turns(vec![sse_text("不應出現")], "reject")).await;
    let (judge, decisions) = http_stub(|_, body| {
        (
            200,
            "application/json",
            choice_answer(body, "sticker:wave", 0.9),
        )
    })
    .await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    cfg.stickers_file = sticker_file(
        "jev-review-interject",
        "wave = CAACAgQAAxkBAAIwave | 揮手\n",
    )?;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![update(1, -7, 11, "今天天氣真好")], bot(), cfg)
        .await?;
    engine.process_chat(-7).await?;
    assert_eq!(decisions.lock().unwrap().len(), 1);
    assert!(
        sent.lock().unwrap().is_empty(),
        "the rejected sticker never leaves"
    );
    let model_seen = model_seen.lock().unwrap().clone();
    assert_eq!(model_seen.len(), 1, "{model_seen:?}");
    assert!(model_seen[0].contains(REVIEW_MARK) && model_seen[0].contains("interject"));
    Ok(())
}

/// A review that cannot produce a strict verdict fails open: the sticker goes out
/// as planned, and the review is attempted exactly once — never retried.
#[tokio::test]
async fn a_failed_review_fails_open_and_sends_the_planned_sticker_once() -> Result<()> {
    for failure in ["http", "garbled", "timeout"] {
        let (model, seen, accepts) = match failure {
            "http" => {
                let (base, seen) = http_stub(|_, body| {
                    if body.contains(REVIEW_MARK) {
                        (500, "application/json", "{}".into())
                    } else {
                        (200, "application/json", review_answer("approve"))
                    }
                })
                .await;
                (base, seen, None)
            }
            "garbled" => {
                let (base, seen) = http_stub(|_, body| {
                    if body.contains(REVIEW_MARK) {
                        (200, "application/json", "this is not json".into())
                    } else {
                        (200, "application/json", review_answer("approve"))
                    }
                })
                .await;
                (base, seen, None)
            }
            _ => {
                // Accepts the connection and never answers: the review must give
                // up on its own and still send the sticker.
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                let address = listener.local_addr()?;
                let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let counted = accepts.clone();
                tokio::spawn(async move {
                    while let Ok((socket, _)) = listener.accept().await {
                        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                            drop(socket);
                        });
                    }
                });
                (
                    format!("http://{address}"),
                    Arc::new(std::sync::Mutex::new(Vec::new())),
                    Some(accepts),
                )
            }
        };
        let (judge, decisions) = http_stub(|_, body| {
            (
                200,
                "application/json",
                choice_answer(body, "sticker:wave", 0.9),
            )
        })
        .await;
        let (telegram, sent) = telegram_stub_ids().await;
        let mut cfg = judged_config(&model, judge);
        if failure == "timeout" {
            // The review's own bound: it must expire long before the test does.
            cfg.request_secs = 1;
        }
        cfg.stickers_file = sticker_file(
            &format!("jev-review-fail-{failure}"),
            "wave = CAACAgQAAxkBAAIwave | 揮手\n",
        )?;
        let store = Store::open(":memory:".into()).await?;
        let engine = engine(cfg.clone(), &store, telegram);
        store
            .ingest(vec![private(1, 5, "打個招呼")], bot(), cfg)
            .await?;
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(8), engine.process_chat(5)).await;
        result??;
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "{failure}: the planned sticker still leaves");
        assert!(
            sent[0].contains("/sendSticker") && sent[0].contains("CAACAgQAAxkBAAIwave"),
            "{failure}: {sent:?}"
        );
        assert_eq!(
            decisions.lock().unwrap().len(),
            1,
            "{failure}: one decision"
        );
        if let Some(count) = &accepts {
            assert_eq!(
                count.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{failure}: exactly one attempt, never a retry"
            );
        } else {
            let seen = seen.lock().unwrap().clone();
            assert_eq!(seen.len(), 1, "{failure}: exactly one attempt: {seen:?}");
            assert!(seen[0].contains(REVIEW_MARK), "{seen:?}");
        }
    }
    Ok(())
}

/// STICKER_REVIEW_ENABLED=0 restores unreviewed sends without touching anything else.
#[tokio::test]
async fn the_sticker_review_can_be_switched_off() -> Result<()> {
    let (model, model_seen) = http_stub(model_turns(vec![sse_text("不應出現")])).await;
    let (judge, decisions) = http_stub(|_, body| {
        (
            200,
            "application/json",
            choice_answer(body, "sticker:wave", 0.9),
        )
    })
    .await;
    let (telegram, sent) = telegram_stub_ids().await;
    let mut cfg = judged_config(&model, judge);
    cfg.sticker_review_enabled = false;
    cfg.stickers_file = sticker_file("jev-review-off", "wave = CAACAgQAAxkBAAIwave | 揮手\n")?;
    let store = Store::open(":memory:".into()).await?;
    let engine = engine(cfg.clone(), &store, telegram);
    store
        .ingest(vec![private(1, 5, "打個招呼")], bot(), cfg)
        .await?;
    engine.process_chat(5).await?;
    assert_eq!(decisions.lock().unwrap().len(), 1);
    assert!(
        model_seen.lock().unwrap().is_empty(),
        "a disabled review costs no request"
    );
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("/sendSticker"));
    Ok(())
}
