pub mod commands;
pub mod config;
pub mod engine;
pub mod jev;
pub mod llm;
pub mod memory;
pub mod model;
pub mod runtime;
pub mod stickers;
pub mod store;
pub mod telegram;
pub mod web;

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn clip(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}
