use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, env, path::PathBuf, str::FromStr};

// Deliberately no Debug: configuration contains credentials.
#[derive(Clone)]
pub struct Config {
    pub tg_token: String,
    pub llm_base: String,
    pub llm_key: String,
    pub llm_model: String,
    /// Used only when the primary model cannot answer (timeout, error, empty reply, or a
    /// provider refusal). Unset disables the retry.
    pub fallback_model: Option<String>,
    pub memory_model: String,
    pub system_prompt: String,
    pub group_prompt: String,
    pub allowed_chats: HashSet<i64>,
    pub database: PathBuf,
    /// Read-only sticker label file (STICKERS.md in the working directory). Resolved from
    /// the operator's environment only; a chat argument is a label, never a path.
    pub stickers_file: PathBuf,
    pub history_limit: usize,
    pub input_chars: usize,
    pub prompt_chars: usize,
    pub reply_chars: usize,
    pub memory_top_k: usize,
    pub memory_chars: usize,
    pub memory_max_items: usize,
    pub memory_every_msgs: usize,
    pub memory_batch: usize,
    pub memory_idle_secs: i64,
    pub memory_max_calls_per_hour: usize,
    pub memory_enabled: bool,
    pub auto_join: bool,
    pub auto_chance: f64,
    pub auto_cooldown_secs: i64,
    pub auto_max_per_hour: usize,
    pub auto_check_secs: i64,
    pub auto_checks_per_hour: usize,
    pub min_text_len: usize,
    pub proactive_secs: i64,
    pub batch_ms: u64,
    pub batch_size: usize,
    pub max_workers: usize,
    pub max_pending: usize,
    pub reply_parallel: usize,
    pub background_parallel: usize,
    pub request_secs: u64,
    /// Budget for unsolicited group decisions (interject/opener). Larger prompts and attached
    /// images push these well past a minute on slow gateways, so they get their own setting.
    pub small_secs: u64,
    /// Hidden reasoning is the bulk of latency on some providers. Both are optional: unset
    /// leaves the provider default in place, and the value is passed through verbatim.
    /// `reasoning_effort` covers streamed replies (private chats, mentions); `small_effort`
    /// covers every non-streamed call: interjections, openers and memory extraction.
    pub reasoning_effort: Option<String>,
    pub small_effort: Option<String>,
    /// TypeSafe Jev selects silence, text or a configured sticker for all chat replies.
    /// Available by default when endpoint/key are configured; only outages fall back.
    pub jev_enabled: bool,
    pub jev_base: String,
    pub jev_key: String,
    pub jev_model: String,
    pub jev_timeout_secs: u64,
    /// Explicitly addressed messages (@mention of the bot, or a reply to one of its
    /// own messages) always get an answer: the judge still picks text or a sticker,
    /// but its "silent" is overridden at both stages and a lost draft gets one fixed
    /// notice. MENTION_FORCE_REPLY=0 hands their silence back to the judge.
    pub mention_force_reply: bool,
    /// Stage 2: every sticker Jev selects is described to the main language model
    /// once before sendSticker — approve sends it, reject falls back to the
    /// prepared draft, or silence when there is none. Review failures fail open.
    /// STICKER_REVIEW_ENABLED=0 restores unreviewed sends.
    pub sticker_review_enabled: bool,
    pub vision_enabled: bool,
    pub vision_max_images: usize,
    pub utc_offset_minutes: i64,
    /// Self-hosted SearXNG used for web search, e.g. http://127.0.0.1:8888. Unset turns every
    /// web tool off and the bot answers from the model alone, as before.
    pub searxng_url: Option<String>,
    pub web_max_results: usize,
    /// Searches plus page reads per chat per rolling hour.
    pub web_max_per_hour: usize,
    pub web_timeout_secs: u64,
    /// Passed to SearXNG as `language` (e.g. zh-TW); unset keeps the instance default.
    pub web_language: Option<String>,
    pub web_safesearch: u8,
    /// Whether the model may read whole pages, not only search snippets.
    pub web_read_pages: bool,
    /// Tool rounds per reply before the model must answer with what it has.
    pub web_rounds: usize,
}

fn value(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.into())
}

