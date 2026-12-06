use super::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Clone, Debug)]
pub(super) enum ReplyAction {
    Silent,
    Text,
    Sticker(String),
}

pub(super) struct ReplyPlan {
    state: Value,
    catalog: BTreeMap<String, stickers::Entry>,
    pub action: Option<ReplyAction>,
    /// Explicitly addressed: an @mention of the bot or a reply to one of its own
    /// messages. Silence is never the answer for these, at either stage.
    pub addressed: bool,
    /// Verdicts this plan's stickers already received, keyed by label: one sticker
    /// is reviewed at most once per decision, and a route rejection is never
    /// re-asked when the flow moves on to its draft.
    reviewed: Mutex<BTreeMap<String, bool>>,
}

/// The only thing an explicitly addressed sender sees when no answer could be produced:
/// one fixed line, sent once, replying to the message that asked.
const ADDRESSED_FAILURE_NOTICE: &str = "這次我沒能生成回答，請再問我一次。";

impl Engine {
    /// None means the decision service is unavailable, never that it chose silence.
    pub(super) async fn reply_plan(
        &self,
        chat: i64,
        mode: Mode,
        message: Option<&Message>,
    ) -> Result<ReplyPlan> {
        let catalog = stickers::load_catalog(&self.cfg.stickers_file).unwrap_or_else(|error| {
            eprintln!("{}", json!({"event":"sticker_skipped","chat_id":chat,"reason":"config","error":error}));
            BTreeMap::new()
        }).into_iter().filter(|(_, entry)| !entry.target.is_empty()).collect();
        let mode_name = match mode {
            Mode::Reply => "reply",
            Mode::Interject => "interject",
            Mode::Opener => "opener",
        };
        let state = json!({
            "mode": mode_name,
            // The judge cannot see the prompt's clock, and 5am sticker sends proved it
            // needs one: time of day is part of "is this the moment to speak".
            "local_time": local_time(crate::now(), self.cfg.utc_offset_minutes),
            "conversation": self.transcript(chat, 14).await?,
            "latest_message": message.and_then(Message::body).map(|text| crate::clip(text, 3000)),
            "reply_to_message": message.and_then(|m| m.reply_to_message.as_ref()).and_then(|m| m.body()).map(|text| crate::clip(text, 400)),
            "reply_to_human": message.and_then(|m| m.reply_to_message.as_ref()).and_then(|m| m.from.as_ref()).is_some_and(|user| !user.is_bot),
            "has_photo": message.is_some_and(Message::has_photo),
        });
        let mut plan = ReplyPlan {
            state,
            catalog,
            action: None,
            addressed: self.addressed(message),
            reviewed: Mutex::new(BTreeMap::new()),
        };
        plan.action = self.choose_reply(chat, &plan, None).await;
        self.enforce_addressed(chat, &mut plan, "route");
        Ok(plan)
    }

    /// An explicitly addressed message: it @mentions the bot or replies to one of the
    /// bot's own messages. A message with neither stays under the judge's full
    /// authority, so the switch widens nothing but the answer to a summons.
    pub(super) fn addressed(&self, message: Option<&Message>) -> bool {
        if !self.cfg.mention_force_reply {
            return false;
        }
        let Some(message) = message else {
            return false;
        };
        let replied_to_bot = message
            .reply_to_message
            .as_ref()
            .and_then(|quoted| quoted.from.as_ref())
            .is_some_and(|author| author.id == self.bot.id);
        let mentioned = self
            .bot
            .username
            .as_deref()
            .filter(|handle| !handle.is_empty())
            .is_some_and(|handle| {
                message
                    .body()
                    .is_some_and(|text| crate::model::has_mention(text, handle))
            });
        replied_to_bot || mentioned
    }

    /// The judge keeps every choice but one: silence is not an answer to an explicitly
    /// addressed message, so it is re-issued as text at this stage. Logged once per
    /// stage, never with the message text.
    pub(super) fn enforce_addressed(&self, chat: i64, plan: &mut ReplyPlan, stage: &str) {
        if plan.addressed && matches!(plan.action, Some(ReplyAction::Silent)) {
            eprintln!(
                "{}",
                json!({"event":"addressed_silence_overridden","chat_id":chat,"stage":stage})
            );
            plan.action = Some(ReplyAction::Text);
        }
    }

