use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Human-maintained sticker labels, read-only at runtime. Same rule as `memory::FILE`:
/// a fixed name resolved against the working directory (the systemd unit pins
/// WorkingDirectory), never built from user input.
pub const FILE: &str = "STICKERS.md";
/// The whole file is bounded: it is read on every lookup, so a runaway edit cannot turn
/// one command into a large allocation.
pub const MAX_BYTES: usize = 16 * 1024;
/// At most this many labels, which keeps `/stickers` inside one message.
pub const MAX_ENTRIES: usize = 64;
/// Label whitelist — and the gate that decides whether a `/sticker` argument is looked up
/// as a label at all: lowercase ASCII, digits, `_`, `-`, 1..=32 bytes. Real file_ids carry
/// uppercase and are far longer, so the two never collide.
pub fn is_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

/// The model's controlled sticker marker: `[sticker:label]`. The model only ever writes
/// a label; the reply path resolves it against this file, so no prompt and no model
/// output ever needs a real file_id.
pub const MARKER: &str = "[sticker:";

const NAMES: &[&str] = &["sticker", "貼紙", "貼圖", "贴纸", "贴图"];

/// Pull the first valid label out and remove every recognized control span, including
/// an unfinished tag. The caller resolves the label against the operator's catalog;
/// model output itself can never supply a file_id or a URL.
pub fn take(text: &str) -> (Option<String>, String) {
    strip(text, false, &configured_path())
}

/// Streaming text may stop anywhere inside a control marker. Hold the possible
/// marker back until it is complete; never flash its prefix in the chat.
pub fn preview(text: &str) -> String {
    strip(text, true, &configured_path()).1
}

/// A bare `[label]` — no `sticker:` prefix — counts as a control span only when it names
/// a label this operator can actually send. Ordinary prose like `[sigh]` or `[範例]` is
/// left exactly as written, so tolerating the model's shorthand cannot eat a real
/// sentence. The model drops the prefix often enough that the strict grammar alone leaked
/// the tag into chat.
fn bare_sendable(path: &Path, name: &str) -> bool {
    if !is_label(name) {
        return false;
    }
    load_catalog(path)
        .map(|catalog| {
            catalog
                .iter()
                .any(|(label, entry)| label.as_str() == name && !entry.target.is_empty())
        })
        .unwrap_or(false)
}

/// The streaming half of `bare_sendable`: a sendable label the current prefix is still
/// growing into, so a partly streamed `[demo_0` is held back instead of flashing.
fn bare_prefix(path: &Path, name: &str) -> bool {
    if name.is_empty() || !is_label(name) {
        return false;
    }
    load_catalog(path)
        .map(|catalog| {
            catalog
                .iter()
                .any(|(label, entry)| !entry.target.is_empty() && label.starts_with(name))
        })
        .unwrap_or(false)
}