/// Optional free-form setting. An empty value means "not set", so a blank line in .env behaves
/// like an absent key instead of sending an empty parameter to the provider.
fn optional(key: &str) -> Option<String> {
    env::var(key).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn number<T: FromStr + PartialOrd + Copy>(key: &str, default: T, min: T, max: T) -> Result<T> {
    let parsed = match env::var(key) {
        Ok(s) => s.trim().parse::<T>().map_err(|_| anyhow::anyhow!("invalid {key}"))?,
        Err(_) => default,
    };
    // This also rejects NaN for floating point settings.
    if !(parsed >= min && parsed <= max) { bail!("out of range: {key}"); }
    Ok(parsed)
}

fn flag(key: &str, default: bool) -> Result<bool> {
    match env::var(key).ok().as_deref() {
        None => Ok(default),
        Some("1" | "true") => Ok(true),
        Some("0" | "false") => Ok(false),
        _ => bail!("invalid boolean: {key}"),
    }
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let dir = PathBuf::from(value("MEMORY_DIR", "./memory"));
        let llm_model = value("LLM_MODEL", "gpt-4o-mini");
        // Empty means no fallback: a single-model setup keeps behaving exactly as before.
        let fallback_model = optional("FALLBACK_MODEL");
        let memory_model = value("MEMORY_MODEL", "");
        let mut allowed = HashSet::new();
        for part in value("ALLOWED_CHATS", "").split(',').filter(|s| !s.trim().is_empty()) {
            allowed.insert(part.trim().parse().context("invalid ALLOWED_CHATS")?);
        }
        let history = number("HISTORY_LEN", 20usize, 1, 100)?;
        let group = number("GROUP_CONTEXT_LEN", 30usize, 0, 200)?;
        Ok(Self {
            tg_token: env::var("TG_TOKEN").or_else(|_| env::var("TELEGRAM_BOT_TOKEN")).unwrap_or_default(),
            llm_key: env::var("LLM_API_KEY").or_else(|_| env::var("OPENAI_API_KEY")).unwrap_or_default(),
            llm_base: value("LLM_BASE_URL", "https://api.openai.com/v1").trim_end_matches('/').into(),
            memory_model: if memory_model.trim().is_empty() { llm_model.clone() } else { memory_model },
            llm_model,
            fallback_model,
            system_prompt: value("SYSTEM_PROMPT", "你是友善的聊天助手，請用簡短中文回答。"),
            group_prompt: value("GROUP_PROMPT", "你是友善的群聊助手，接話自然、簡短，一次一兩句，不要硬找話題。"),
            allowed_chats: allowed,
            database: env::var("DATABASE_PATH").map(PathBuf::from).unwrap_or_else(|_| dir.join("bot.sqlite3")),
            stickers_file: crate::stickers::configured_path(),
            history_limit: history * 2 + group,
            input_chars: number("MAX_INPUT_CHARS", 6000usize, 100, 16000)?,
            prompt_chars: number("PROMPT_MAX_CHARS", 18000usize, 4000, 100000)?,
            reply_chars: number("MAX_REPLY_CHARS", 12000usize, 500, 32000)?,
            memory_top_k: number("MEMORY_TOP_K", 8usize, 1, 30)?,
            memory_chars: number("MEMORY_CONTEXT_CHARS", 2000usize, 200, 6000)?,
            memory_max_items: number("MEMORY_MAX_ITEMS", 200usize, 10, 5000)?,
            memory_every_msgs: number("MEMORY_EVERY_MSGS", 8usize, 2, 200)?,
            memory_batch: number("MEMORY_BATCH_SIZE", 40usize, 4, 100)?,
            memory_idle_secs: number("MEMORY_IDLE_SECS", 120i64, 30, 86400)?,
            memory_max_calls_per_hour: number("MEMORY_MAX_CALLS_PER_HOUR", 12usize, 1, 120)?,
            memory_enabled: flag("MEMORY_ENABLED", true)?,
            auto_join: flag("AUTO_JOIN", true)?,
            auto_chance: number("AUTO_CHANCE", 1.0f64, 0.0, 1.0)?,
            auto_cooldown_secs: number("AUTO_COOLDOWN_SECS", 45i64, 0, 86400)?,
            auto_max_per_hour: number("AUTO_MAX_PER_HOUR", 20usize, 0, 120)?,
            auto_check_secs: number("AUTO_CHECK_SECS", 8i64, 1, 3600)?,
            auto_checks_per_hour: number("AUTO_CHECKS_PER_HOUR", 60usize, 0, 240)?,
            min_text_len: number("MIN_TEXT_LEN", 2usize, 1, 100)?,
            proactive_secs: number("PROACTIVE_AFTER_SECS", 0i64, 0, 86400)?,
            batch_ms: number("GROUP_BATCH_MS", 1200u64, 0, 5000)?,
            batch_size: number("GROUP_BATCH_SIZE", 16usize, 1, 100)?,
            max_workers: number("MAX_CHAT_WORKERS", 16usize, 1, 128)?,
            max_pending: number("MAX_PENDING_UPDATES", 5000usize, 100, 100000)?,
            reply_parallel: number("LLM_REPLY_CONCURRENCY", 4usize, 1, 32)?,
            background_parallel: number("LLM_BACKGROUND_CONCURRENCY", 1usize, 1, 4)?,
            request_secs: number("LLM_TIMEOUT_SECS", 60u64, 10, 180)?,
            small_secs: number("LLM_SMALL_TIMEOUT_SECS", 90u64, 10, 300)?,
            reasoning_effort: optional("LLM_REASONING_EFFORT"),
            small_effort: optional("LLM_SMALL_REASONING_EFFORT"),
            jev_enabled: flag("JEV_ENABLED", true)?,
            jev_base: value("JEV_BASE_URL", ""),
            jev_key: optional("JEV_API_KEY").unwrap_or_default(),
            jev_model: value("JEV_MODEL", "jev-1.13"),
            jev_timeout_secs: number("JEV_TIMEOUT_SECS", 12u64, 2, 60)?,
            mention_force_reply: flag("MENTION_FORCE_REPLY", true)?,
            sticker_review_enabled: flag("STICKER_REVIEW_ENABLED", true)?,
            vision_enabled: flag("VISION_ENABLED", true)?,
            vision_max_images: number("VISION_MAX_IMAGES", 2usize, 1, 8)?,
            utc_offset_minutes: (number("BOT_UTC_OFFSET", 8.0f64, -12.0, 14.0)? * 60.0).round() as i64,
            searxng_url: optional("SEARXNG_URL").map(|u| u.trim_end_matches('/').to_string()),
            web_max_results: number("WEB_SEARCH_MAX_RESULTS", 5usize, 1, 10)?,
            web_max_per_hour: number("WEB_MAX_PER_HOUR", 30usize, 1, 500)?,
            web_timeout_secs: number("WEB_TIMEOUT_SECS", 12u64, 3, 60)?,
            web_language: optional("WEB_SEARCH_LANGUAGE"),
            web_safesearch: number("WEB_SEARCH_SAFESEARCH", 1u8, 0, 2)?,
            web_read_pages: flag("WEB_READ_PAGES", true)?,
            web_rounds: number("WEB_TOOL_ROUNDS", 3usize, 1, 5)?,
        })
    }

    pub fn validate_live(&self) -> Result<()> {
        if self.tg_token.is_empty() || self.llm_key.is_empty() { bail!("missing bot or model credential"); }
        let url = reqwest::Url::parse(&self.llm_base).context("invalid LLM_BASE_URL")?;
        if !matches!(url.scheme(), "https" | "http") || !url.username().is_empty() || url.password().is_some() {
            bail!("LLM_BASE_URL must be an HTTP(S) URL without embedded credentials");
        }
        if self.memory_chars + self.input_chars >= self.prompt_chars {
            bail!("PROMPT_MAX_CHARS must exceed MAX_INPUT_CHARS + MEMORY_CONTEXT_CHARS");
        }
        if let Some(base) = &self.searxng_url {
            let url = reqwest::Url::parse(base).context("invalid SEARXNG_URL")?;
            if !matches!(url.scheme(), "https" | "http") || !url.username().is_empty() || url.password().is_some() {
                bail!("SEARXNG_URL must be an HTTP(S) URL without embedded credentials");
            }
        }
        Ok(())
    }

    pub fn allowed(&self, id: i64) -> bool { self.allowed_chats.is_empty() || self.allowed_chats.contains(&id) }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub auto_join: Option<bool>,
    pub auto_chance: Option<f64>, // Percentage, compatible with legacy settings.
    pub cooldown_secs: Option<i64>,
    pub max_per_hour: Option<usize>,
    pub group_prompt: Option<String>,
    pub proactive_secs: Option<i64>,
    pub memory_enabled: Option<bool>,
}

impl Settings {
    pub fn auto(&self, c: &Config) -> bool { self.auto_join.unwrap_or(c.auto_join) }
    pub fn chance(&self, c: &Config) -> f64 { self.auto_chance.unwrap_or(c.auto_chance * 100.0).clamp(0.0, 100.0) / 100.0 }
    pub fn cooldown(&self, c: &Config) -> i64 { self.cooldown_secs.unwrap_or(c.auto_cooldown_secs).clamp(0, 86400) }
    pub fn max(&self, c: &Config) -> usize { self.max_per_hour.unwrap_or(c.auto_max_per_hour).min(120) }
    pub fn proactive(&self, c: &Config) -> i64 { self.proactive_secs.unwrap_or(c.proactive_secs).clamp(0, 86400) }
    pub fn memory(&self, c: &Config) -> bool { self.memory_enabled.unwrap_or(c.memory_enabled) }
    pub fn prompt<'a>(&'a self, c: &'a Config) -> &'a str { self.group_prompt.as_deref().unwrap_or(&c.group_prompt) }
}
