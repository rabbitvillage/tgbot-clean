use serde::{ser::SerializeMap, Deserialize, Serialize, Serializer};

#[derive(Clone, Deserialize, Serialize)]
pub struct Update {
    pub update_id: i64,
    pub message: Option<Message>,
    pub callback_query: Option<Callback>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Message {
    pub message_id: i64,
    pub date: Option<i64>,
    pub chat: Chat,
    pub from: Option<User>,
    pub text: Option<String>,
    pub reply_to_message: Option<Box<Message>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo: Option<Vec<PhotoSize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticker: Option<Sticker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_group_id: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct PhotoSize {
    pub file_id: String,
    pub width: i64,
    pub height: i64,
    #[serde(default)]
    pub file_size: Option<i64>,
}

/// The sticker a message carries. Only `file_id` is used — /sticker_id echoes it back and
/// /sticker sends it — so the rest of Telegram's sticker payload is ignored on purpose.
/// Extra fields in the wire JSON (set, emoji, dimensions…) are skipped by serde.
#[derive(Clone, Deserialize, Serialize)]
pub struct Sticker {
    pub file_id: String,
}

impl Message {
    /// Text typed by the user: the message body, or a photo's caption.
    pub fn body(&self) -> Option<&str> {
        self.text.as_deref().or(self.caption.as_deref())
    }
    pub fn has_photo(&self) -> bool { self.photo.as_ref().map(|p| !p.is_empty()).unwrap_or(false) }
    /// What the transcript keeps. Images are never stored, only marked.
    pub fn transcript(&self) -> Option<String> {
        let body = self.body().map(str::trim).filter(|t| !t.is_empty());
        match (self.has_photo(), body) {
            (true, Some(t)) => Some(format!("[圖片] {t}")),
            (true, None) => Some("[圖片]".into()),
            (false, Some(t)) => Some(t.to_string()),
            (false, None) => None,
        }
    }
    /// The largest rendition that stays within a vision-friendly size.
    pub fn best_photo(&self) -> Option<&PhotoSize> {
        let sizes = self.photo.as_ref()?;
        sizes.iter().rfind(|p| p.width.max(p.height) <= 1600 && p.file_size.unwrap_or(0) <= 5_000_000)
            .or_else(|| sizes.first())
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
    pub title: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct User {
    pub id: i64,
    pub is_bot: bool,
    pub username: Option<String>,
    pub first_name: Option<String>,
}

impl User {
    pub fn label(&self) -> String {
        self.username.clone().or_else(|| self.first_name.clone()).unwrap_or_else(|| self.id.to_string())
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Callback {
    pub id: String,
    pub from: User,
    pub message: Option<Message>,
    pub data: Option<String>,
}

/// One chat-completions message. `images` holds data URLs and switches the wire format
/// to multimodal content parts; text-only messages keep the plain string form.
/// `tool_calls` marks an assistant turn that asked for tools, `tool_call_id` the answer
/// to one of those calls.
#[derive(Clone, Debug)]
pub struct ChatMsg {
    pub role: String,
    pub content: String,
    pub images: Vec<String>,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
}

/// A function call the model asked for. `arguments` is the raw JSON text it produced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl ChatMsg {
    pub fn new(role: &str, content: impl Into<String>) -> Self {
        Self { role: role.into(), content: content.into(), images: Vec::new(), tool_calls: Vec::new(), tool_call_id: None }
    }
    /// The assistant turn that requested these calls; it must precede their results.
    pub fn calls(calls: Vec<ToolCall>) -> Self { Self { tool_calls: calls, ..Self::new("assistant", "") } }
    pub fn tool_result(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self { tool_call_id: Some(id.into()), ..Self::new("tool", content) }
    }
}

impl Serialize for ChatMsg {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(None)?;
        map.serialize_entry("role", &self.role)?;
        if !self.images.is_empty() {
            let mut parts = vec![serde_json::json!({"type":"text","text":self.content})];
            parts.extend(self.images.iter().map(|url| serde_json::json!({"type":"image_url","image_url":{"url":url}})));
            map.serialize_entry("content", &parts)?;
        } else if self.content.is_empty() && !self.tool_calls.is_empty() {
            // A pure tool request carries no text; providers expect null rather than "".
            map.serialize_entry("content", &Option::<String>::None)?;
        } else {
            map.serialize_entry("content", &self.content)?;
        }
        if !self.tool_calls.is_empty() {
            let calls: Vec<_> = self.tool_calls.iter().map(|c| serde_json::json!({
                "id":c.id,"type":"function","function":{"name":c.name,"arguments":c.arguments}})).collect();
            map.serialize_entry("tool_calls", &calls)?;
        }
        if let Some(id) = &self.tool_call_id { map.serialize_entry("tool_call_id", id)?; }
        map.end()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EventKind { Passive = 0, Direct = 1, Control = 2 }

impl Update {
    pub fn chat(&self) -> Option<&Chat> {
        self.message.as_ref().map(|m| &m.chat)
            .or_else(|| self.callback_query.as_ref()?.message.as_ref().map(|m| &m.chat))
    }
    pub fn classify(&self, bot: &User) -> Option<EventKind> {
        if let Some(cb) = &self.callback_query {
            return (!cb.from.is_bot && cb.message.is_some()).then_some(EventKind::Control);
        }
        let m = self.message.as_ref()?;
        if m.from.as_ref().map(|u| u.is_bot).unwrap_or(false) { return None; }
        if !matches!(m.chat.kind.as_str(), "private" | "group" | "supergroup") { return None; }
        let text = m.body().unwrap_or("").trim();
        if text.is_empty() && !m.has_photo() && m.sticker.is_none() {
            return None;
        }
        // A sticker message is a request for its file_id (/sticker_id): a control event
        // answered in commands.rs — never model input, so the model never picks or sends
        // stickers, and a sticker from a non-member of the conversation changes nothing.
        if m.sticker.is_some() {
            return Some(EventKind::Control);
        }
        if m.text.is_some() && text.starts_with('/') {
            let token = text.split_whitespace().next()?;
            if let Some((_, target)) = token.split_once('@') {
                if !bot.username.as_deref().map(|n| n.eq_ignore_ascii_case(target)).unwrap_or(false) { return None; }
            }
            return Some(EventKind::Control);
        }
        let mentioned = bot.username.as_deref().map(|name| has_mention(text, name)).unwrap_or(false);
        let reply = m.reply_to_message.as_ref().and_then(|m| m.from.as_ref()).map(|u| u.id == bot.id).unwrap_or(false);
        Some(if m.chat.kind == "private" || mentioned || reply { EventKind::Direct } else { EventKind::Passive })
    }
}

pub fn has_mention(text: &str, name: &str) -> bool {
    let lower = text.to_lowercase();
    let needle = format!("@{}", name.to_lowercase());
    lower.match_indices(&needle).any(|(i, _)| {
        let before = lower[..i].chars().next_back();
        let after = lower[i + needle.len()..].chars().next();
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        !before.map(word).unwrap_or(false) && !after.map(word).unwrap_or(false)
    })
}

#[derive(Clone)]
pub struct Pending {
    pub update: Update,
    pub kind: EventKind,
}

#[derive(Clone, Debug, Serialize)]
pub struct StoredMessage {
    pub seq: i64,
    pub message_id: i64,
    pub sender_id: Option<i64>,
    pub sender_name: String,
    pub role: String,
    pub content: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Fact {
    pub id: i64,
    pub subject: String,
    pub subject_label: String,
    pub predicate: String,
    pub value: String,
    pub object_entity: Option<String>,
    pub confidence: f64,
    pub updated_at: i64,
}