fn strip(text: &str, streaming: bool, path: &Path) -> (Option<String>, String) {
    let mut label = None;
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(['[', '【']) {
        let opening = rest[start..].chars().next().unwrap();
        let after = &rest[start + opening.len_utf8()..];
        let close = if opening == '[' { ']' } else { '】' };
        // The control grammar is small; do not rescan a whole long answer for
        // every ordinary opening bracket in prose.
        let bound = after.char_indices().nth(128).map(|(i, _)| i).unwrap_or(after.len());
        let end = after[..bound].find(close);
        let inner = after[..end.unwrap_or(bound)].trim();
        let (name, value) = inner.split_once([':', '：']).unwrap_or((inner, ""));
        let name = name.trim().to_ascii_lowercase();
        // The documented grammar is `[sticker:label]`. The model also drops the prefix and
        // writes the bare `[label]`, which used to reach the chat as literal text: accept
        // that only when it names a label this operator can actually send, so an ordinary
        // `[sigh]` in prose is never eaten.
        let prefixed = NAMES.contains(&name.as_str());
        let bare = end.is_some() && value.is_empty() && bare_sendable(path, &name);
        let pending = end.is_none() && streaming
            && (NAMES.iter().any(|candidate| candidate.starts_with(&name))
                || bare_prefix(path, &name));
        if prefixed || bare || pending {
            out.push_str(&rest[..start]);
            if let Some(end) = end {
                // `[sticker:label]` carries the label after the colon; the tolerated bare
                // `[label]` carries it as the whole inner text.
                let candidate = if bare { name.as_str() } else { value.trim() };
                if label.is_none() && is_label(candidate) {
                    label = Some(candidate.to_string());
                }
                rest = &after[end + close.len_utf8()..];
                continue;
            }
            // An unclosed control tag is not display text, even in the final answer.
            return (label, out);
        }
        out.push_str(&rest[..start + opening.len_utf8()]);
        rest = after;
    }
    out.push_str(rest);
    (label, out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub target: String,
    pub description: String,
}

/// Where the labels live: `STICKERS_FILE` when the operator sets one, else STICKERS.md
/// in the working directory. Only the operator controls this — a chat argument is a
/// label, never a path.
pub fn configured_path() -> PathBuf {
    PathBuf::from(
        std::env::var("STICKERS_FILE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| FILE.to_string()),
    )
}

/// Parse the file body. Every failure is a short line-numbered notice: the offending
/// line's content is never echoed, so a broken or hand-edited file cannot push text into
/// the chat or a log line.
pub fn parse(text: &str) -> Result<BTreeMap<String, String>, String> {
    Ok(parse_catalog(text)?.into_iter().map(|(label, entry)| (label, entry.target)).collect())
}

pub fn parse_catalog(text: &str) -> Result<BTreeMap<String, Entry>, String> {
    let mut labels = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        // Blank lines, `#` headings and HTML comments are prose: this is a .md file first.
        if line.is_empty() || line.starts_with('#') || line.starts_with("<!--") {
            continue;
        }
        let number = index + 1;
        let Some((label, value)) = line.split_once('=') else {
            return Err(format!("第 {number} 行不是「標籤 = file_id」格式"));
        };
        let label = label.trim();
        if !is_label(label) {
            return Err(format!(
                "第 {number} 行的標籤不合規則（小寫英數、_、-，最多 32 字元）"
            ));
        }
        let (value, description) = value.split_once('|').unwrap_or((value, ""));
        let value = value.trim();
        let description = description.trim();
        if description.chars().count() > 100 || description.chars().any(char::is_control) {
            return Err(format!("第 {number} 行的造型描述過長或含控制字元"));
        }
        // A value must be exactly what sendSticker would accept, checked by the same
        // function a direct /sticker argument goes through. Empty stays allowed: the
        // template ships labels with no file_id until the real one is known.
        if !value.is_empty() && crate::commands::sticker_target(value).is_err() {
            return Err(format!(
                "第 {number} 行不是可用的 file_id『貼紙識別碼』或靜態 .webp『貼紙圖片』網址；動畫與影片需使用識別碼"
            ));
        }
        if labels.contains_key(label) {
            return Err(format!("第 {number} 行的標籤重複"));
        }
        labels.insert(label.to_string(), Entry { target: value.to_string(), description: description.to_string() });
    }
    if labels.len() > MAX_ENTRIES {
        return Err(format!("標籤超過 {MAX_ENTRIES} 個"));
    }
    Ok(labels)
}

/// Read the file. Absent means "no labels configured" — not an error, so a checkout
/// without STICKERS.md starts and chats exactly as before.
pub fn load(path: &Path) -> Result<BTreeMap<String, String>, String> {
    Ok(load_catalog(path)?.into_iter().map(|(label, entry)| (label, entry.target)).collect())
}

pub fn load_catalog(path: &Path) -> Result<BTreeMap<String, Entry>, String> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(_) => return Err("檔案無法讀取".to_string()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)
        .map_err(|_| "檔案無法讀取".to_string())?;
    if bytes.len() > MAX_BYTES {
        return Err(format!("檔案超過 {MAX_BYTES} 位元組"));
    }
    let text = String::from_utf8(bytes).map_err(|_| "檔案不是 UTF-8 文字".to_string())?;
    parse_catalog(&text)
}

/// One label. `Ok(None)` means the label is unknown (or the file has no labels yet);
/// `Err` means the file itself is broken and the caller should say so safely.
pub fn get(path: &Path, label: &str) -> Result<Option<String>, String> {
    Ok(load(path)?.get(label).cloned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway catalog so the bare-label rule is tested without touching the
    /// project's own STICKERS.md or the STICKERS_FILE environment variable.
    fn catalog(body: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("tgbot-bare-{stamp}.md"));
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn a_bare_configured_label_becomes_a_sticker_and_leaves_no_text() {
        let path = catalog("demo_04 = CAACAgQAAxkBAAIxyz=\nhollow =\n");
        // The shorthand the model actually wrote, with the sentence it appended: the tag is
        // consumed and the explanation survives as the reply body. `strip()` leaves the
        // surrounding whitespace alone — the reply path tidies it — so assert the invariant
        // (the tag never survives as text) rather than the exact spacing.
        let (label, body) = strip("[demo_04]\n\n一次只能發一張，想看多幾張就多喊幾聲～", false, &path);
        assert_eq!(label.as_deref(), Some("demo_04"));
        assert!(body.contains("一次只能發一張"), "the sentence survives: {body}");
        assert!(!body.contains("demo_04"), "the tag must not reach the chat: {body}");
        // Only a sendable label counts, so ordinary prose is never eaten.
        assert_eq!(strip("[sigh]", false, &path), (None, "[sigh]".to_string()));
        assert_eq!(strip("[範例]", false, &path), (None, "[範例]".to_string()));
        // Unknown, or configured but with no file_id yet: not a control span.
        assert_eq!(strip("[demo_09]", false, &path), (None, "[demo_09]".to_string()));
        assert_eq!(strip("[hollow]", false, &path), (None, "[hollow]".to_string()));
        // The documented form is unchanged.
        assert_eq!(
            strip("[sticker:demo_04]", false, &path),
            (Some("demo_04".to_string()), String::new())
        );
    }

    #[test]
    fn a_partly_streamed_bare_label_is_held_back() {
        let path = catalog("demo_04 = CAACAgQAAxkBAAIxyz=\n");
        assert_eq!(strip("好[demo_0", true, &path).1, "好");
        assert_eq!(strip("好[v", true, &path).1, "好");
        // A bracket that no sendable label starts with still streams as prose.
        assert_eq!(strip("好[x", true, &path).1, "好[x");
    }
}
