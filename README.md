# tgbot — Telegram group-chat LLM bot + read-only monitoring dashboard

A Telegram bot written in Rust that chats in private messages and groups using any
OpenAI-compatible chat model, plus a small read-only web dashboard (Python standard
library) for watching it run.

## Features

- **Reliable queueing**: incoming updates go into a local persistent queue; each chat is
  processed in order, many chats in parallel, with separate model slots for replies and
  background work.
- **Group participation**: answers when mentioned, can join ongoing conversations and
  open topics on its own, with cooldowns and hourly limits.
- **Jev decision model** (optional external service): decides between staying silent,
  replying with text, or sending a configured sticker; the bot falls back to built-in
  rules only when the service is unavailable.
- **Traceable long-term memory** in SQLite: facts, people/relations, verbatim evidence and
  versions; `/memories`, `/memory <id>` and `/forget <id>` commands.
- **Vision**: images can be passed to the text model.
- **Web search** (optional): via a self-hosted SearXNG instance, with SSRF protection when
  reading pages.
- **Real stickers**: label → `file_id` mapping in a local, never-committed `STICKERS.md`.

## Repository layout

```
tgbot/                 Telegram bot (Rust)
  src/                 source modules
  tests/               functional tests
  Docs/                architecture, verification, migration, feature refinement records, custom queries
  .env.example         configuration template (no real credentials)
  tgbot.service.example  example systemd unit
tgbot-dash/            read-only web dashboard (Python standard library, no dependencies)
  dash.py              backend (read-only SQLite / journalctl / systemctl queries)
  static/              single-page frontend
  deploy/              deploy script + nginx / systemd / fail2ban templates
SETUP.md               pre-deployment checklist (Traditional Chinese)
PACKAGE-NOTES.md       packaging and redaction notes
```

## Quick start (bot)

```sh
cd tgbot
cp .env.example .env          # fill in TG_TOKEN and LLM_API_KEY at least
cargo build --release --locked
./target/release/tgbot run
```

### Main environment variables

The full list with defaults is in [`tgbot/.env.example`](tgbot/.env.example).

| Variable | Required | Description |
| --- | --- | --- |
| `TG_TOKEN` | yes | Telegram bot token from @BotFather (alias `TELEGRAM_BOT_TOKEN`). |
| `LLM_API_KEY` | yes | API key of the OpenAI-compatible model provider (alias `OPENAI_API_KEY`). |
| `LLM_BASE_URL` / `LLM_MODEL` | no | Model endpoint and model name. |
| `ALLOWED_CHATS` | recommended | Comma-separated chat IDs allowed to use the bot. Empty = anyone. |
| `DATABASE_PATH` | recommended | Absolute path of the SQLite database (default `./memory/bot.sqlite3`). |
| `JEV_ENABLED` / `JEV_BASE_URL` / `JEV_API_KEY` | no | Decision-model service. |
| `SEARXNG_URL` | no | Self-hosted SearXNG base URL for web search. |
| `STICKERS_FILE` | no | Sticker label file (default `STICKERS.md`). |

Dashboard variables: `TGBOT_DIR` (bot folder, default `/opt/tgbot`) and `TGBOT_DB`
(database path, default `$TGBOT_DIR/memory/bot.sqlite3`).

## Quick start (dashboard)

See [`tgbot-dash/README.md`](tgbot-dash/README.md) and section 4 of [SETUP.md](SETUP.md).
The dashboard listens on `127.0.0.1:8787` behind nginx. The default nginx template is
**plain HTTP**: use HTTPS, an IP allowlist or an SSH tunnel before exposing it.

## Tests

```sh
cd tgbot && cargo test --locked             # unit + functional tests (offline, fake services)
python3 tgbot-dash/_localtest.py            # dashboard smoke test with a throw-away database (writes to /tmp/dashtest)
```

## Privacy notes

The bot stores **every chat message verbatim** in its local SQLite database
(`tgbot/memory/`, git-ignored). Do not copy `memory/` when moving a deployment unless you
intend to move that data. See section 8 of SETUP.md for what is sent to which service.

## Authors

- rabbitvillage
- minis-agent — co-author (initial dashboard deployment and the server-code sync commit)

## License

MIT — see [LICENSE](LICENSE).

---

## 繁體中文說明

這是用 Rust 寫的 Telegram 群聊機器人，可接任何 OpenAI 相容的聊天模型；另附一個只讀的網頁監控面板（Python 標準函式庫）。

- 功能：私聊、群組點名、自動插話與開話題、可追溯的長期記憶（SQLite）、看圖、自架 SearXNG 上網查詢、真正的貼紙。
- 安裝：`cd tgbot && cp .env.example .env`，至少填 `TG_TOKEN`『Telegram 機器人金鑰』與 `LLM_API_KEY`『模型服務金鑰』，
  再 `cargo build --release --locked`。部署前請先讀 [SETUP.md『部署前必做設定』](SETUP.md)。
- 監控面板預設是不加密的 HTTP，對外開放前必須改用 HTTPS、限制 IP 或 SSH 通道。
- 機器人會把所有聊天原文存在本機資料庫 `tgbot/memory/`（不進版本控管）。
- 作者：rabbitvillage；共同作者：minis-agent。授權：MIT。