    /// One fixed notice for an answer that could never be produced. Sent at most once
    /// per request; a refused send is logged without the text and never retried.
    pub(super) async fn addressed_failure(&self, chat: i64, reply_to: Option<i64>) {
        if let Err(error) = self
            .telegram
            .send(chat, ADDRESSED_FAILURE_NOTICE, reply_to)
            .await
        {
            eprintln!(
                "{}",
                json!({"event":"addressed_notice_failed","chat_id":chat,"error":error.to_string()})
            );
        }
    }

    async fn choose_reply(
        &self,
        chat: i64,
        plan: &ReplyPlan,
        draft: Option<&str>,
    ) -> Option<ReplyAction> {
        let mut criteria = BTreeMap::from([(
            "silent".into(),
            "保持沉默，不傳送任何訊息；這是正常決策。".into(),
        )]);
        if draft.is_none_or(|text| !text.is_empty()) {
            criteria.insert(
                "text".into(),
                if draft.is_some() {
                    "原樣發送 state.draft 內的完整文字，不附加貼圖。"
                } else {
                    "先由文字模型產生草稿，再交回你確認是否發送。"
                }
                .into(),
            );
        }
        for (label, entry) in &plan.catalog {
            criteria.insert(
                format!("sticker:{label}"),
                format!(
                    "只傳送一張已設定的貼圖，不附加文字。標籤：{label}；造型：{}",
                    entry.description
                ),
            );
        }
        let stage = if draft.is_some() { "delivery" } else { "route" };
        let mut state = plan.state.clone();
        state["stage"] = stage.into();
        if let Some(text) = draft {
            state["draft"] = text.into();
        }
        let started = std::time::Instant::now();
        match self.jev.choose(&state, &criteria).await {
            Ok(selected) => {
                let mut line = json!({"event":"jev_decision","chat_id":chat,"stage":stage,
                    "mode":plan.state["mode"],"choice":selected.choice,
                    "confidence":selected.confidence,"ms":started.elapsed().as_millis()});
                // The draft is the only input the journal never saw; a short prefix makes
                // the rare delivery rejection auditable without logging whole replies.
                if stage == "delivery" {
                    if let Some(draft) = state["draft"].as_str() {
                        line["draft"] = crate::clip(draft, 80).into();
                    }
                }
                eprintln!("{line}");
                // Silence on an explicit @mention breaks the judge's own standing rule;
                // this event exists so the case can be counted rather than discovered
                // by hand in a 700-row sample.
                if selected.choice == "silent" {
                    if let (Some(latest), Some(handle)) =
                        (state["latest_message"].as_str(), self.bot.username.as_deref())
                    {
                        if !handle.is_empty()
                            && latest
                                .to_lowercase()
                                .contains(&format!("@{}", handle.to_lowercase()))
                        {
                            eprintln!("{}", json!({"event":"jev_mention_silent",
                                "chat_id":chat,"mode":plan.state["mode"],
                                "confidence":selected.confidence}));
                        }
                    }
                }
                Some(match selected.choice.as_str() {
                    "silent" => ReplyAction::Silent,
                    "text" => ReplyAction::Text,
                    key => ReplyAction::Sticker(
                        key.strip_prefix("sticker:")
                            .expect("validated choice")
                            .into(),
                    ),
                })
            }
            Err(error) => {
                eprintln!(
                    "{}",
                    json!({"event":"jev_fallback","chat_id":chat,"stage":stage,"reason":error.to_string()})
                );
                None
            }
        }
    }

