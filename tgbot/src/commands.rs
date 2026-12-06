use crate::{
    config::Settings,
    engine::Engine,
    model::{Callback, Message, Pending},
    stickers,
};
use anyhow::{Context, Result};
use serde_json::{json, Value};

impl Engine {
    pub async fn command(&self, event: &Pending) -> Result<()> {
        if let Some(cb) = &event.update.callback_query {
            return self.callback(event.update.update_id, cb).await;
        }
        let msg = event
            .update
            .message
            .as_ref()
            .context("command has no message")?;
        // /sticker_id: sending a sticker asks for its file_id — in private chat only.
        // Answered here, before any command parsing, so it is never model input. A group
        // gets silence for a direct sticker: no admin lookup, no notice, no file_id.
        if let Some(sticker) = &msg.sticker {
            if msg.chat.kind != "private" {
                return Ok(());
            }
            return self.reply_file_id(msg, &sticker.file_id).await;
        }
        let text = msg.text.as_deref().unwrap_or("");
        let mut parts = text.split_whitespace();
        let cmd = parts.next().unwrap_or("").split('@').next().unwrap_or("");
        let argument = parts.next().unwrap_or("");
        let chat = msg.chat.id;
        // The command form is private-only for the same reason, admin or not: a group
        // that asks for a file_id (with or without a sticker quoted) is ignored entirely,
        // before the admin gate could answer with a refusal notice.
        if cmd == "/sticker_id" && msg.chat.kind != "private" {
            return Ok(());
        }
        if matches!(cmd, "/start" | "/help") {
            self.telegram.send(chat,"私聊可以直接說話；群組中標註或回覆我就會回答。\n/settings『群設定』\n/reset『清除近期對話』\n/memories 頁碼『查看記憶』\n/memory 編號『查看原始證據』\n/forget 編號『忘記指定記憶』\n/sticker 標籤或file_id或https網址『發送貼紙；動畫與影片使用識別碼』\n/stickers『標籤清單（STICKERS.md）』\n/sticker_id 回覆貼紙訊息『取得該貼紙 file_id』；私聊直接傳送貼紙也會回 file_id（限私聊，群組不回應）\n群組的設定、記憶管理與貼紙操作限管理員。",Some(msg.message_id)).await?;
            return Ok(());
        }
        if !matches!(
            cmd,
            "/settings"
                | "/reset"
                | "/memories"
                | "/memory"
                | "/forget"
                | "/sticker"
                | "/stickers"
                | "/sticker_id"
        ) {
            return Ok(());
        }
        if msg.chat.kind != "private" {
            let uid = msg.from.as_ref().map(|u| u.id).unwrap_or(0);
            if !self.telegram.admin(chat, uid).await? {
                self.telegram
                    .send(chat, "這項管理操作限群組管理員使用。", Some(msg.message_id))
                    .await?;
                return Ok(());
            }
        }
        match cmd {
            "/settings" if msg.chat.kind == "private" => {
                self.telegram
                    .send(chat, "群設定面板請在群組中開啟。", None)
                    .await?;
            }
            "/settings" => self.show_panel(chat, None).await?,
            "/reset" => {
                self.store
                    .reset_context(chat, event.update.update_id)
                    .await?;
                self.telegram
                    .send(chat, "已清除模型使用的近期對話，長期記憶保留。", None)
                    .await?;
            }
            "/memories" => {
                self.list_memories(chat, argument.parse::<usize>().unwrap_or(1).max(1))
                    .await?
            }
            "/memory" => {
                if let Ok(id) = argument.trim_start_matches('#').parse::<i64>() {
                    let detail = self.store.fact_detail(chat, id).await?;
                    self.telegram.send(chat, &detail, None).await?;
                } else {
                    self.telegram
                        .send(chat, "請提供記憶列表中的固定編號。", None)
                        .await?;
                }
            }
            "/forget" => {
                if let Ok(id) = argument.trim_start_matches('#').parse::<i64>() {
                    let count = self
                        .store
                        .forget(chat, Some(id), event.update.update_id)
                        .await?;
                    if count > 0 {
                        self.sync_memory_file().await;
                    }
                    let text = if count > 0 {
                        "已忘記這筆記憶與舊版本，同時清除近期上下文，避免被重新記起。"
                    } else {
                        "找不到這個聊天室的記憶編號。"
                    };
                    self.telegram.send(chat, text, None).await?;
                } else {
                    self.telegram
                        .send(chat, "請提供記憶列表中的固定編號。", None)
                        .await?;
                }
            }
            "/sticker" => {
                // A label-shaped argument is looked up in STICKERS.md first; anything
                // else keeps the direct file_id / https behaviour exactly as before. The
                // config is only consulted (and only able to fail) for label-shaped input.
                let configured = if stickers::is_label(argument) {
                    match stickers::get(&self.cfg.stickers_file, argument) {
                        Ok(found) => found,
                        Err(error) => {
                            self.telegram
                                .send(
                                    chat,
                                    &format!("貼紙設定檔無法讀取：{error}"),
                                    Some(msg.message_id),
                                )
                                .await?;
                            return Ok(());
                        }
                    }
                } else {
                    None
                };
                let target = match configured {
                    Some(id) if id.is_empty() => {
                        self.telegram.send(chat, "這個標籤已建立，但設定檔還沒填入 file_id。先發送一張貼紙取得（/sticker_id），再填回 STICKERS.md。", Some(msg.message_id)).await?;
                        return Ok(());
                    }
                    Some(id) => id,
                    None => match sticker_target(argument) {
                        Ok(target) => target.to_string(),
                        Err(_) => {
                            self.telegram
                                .send(
                                    chat,
                                    "用法：/sticker <貼紙 file_id 或 https『安全連線』網址（僅 .webp『靜態貼紙』）>",
                                    Some(msg.message_id),
                                )
                                .await?;
                            return Ok(());
                        }
                    },
                };
                // A rejected or unreachable send is reported in chat; the log line never
                // carries the target's origin beyond the event tag (Telegram errors do not
                // include the credential).
                if let Err(error) = self
                    .telegram
                    .send_sticker(chat, &target, Some(msg.message_id))
                    .await
                {
                    eprintln!(
                        "{}",
                        serde_json::json!({"event":"sticker_failed","chat_id":chat,"error":error.to_string()})
                    );
                    self.telegram.send(chat,"貼紙沒有送出：請確認這是 Telegram 貼紙的 file_id，或靜態貼紙的安全網頁網址；動畫與影片需使用 file_id『貼紙識別碼』。",None).await?;
                }
            }
            "/stickers" => {
                let text = match stickers::load(&self.cfg.stickers_file) {
                    Ok(labels) if labels.is_empty() => {
                        "尚未設定任何貼紙標籤。在 STICKERS.md 以「標籤 = file_id」新增，file_id 可用 /sticker_id 取得。"
                            .to_string()
                    }
                    Ok(labels) => {
                        let mut text = String::from("貼紙標籤（用 /sticker 標籤 發送）：\n");
                        for (label, value) in labels {
                            text.push_str(&format!(
                                "{label} {}\n",
                                if value.is_empty() {
                                    "（尚未填 file_id）"
                                } else {
                                    "✓"
                                }
                            ));
                        }
                        text
                    }
                    // Safe by construction: the notice carries a line number, never the file's text.
                    Err(error) => format!("貼紙設定檔無法讀取：{error}"),
                };
                self.telegram
                    .send(chat, &text, Some(msg.message_id))
                    .await?;
            }
            "/sticker_id" => {
                match msg
                    .reply_to_message
                    .as_ref()
                    .and_then(|r| r.sticker.as_ref())
                {
                    Some(sticker) => self.reply_file_id(msg, &sticker.file_id).await?,
                    None => {
                        self.telegram
                            .send(
                                chat,
                                "請直接傳送一張貼紙，或用 /sticker_id 回覆該貼紙訊息。",
                                Some(msg.message_id),
                            )
                            .await?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The /sticker_id answer: the raw file_id, clipped, sent to the chat that asked for
    /// it. It never reaches a log line — logs carry the event tag only.
    async fn reply_file_id(&self, msg: &Message, file_id: &str) -> Result<()> {
        self.telegram
            .send(
                msg.chat.id,
                &format!("貼紙 file_id：\n{}", crate::clip(file_id, 512)),
                Some(msg.message_id),
            )
            .await?;
        Ok(())
    }

    async fn list_memories(&self, chat: i64, page: usize) -> Result<()> {
        let facts = self.store.facts(chat, self.cfg.memory_max_items).await?;
        let pages = facts.len().div_ceil(15).max(1);
        let page = page.min(pages);
        let mut text = format!(
            "長期記憶，第 {page}/{pages} 頁，共 {} 筆。編號固定，不會因刪除而重排。\n",
            facts.len()
        );
        for f in facts.iter().skip((page - 1) * 15).take(15) {
            text.push_str(&format!(
                "#{} {}：{}\n",
                f.id,
                crate::clip(&f.subject_label, 24),
                crate::clip(&f.value, 130)
            ));
        }
        if facts.is_empty() {
            text.push_str("目前沒有已保存的記憶。");
        }
        self.telegram.send(chat, &text, None).await?;
        Ok(())
    }

    async fn show_panel(&self, chat: i64, message: Option<i64>) -> Result<()> {
        let s = self.store.settings(chat).await?;
        let on = |b| if b { "開" } else { "關" };
        // With the judge on, the sampling percentage no longer decides anything; say which one is.
        let sampling = if self.jev.enabled() {
            "由 Jev 判斷".to_string()
        } else {
            format!("抽樣 {}%", (s.chance(&self.cfg) * 100.0) as usize)
        };
        let text = format!("群組設定\n自動插話：{}，{}\n插話冷卻：{} 秒，每小時最多 {} 次\n模型判斷上限：每小時 {} 次\nJev 插話判斷：{}\n主動開話題：{} 秒（0 表示關閉）\n長期記憶：{}\n人設：{}\n按鈕可循環切換選項。",
            on(s.auto(&self.cfg)),sampling,s.cooldown(&self.cfg),s.max(&self.cfg),self.cfg.auto_checks_per_hour,
            on(self.jev.enabled()),s.proactive(&self.cfg),on(s.memory(&self.cfg)),style_label(&s));
        let button = |text: &str, action: &str| json!({"text":text,"callback_data":format!("v2:{chat}:{action}")});
        let keyboard = json!([
            [
                button("自動插話", "auto"),
                button("抽樣 30/60/100%", "chance")
            ],
            [
                button("冷卻 30/90/300 秒", "cooldown"),
                button("上限 6/12/30 次", "max")
            ],
            [
                button("開話題 關/30分/2時", "proactive"),
                button("切換人設", "style")
            ],
            [
                button("長期記憶 開/關", "memory"),
                button("查看記憶", "list")
            ],
            [button("清空記憶", "clear"), button("重新整理", "refresh")]
        ]);
        self.telegram.panel(chat, &text, keyboard, message).await
    }

    async fn callback(&self, event: i64, cb: &Callback) -> Result<()> {
        let Some(msg) = &cb.message else {
            return Ok(());
        };
        let chat = msg.chat.id;
        let parts: Vec<_> = cb.data.as_deref().unwrap_or("").splitn(3, ':').collect();
        if parts.len() != 3 || parts[0] != "v2" || parts[1].parse::<i64>().ok() != Some(chat) {
            let _ = self
                .telegram
                .answer(&cb.id, "請在本群開啟新的設定面板。")
                .await;
            return Ok(());
        }
        if !matches!(msg.chat.kind.as_str(), "group" | "supergroup")
            || !self.cfg.allowed(chat)
            || !self.telegram.admin(chat, cb.from.id).await?
        {
            let _ = self.telegram.answer(&cb.id, "只有本群管理員能操作。").await;
            return Ok(());
        }
        let _ = self.telegram.answer(&cb.id, "").await;
        let mut s = self.store.settings(chat).await?;
        match parts[2] {
            "refresh" => return self.show_panel(chat, Some(msg.message_id)).await,
            "list" => return self.list_memories(chat, 1).await,
            "clear" => {
                let keyboard: Value = json!([[{"text":"確認清空","callback_data":format!("v2:{chat}:confirm_clear")},{"text":"返回","callback_data":format!("v2:{chat}:refresh")}]]);
                return self.telegram.panel(chat,"清空全部長期記憶，也會清除模型使用的近期上下文。原始訊息仍保存在本機資料庫。",keyboard,Some(msg.message_id)).await;
            }
            "confirm_clear" => {
                self.store.forget(chat, None, event).await?;
                self.sync_memory_file().await;
                return self.show_panel(chat, Some(msg.message_id)).await;
            }
            "auto" => s.auto_join = Some(!s.auto(&self.cfg)),
            "chance" => {
                s.auto_chance =
                    Some(next((s.chance(&self.cfg) * 100.0) as i64, &[30, 60, 100]) as f64)
            }
            "cooldown" => s.cooldown_secs = Some(next(s.cooldown(&self.cfg), &[30, 90, 300])),
            "max" => s.max_per_hour = Some(next(s.max(&self.cfg) as i64, &[6, 12, 30]) as usize),
            "proactive" => s.proactive_secs = Some(next(s.proactive(&self.cfg), &[0, 1800, 7200])),
            "memory" => s.memory_enabled = Some(!s.memory(&self.cfg)),
            "style" => {
                s.group_prompt = match style_label(&s) {
                    "預設隨和" => Some("你是群裡的玩梗高手，幽默接話，一次一兩句。".into()),
                    "幽默玩梗" => Some("你是群裡的熱情捧哏，口語化接話，一次一兩句。".into()),
                    "熱情捧哏" => {
                        Some("你是群裡的高冷成員，非必要不說話，回應盡量十幾字。".into())
                    }
                    _ => None,
                }
            }
            _ => return Ok(()),
        }
        self.store.set_settings(chat, event, s).await?;
        self.show_panel(chat, Some(msg.message_id)).await
    }
}

fn next(current: i64, options: &[i64]) -> i64 {
    options
        .iter()
        .position(|n| *n == current)
        .map(|i| options[(i + 1) % options.len()])
        .unwrap_or(options[0])
}

/// What sendSticker accepts, checked before any request goes out: a Telegram sticker
/// file_id (base64-style token: base64 and base64url alphabets, with or without `=`
/// padding), or an https URL whose path ends in .webp. Animated/video stickers need
/// a file_id: Telegram does not accept them by URL. Plain http is refused so a
/// sticker link cannot downgrade the transport; `:` and `.` stay out of the token branch
/// so no scheme (`HTTPS://…`, `data:…`) can slip through it.
pub fn sticker_target(argument: &str) -> std::result::Result<&str, &'static str> {
    let target = argument.trim();
    if target.is_empty() {
        return Err("empty");
    }
    if target.len() > 512 || target.contains(char::is_whitespace) {
        return Err("too long or contains whitespace");
    }
    if target.starts_with("https://") {
        let url = reqwest::Url::parse(target).map_err(|_| "invalid sticker URL")?;
        if url.host_str().is_some() && url.username().is_empty() && url.password().is_none()
            && url.path().to_ascii_lowercase().ends_with(".webp") {
            Ok(target)
        } else {
            Err("use a .webp https URL; animated/video stickers require a file_id")
        }
    } else if target.starts_with("http://") {
        Err("plain http is not allowed")
    } else if !target.is_empty()
        && target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '/' | '='))
    {
        Ok(target)
    } else {
        Err("not a sticker file_id or https URL")
    }
}
fn style_label(s: &Settings) -> &'static str {
    match s.group_prompt.as_deref() {
        None => "預設隨和",
        Some(t) if t.contains("玩梗高手") => "幽默玩梗",
        Some(t) if t.contains("熱情捧哏") => "熱情捧哏",
        Some(t) if t.contains("高冷成員") => "高冷簡短",
        Some(_) => "自訂",
    }
}
