-- 唯讀查詢；請先在工具中綁定聊天室與記憶編號。
PRAGMA query_only = ON;

-- 活躍、封存、被更正的資料都可由本機管理者檢視；已忘記內容會留空。
SELECT id, subject, predicate, value, object_entity, state, confidence,
       datetime(updated_at, 'unixepoch') AS updated_utc
FROM facts WHERE chat_id = :chat_id ORDER BY id DESC LIMIT 100;

-- 指定事實的來源，外層同時驗證聊天室範圍。
SELECT f.id, e.origin, m.message_id, m.sender_id, e.quote
FROM facts f JOIN evidence e ON e.fact_id = f.id
LEFT JOIN messages m ON m.seq = e.message_seq AND m.chat_id = f.chat_id
WHERE f.chat_id = :chat_id AND f.id = :fact_id;

-- 人物關係。
SELECT subject, predicate, object_entity, value
FROM facts WHERE chat_id = :chat_id AND state = 'active' AND object_entity IS NOT NULL;

-- 佇列；完成的訊息只保留去重編號，原始載荷已清空。
SELECT status, count(*) AS count, min(received_at) AS oldest_received_at
FROM inbox WHERE chat_id = :chat_id GROUP BY status;

-- 近一小時嘗試數。
SELECT category, count(*) AS count
FROM rate_events WHERE chat_id = :chat_id AND happened_at > unixepoch() - 3600
GROUP BY category;

-- 記憶處理與失效世代。
SELECT context_floor, memory_cursor, memory_epoch,
       datetime(memory_retry_at, 'unixepoch') AS retry_utc
FROM chats WHERE chat_id = :chat_id;
