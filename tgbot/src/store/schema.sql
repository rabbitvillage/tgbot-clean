PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA busy_timeout = 5000;

CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS chats (
    chat_id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL DEFAULT 'unknown',
    settings TEXT NOT NULL DEFAULT '{}',
    context_floor INTEGER NOT NULL DEFAULT 0,
    memory_cursor INTEGER NOT NULL DEFAULT 0,
    memory_epoch INTEGER NOT NULL DEFAULT 0,
    memory_retry_at INTEGER NOT NULL DEFAULT 0,
    last_activity INTEGER NOT NULL DEFAULT 0,
    last_proactive INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS inbox (
    update_id INTEGER PRIMARY KEY,
    chat_id INTEGER NOT NULL REFERENCES chats(chat_id),
    priority INTEGER NOT NULL,
    payload TEXT NOT NULL,
    status INTEGER NOT NULL DEFAULT 0 CHECK(status IN (0,1,2)),
    received_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS inbox_ready ON inbox(status, chat_id, update_id);
CREATE TABLE IF NOT EXISTS messages (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id INTEGER NOT NULL REFERENCES chats(chat_id),
    message_id INTEGER NOT NULL,
    sender_id INTEGER,
    sender_name TEXT NOT NULL DEFAULT '',
    role TEXT NOT NULL CHECK(role IN ('user','assistant')),
    content TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE(chat_id, message_id, role)
);
CREATE INDEX IF NOT EXISTS messages_chat_seq ON messages(chat_id, seq);
CREATE INDEX IF NOT EXISTS messages_memory ON messages(chat_id, role, seq);
CREATE TABLE IF NOT EXISTS entities (
    chat_id INTEGER NOT NULL REFERENCES chats(chat_id),
    entity_key TEXT NOT NULL,
    label TEXT NOT NULL,
    PRIMARY KEY(chat_id, entity_key)
);
CREATE TABLE IF NOT EXISTS facts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id INTEGER NOT NULL REFERENCES chats(chat_id),
    subject TEXT NOT NULL,
    predicate TEXT NOT NULL,
    value TEXT NOT NULL,
    object_entity TEXT,
    confidence REAL NOT NULL CHECK(confidence BETWEEN 0 AND 1),
    state TEXT NOT NULL DEFAULT 'active' CHECK(state IN ('active','superseded','archived','forgotten')),
    supersedes INTEGER REFERENCES facts(id),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY(chat_id,subject) REFERENCES entities(chat_id,entity_key),
    FOREIGN KEY(chat_id,object_entity) REFERENCES entities(chat_id,entity_key)
);
CREATE INDEX IF NOT EXISTS facts_chat_subject ON facts(chat_id, state, subject);
CREATE INDEX IF NOT EXISTS facts_graph_object ON facts(chat_id, state, object_entity);
CREATE TABLE IF NOT EXISTS fact_terms (
    chat_id INTEGER NOT NULL,
    term TEXT NOT NULL,
    fact_id INTEGER NOT NULL REFERENCES facts(id),
    PRIMARY KEY(chat_id, term, fact_id)
);
CREATE TABLE IF NOT EXISTS evidence (
    fact_id INTEGER NOT NULL REFERENCES facts(id),
    message_seq INTEGER REFERENCES messages(seq),
    quote TEXT NOT NULL,
    origin TEXT NOT NULL DEFAULT 'message',
    UNIQUE(fact_id, message_seq, quote)
);
CREATE TABLE IF NOT EXISTS rate_events (
    chat_id INTEGER NOT NULL REFERENCES chats(chat_id),
    category TEXT NOT NULL,
    happened_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS rate_lookup ON rate_events(chat_id, category, happened_at);
PRAGMA user_version = 1;