    /// The single review point for every sticker Jev selects, shared by the route
    /// and the delivery stage. The verdict is cached per label, so a decision can
    /// never review the same sticker twice — a failure is cached as a fail-open
    /// approval too, so nothing is ever retried. Disabled configuration costs no
    /// request. Failures log a sanitized reason, never chat text, and fall open:
    /// the sticker leaves exactly as planned.
    pub(super) async fn review_sticker(
        &self,
        chat: i64,
        plan: &ReplyPlan,
        stage: &str,
        label: &str,
        draft: &str,
    ) -> bool {
        if !self.cfg.sticker_review_enabled {
            return true;
        }
        if let Some(verdict) = plan.reviewed.lock().unwrap().get(label).copied() {
            return verdict;
        }
        if !plan.catalog.contains_key(label) {
            // Delivery reports the missing configuration itself, as it always did.
            return true;
        }
        let mode = plan.state["mode"].as_str().unwrap_or("reply");
        // The reviewer judges the label and its described shape — never the file
        // id, a credential or a URL — plus only the state a decision needs: mode,
        // stage, local time, the latest message, whether the sender addressed the
        // bot, whether the bot's last word was a sticker, and at delivery the
        // draft. No transcript, no conversation text.
        let mut state = json!({
            "mode": mode,
            "stage": stage,
            "local_time": plan.state["local_time"],
            "latest_message": plan.state["latest_message"],
            "addressed": plan.addressed,
            "recent_sticker_reply": plan.state["conversation"].as_str()
                .is_some_and(|text| text.contains("已傳送貼紙")),
            "sticker": {
                "label": label,
                "description": plan.catalog.get(label)
                    .map(|entry| entry.description.as_str()).unwrap_or(""),
            },
        });
        if !draft.is_empty() {
            state["draft"] = crate::clip(draft, 400).into();
        }
        let started = std::time::Instant::now();
        let approve = match self.llm.review(&state).await {
            Ok(verdict) => verdict,
            Err(error) => {
                eprintln!(
                    "{}",
                    json!({"event":"sticker_review_error","chat_id":chat,
                    "mode":mode,"stage":stage,"label":label,
                    "reason":llm::failure_of(&error).map(Failure::code).unwrap_or("unknown"),
                    "error":crate::clip(&error.to_string(),160),
                    "ms":started.elapsed().as_millis(),"fallback":"send"})
                );
                plan.reviewed
                    .lock()
                    .unwrap()
                    .insert(label.to_string(), true);
                return true;
            }
        };
        plan.reviewed
            .lock()
            .unwrap()
            .insert(label.to_string(), approve);
        let verdict = if approve { "approve" } else { "reject" };
        eprintln!(
            "{}",
            json!({"event":"sticker_review","chat_id":chat,"mode":mode,
            "stage":stage,"label":label,"verdict":verdict,
            "ms":started.elapsed().as_millis()})
        );
        approve
    }

    pub(super) async fn direct_decided(
        &self,
        mut plan: ReplyPlan,
        message: &Message,
        album: &[&Message],
        query: &str,
    ) -> Result<()> {
        let chat = message.chat.id;
        // Stage-2 review at route: a rejected sticker hands the turn to the
        // ordinary text draft below instead of sending anything. The verdict is
        // cached under the label, so no stage can review it again.
        let sticker = match plan.action.as_ref() {
            Some(ReplyAction::Sticker(label)) => Some(label.clone()),
            _ => None,
        };
        if let Some(label) = sticker {
            if !self.review_sticker(chat, &plan, "route", &label, "").await {
                plan.action = Some(ReplyAction::Text);
            }
        }
        let Some(ReplyAction::Text) = plan.action else {
            return self
                .deliver_decision(
                    chat,
                    Mode::Reply,
                    &plan,
                    plan.action.as_ref().expect("available decision"),
                    "",
                    Some(message.message_id),
                )
                .await;
        };
        let mut messages = self
            .prompt(
                Scene {
                    chat,
                    group: message.chat.kind != "private",
                    title: message.chat.title.as_deref(),
                    speaker: message.from.as_ref(),
                    query,
                    mode: Mode::Reply,
                    online: self.web.is_some() && self.llm.tools_available(),
                },
                true,
            )
            .await?;
        if let Some(quoted) = quote(message, self.bot.id) {
            attach_text(&mut messages, &quoted);
        }
        attach_images(&mut messages, self.images(album).await);
        let mut readable: HashSet<String> = album
            .iter()
            .filter_map(|m| m.body())
            .chain(message.reply_to_message.as_ref().and_then(|m| m.body()))
            .flat_map(web::links)
            .collect();
        // Drafts and web progress stay local until Jev approves the complete reply.
        let (preview, _receiver) = watch::channel(String::new());
        let mut lookups = 0;
        match self
            .converse(chat, &mut messages, &preview, &mut readable, &mut lookups)
            .await
        {
            Ok(draft) => {
                self.finish_decided(chat, Mode::Reply, &plan, draft, Some(message.message_id))
                    .await
            }
            Err(error) => {
                eprintln!(
                    "{}",
                    json!({"event":"jev_draft_failed","chat_id":chat,"error":error.to_string(),"web_lookups":lookups})
                );
                if plan.addressed {
                    // The summons was explicit: one fixed notice, replying to it,
                    // instead of an empty chat. A refused send is never retried.
                    self.addressed_failure(chat, Some(message.message_id)).await;
                }
                Ok(())
            }
        }
    }

