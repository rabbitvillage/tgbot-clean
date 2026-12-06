use crate::model::{Update, User};
use anyhow::{anyhow, bail, Context, Result};
use reqwest::Client;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::watch;

#[derive(Clone)]
pub struct Telegram { client: Client, base: String }

#[derive(Deserialize)]
struct Response<T> { ok: bool, result: Option<T>, error_code: Option<i64>, description: Option<String>, parameters: Option<Parameters> }

#[derive(Deserialize)]
struct Parameters { retry_after: Option<u64> }

impl Telegram {
    pub fn new(token: &str) -> Result<Self> { Self::with_base(&format!("https://api.telegram.org/bot{token}")) }
    /// Talk to another Bot API server, such as a self-hosted one; `base` ends in /bot<token>.
    pub fn with_base(base: &str) -> Result<Self> {
        Ok(Self { client:Client::builder().connect_timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none()).build()?, base:base.trim_end_matches('/').to_string() })
    }
    async fn call<T: DeserializeOwned>(&self, method: &str, body: Value, seconds: u64) -> Result<T> {
        // One wait on a short flood-control reply (429 with retry_after), then give up.
        for attempt in 0..2 {
            // Do not format reqwest errors: their URL may contain the bot credential.
            let response = self.client.post(format!("{}/{method}",self.base)).json(&body)
                .timeout(Duration::from_secs(seconds)).send().await.map_err(|_| anyhow!("Telegram connection failed"))?;
            let status = response.status().as_u16();
            let data: Response<T> = response.json().await.map_err(|_| anyhow!("invalid Telegram response ({status})"))?;
            if data.ok { return data.result.context("Telegram response missing result"); }
            let code = data.error_code.unwrap_or(status as i64);
            let description = data.description.as_deref().map(sanitize_description);
            match retry_wait(code, attempt, data.parameters.and_then(|p| p.retry_after)) {
                Some(wait) => tokio::time::sleep(wait).await,
                // The sanitized description carries no credential (see sanitize_description).
                None => bail!(
                    "Telegram rejected request ({code}){}",
                    description.map(|d| format!(": {d}")).unwrap_or_default()
                ),
            }
        }
        bail!("Telegram rejected request (429)")
    }
    pub async fn me(&self) -> Result<User> { self.call("getMe",json!({}),15).await }
    pub async fn updates(&self, offset: i64) -> Result<Vec<Update>> {
        self.call("getUpdates",json!({"offset":offset,"timeout":30,"limit":100,"allowed_updates":["message","callback_query"]}),40).await
    }
    // Link preview cards are off: a reply that lists its sources would otherwise grow a
    // large card for the first link.
    pub async fn send(&self, chat: i64, text: &str, reply: Option<i64>) -> Result<i64> {
        let mut body = json!({"chat_id":chat,"text":preview(text),"link_preview_options":{"is_disabled":true}});
        if let Some(id) = reply { body["reply_parameters"] = json!({"message_id":id,"allow_sending_without_reply":true}); }
        let result: Value = self.call("sendMessage",body,15).await?;
        result.get("message_id").and_then(Value::as_i64).context("Telegram did not return message ID")
    }
    /// Send a sticker. `sticker` is a Telegram sticker file_id or an https URL to a
    /// static .webp file; animations/videos use file_id. Retries do not leak credentials.
    pub async fn send_sticker(&self, chat: i64, sticker: &str, reply: Option<i64>) -> Result<i64> {
        let mut body = json!({"chat_id":chat,"sticker":sticker});
        if let Some(id) = reply { body["reply_parameters"] = json!({"message_id":id,"allow_sending_without_reply":true}); }
        let result: Value = self.call("sendSticker",body,15).await?;
        result.get("message_id").and_then(Value::as_i64).context("Telegram did not return message ID")
    }
    pub async fn edit(&self, chat: i64, id: i64, text: &str) -> Result<()> {
        let _: Value = self.call("editMessageText",json!({"chat_id":chat,"message_id":id,"text":preview(text),
            "link_preview_options":{"is_disabled":true}}),15).await?;
        Ok(())
    }
    /// Download a photo as a data URL for a vision model. Bounded in size and time.
    pub async fn photo_data_url(&self, file_id: &str) -> Result<String> {
        use base64::Engine as _;
        use futures_util::StreamExt;
        const LIMIT: usize = 5_000_000;
        let file: Value = self.call("getFile",json!({"file_id":file_id}),15).await?;
        let path = file.get("file_path").and_then(Value::as_str).context("Telegram file has no path")?;
        if file.get("file_size").and_then(Value::as_u64).unwrap_or(0) as usize > LIMIT { bail!("photo exceeds download limit"); }
        // The download URL embeds the bot credential; never let it reach an error message.
        let url = format!("{}/{path}",self.base.replacen("/bot","/file/bot",1));
        let response = self.client.get(url).timeout(Duration::from_secs(20)).send().await
            .map_err(|_| anyhow!("Telegram file download failed"))?;
        if !response.status().is_success() { bail!("Telegram file download rejected ({})",response.status().as_u16()); }
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| anyhow!("Telegram file download interrupted"))?;
            if bytes.len()+chunk.len() > LIMIT { bail!("photo exceeds download limit"); }
            bytes.extend_from_slice(&chunk);
        }
        let mime = match bytes.get(..4) {
            Some([0x89, b'P', b'N', b'G']) => "image/png",
            Some([b'R', b'I', b'F', b'F']) => "image/webp",
            Some([b'G', b'I', b'F', _]) => "image/gif",
            _ => "image/jpeg",
        };
        Ok(format!("data:{mime};base64,{}",base64::engine::general_purpose::STANDARD.encode(&bytes)))
    }
    pub async fn delete(&self, chat: i64, id: i64) -> Result<()> {
        let _: bool = self.call("deleteMessage",json!({"chat_id":chat,"message_id":id}),10).await?;
        Ok(())
    }
    pub async fn admin(&self, chat: i64, user: i64) -> Result<bool> {
        let result: Value = self.call("getChatMember",json!({"chat_id":chat,"user_id":user}),10).await?;
        Ok(matches!(result.get("status").and_then(Value::as_str),Some("creator" | "administrator")))
    }
    pub async fn answer(&self, id: &str, text: &str) -> Result<()> {
        let _: bool = self.call("answerCallbackQuery",json!({"callback_query_id":id,"text":text}),10).await?;
        Ok(())
    }
    pub async fn panel(&self, chat: i64, text: &str, keyboard: Value, message: Option<i64>) -> Result<()> {
        let mut body = json!({"chat_id":chat,"text":preview(text),"reply_markup":{"inline_keyboard":keyboard}});
        let method = if let Some(id) = message { body["message_id"] = id.into(); "editMessageText" } else { "sendMessage" };
        let _: Value = self.call(method,body,15).await?;
        Ok(())
    }
    pub async fn render(&self, chat: i64, id: i64, mut rx: watch::Receiver<String>) -> Result<()> {
        let mut interval = tokio::time::interval(Duration::from_millis(1200));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last = String::new();
        loop {
            tokio::select! {
                changed = rx.changed() => { if changed.is_err() { break; } }
                _ = interval.tick() => {
                    let text = preview(&rx.borrow().clone());
                    if !text.is_empty() && text != last && self.edit(chat,id,&text).await.is_ok() { last = text; }
                }
            }
        }
        let text = preview(&rx.borrow().clone());
        if !text.is_empty() && text != last { self.edit(chat,id,&text).await?; }
        Ok(())
    }
}