    pub(super) async fn finish_decided(
        &self,
        chat: i64,
        mode: Mode,
        plan: &ReplyPlan,
        draft: String,
        reply_to: Option<i64>,
    ) -> Result<()> {
        let draft = if draft.contains("<SILENT") {
            String::new()
        } else {
            tidy(&stickers::preview(&draft)).trim().to_string()
        };
        if plan.addressed && draft.is_empty() {
            // Nothing survived to deliver: an empty draft is never put to the judge,
            // and the addressed sender gets the one fixed notice instead of silence.
            eprintln!(
                "{}",
                json!({"event":"addressed_draft_empty","chat_id":chat,"stage":"delivery"})
            );
            self.addressed_failure(chat, reply_to).await;
            return Ok(());
        }
        // Only a failed decision request may release the already prepared text.
        // Silence and low confidence never release a draft or invoke another policy.
        let mut action = self
            .choose_reply(chat, plan, Some(&draft))
            .await
            .unwrap_or(ReplyAction::Text);
        if plan.addressed && matches!(action, ReplyAction::Silent) {
            // The delivery stage may not swallow what the route stage committed to.
            eprintln!(
                "{}",
                json!({"event":"addressed_silence_overridden","chat_id":chat,"stage":"delivery"})
            );
            action = ReplyAction::Text;
        }
        self.deliver_decision(chat, mode, plan, &action, &draft, reply_to)
            .await
    }

    pub(super) async fn deliver_decision(
        &self,
        chat: i64,
        mode: Mode,
        plan: &ReplyPlan,
        action: &ReplyAction,
        text: &str,
        reply_to: Option<i64>,
    ) -> Result<()> {
        if (mode == Mode::Interject && self.store.has_direct(chat).await?)
            || (mode == Mode::Opener && self.store.has_pending(chat).await?)
        {
            return Ok(());
        }
        // The last gate before sendSticker: it covers the delivery stage and the
        // interjection/opener route (the direct route already reviewed at entry).
        // A rejection sends the draft that already exists, or stays silent without
        // one; the cached verdict keeps this to one review per sticker.
        let action = match action {
            ReplyAction::Sticker(label) => {
                let stage = if text.is_empty() { "route" } else { "delivery" };
                if self.review_sticker(chat, plan, stage, label, text).await {
                    action
                } else if text.is_empty() {
                    // The direct route was already handed to the text flow before
                    // reaching here, so only an interjection or opener reaches a
                    // rejection with no draft — and they stay silent.
                    return Ok(());
                } else {
                    // Release the already written draft; nothing new is generated.
                    &ReplyAction::Text
                }
            }
            other => other,
        };
        let (id, recorded) = match action {
            ReplyAction::Silent => return Ok(()),
            ReplyAction::Sticker(label) => {
                let entry = plan
                    .catalog
                    .get(label)
                    .context("selected sticker is not configured")?;
                let id = self
                    .telegram
                    .send_sticker(chat, &entry.target, reply_to)
                    .await?;
                if mode != Mode::Reply {
                    self.store.mark_spoken(chat).await?;
                }
                (id, "（已傳送貼紙）".to_string())
            }
            ReplyAction::Text => {
                let parts = telegram::chunks(text);
                let Some(first) = parts.first() else {
                    return Ok(());
                };
                let id = self.telegram.send(chat, first, reply_to).await?;
                if mode != Mode::Reply {
                    self.store.mark_spoken(chat).await?;
                }
                for part in parts.iter().skip(1) {
                    self.telegram.send(chat, part, None).await?;
                }
                (id, text.to_string())
            }
        };
        if let Err(error) = self.store.record_reply(chat, id, recorded).await {
            eprintln!(
                "{}",
                json!({"event":"reply_record_failed","chat_id":chat,"error":error.to_string()})
            );
        }
        Ok(())
    }
}