/// One wait on a short flood-control reply (429 with `retry_after`), then give up. The
/// ceiling keeps a chat worker from stalling: 11–30s flood waits are routine in peaks,
/// while anything longer fails fast instead of blocking the queue for half a minute more.
const MAX_RETRY_WAIT_SECS: u64 = 30;

/// The single allowed wait, or None to fail the call now.
fn retry_wait(code: i64, attempt: usize, retry_after: Option<u64>) -> Option<Duration> {
    match retry_after {
        Some(wait) if code == 429 && attempt == 0 && wait <= MAX_RETRY_WAIT_SECS => {
            Some(Duration::from_secs(wait))
        }
        _ => None,
    }
}

/// Telegram's `description` for the log, clipped and stripped of anything credential
/// shaped — any URL, and a bot-token like `<digits>:<secret>` run wherever it sits —
/// so error text can never carry the bot credential into logs or chat notices.
fn sanitize_description(text: &str) -> String {
    let words: Vec<&str> = text
        .split_whitespace()
        .map(|word| {
            if credential_shaped(word) {
                "[redacted]"
            } else {
                word
            }
        })
        .collect();
    crate::clip(&words.join(" "), 200)
}

fn credential_shaped(word: &str) -> bool {
    if word.contains("://") {
        return true;
    }
    let b = word.as_bytes();
    (0..b.len()).any(|i| {
        if !b[i].is_ascii_digit() {
            return false;
        }
        let mut end = i;
        while end < b.len() && b[end].is_ascii_digit() {
            end += 1;
        }
        end - i >= 5
            && b.get(end) == Some(&b':')
            && b.len() > end + 8
            && b[end + 1..=end + 8]
                .iter()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'=' | b'.'))
    })
}

pub fn chunks(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut units = 0;
    for c in text.chars() {
        if units+c.len_utf16() > 3500 { result.push(std::mem::take(&mut current)); units = 0; }
        current.push(c); units += c.len_utf16();
    }
    if !current.is_empty() { result.push(current); }
    result
}
/// One funnel for every outgoing text: clip to Telegram's limit, and drop any sticker
/// tag the model wrote — a raw `[sticker:…]` can never reach a chat.
pub fn preview(text: &str) -> String {
    let text = crate::stickers::preview(text);
    chunks(&text).into_iter().next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions_reach_the_log_without_credentials() {
        assert_eq!(
            sanitize_description("Bad Request: sticker invalid"),
            "Bad Request: sticker invalid"
        );
        assert_eq!(
            sanitize_description("Too  Many\nRequests: retry after 5"),
            "Too Many Requests: retry after 5"
        );
        assert_eq!(
            sanitize_description("123456789:AAHdqLkdqL3xVGvQywZ"),
            "[redacted]"
        );
        assert_eq!(
            sanitize_description("see https://api.telegram.org/bot123456789:AAH_x/getFile"),
            "see [redacted]"
        );
        assert_eq!(
            sanitize_description("echo bot123456789:AAHdqLkdqL3xVGv end"),
            "echo [redacted] end",
            "a token embedded mid-word is redacted too"
        );
        assert!(
            sanitize_description(&"字".repeat(400)).chars().count() <= 200,
            "log lines stay short"
        );
    }

    #[test]
    fn a_flood_wait_retries_once_inside_the_ceiling_and_never_longer() {
        assert_eq!(retry_wait(429, 0, Some(5)), Some(Duration::from_secs(5)));
        assert_eq!(retry_wait(429, 0, Some(30)), Some(Duration::from_secs(30)));
        assert_eq!(
            retry_wait(429, 0, Some(31)),
            None,
            "long floods fail fast instead of blocking the queue"
        );
        assert_eq!(retry_wait(429, 1, Some(1)), None, "one wait only");
        assert_eq!(
            retry_wait(400, 0, Some(1)),
            None,
            "only 429 is flood control"
        );
        assert_eq!(retry_wait(429, 0, None), None, "no wait to honour");
    }
}
